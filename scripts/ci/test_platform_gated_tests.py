#!/usr/bin/env python3
"""Run with: python3 -B scripts/ci/test_platform_gated_tests.py."""

import contextlib
import io
from pathlib import Path
import tempfile
import tomllib
import unittest

import platform_gated_tests as gated


class ParserTests(unittest.TestCase):
    def parse(self, source):
        tests, _ = gated.parse_source(source, "crates/example/src/lib.rs")
        return [test for test in tests if gated.has_platform_gate(test.gates)]

    def test_target_os_and_attribute_order_and_lines(self):
        tests = self.parse('''// leading comment
#[cfg(target_os = "linux")]
#[test]
fn linux_only() {}
#[test]
#[cfg(target_os = "macos")]
fn mac_only() {}
#[test]
fn portable() {}
''')
        self.assertEqual([(test.name, test.line) for test in tests], [("linux_only", 4), ("mac_only", 7)])
        self.assertTrue(gated.evaluate(tests[0].gates[0], "linux"))
        self.assertFalse(gated.evaluate(tests[0].gates[0], "macos"))

    def test_not_target_os(self):
        test, = self.parse('''#[cfg(not(target_os = "macos"))]
#[test] fn fallback() {}
''')
        self.assertTrue(gated.evaluate(test.gates[0], "linux"))
        self.assertFalse(gated.evaluate(test.gates[0], "macos"))

    def test_all_test_target_os_multiline(self):
        test, = self.parse('''#[cfg(all(
    test,
    target_os = "linux",
))]
#[test] fn combined() {}
''')
        self.assertTrue(gated.evaluate(test.gates[0], "linux"))
        self.assertFalse(gated.evaluate(test.gates[0], "macos"))

    def test_gated_module_inherits_and_does_not_leak(self):
        tests = self.parse('''#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test] fn first() {}
    mod nested {
        #[cfg(not(target_os = "linux"))]
        #[test] fn second() {}
    }
}
#[test] fn portable() {}
''')
        self.assertEqual([test.name for test in tests], ["tests::first", "tests::nested::second"])
        self.assertEqual([len(test.gates) for test in tests], [1, 2])
        self.assertIn("(2 of 2)", gated.report(tests, "linux"))
        self.assertIn("(0 of 2)", gated.report(tests, "macos"))

    def test_inner_file_and_module_cfg(self):
        tests = self.parse('''#![cfg(target_os = "linux")]
mod tests {
    #![cfg(test)]
    #[test] fn inherited() {}
}
''')
        self.assertEqual(tests[0].name, "tests::inherited")
        self.assertEqual(len(tests[0].gates), 2)

    def test_comments_literals_helpers_and_body_cfg_are_not_tests(self):
        tests = self.parse('''/* #[cfg(target_os = "fake")] /* nested */ #[test] fn fake() {} */
const SAMPLE: &str = r###"#[cfg(target_os = "fake")] #[test] fn fake() {}"###;
#[cfg(target_os = "linux")]
fn helper() { let text = "}\\\"{"; }
#[test]
fn portable() {
    #[cfg(target_os = "linux")] let x = '{';
}
// #[cfg(target_os = "fake")]
#[test] fn another_portable() {}
''')
        self.assertEqual(tests, [])

    def test_any_not_and_unknown_predicates_are_conservative(self):
        tests = self.parse('''#[test]
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn other_os() {}
#[test]
#[cfg(any(feature = "optional", target_os = "linux"))]
fn unknown_feature() {}
#[test]
#[cfg(all(feature = "optional", target_os = "linux"))]
fn linux_with_feature() {}
''')
        self.assertFalse(gated.evaluate(tests[0].gates[0], "linux"))
        self.assertTrue(gated.evaluate(tests[0].gates[0], "windows"))
        self.assertIsNone(gated.evaluate(tests[1].gates[0], "macos"))
        self.assertFalse(gated.evaluate(tests[2].gates[0], "macos"))
        summary = gated.report(tests, "macos")
        self.assertIn("(2 of 3)", summary)
        self.assertNotIn("`unknown_feature`", summary)

    def test_unix_windows_and_nested_family_expressions(self):
        tests = self.parse('''#[cfg(unix)]
#[test] fn unix_only() {}
#[cfg(windows)]
#[test] fn windows_only() {}
#[cfg(all(test, not(windows), any(unix, feature = "optional")))]
#[test] fn nested() {}
''')
        self.assertEqual(len(tests), 3)
        for platform in ("linux", "macos"):
            self.assertEqual([gated.evaluate(test.gates[0], platform) for test in tests], [True, False, True])
        self.assertEqual([gated.evaluate(test.gates[0], "windows") for test in tests], [False, True, False])
        self.assertIsNone(gated.evaluate(tests[0].gates[0], "unknown"))

    def test_malformed_source_is_an_error(self):
        with self.assertRaises(ValueError):
            self.parse('mod tests { #[test] fn broken() {}')


class InventoryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mv-platform-gated-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.source = self.root / "crates/example/src"
        self.source.mkdir(parents=True)
        (self.root / "tests").mkdir()
        self.lib = self.source / "lib.rs"
        self.lib.write_text('''#[cfg(target_os = "linux")]
#[test] fn linux_only() {}
#[cfg(not(target_os = "macos"))]
#[test] fn non_macos() {}
''', encoding="utf-8")

    def run_main(self, *args):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = gated.main(["--root", str(self.root), *args])
        return code, stdout.getvalue(), stderr.getvalue()

    def test_drift_addition_removal_and_gate_change(self):
        self.assertEqual(self.run_main("--update")[0], 0)
        self.assertEqual(self.run_main("--check")[0], 0)
        original = self.lib.read_text(encoding="utf-8")
        self.lib.write_text(original + '\n#[cfg(target_os = "macos")]\n#[test] fn added() {}\n', encoding="utf-8")
        code, _, error = self.run_main("--check")
        self.assertEqual(code, 1)
        self.assertIn("inventory drift", error)
        self.assertIn("added", error)
        self.lib.write_text(original, encoding="utf-8")
        self.assertEqual(self.run_main("--check")[0], 0)
        self.lib.write_text("", encoding="utf-8")
        self.assertEqual(self.run_main("--check")[0], 1)
        self.lib.write_text(original.replace('"linux"', '"macos"'), encoding="utf-8")
        self.assertEqual(self.run_main("--check")[0], 1)

    def test_inventory_keys_on_cfg_file_and_test_not_line(self):
        self.assertEqual(self.run_main("--update")[0], 0)
        pinned = (self.root / "tests/platform-gated.txt").read_text(encoding="utf-8")
        self.assertIn('target_os = "linux"\tcrates/example/src/lib.rs\tlinux_only\n', pinned)
        self.assertNotIn("lib.rs:", pinned)
        original = self.lib.read_text(encoding="utf-8")

        self.lib.write_text("// unrelated edit\nconst SHIFT: u8 = 1;\n\n" + original, encoding="utf-8")
        code, output, error = self.run_main("--check", "--platform", "macos")
        self.assertEqual((code, error), (0, ""))
        self.assertIn("crates/example/src/lib.rs:5", output)

        self.lib.write_text(original.replace("fn linux_only", "fn renamed_linux_only"), encoding="utf-8")
        code, _, error = self.run_main("--check")
        self.assertEqual(code, 1)
        self.assertIn("-" + 'target_os = "linux"\tcrates/example/src/lib.rs\tlinux_only', error)
        self.assertIn("+" + 'target_os = "linux"\tcrates/example/src/lib.rs\trenamed_linux_only', error)

        self.lib.write_text(original + '#[cfg(target_os = "macos")]\n#[test] fn added() {}\n', encoding="utf-8")
        self.assertEqual(self.run_main("--check")[0], 1)
        self.lib.write_text(original.split("#[cfg(not")[0], encoding="utf-8")
        code, _, error = self.run_main("--check")
        self.assertEqual(code, 1)
        self.assertIn("-" + 'not (target_os = "macos")\tcrates/example/src/lib.rs\tnon_macos', error)
        self.lib.write_text(original, encoding="utf-8")
        self.assertEqual(self.run_main("--check")[0], 0)

    def test_summary_appends_and_names_only_excluded_tests(self):
        summary = self.root / "summary.md"
        summary.write_text("Earlier step\n", encoding="utf-8")
        code, output, error = self.run_main("--platform", "macos", "--summary", str(summary))
        self.assertEqual((code, error), (0, ""))
        self.assertIn("(2 of 2)", output)
        self.assertIn("crates/example/src/lib.rs:2", output)
        self.assertEqual(summary.read_text(encoding="utf-8"), "Earlier step\n" + output)
        self.assertEqual(self.run_main("--platform", "linux")[1].count("- `"), 0)

    def test_file_module_gate_reaches_tests(self):
        self.lib.write_text('''#[cfg(all(test, target_os = "macos"))]
mod gated;
#[test] fn portable() {}
''', encoding="utf-8")
        (self.source / "gated.rs").write_text('''#[test] fn inherited() {}
mod nested { #[test] fn nested_test() {} }
''', encoding="utf-8")
        tests = gated.collect(self.root)
        self.assertEqual([test.name for test in tests], ["inherited", "nested::nested_test"])
        self.assertIn("(2 of 2)", gated.report(tests, "linux"))
        self.assertIn("(0 of 2)", gated.report(tests, "macos"))

    def test_split_file_modules_inherit_family_gates(self):
        self.lib.write_text("mod split;\n", encoding="utf-8")
        (self.source / "split.rs").write_text("#[cfg(unix)] mod unix;\n#[cfg(windows)] mod windows;\n", encoding="utf-8")
        split = self.source / "split"
        split.mkdir()
        for platform in ("unix", "windows"):
            (split / f"{platform}.rs").write_text("#[cfg(test)] mod tests { #[test] fn refuses() {} }\n", encoding="utf-8")
        tests = gated.collect(self.root)
        self.assertEqual(len(tests), 2)
        for platform in ("linux", "macos", "windows"):
            self.assertIn("(1 of 2)", gated.report(tests, platform))
        self.assertEqual(self.run_main("--update")[0], 0)
        self.assertEqual(self.run_main("--check", "--platform", "windows")[0], 0)

    def test_missing_inventory_fails(self):
        code, _, error = self.run_main("--check")
        self.assertEqual(code, 1)
        self.assertIn("platform-gated.txt", error)

    def test_checkout_inventory_and_known_groups(self):
        tests = gated.collect(gated.REPO)
        expected = (gated.REPO / "tests/platform-gated.txt").read_text(encoding="utf-8")
        self.assertEqual(gated.inventory(tests), expected)
        paths = {test.path for test in tests}
        self.assertTrue({
            "crates/mv-herdr/src/run.rs",
            "crates/mv-cli/src/commands/board_data.rs",
            "crates/mv-cli/src/commands/doctor.rs",
            "crates/mv-cli/src/commands/stop.rs",
            "crates/mv-cli/src/commands/workers.rs",
            "crates/mv-cli/src/commands/presence.rs",
            "crates/mv-engine/src/runner/agy_trust.rs",
            "crates/mv-state/src/worktrees.rs",
        }.issubset(paths))


class WorkflowTests(unittest.TestCase):
    def test_darwin_runs_every_workspace_crate(self):
        from test_workflows import collect_jobs

        workflow = (gated.REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        jobs = {name: body for name, _, body in collect_jobs(workflow)}
        self.assertIn("cargo test --workspace --locked --all-features --no-fail-fast", jobs["darwin"])

    def test_windows_jobs_preserve_compile_and_refusal_boundaries(self):
        from test_workflows import collect_jobs

        workflow = (gated.REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        jobs = {name: body for name, _, body in collect_jobs(workflow)}
        check = jobs["windows-core-check"]
        self.assertIn("runs-on: ubuntu-latest", check)
        self.assertIn("timeout-minutes: 25", check)
        self.assertIn("targets: x86_64-pc-windows-gnu", check)
        self.assertIn("cargo check -p mv-core -p mv-win -p mv-config -p mv-herdr -p mv-state -p mv-engine -p mv-board --locked --target x86_64-pc-windows-gnu --all-targets", check)
        self.assertIn("components: clippy", check)
        self.assertIn("cargo clippy -p mv-win -p mv-config -p mv-herdr -p mv-state -p mv-engine -p mv-board --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings", check)
        self.assertIn("cargo check -p mv-cli --locked --target x86_64-pc-windows-gnu --bins", check)
        self.assertIn("cargo clippy -p mv-cli --locked --target x86_64-pc-windows-gnu --bins -- -D warnings", check)
        self.assertIn("cargo clippy -p mv-cli --locked --target x86_64-pc-windows-gnu --bins --test activity_worktrees_accounts --test admission_store_edges --test breaker_auto_close --test check_doctor_usage_providers --test command_exit_codes --test doctor --test input_and_source --test lane_run --test legacy_name_guard --test new_path_spelling --test nexus_claim --test notify_delivery --test plugin_commands --test plugin_config_fallback --test probe_determinism --test projects_rename --test prompt_commands --test prune_regenerable --test roster_retired_key --test setup_and_records --test single_seat_surfaces --test status_feed --test timer_dry_run --test unnamed_nexus --test web --profile test --all-features -- -D warnings", check)
        native = jobs["windows-core"]
        self.assertIn("runs-on: windows-2025", native)
        self.assertIn("timeout-minutes: 45", native)
        self.assertIn("shell: bash", native)
        self.assertIn("GIT_CONFIG_KEY_0: core.autocrlf", native)
        self.assertIn('GIT_CONFIG_VALUE_0: "false"', native)
        self.assertIn("cargo test -p mv-core -p mv-win -p mv-config -p mv-herdr -p mv-state -p mv-engine -p mv-board --locked --target x86_64-pc-windows-msvc --all-features", native)
        self.assertIn("cargo test -p mv-cli --bins --test activity_worktrees_accounts --test admission_store_edges --test breaker_auto_close --test check_doctor_usage_providers --test command_exit_codes --test doctor --test input_and_source --test lane_run --test legacy_name_guard --test new_path_spelling --test nexus_claim --test notify_delivery --test plugin_commands --test plugin_config_fallback --test probe_determinism --test projects_rename --test prompt_commands --test prune_regenerable --test roster_retired_key --test setup_and_records --test single_seat_surfaces --test status_feed --test timer_dry_run --test unnamed_nexus --test web --locked --target x86_64-pc-windows-msvc --all-features", native)
        for name in ("windows-core-check", "windows-core"):
            self.assertIn(name, jobs["runnerless-rerun"].split("timeout-minutes:")[0])

    def test_no_non_unix_security_fallbacks_remain(self):
        source = gated.REPO / "crates/mv-core/src"
        for path in source.rglob("*.rs"):
            self.assertNotIn("#[cfg(not(unix))]", path.read_text(encoding="utf-8"), str(path))

    def test_only_mv_win_may_contain_unsafe(self):
        def manifest(path):
            return tomllib.loads((gated.REPO / path).read_text(encoding="utf-8"))

        workspace = manifest("Cargo.toml")["workspace"]
        self.assertEqual(workspace["lints"]["rust"]["unsafe_code"], "forbid")
        self.assertIn("crates/mv-win", workspace["members"])
        for member in workspace["members"]:
            if member != "crates/mv-win":
                self.assertEqual(manifest(f"{member}/Cargo.toml")["lints"], {"workspace": True}, member)
        # mv-win cannot inherit the table, so a new workspace lint must be copied.
        expected = {tool: dict(lints) for tool, lints in workspace["lints"].items()}
        expected["rust"].update(unsafe_code="allow", unsafe_op_in_unsafe_fn="deny")
        expected["clippy"]["undocumented_unsafe_blocks"] = "deny"
        self.assertEqual(manifest("crates/mv-win/Cargo.toml")["lints"], expected)

    def test_platform_summaries_and_parser_check_are_wired(self):
        from test_workflows import collect_jobs

        workflow = (gated.REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        jobs = {name: body for name, _, body in collect_jobs(workflow)}
        for job, platform in (("test", "linux"), ("darwin", "macos"), ("windows-core", "windows")):
            command = (
                "python3 -B scripts/ci/platform_gated_tests.py --check "
                f'--platform {platform} --summary "$GITHUB_STEP_SUMMARY"'
            )
            self.assertEqual(jobs[job].count(command), 1)
            self.assertLess(jobs[job].index(command), jobs[job].index("cargo test"))
        self.assertIn("python3 -B scripts/ci/test_platform_gated_tests.py", jobs["test"])


if __name__ == "__main__":
    unittest.main()
