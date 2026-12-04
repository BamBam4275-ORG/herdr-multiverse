#!/usr/bin/env python3
"""Plugin boundary regressions, run with python3 scripts/test_plugin.py."""

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest


REPO = Path(__file__).resolve().parent.parent


class PluginTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="plugin-test-", dir=REPO / "scripts")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "plugin checkout's files"
        (self.root / "scripts").mkdir(parents=True)
        (self.root / "bin").mkdir()
        shutil.copy2(REPO / "scripts/plugin-action.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/open-dashboard.sh", self.root / "scripts")
        self.manifest = tomllib.loads((REPO / "herdr-plugin.toml").read_text())
        self.config = Path(self.temp.name) / "plugin config"
        self.state = Path(self.temp.name) / "plugin state"
        self.config.mkdir()
        self.state.mkdir()
        (self.config / "config.toml").write_text("# isolated config\n")
        fake_herdr = Path(self.temp.name) / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\nexit 99\n")
        fake_herdr.chmod(0o755)
        self.env = {
            "PATH": str(Path(sys.executable).parent) + os.pathsep + os.defpath,
            "HOME": self.temp.name,
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.config),
            "HERDR_PLUGIN_STATE_DIR": str(self.state),
            # Stale ambient overrides must not retarget managed actions.
            "MULTIVERSE_CONFIG": "/unrelated/config.toml",
            "MULTIVERSE_STATE_DIR": "/unrelated/state",
            "MULTIVERSE_INVOCATION": "unrelated-command",
            "MULTIVERSE_READ_ONLY": "1",
        }
        self.binary = self.root / "bin/multiverse"
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "print(json.dumps({'argv': sys.argv[1:], 'env': dict(os.environ)}))\n"
            "sys.exit(int(os.environ.get('FIXTURE_EXIT', '0')))\n"
        )
        self.binary.chmod(0o755)
        bootstrap = self.root / "scripts/bootstrap-plugin.sh"
        bootstrap.write_text("#!/bin/sh\necho 'unexpected bootstrap' >&2\nexit 97\n")
        bootstrap.chmod(0o755)

    def run_entry(self, entry, env=None):
        return subprocess.run(
            entry["command"], cwd=self.root, env=self.env if env is None else env,
            text=True, capture_output=True, check=False,
        )

    def test_all_manifest_commands_without_plugin_root(self):
        expected = {
            "multiverse-doctor": ["doctor"],
            "multiverse-check": ["check", "--read-only"],
            "multiverse-accounts": ["accounts"],
            "multiverse-tasks": ["tasks", "--read-only"],
            "multiverse-board": ["board", "--all", "--read-only"],
            "multiverse-start": ["start", "multiverse"],
            "multiverse-workers": ["workers"],
            "multiverse-import-python": ["import-python"],
            "dashboard": ["board", "--all", "--watch", "--read-only"],
        }
        entries = self.manifest["actions"] + self.manifest["panes"]
        self.assertEqual(
            {entry["id"] for entry in entries},
            set(expected) | {"multiverse-dashboard"},
        )
        dashboard = next(
            entry for entry in self.manifest["actions"] if entry["id"] == "multiverse-dashboard"
        )
        self.assertEqual(dashboard["command"], ["scripts/open-dashboard.sh"])
        self.assertEqual(dashboard["title"], "Multiverse: Open live board")
        self.assertEqual(dashboard["contexts"], ["global"])
        for entry in entries:
            if entry["id"] == "multiverse-dashboard":
                continue
            with self.subTest(entry=entry["id"]):
                result = self.run_entry(entry)
                self.assertEqual(result.returncode, 0, result.stderr)
                output = json.loads(result.stdout)
                self.assertEqual(output["argv"], expected[entry["id"]])
                env = output["env"]
                self.assertEqual(env["MULTIVERSE_CONFIG"], str(self.config / "config.toml"))
                self.assertEqual(env["MULTIVERSE_STATE_DIR"], str(self.state))
                self.assertEqual(env["HERDR_BIN_PATH"], self.env["HERDR_BIN_PATH"])
                self.assertEqual(shlex.split(env["MULTIVERSE_INVOCATION"]), [str(self.binary)])
                if entry["id"] in ("multiverse-start", "multiverse-import-python"):
                    self.assertNotIn("MULTIVERSE_READ_ONLY", env)
                else:
                    self.assertEqual(env["MULTIVERSE_READ_ONLY"], "1")

    def test_missing_config_refuses_global_fallback_before_bootstrap(self):
        (self.config / "config.toml").unlink()
        self.binary.unlink()
        # `import-python`'s whole job is creating this file; it has its own
        # exemption, checked separately below.
        # Dashboard talks only to herdr (open-dashboard.sh) and never
        # reaches plugin-action.sh, so a missing config.toml is not its
        # error path — covered by the dashboard tests below.
        entries = [
            entry
            for entry in self.manifest["actions"] + self.manifest["panes"]
            if entry["id"] not in ("multiverse-import-python", "multiverse-dashboard")
        ]
        for entry in entries:
            with self.subTest(entry=entry["id"]):
                result = self.run_entry(entry)
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertIn("config.toml", result.stderr)
                self.assertNotIn("unexpected bootstrap", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_import_python_runs_without_an_existing_config(self):
        (self.config / "config.toml").unlink()
        entry = next(
            entry
            for entry in self.manifest["actions"]
            if entry["id"] == "multiverse-import-python"
        )
        result = self.run_entry(entry)
        self.assertEqual(result.returncode, 0, result.stderr)
        output = json.loads(result.stdout)
        self.assertEqual(output["argv"], ["import-python"])
        env = output["env"]
        self.assertEqual(env["MULTIVERSE_CONFIG"], str(self.config / "config.toml"))
        self.assertEqual(env["MULTIVERSE_STATE_DIR"], str(self.state))
        self.assertNotIn("MULTIVERSE_READ_ONLY", env)

    def test_missing_or_relative_plugin_dirs_are_configuration_errors(self):
        for key in ("HERDR_PLUGIN_CONFIG_DIR", "HERDR_PLUGIN_STATE_DIR"):
            for value in (None, "", "relative/path"):
                with self.subTest(key=key, value=value):
                    env = self.env.copy()
                    if value is None:
                        env.pop(key)
                    else:
                        env[key] = value
                    result = self.run_entry(self.manifest["actions"][0], env)
                    self.assertEqual(result.returncode, 3, result.stderr)
                    self.assertIn(key, result.stderr)

    def test_invocation_survives_another_working_directory(self):
        result = self.run_entry(self.manifest["actions"][5])
        self.assertEqual(result.returncode, 0, result.stderr)
        env = json.loads(result.stdout)["env"]
        invocation = subprocess.run(
            ["sh", "-c", env["MULTIVERSE_INVOCATION"] + " --version"],
            cwd=self.temp.name, env=env, text=True, capture_output=True, check=False,
        )
        self.assertEqual(invocation.returncode, 0, invocation.stderr)
        self.assertEqual(json.loads(invocation.stdout)["argv"], ["--version"])

    def test_binary_exit_status_is_preserved(self):
        self.env["FIXTURE_EXIT"] = "7"
        result = self.run_entry(self.manifest["actions"][0])
        self.assertEqual(result.returncode, 7, result.stderr)

    def test_missing_binary_uses_last_mile_bootstrap(self):
        self.binary.unlink()
        result = self.run_entry(self.manifest["actions"][0])
        self.assertEqual(result.returncode, 97, result.stderr)
        self.assertIn("unexpected bootstrap", result.stderr)

    def test_manifest_commands_are_executable_in_the_checkout(self):
        # Herdr execs these paths directly, with no `sh` prefix (plugin-action.sh's
        # own header: "Herdr runs these from the plugin directory"). A script that
        # loses its +x bit — a hand-edit without re-chmod, an editor or transfer
        # that resets permissions, a `git update-index --chmod=-x` typo — would
        # fail every fresh `herdr plugin install`/action invoke with "Permission
        # denied", not just in this checkout: the git-tracked mode is what a new
        # clone gets.
        commands = {self.manifest["build"][0]["command"][0]}
        commands.update(
            entry["command"][0] for entry in self.manifest["actions"] + self.manifest["panes"]
        )
        for relative in sorted(commands):
            path = REPO / relative
            with self.subTest(command=relative):
                self.assertTrue(path.is_file(), f"{relative} is missing")
                self.assertTrue(os.access(path, os.X_OK), f"{relative} is not executable")

    def test_start_description_matches_the_live_dashboard_pane(self):
        # The hub's board is the live plugin dashboard pane
        # (`ensure_home_dashboard_pane` in start.rs), not the one-shot
        # `board` tab — card 20261204-b-56afa4.
        start = next(
            entry for entry in self.manifest["actions"] if entry["id"] == "multiverse-start"
        )
        self.assertIn("live `dashboard` pane", start["description"])
        self.assertIn("board --all --watch --read-only", start["description"])
        self.assertNotIn("unfocused `board` tab", start["description"])

    def test_manifest_contract_and_license(self):
        workspace = tomllib.loads((REPO / "Cargo.toml").read_text())
        self.assertEqual(self.manifest["version"], workspace["workspace"]["package"]["version"])
        self.assertEqual(workspace["workspace"]["package"]["license"], "MIT OR Apache-2.0")
        self.assertTrue((REPO / "LICENSE-MIT").is_file())
        self.assertTrue((REPO / "LICENSE-APACHE").is_file())
        self.assertFalse((REPO / "LICENSE").exists())
        self.assertEqual(self.manifest["platforms"], ["linux", "macos"])
        self.assertEqual(self.manifest["panes"][0]["placement"], "tab")
        for key in ("startup", "events", "link_handlers"):
            self.assertNotIn(key, self.manifest)
        for action in self.manifest["actions"]:
            self.assertEqual(action["contexts"], ["global"])
            self.assertNotIn(action["id"], ("multiverse-dispatch", "multiverse-council"))

    def _dashboard_entry(self):
        return next(
            entry
            for entry in self.manifest["actions"]
            if entry["id"] == "multiverse-dashboard"
        )

    def _pane(self, pane_id, workspace_id, label=None):
        # Field order and nested scroll/agent_session match the 0.9.5
        # `pane list` capture in fixtures/herdr/pane-list-0.9.5.json so
        # the script's awk walker is exercised against the live shape.
        pane = {
            "agent_status": "unknown",
            "cwd": "/tmp",
            "focused": False,
            "foreground_cwd": "/tmp",
        }
        if label is not None:
            pane["label"] = label
        pane["pane_id"] = pane_id
        pane["revision"] = 0
        pane["scroll"] = {
            "max_offset_from_bottom": 0,
            "offset_from_bottom": 0,
            "viewport_rows": 40,
        }
        pane["tab_id"] = f"{workspace_id}:t1"
        pane["terminal_id"] = "term_1"
        pane["workspace_id"] = workspace_id
        return pane

    def _install_dashboard_herdr(self, panes, pretty=False, raw=None):
        if raw is None:
            payload = {
                "id": "cli:pane:list",
                "result": {"panes": panes, "type": "pane_list"},
            }
            text = (
                json.dumps(payload, indent=2)
                if pretty
                else json.dumps(payload, separators=(",", ":"))
            )
        else:
            text = raw
        json_path = Path(self.temp.name) / "pane-list.json"
        json_path.write_text(text)
        log = Path(self.temp.name) / "fake-herdr.log"
        if log.exists():
            log.unlink()
        fake = Path(self.temp.name) / "fake-herdr"
        fake.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            f"log={shlex.quote(str(log))}\n"
            f"json={shlex.quote(str(json_path))}\n"
            "printf '%s\\n' \"$*\" >> \"$log\"\n"
            'if [ "${1:-}" = "pane" ] && [ "${2:-}" = "list" ]; then\n'
            '    cat "$json"\n'
            "    exit 0\n"
            "fi\n"
            'if [ "${1:-}" = "plugin" ] && [ "${2:-}" = "pane" ]; then\n'
            '    if [ "${3:-}" = "focus" ] || [ "${3:-}" = "open" ]; then\n'
            "        exit 0\n"
            "    fi\n"
            "fi\n"
            'echo "fake-herdr: unexpected argv: $*" >&2\n'
            "exit 98\n"
        )
        fake.chmod(0o755)
        self.env["HERDR_BIN_PATH"] = str(fake)
        self._herdr_log = log
        return log

    def _herdr_argv_log(self):
        if not getattr(self, "_herdr_log", Path("/nonexistent")).exists():
            return []
        return self._herdr_log.read_text().splitlines()

    def _assert_no_close_or_kill(self, lines):
        joined = "\n".join(lines)
        for needle in ("close", "kill", "pkill", "killall"):
            self.assertNotIn(needle, joined)

    def _run_dashboard(self, env=None):
        return self.run_entry(self._dashboard_entry(), env)

    def test_dashboard_opens_when_no_labeled_pane(self):
        self._install_dashboard_herdr(
            [
                self._pane("w51:p1", "w51"),
                self._pane("w52:p2", "w52", label="some other tab"),
            ]
        )
        trap_dir = Path(self.temp.name) / "path-trap"
        trap_dir.mkdir()
        trap_log = Path(self.temp.name) / "path-trap.log"
        trap = trap_dir / "herdr"
        trap.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(trap_log))}\n"
            "echo 'path-trap herdr must not run' >&2\n"
            "exit 96\n"
        )
        trap.chmod(0o755)
        self.env["PATH"] = str(trap_dir) + os.pathsep + self.env["PATH"]
        self.binary.unlink()
        (self.config / "config.toml").unlink()
        result = self._run_dashboard()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("opening multiverse dashboard", result.stdout)
        lines = self._herdr_argv_log()
        self.assertEqual(lines[0], "pane list")
        self.assertEqual(
            lines[1],
            "plugin pane open --plugin multiverse --entrypoint dashboard",
        )
        self.assertEqual(len(lines), 2)
        self._assert_no_close_or_kill(lines)
        self.assertFalse(trap_log.exists(), trap_log.read_text() if trap_log.exists() else "")

    def test_dashboard_focuses_existing_labeled_pane(self):
        self._install_dashboard_herdr(
            [
                self._pane("w51:p1", "w51"),
                self._pane(
                    "w52:p99",
                    "w52",
                    label="Multiverse Dashboard",
                ),
            ]
        )
        result = self._run_dashboard()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("focusing w52:p99", result.stdout)
        lines = self._herdr_argv_log()
        self.assertEqual(lines, ["pane list", "plugin pane focus w52:p99"])
        self._assert_no_close_or_kill(lines)

    def test_dashboard_prefers_current_workspace(self):
        self._install_dashboard_herdr(
            [
                self._pane("w52:p99", "w52", label="Multiverse Dashboard"),
                self._pane("w99:p1", "w99", label="Multiverse Dashboard"),
            ]
        )
        env = self.env.copy()
        env["HERDR_WORKSPACE_ID"] = "w99"
        result = self._run_dashboard(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("focusing w99:p1", result.stdout)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w99:p1"],
        )

    def test_dashboard_focuses_session_pane_when_workspace_has_none(self):
        self._install_dashboard_herdr(
            [self._pane("w52:p99", "w52", label="Multiverse Dashboard")]
        )
        env = self.env.copy()
        env["HERDR_WORKSPACE_ID"] = "w1"
        result = self._run_dashboard(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("focusing w52:p99", result.stdout)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w52:p99"],
        )

    def test_dashboard_parses_pretty_json_and_real_0_9_5_capture(self):
        self._install_dashboard_herdr(
            [self._pane("w7:p3", "w7", label="Multiverse Dashboard")],
            pretty=True,
        )
        result = self._run_dashboard()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w7:p3"],
        )

        capture = json.loads((REPO / "fixtures/herdr/pane-list-0.9.5.json").read_text())
        capture["result"]["panes"].append(
            self._pane("w99:p1", "w99", label="Multiverse Dashboard")
        )
        self._install_dashboard_herdr(
            None, raw=json.dumps(capture, separators=(",", ":"))
        )
        env = self.env.copy()
        env["HERDR_WORKSPACE_ID"] = "w99"
        result = self._run_dashboard(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w99:p1"],
        )

    def test_dashboard_falls_back_to_path_herdr_without_bin_path(self):
        self._install_dashboard_herdr([])
        bindir = Path(self.temp.name) / "path-herdr"
        bindir.mkdir()
        shutil.copy2(Path(self.env["HERDR_BIN_PATH"]), bindir / "herdr")
        env = self.env.copy()
        env.pop("HERDR_BIN_PATH")
        env["PATH"] = str(bindir) + os.pathsep + env["PATH"]
        result = self._run_dashboard(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("opening multiverse dashboard", result.stdout)
        self.assertEqual(
            self._herdr_argv_log(),
            [
                "pane list",
                "plugin pane open --plugin multiverse --entrypoint dashboard",
            ],
        )


def load_tests(loader, tests, _pattern):
    tests_dir = REPO / "scripts/tests"
    # Keep bootstrap lifecycle regressions in the plugin boundary check.
    tests.addTests(loader.discover(str(tests_dir), pattern="test_bootstrap.py"))
    # Keep private-name regressions (git-grep ERE validity) in the plugin boundary check.
    tests.addTests(loader.discover(str(tests_dir), pattern="test_private_names.py"))
    # Keep changelog-fragment-collector regressions in the plugin boundary check.
    tests.addTests(
        loader.discover(str(REPO / "scripts/release"), pattern="test_collect_changelog.py")
    )
    # test_release.py imports BootstrapTests into its own module namespace, so
    # a plain loader.discover(pattern="test_release.py") would also re-collect
    # and re-run every test_bootstrap.py test added above, under the same
    # class, for no extra coverage. Load RealReleaseTests directly instead.
    sys.path.insert(0, str(tests_dir))
    try:
        import test_release
    finally:
        sys.path.remove(str(tests_dir))
    # RealReleaseTests' two build-dependent tests only work after `python3
    # scripts/tests/test_release.py` itself has built real macOS release
    # archives and recorded them on the class (build_env/built_binaries); run
    # here, without that setup, they would reach for a real cargo/rustup
    # toolchain (or crash on the missing attributes). Skip exactly those two
    # with a clear reason instead of wiring a real build into this fast,
    # required check — everything else RealReleaseTests inherits uses the
    # same fake-release fixture as test_bootstrap.py and runs normally here.
    build_dependent = (
        "test_missing_release_builds_from_source",
        "test_each_packaged_target_installs_exact_binary",
    )
    reason = (
        "needs a real macOS cargo/rustup toolchain and network access; "
        "run scripts/tests/test_release.py directly"
    )
    for name in build_dependent:
        setattr(
            test_release.RealReleaseTests,
            name,
            unittest.skip(reason)(getattr(test_release.RealReleaseTests, name)),
        )
    tests.addTests(loader.loadTestsFromTestCase(test_release.RealReleaseTests))
    return tests


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    unittest.main()
