"""Regression checks for replay/reporting; no oracle or live fleet required."""

from __future__ import annotations

import contextlib
import copy
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import process_inspection
import run_all
from fake_herdr import argv_matches
import run_scenario as run_scenario_module
from run_scenario import run_scenario
from sandbox import make_sandbox


class NexusTokenArgumentTests(unittest.TestCase):
    def test_only_whole_64_lowercase_hex_environment_argument_matches(self):
        expected = ["workspace", "create", "--env", "MULTIVERSE_NEXUS_TOKEN=<NEXUS_TOKEN>"]
        def actual(token):
            return expected[:-1] + [f"MULTIVERSE_NEXUS_TOKEN={token}"]
        self.assertTrue(argv_matches(expected, actual("a0" * 32)))
        for token in ["a" * 63, "a" * 65, "A0" * 32, "", "a" * 64 + " suffix"]:
            with self.subTest(token=token):
                self.assertFalse(argv_matches(expected, actual(token)))
        self.assertFalse(argv_matches(expected, ["pane"] + actual("a" * 64)[1:]))
        self.assertFalse(argv_matches(expected, actual("a" * 64) + ["extra"]))
        self.assertFalse(argv_matches(["<NEXUS_TOKEN>"], ["a" * 64]))
        self.assertFalse(argv_matches(["prefix MULTIVERSE_NEXUS_TOKEN=<NEXUS_TOKEN>"],
                                      ["prefix MULTIVERSE_NEXUS_TOKEN=" + "a" * 64]))
        self.assertFalse(argv_matches(["MULTIVERSE_NEXUS_TOKEN="], actual("a" * 64)[-1:]))
        self.assertTrue(argv_matches(["MULTIVERSE_NEXUS_TOKEN="], ["MULTIVERSE_NEXUS_TOKEN="]))


class ReplayTests(unittest.TestCase):
    """`run_scenario`/`fake_herdr.py`'s own behavior against a throwaway
    Python script standing in for the Rust binary: drift detection,
    transcript exhaustion/mismatch, herdr isolation, capture dependencies,
    environment isolation, and `run_all.py`'s batch report."""

    def setUp(self):
        """A temp dir, a path for the stand-in "rust" binary, and a
        minimal one-step scenario each test customizes."""
        self.temp = tempfile.TemporaryDirectory(prefix="conformance-test-")
        self.addCleanup(self.temp.cleanup)
        # Authority runs export MV_REQUIRE_CAPABILITIES; tests set it themselves.
        environ = patch.dict(os.environ)
        environ.start()
        self.addCleanup(environ.stop)
        os.environ.pop(process_inspection.REQUIRE_ENV, None)
        # `run_all.main` runs this after building Rust; never run cargo here.
        runner_tests = patch.object(run_all, 'run_history_runner_tests', return_value=True)
        self.runner_tests = runner_tests.start()
        self.addCleanup(runner_tests.stop)
        self.root = Path(self.temp.name)
        self.binary = self.root / "test cli"
        self.scenario = {
            "id": "regression",
            "projects": {"sandbox": {"files": {"input": "keep\n"}}},
            "steps": [{"cwd": "sandbox", "argv": ["check"],
                       "expect": {"exit": 0, "stdout": "recorded", "stderr": ""}}],
            "expect_tree": [{"root": "sandbox", "unchanged": True}],
        }

    def cli(self, source):
        """Write `source` as the stand-in "rust" binary's Python body."""
        self.binary.write_text(
            f"#!{sys.executable}\n" + source, encoding="utf-8"
        )
        self.binary.chmod(0o700)

    def replay(self, scenario=None):
        """Run `scenario` (or the default one) against the stand-in binary."""
        return run_scenario(
            scenario or self.scenario, impl="rust", python_repo=None,
            rust_bin=str(self.binary),
        )

    def test_recorded_expectation_passes_and_stdout_drift_fails(self):
        self.cli("print('recorded')\n")
        self.assertTrue(self.replay().ok)
        self.cli("print('drift')\n")
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertEqual(result.steps[0].status, "FAIL")
        self.assertIn("stdout mismatch", "\n".join(result.failures))

    def test_stdout_not_contains_rejects_a_forbidden_substring(self):
        self.cli("print('recorded\\x1b[92m')\n")
        self.scenario['steps'][0]['expect'] = {
            "exit": 0,
            "stdout_contains": ["recorded"],
            "stdout_not_contains": ["\u001b"],
        }
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertIn("unexpectedly contains", "\n".join(result.failures))
        self.cli("print('recorded')\n")
        self.assertTrue(self.replay().ok)

    def test_exit_in_rejects_a_code_outside_the_allowed_set(self):
        self.scenario['steps'][0]['expect'] = {"exit_in": [0, 1, 2]}
        self.cli("import sys\nprint('recorded')\nsys.exit(2)\n")
        self.assertTrue(self.replay().ok)
        self.cli("import sys\nprint('recorded')\nsys.exit(99)\n")
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertIn("exit 99, expected one of [0, 1, 2]", "\n".join(result.failures))

    def test_file_mutation_fails_even_when_command_passes(self):
        self.cli("from pathlib import Path\nPath('input').write_text('changed')\nprint('recorded')\n")
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertEqual(result.steps[0].status, "PASS")
        self.assertIn("changed when it should not", "\n".join(result.failures))

    def test_empty_transcript_rejects_swallowed_unexpected_call(self):
        self.cli(
            "import os, subprocess\n"
            "subprocess.run([os.environ['HERDR_BIN_PATH'], 'agent', 'list'], "
            "capture_output=True)\nprint('recorded')\n"
        )
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertIn("unexpected argv", "\n".join(result.failures))

    def test_bare_herdr_is_also_isolated(self):
        self.cli(
            "import subprocess\n"
            "subprocess.run(['herdr', 'agent', 'list'], capture_output=True)\n"
            "print('recorded')\n"
        )
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertIn("unexpected argv", "\n".join(result.failures))

    def test_mismatched_call_is_not_erased_by_later_matching_call(self):
        self.cli(
            "import os, subprocess\n"
            "for argv in [['wrong'], ['--version']]:\n"
            "    subprocess.run([os.environ['HERDR_BIN_PATH'], *argv], capture_output=True)\n"
            "print('recorded')\n"
        )
        self.scenario['steps'][0]['transcript'] = [{"match_argv": ["--version"]}]
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertIn("argv mismatch", "\n".join(result.failures))

    def test_unused_transcript_fails(self):
        self.cli("print('recorded')\n")
        self.scenario['steps'][0]['transcript'] = [{"match_argv": ["--version"]}]
        self.assertIn("transcript not exhausted", "\n".join(self.replay().failures))

    def test_missing_capture_is_reported_and_independent_commands_still_run(self):
        self.cli("print('recorded')\n")
        dependent = copy.deepcopy(self.scenario['steps'][0])
        dependent['argv'] = ['result', '{{capture:task}}']
        self.scenario['steps'].extend([dependent, copy.deepcopy(self.scenario['steps'][0])])
        result = self.replay()
        self.assertFalse(result.ok)
        self.assertEqual([step.status for step in result.steps],
                         ['PASS', 'NOT RUN (missing capture)', 'PASS'])

    def test_environment_is_isolated_and_runtime_is_separate(self):
        self.cli(
            "import os\n"
            "assert 'MULTIVERSE_TASK_ID' not in os.environ\n"
            "assert os.environ['MULTIVERSE_CONFIG'].startswith(os.environ['HERDR_PLUGIN_CONFIG_DIR'])\n"
            "assert os.environ['MULTIVERSE_STATE_DIR'] == os.environ['HERDR_PLUGIN_STATE_DIR']\n"
            "assert os.environ['HERDR_PLUGIN_CONFIG_DIR'] != os.environ['HERDR_PLUGIN_STATE_DIR']\n"
            "print('recorded')\n"
        )
        with patch.dict(os.environ, {'MULTIVERSE_TASK_ID': 'ambient-task'}):
            self.assertTrue(self.replay().ok)
        self.scenario['steps'][0]['env'] = {'HERDR_BIN_PATH': '/not-the-fake'}
        self.assertIn("cannot override isolated HERDR_BIN_PATH", "\n".join(self.replay().failures))

    def test_batch_builds_rust_by_default_and_returns_parity_failure(self):
        self.cli("print('drift')\n")
        (self.root / 'regression.json').write_text(json.dumps(self.scenario))
        output = io.StringIO()
        with patch.object(run_all, 'SCENARIOS_DIR', self.root), \
             patch.object(run_all, 'build_rust_binary', return_value=str(self.binary)) as build, \
             contextlib.redirect_stdout(output):
            status = run_all.main([])
        build.assert_called_once_with()
        self.assertEqual(status, 1)
        self.assertIn('regression | rust | 0 | ["check"] | FAIL', output.getvalue())
        self.assertIn('rust: 0/1 passed', output.getvalue())

    def test_run_scenario_skips_without_running_steps(self):
        self.cli("raise SystemExit('should not run')\n")
        self.scenario['requires'] = ['process-inspection']
        with process_inspection.override(False):
            result = self.replay()
        self.assertTrue(result.skipped)
        self.assertTrue(result.ok)
        self.assertEqual(result.steps, [])
        self.assertEqual(result.failures, [])

    def test_process_inspection_skip_is_never_pass_and_counts_separately(self):
        self.cli("print('recorded')\n")
        self.scenario['id'] = 'needs-ps'
        self.scenario['requires'] = ['process-inspection']
        (self.root / 'needs-ps.json').write_text(json.dumps(self.scenario))
        output = io.StringIO()
        with process_inspection.override(False), \
             patch.object(run_all, 'SCENARIOS_DIR', self.root), \
             patch.object(run_all, 'build_rust_binary', return_value=str(self.binary)), \
             contextlib.redirect_stdout(output):
            status = run_all.main([])
        text = output.getvalue()
        self.assertEqual(status, 0)
        self.assertIn('needs-ps [rust]: SKIP (process inspection unavailable)', text)
        self.assertNotIn('needs-ps [rust]: PASS', text)
        self.assertIn('rust: 0/1 passed, 1 skipped', text)

    def test_process_inspection_unavailable_does_not_hide_a_failure(self):
        self.cli("print('drift')\n")
        failing = copy.deepcopy(self.scenario)
        failing['id'] = 'drift'
        needing = copy.deepcopy(self.scenario)
        needing['id'] = 'needs-ps'
        needing['requires'] = ['process-inspection']
        (self.root / 'drift.json').write_text(json.dumps(failing))
        (self.root / 'needs-ps.json').write_text(json.dumps(needing))
        output = io.StringIO()
        with process_inspection.override(False), \
             patch.object(run_all, 'SCENARIOS_DIR', self.root), \
             patch.object(run_all, 'build_rust_binary', return_value=str(self.binary)), \
             contextlib.redirect_stdout(output):
            status = run_all.main([])
        text = output.getvalue()
        self.assertEqual(status, 1)
        self.assertIn('drift [rust]: FAIL', text)
        self.assertIn('needs-ps [rust]: SKIP (process inspection unavailable)', text)
        self.assertIn('rust: 0/2 passed, 1 skipped', text)

    def test_process_inspection_available_runs_required_scenarios(self):
        self.cli("print('recorded')\n")
        self.scenario['id'] = 'needs-ps'
        self.scenario['requires'] = ['process-inspection']
        (self.root / 'needs-ps.json').write_text(json.dumps(self.scenario))
        output = io.StringIO()
        with process_inspection.override(True), \
             patch.object(run_all, 'SCENARIOS_DIR', self.root), \
             patch.object(run_all, 'build_rust_binary', return_value=str(self.binary)), \
             contextlib.redirect_stdout(output):
            status = run_all.main([])
        text = output.getvalue()
        self.assertEqual(status, 0)
        self.assertIn('needs-ps [rust]: PASS', text)
        self.assertNotIn('SKIP (process inspection unavailable)', text)
        self.assertIn('rust: 1/1 passed', text)
        self.assertNotIn('skipped', text)

    def run_all_needing_ps(self, *, available, require):
        """`run_all.main` over one `needs-ps` scenario with the probe forced
        to `available` and MV_REQUIRE_CAPABILITIES set to `require`."""
        self.scenario['id'] = 'needs-ps'
        self.scenario['requires'] = ['process-inspection']
        (self.root / 'needs-ps.json').write_text(json.dumps(self.scenario))
        output = io.StringIO()
        with process_inspection.override(available), \
             patch.dict(os.environ, {process_inspection.REQUIRE_ENV: require}), \
             patch.object(run_all, 'SCENARIOS_DIR', self.root), \
             patch.object(run_all, 'build_rust_binary', return_value=str(self.binary)), \
             contextlib.redirect_stdout(output):
            status = run_all.main([])
        return status, output.getvalue()

    def test_required_capability_turns_skip_into_fail(self):
        self.cli("raise SystemExit('should not run')\n")
        for require in ['process-inspection', 'all', 'non-utf8-names, process-inspection']:
            with self.subTest(require=require):
                status, text = self.run_all_needing_ps(available=False, require=require)
                self.assertEqual(status, 1)
                self.assertIn('needs-ps [rust]: FAIL', text)
                self.assertIn(
                    'process inspection unavailable: MV_REQUIRE_CAPABILITIES '
                    'requires `process-inspection` on this host', text)
                self.assertNotIn('SKIP', text)
                self.assertIn('rust: 0/1 passed', text)
                self.assertNotIn('skipped', text)

    def test_requiring_another_capability_keeps_the_skip(self):
        self.cli("raise SystemExit('should not run')\n")
        for require in ['', 'non-utf8-names']:
            with self.subTest(require=require):
                status, text = self.run_all_needing_ps(available=False, require=require)
                self.assertEqual(status, 0)
                self.assertIn('needs-ps [rust]: SKIP (process inspection unavailable)', text)
                self.assertIn('rust: 0/1 passed, 1 skipped', text)

    def test_required_and_available_runs_normally(self):
        self.cli("print('recorded')\n")
        status, text = self.run_all_needing_ps(available=True, require='all')
        self.assertEqual(status, 0)
        self.assertIn('needs-ps [rust]: PASS', text)
        self.assertIn('rust: 1/1 passed', text)

    def test_unknown_required_capability_is_a_setup_error(self):
        self.cli("print('recorded')\n")
        status, text = self.run_all_needing_ps(available=True, require='process-inspecton')
        self.assertEqual(status, 2)
        self.assertIn('MV_REQUIRE_CAPABILITIES: unknown capability `process-inspecton`', text)
        self.assertNotIn('needs-ps [rust]', text)

    def test_run_scenario_exits_one_when_a_required_capability_is_missing(self):
        self.cli("raise SystemExit('should not run')\n")
        self.scenario['requires'] = ['process-inspection']
        path = self.root / 'needs-ps.json'
        path.write_text(json.dumps(self.scenario))
        argv = [str(path), '--rust-bin', str(self.binary)]
        for require, expected_status, expected_line in [
            (None, 0, 'regression [rust]: SKIP (process inspection unavailable)'),
            ('process-inspection', 1, 'regression [rust]: FAIL'),
        ]:
            with self.subTest(require=require):
                if require is not None:
                    os.environ[process_inspection.REQUIRE_ENV] = require
                output = io.StringIO()
                with process_inspection.override(False), contextlib.redirect_stdout(output):
                    status = run_scenario_module.main(argv)
                self.assertEqual(status, expected_status)
                self.assertIn(expected_line, output.getvalue())

    def test_summary_without_skips_stays_impl_passed_over_total(self):
        self.assertEqual(run_all.format_impl_summary('rust', 188, 0, 0), 'rust: 188/188 passed')
        self.assertEqual(
            run_all.format_impl_summary('rust', 188, 0, 5),
            'rust: 183/188 passed, 5 skipped',
        )
        self.assertEqual(
            run_all.format_impl_summary('rust', 188, 2, 5),
            'rust: 181/188 passed, 5 skipped',
        )

    def test_relative_binary_override_is_resolved_before_changing_cwd(self):
        self.cli("print('recorded')\n")
        (self.root / 'regression.json').write_text(json.dumps(self.scenario))
        with patch.object(run_all, 'SCENARIOS_DIR', self.root), \
             patch.object(run_all, 'build_rust_binary') as build, \
             contextlib.redirect_stdout(io.StringIO()):
            status = run_all.main(['--rust-bin', os.path.relpath(self.binary)])
        build.assert_not_called()
        self.runner_tests.assert_not_called()
        self.assertEqual(status, 0)

    def test_history_runner_test_failure_fails_the_batch(self):
        self.cli("print('recorded')\n")
        (self.root / 'regression.json').write_text(json.dumps(self.scenario))
        for passed, expected in ((True, 0), (False, 1)):
            with self.subTest(passed=passed):
                self.runner_tests.reset_mock()
                self.runner_tests.return_value = passed
                with patch.object(run_all, 'SCENARIOS_DIR', self.root), \
                     patch.object(run_all, 'build_rust_binary', return_value=str(self.binary)), \
                     contextlib.redirect_stdout(io.StringIO()):
                    status = run_all.main([])
                self.runner_tests.assert_called_once_with()
                self.assertEqual(status, expected)


class NestedWorkspaceTests(unittest.TestCase):
    """The two crates outside the root workspace: `run_all.py`'s lockfile
    checks and the history runner's own test run."""

    def test_committed_nested_locks_match_the_workspace(self):
        for check in (run_all.check_history_runner_lock, run_all.check_seed_check_lock):
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertTrue(check(), output.getvalue())

    def test_stale_seed_check_lock_is_reported(self):
        with tempfile.TemporaryDirectory(prefix="conformance-test-") as temp:
            root = Path(temp)
            (root / "crates/mv-core").mkdir(parents=True)
            (root / "crates/mv-core/Cargo.toml").write_text(
                '[package]\nname = "mv-core"\nversion.workspace = true\n'
            )
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/mv-core"]\n'
                '[workspace.package]\nversion = "0.2.0"\n'
            )
            crate = root / run_all.SEED_CHECK
            crate.mkdir(parents=True)
            (crate / "Cargo.toml").write_text(
                '[dependencies]\nmv-core = { path = "../../../crates/mv-core" }\n'
            )
            (crate / "Cargo.lock").write_text(
                'version = 4\n[[package]]\nname = "mv-core"\nversion = "0.1.0"\n'
            )
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertFalse(run_all.check_seed_check_lock(root))
        self.assertIn("seed-check lock: FAIL (mv-core (0.1.0 != 0.2.0))", output.getvalue())
        self.assertIn(f"--manifest-path {run_all.SEED_CHECK}/Cargo.toml -p mv-core", output.getvalue())

    def test_history_runner_tests_use_the_lock_and_the_ignored_target(self):
        for code in (0, 101):
            with self.subTest(code=code), \
                 patch.object(run_all.subprocess, 'run') as run, \
                 contextlib.redirect_stdout(io.StringIO()):
                run.return_value.returncode = code
                self.assertEqual(run_all.run_history_runner_tests(), code == 0)
            argv = run.call_args.args[0]
            self.assertEqual(argv[:3], ["cargo", "test", "--locked"])
            self.assertIn(f"{run_all.HISTORY_RUNNER}/Cargo.toml", argv)
            self.assertIn("target/history-runner", argv)


class SandboxGitTests(unittest.TestCase):
    def test_fixture_git_ignores_the_developer_config(self):
        """Commit signing and hooks from the global config stay out."""
        with tempfile.TemporaryDirectory(prefix="conformance-test-") as temp:
            root = Path(temp).resolve()
            hooks = root / "hooks"
            hooks.mkdir()
            (hooks / "pre-commit").write_text("#!/bin/sh\nexit 1\n")
            (hooks / "pre-commit").chmod(0o755)
            config = root / "gitconfig"
            config.write_text(
                f'[core]\n\thooksPath = "{hooks}"\n'
                '[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = /nonexistent/gpg\n'
            )
            with patch.dict(os.environ, {"GIT_CONFIG_GLOBAL": str(config)}):
                path = make_sandbox(root).add_project(
                    "sandbox", {"git": True, "files": {"input": "keep\n"}}
                )
            self.assertTrue((path / ".git/refs/heads/main").is_file())


if __name__ == '__main__':
    unittest.main()
