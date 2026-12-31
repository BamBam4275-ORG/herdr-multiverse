#!/usr/bin/env python3
"""Plugin boundary regressions, run with python3 scripts/test_plugin.py."""

import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tomllib
import unittest
from unittest import mock
import zlib


REPO = Path(__file__).resolve().parent.parent


def _resolve_path(raw, repo):
    path = Path(raw)
    if not path.is_absolute():
        path = repo / path
    return Path(os.path.abspath(path))


def _cli_required(env=None):
    env = os.environ if env is None else env
    if env.get("MV_TEST_PLUGIN_REQUIRE_CLI") == "1":
        return True
    ci = env.get("CI", "").strip().lower()
    return bool(ci) and ci not in ("0", "false")


def resolve_multiverse_bin(env=None, repo=REPO):
    """Locate the multiverse CLI binary for real-CLI plugin tests.

    Precedence:
      1. MULTIVERSE_TEST_BIN, if set and non-empty (no fallback when set).
      2. ${CARGO_TARGET_DIR:-REPO/target}/debug/multiverse
      3. ${CARGO_TARGET_DIR:-REPO/target}/release/multiverse
      4. REPO/bin/multiverse

    Returns (path_or_none, searched_paths).
    """
    env = os.environ if env is None else env
    override = env.get("MULTIVERSE_TEST_BIN", "").strip()
    if override:
        candidates = [_resolve_path(override, repo)]
    else:
        target_raw = env.get("CARGO_TARGET_DIR", "").strip()
        target_dir = _resolve_path(target_raw, repo) if target_raw else repo / "target"
        candidates = [
            target_dir / "debug/multiverse",
            target_dir / "release/multiverse",
            repo / "bin/multiverse",
        ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate, candidates
    return None, candidates


class PluginTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="plugin-test-", dir=REPO / "scripts")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "plugin checkout's files"
        (self.root / "scripts").mkdir(parents=True)
        (self.root / "bin").mkdir()
        shutil.copy2(REPO / "scripts/plugin-action.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/open-dashboard.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/dashboard-pane.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/open-pickers.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/pickers-pane.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/inspect-task.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/reclaim-preview.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/reconcile-event.sh", self.root / "scripts")
        shutil.copy2(REPO / "scripts/warn-version-drift.sh", self.root / "scripts")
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
            "SHELL": "/bin/true",
            "HERDR_BIN_PATH": str(fake_herdr),
            # The same guard every cargo run sets: no script may fall back
            # to a real herdr on PATH from inside this harness.
            "MV_TEST_FORBID_REAL_HERDR": "1",
            # The test folder is inside this repository. Without it the status
            # snapshot asks this repository's own remote about each project.
            "GIT_CEILING_DIRECTORIES": self.temp.name,
            "HERDR_PLUGIN_CONFIG_DIR": str(self.config),
            "HERDR_PLUGIN_STATE_DIR": str(self.state),
            "HERDR_PLUGIN_CONTEXT_JSON": json.dumps({"focused_pane_id": "w1:p1"}),
            # Stale ambient overrides must not retarget managed actions.
            "MULTIVERSE_CONFIG": "/unrelated/config.toml",
            "MULTIVERSE_STATE_DIR": "/unrelated/state",
            "MULTIVERSE_INVOCATION": "unrelated-command",
            "MULTIVERSE_READ_ONLY": "1",
        }
        # Run the literal manifest argv. This stand-in routes plugin words to
        # the retained scripts and ordinary words to the per-test CLI fixture.
        # Real CLI parity/manifest tests below are required in CI.
        self.program = self.root / "bin/multiverse"
        shutil.copy2(REPO / "scripts/tests/plugin_standin.py", self.program)
        self.program.chmod(0o755)
        self.binary = self.root / "bin/fixture-cli"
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

    @staticmethod
    def stop_child(proc):
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=5)

    def run_entry(self, entry, env=None):
        try:
            return subprocess.run(
                entry["command"], cwd=self.root, env=self.env if env is None else env,
                stdin=subprocess.DEVNULL, timeout=30,
                text=True, capture_output=True, check=False,
            )
        except subprocess.TimeoutExpired as exc:
            self.fail(f"manifest command {entry['command']!r} timed out after {exc.timeout}s")

    def test_run_entry_closes_stdin_for_interactive_shell(self):
        result = self.run_entry({"command": ["/bin/sh", "-i"]})
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_run_entry_reports_timeout(self):
        entry = {"command": ["fixture-command"]}
        with mock.patch("subprocess.run", side_effect=subprocess.TimeoutExpired(entry["command"], 30)):
            with self.assertRaisesRegex(AssertionError, "fixture-command.*timed out after 30s"):
                self.run_entry(entry)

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
            "multiverse-inspect-task": ["tasks", "--read-only", "--for-pane", "w1:p1"],
            "dashboard": ["board", "--all", "--read-only"],
            "pickers": ["pickers"],
        }
        entries = self.manifest["actions"] + self.manifest["panes"]
        self.assertEqual(
            {entry["id"] for entry in entries},
            set(expected)
            | {
                "multiverse-dashboard",
                "multiverse-reclaim-preview",
                "multiverse-pickers",
            },
        )
        dashboard = next(
            entry for entry in self.manifest["actions"] if entry["id"] == "multiverse-dashboard"
        )
        self.assertEqual(dashboard["command"], ["bin/multiverse", "plugin", "open", "dashboard"])
        self.assertEqual(dashboard["title"], "Multiverse: Open board")
        pickers = next(
            entry for entry in self.manifest["actions"] if entry["id"] == "multiverse-pickers"
        )
        self.assertEqual(pickers["command"], ["bin/multiverse", "plugin", "open", "pickers"])
        self.assertEqual(pickers["title"], "Multiverse: Open pickers")
        self.assertEqual(dashboard["contexts"], ["global"])
        for entry in entries:
            if entry["id"] in (
                "multiverse-dashboard",
                "multiverse-reclaim-preview",
                "multiverse-pickers",
            ):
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
                self.assertEqual(shlex.split(env["MULTIVERSE_INVOCATION"]), [str(self.program)])
                if entry["id"] in ("multiverse-start", "multiverse-import-python"):
                    self.assertNotIn("MULTIVERSE_READ_ONLY", env)
                else:
                    self.assertEqual(env["MULTIVERSE_READ_ONLY"], "1")

    def test_dashboard_prints_once_then_hands_over_to_clean_interactive_shell(self):
        entry = next(e for e in self.manifest["panes"] if e["id"] == "dashboard")
        self.assertEqual(entry["command"], ["bin/multiverse", "plugin", "pane", "dashboard"])
        shell = self.root / "fixture-shell"
        shell.write_text(
            "#!/usr/bin/env python3\nimport json, os, sys\n"
            "print(json.dumps({'shell': sys.argv[1:], 'env': dict(os.environ)}))\n"
        )
        shell.chmod(0o755)
        for code in (0, 7):
            with self.subTest(board_exit=code):
                env = dict(self.env, SHELL=str(shell), FIXTURE_EXIT=str(code))
                for key in ("MULTIVERSE_CONFIG", "MULTIVERSE_STATE_DIR",
                            "MULTIVERSE_READ_ONLY", "MULTIVERSE_INVOCATION"):
                    env.pop(key)
                result = self.run_entry(entry, env)
                self.assertEqual(result.returncode, 0, result.stderr)
                board, prompt = map(json.loads, result.stdout.splitlines())
                self.assertEqual(board["argv"], ["board", "--all", "--read-only"])
                self.assertEqual(board["env"]["MULTIVERSE_READ_ONLY"], "1")
                self.assertEqual(prompt["shell"], ["-i"])
                for key in ("MULTIVERSE_CONFIG", "MULTIVERSE_STATE_DIR",
                            "MULTIVERSE_READ_ONLY", "MULTIVERSE_INVOCATION"):
                    self.assertNotIn(key, prompt["env"])

    def test_dashboard_shell_fallback_and_config_failure_still_leave_prompt(self):
        entry = next(e for e in self.manifest["panes"] if e["id"] == "dashboard")
        (self.config / "config.toml").unlink()
        for shell in (None, "/no-such-shell", str(self.config)):
            env = dict(self.env)
            env.pop("SHELL", None)
            if shell is not None:
                env["SHELL"] = shell
            result = subprocess.run(
                entry["command"], cwd=self.root, env=env, input="echo shell-ready\nexit 0\n",
                text=True, capture_output=True, timeout=30, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("config.toml", result.stderr)
            self.assertEqual(result.stdout, "shell-ready\n")

    def test_pickers_prints_once_then_hands_over_to_clean_interactive_shell(self):
        entry = next(e for e in self.manifest["panes"] if e["id"] == "pickers")
        self.assertEqual(entry["command"], ["bin/multiverse", "plugin", "pane", "pickers"])
        shell = self.root / "fixture-shell"
        shell.write_text(
            "#!/usr/bin/env python3\nimport json, os, sys\n"
            "print(json.dumps({'shell': sys.argv[1:], 'env': dict(os.environ)}))\n"
        )
        shell.chmod(0o755)
        for code in (0, 7):
            with self.subTest(pickers_exit=code):
                env = dict(self.env, SHELL=str(shell), FIXTURE_EXIT=str(code))
                for key in ("MULTIVERSE_CONFIG", "MULTIVERSE_STATE_DIR",
                            "MULTIVERSE_READ_ONLY", "MULTIVERSE_INVOCATION"):
                    env.pop(key)
                result = self.run_entry(entry, env)
                self.assertEqual(result.returncode, 0, result.stderr)
                report, prompt = map(json.loads, result.stdout.splitlines())
                self.assertEqual(report["argv"], ["pickers"])
                self.assertEqual(report["env"]["MULTIVERSE_READ_ONLY"], "1")
                self.assertEqual(prompt["shell"], ["-i"])
                for key in ("MULTIVERSE_CONFIG", "MULTIVERSE_STATE_DIR",
                            "MULTIVERSE_READ_ONLY", "MULTIVERSE_INVOCATION",
                            "MULTIVERSE_PLUGIN_VERSION_CHECKED"):
                    self.assertNotIn(key, prompt["env"])

    def test_pickers_shell_fallback_and_config_failure_still_leave_prompt(self):
        entry = next(e for e in self.manifest["panes"] if e["id"] == "pickers")
        (self.config / "config.toml").unlink()
        for shell in (None, "/no-such-shell", str(self.config)):
            env = dict(self.env)
            env.pop("SHELL", None)
            if shell is not None:
                env["SHELL"] = shell
            result = subprocess.run(
                entry["command"], cwd=self.root, env=env, input="echo shell-ready\nexit 0\n",
                text=True, capture_output=True, timeout=30, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("config.toml", result.stderr)
            self.assertEqual(result.stdout, "shell-ready\n")

    def test_pickers_pane_focus_binds_choice_to_snapshot_pane(self):
        # The pane prints one snapshot, then `--focus` must use that row's
        # pane id. Passing the typed number lets a later rescan focus a
        # different pane if pickers opened, closed, or reordered.
        entry = next(e for e in self.manifest["panes"] if e["id"] == "pickers")
        calls = Path(self.temp.name) / "pickers-calls.jsonl"
        snapshot = (
            "1  sandbox  w1:p-original  sandbox-buil-ts  2  Which fix?\n"
            "2  sandbox  w1:p-other  sandbox-scou-ts  1  Other?\n"
        )
        shell = self.root / "fixture-shell"
        shell.write_text("#!/bin/sh\nexit 0\n")
        shell.chmod(0o755)
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "with open(os.environ['PICKERS_CALLS'], 'a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "if sys.argv[1:] == ['pickers']:\n"
            "    sys.stdout.write(os.environ['PICKERS_SNAPSHOT'])\n"
            "sys.exit(0)\n"
        )
        self.binary.chmod(0o755)
        env = dict(
            self.env,
            SHELL=str(shell),
            PICKERS_CALLS=str(calls),
            PICKERS_SNAPSHOT=snapshot,
        )
        for key in ("MULTIVERSE_CONFIG", "MULTIVERSE_STATE_DIR",
                    "MULTIVERSE_READ_ONLY", "MULTIVERSE_INVOCATION"):
            env.pop(key)
        master, slave = pty.openpty()
        try:
            proc = subprocess.Popen(
                entry["command"],
                cwd=self.root,
                env=env,
                stdin=slave,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.addCleanup(self.stop_child, proc)
            os.close(slave)
            slave = -1
            os.write(master, b"1\n")
            stdout, stderr = proc.communicate(timeout=30)
        finally:
            if slave >= 0:
                os.close(slave)
            os.close(master)
        self.assertEqual(proc.returncode, 0, stderr)
        self.assertEqual(stdout, snapshot)
        logged = [
            json.loads(line) for line in calls.read_text().splitlines() if line
        ]
        self.assertEqual(logged[0], ["pickers"], logged)
        self.assertIn(["pickers", "--focus", "w1:p-original"], logged, logged)
        self.assertNotIn(["pickers", "--focus", "1"], logged, logged)

    def run_pickers_pane_on_a_tty(self, typed):
        """Type one line at the pane's prompt; return its result and each
        multiverse call as (argv, MULTIVERSE_READ_ONLY, stdin is a tty)."""
        entry = next(e for e in self.manifest["panes"] if e["id"] == "pickers")
        calls = Path(self.temp.name) / "decision-calls.jsonl"
        calls.unlink(missing_ok=True)
        shell = self.root / "fixture-shell"
        shell.write_text("#!/bin/sh\nexit 0\n")
        shell.chmod(0o755)
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "with open(os.environ['PICKERS_CALLS'], 'a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps([sys.argv[1:], os.environ.get('MULTIVERSE_READ_ONLY'),\n"
            "                        sys.stdin.isatty()]) + '\\n')\n"
            "if sys.argv[1:] == ['pickers']:\n"
            "    print('1  sandbox  w1:p1  sandbox-buil-ts  2  Which fix?')\n"
            "if sys.argv[1:] == ['pickers', '--decisions']:\n"
            "    print('d1  sandbox  20261229-b-aaaaaa  open  t  First?')\n"
            "    print('d2  sandbox  20261229-b-bbbbbb  open  t  Second?')\n"
        )
        self.binary.chmod(0o755)
        master, slave = pty.openpty()
        try:
            os.write(master, typed)
            result = subprocess.run(
                entry["command"], cwd=self.root,
                env=dict(self.env, SHELL=str(shell), PICKERS_CALLS=str(calls)),
                stdin=slave, capture_output=True, text=True, timeout=30, check=False,
            )
        finally:
            os.close(slave)
            os.close(master)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result, [json.loads(line) for line in calls.read_text().splitlines()]

    def test_pickers_pane_lists_the_decisions_and_answers_none(self):
        for typed in (b"d2\n", b"d3\n", b"d\n", b"q\n", b"\n", b"2\n"):
            with self.subTest(typed=typed):
                result, calls = self.run_pickers_pane_on_a_tty(typed)
                self.assertIn("d2  sandbox  20261229-b-bbbbbb", result.stdout)
                self.assertEqual(calls, [
                    [["pickers"], "1", True],
                    [["pickers", "--decisions"], "1", True],
                ])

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
            if entry["id"] not in (
                "multiverse-import-python",
                "multiverse-dashboard",
                "dashboard",
                "multiverse-pickers",
                "pickers",
            )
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
            cwd=self.temp.name, env=env, text=True, capture_output=True, check=False, stdin=subprocess.DEVNULL, timeout=30,
        )
        self.assertEqual(invocation.returncode, 0, invocation.stderr)
        self.assertEqual(json.loads(invocation.stdout)["argv"], ["--version"])

    def test_binary_exit_status_is_preserved(self):
        self.env["FIXTURE_EXIT"] = "7"
        result = self.run_entry(self.manifest["actions"][0])
        self.assertEqual(result.returncode, 7, result.stderr)

    def test_retained_script_still_uses_last_mile_bootstrap(self):
        self.program.unlink()
        result = self.run_entry({"command": ["scripts/plugin-action.sh", "doctor"]})
        self.assertEqual(result.returncode, 97, result.stderr)
        self.assertIn("unexpected bootstrap", result.stderr)

    def test_retained_openers_and_events_still_run_without_a_program(self):
        self._install_dashboard_herdr([])
        self.program.unlink()
        self.binary.unlink()
        (self.config / "config.toml").unlink()
        for name in ("open-dashboard.sh", "open-pickers.sh", "reconcile-event.sh"):
            with self.subTest(script=name):
                result = self.run_entry({"command": ["scripts/" + name]})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("unexpected bootstrap", result.stderr)

    def test_manifest_commands_are_executable_in_the_installed_plugin(self):
        # bin/multiverse is generated by the build hook, not tracked in git.
        # Every other executable must ship in the source checkout, with +x.
        for kind in ("build", "actions", "panes", "events"):
            for entry in self.manifest[kind]:
                command = entry["command"]
                with self.subTest(kind=kind, command=command):
                    relative = Path(command[0])
                    self.assertFalse(relative.is_absolute())
                    self.assertNotIn("..", relative.parts)
                    if command[0] == "bin/multiverse":
                        path = self.program
                        self.assertEqual(command[1], "plugin")
                    else:
                        self.assertEqual(kind, "build")
                        path = REPO / relative
                    self.assertTrue(path.is_file(), f"{relative} is missing")
                    self.assertTrue(os.access(path, os.X_OK), f"{relative} is not executable")

    def test_missing_program_cannot_bootstrap_any_manifest_entrypoint(self):
        self.program.unlink()
        for kind in ("actions", "panes", "events"):
            for entry in self.manifest[kind]:
                with self.subTest(kind=kind, command=entry["command"]):
                    with self.assertRaises(FileNotFoundError):
                        self.run_entry(entry)

    def test_start_description_matches_one_shot_board_tab(self):
        # Hub `start` defaults to an unfocused `board` tab and pane running
        # one-shot `board --all --read-only`; `--watch` is opt-in via
        # `--dashboard` or `[board].dashboard_tab` (card 20261204-b-cf3d98).
        start = next(
            entry for entry in self.manifest["actions"] if entry["id"] == "multiverse-start"
        )
        self.assertIn("unfocused `board` tab and pane", start["description"])
        self.assertIn("board --all --read-only", start["description"])
        self.assertIn("--dashboard", start["description"])
        self.assertIn("[board].dashboard_tab", start["description"])
        self.assertNotIn("live `dashboard` pane", start["description"])
        self.assertNotIn("board --all --watch --read-only", start["description"])

    def test_manifest_contract_and_license(self):
        workspace = tomllib.loads((REPO / "Cargo.toml").read_text())
        self.assertEqual(self.manifest["version"], workspace["workspace"]["package"]["version"])
        self.assertEqual(workspace["workspace"]["package"]["license"], "MIT OR Apache-2.0")
        self.assertTrue((REPO / "LICENSE-MIT").is_file())
        self.assertTrue((REPO / "LICENSE-APACHE").is_file())
        self.assertFalse((REPO / "LICENSE").exists())
        self.assertEqual(self.manifest["platforms"], ["linux", "macos"])
        self.assertEqual(self.manifest["panes"][0]["placement"], "tab")
        for key in ("startup", "link_handlers"):
            self.assertNotIn(key, self.manifest)
        self.assertEqual(
            self.manifest.get("events"),
            [
                {"on": "pane.agent_status_changed", "command": ["bin/multiverse", "plugin", "event"]},
                {"on": "pane.exited", "command": ["bin/multiverse", "plugin", "event"]},
            ],
        )
        for action in self.manifest["actions"]:
            expected_context = "pane" if action["id"] == "multiverse-inspect-task" else "global"
            self.assertEqual(action["contexts"], [expected_context])
            self.assertNotIn(action["id"], ("multiverse-dispatch", "multiverse-council"))

    def _action(self, action_id):
        return next(entry for entry in self.manifest["actions"] if entry["id"] == action_id)

    def _event(self, event_name):
        matches = [
            entry for entry in self.manifest.get("events", []) if entry.get("on") == event_name
        ]
        self.assertEqual(len(matches), 1, f"expected one [[events]] hook for {event_name!r}")
        return matches[0]

    def test_inspect_context_prefers_focused_pane_and_falls_back_to_agent(self):
        entry = self._action("multiverse-inspect-task")
        for context, selector in (
            ({"focused_pane_id": "w2:p7", "agent_name": "mv-builder-other"}, "w2:p7"),
            ({"pane_id": "w3:p9"}, "w3:p9"),
            ({"agent_name": "mv-builder-target"}, "mv-builder-target"),
        ):
            with self.subTest(context=context):
                self.env["HERDR_PLUGIN_CONTEXT_JSON"] = json.dumps(context, indent=2)
                self.env["HERDR_PANE_ID"] = "w99:p99"
                result = self.run_entry(entry)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["argv"],
                                 ["tasks", "--read-only", "--for-pane", selector])
        for context in ("", "{}", '{"focused_pane_id":"$(touch surprise)"}'):
            self.env["HERDR_PLUGIN_CONTEXT_JSON"] = context
            result = self.run_entry(entry)
            self.assertEqual(result.returncode, 3, result.stderr)
            self.assertEqual(result.stdout, "")

    def test_reclaim_preview_enumerates_projects_and_never_applies(self):
        log = self.state / "argv.jsonl"
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "assert os.environ['MULTIVERSE_READ_ONLY'] == '1'\n"
            f"with Path({str(log)!r}).open('a') as out: out.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "if sys.argv[1:] == ['projects', '--names']: print('first\\nsecond project')\n"
            "else: print('preview ' + sys.argv[-1])\n"
        )
        result = self.run_entry(self._action("multiverse-reclaim-preview"))
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(calls, [
            ["projects", "--names"],
            ["tasks", "--read-only", "--reclaimable", "--", "first"],
            ["tasks", "--read-only", "--reclaimable", "--", "second project"],
        ])
        self.assertTrue(all("--yes" not in call for call in calls))
        self.assertIn("preview first", result.stdout)
        self.assertIn("preview second project", result.stdout)
        for script in ("inspect-task.sh", "reclaim-preview.sh"):
            self.assertNotIn("--yes", (REPO / "scripts" / script).read_text())

    def test_reclaim_preview_continues_past_a_failing_project(self):
        """One project that cannot be previewed does not hide the others,
        and its exit status is still the script's."""
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "if sys.argv[1:] == ['projects', '--names']: print('first\\nbroken\\nlast')\n"
            "elif sys.argv[-1] == 'broken': sys.exit(3)\n"
            "else: print('preview ' + sys.argv[-1])\n"
        )
        result = self.run_entry(self._action("multiverse-reclaim-preview"))
        self.assertEqual(result.returncode, 3, result.stdout + result.stderr)
        self.assertIn("preview first", result.stdout)
        self.assertIn("preview last", result.stdout)
        self.assertIn("reclaim-preview: broken failed (exit 3)", result.stderr)

    def _install_versioned_binary(self, version, version_exit=0):
        """Give the checkout the real manifest and a binary that reports
        `version` and logs its argv; returns the log."""
        shutil.copy2(REPO / "herdr-plugin.toml", self.root)
        log = Path(self.temp.name) / "versioned-argv.log"
        log.unlink(missing_ok=True)
        self.binary.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(log))}\n"
            'case "$1" in\n'
            f"    --version) echo 'multiverse {version}'; exit {version_exit} ;;\n"
            "    projects) printf 'first\\nsecond\\n' ;;\n"
            "esac\n"
            'exit "${FIXTURE_EXIT:-0}"\n'
        )
        return log

    def test_every_action_warns_once_about_a_stale_linked_binary(self):
        self._install_dashboard_herdr([])
        for entry in self.manifest["actions"]:
            with self.subTest(entry=entry["id"]):
                log = self._install_versioned_binary("0.0.1")
                result = self.run_entry(entry)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr.count("warning:"), 1, result.stderr)
                self.assertIn('"multiverse 0.0.1"', result.stderr)
                self.assertIn(f"version {self.manifest['version']};", result.stderr)
                self.assertNotIn("warning:", result.stdout)
                self.assertEqual(log.read_text().splitlines().count("--version"), 1)

    def test_version_check_is_silent_when_there_is_nothing_to_report(self):
        entry = self._action("multiverse-doctor")
        for name, version, version_exit in (
            ("same version", self.manifest["version"], 0),
            ("--version fails", "0.0.1", 9),
        ):
            with self.subTest(name):
                log = self._install_versioned_binary(version, version_exit)
                result = self.run_entry(entry)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, "")
                self.assertEqual(log.read_text().splitlines(), ["--version", "doctor"])
        for name in ("herdr-plugin.toml", "scripts/warn-version-drift.sh"):
            with self.subTest(missing=name):
                log = self._install_versioned_binary("0.0.1")
                (self.root / name).unlink()
                result = self.run_entry(entry)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, "")
                self.assertEqual(log.read_text().splitlines(), ["doctor"])

    def test_version_warning_keeps_the_exit_status_and_skips_the_pane(self):
        self._install_versioned_binary("0.0.1")
        self.env["FIXTURE_EXIT"] = "7"
        result = self.run_entry(self._action("multiverse-doctor"))
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(result.stderr.count("warning:"), 1, result.stderr)

        # The board clears the pane's screen, so the pane does not check.
        log = self._install_versioned_binary("0.0.1")
        self.env["SHELL"] = shutil.which("true")
        result = self.run_entry(self.manifest["panes"][0])
        self.assertEqual(result.stderr, "")
        self.assertEqual(log.read_text().splitlines(), ["board --all --read-only"])

    def test_opening_the_pickers_pane_prints_no_second_version_warning(self):
        """The action that opens the pane warns; the pane's own calls, the
        two lists and then the focus of a chosen row, do not."""
        herdr_log = self._install_dashboard_herdr([])
        version_log = self._install_versioned_binary("0.0.1")
        action = self._run_pickers()
        self.assertEqual(action.returncode, 0, action.stderr)
        self.assertEqual(action.stderr.count("warning:"), 1, action.stderr)
        self.assertEqual(action.stdout, "open-pickers: opening multiverse pickers\n")
        self.assertEqual(herdr_log.read_text().splitlines(), [
            "pane list",
            "plugin pane open --plugin multiverse --entrypoint pickers",
        ])
        self.assertEqual(version_log.read_text().splitlines(), ["--version"])

        row = "1  sandbox  w1:p-original  sandbox-buil-ts  2  Which fix?"
        decisions = (
            "d1  sandbox  20261229-b-aaaaaa  open  t  First?\n"
            "d2  sandbox  20261229-b-bbbbbb  open  t  Second?"
        )
        self.binary.write_text(self.binary.read_text().replace(
            'case "$1" in\n',
            'case "$*" in\n'
            f"    pickers) echo {shlex.quote(row)} ;;\n"
            f"    'pickers --decisions') echo {shlex.quote(decisions)} ;;\n"
            'esac\ncase "$1" in\n',
        ))
        entry = next(e for e in self.manifest["panes"] if e["id"] == "pickers")
        for typed, chosen in (
            (b"1\n", ["pickers --focus w1:p-original"]),
            (b"d2\n", []),
        ):
            with self.subTest(typed=typed):
                version_log.unlink()
                master, slave = pty.openpty()
                try:
                    os.write(master, typed)
                    pane = subprocess.run(
                        entry["command"], cwd=self.root,
                        env=dict(self.env, SHELL=shutil.which("true")),
                        stdin=slave, text=True, capture_output=True, timeout=30, check=False,
                    )
                finally:
                    os.close(slave)
                    os.close(master)
                self.assertEqual(pane.returncode, 0, pane.stderr)
                self.assertEqual(pane.stdout, f"{row}\n{decisions}\n")
                self.assertEqual(
                    pane.stderr,
                    "Select 1-9 to focus a picker, or q to quit: ",
                )
                self.assertEqual(
                    version_log.read_text().splitlines(),
                    ["pickers", "pickers --decisions", *chosen],
                )

    def _require_multiverse_bin(self, purpose, env=None, repo=REPO):
        cli, searched = resolve_multiverse_bin(env=env, repo=repo)
        if cli is not None:
            return cli
        checked = ", ".join(str(p) for p in searched)
        message = f"multiverse CLI not found to {purpose}; checked: {checked}"
        if _cli_required(env=env):
            self.fail(
                f"{message} (required because CI or MV_TEST_PLUGIN_REQUIRE_CLI=1 is set)"
            )
        self.skipTest(message)

    def test_task_actions_with_real_reader_and_isolated_herdr(self):
        reader = self._require_multiverse_bin("check the real task reader")
        project = Path(self.temp.name) / "project"
        history = project / ".multiverse"
        history.mkdir(parents=True)
        (self.config / "config.toml").write_text(
            f"[projects.sandbox]\npath = {json.dumps(str(project))}\n"
        )
        task = "20261204-critic-aaaaaa"
        other = "20261204-critic-bbbbbb"
        lines = []
        for task_id, pane, name in ((task, "w1:p7", "mv-critic-target"),
                                    (other, "w1:p8", "mv-critic-other")):
            lines.extend([
                f"2026-12-04T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=critic\tagent={name}",
                f"2026-12-04T00:01:00Z\tevent=started\ttask={task_id}\tpane={pane}",
            ])
            task_dir = history / "tasks" / task_id
            task_dir.mkdir(parents=True)
            (task_dir / "status").write_text("done")
        lines.append(f"2026-12-04T00:02:00Z\tevent=result\ttask={task}\tstatus=done\tstate=done\tpane=w1:p7")
        lines.extend([
            '2026-12-04T00:00:00Z\tv=1\tseq=6\tevent=backlog\titem=20261204-b-aaaaaa\ttitle="Inspect me"\tpriority=P2\tstate=open',
            f"2026-12-04T00:03:00Z\tv=1\tseq=7\tevent=backlog\titem=20261204-b-aaaaaa\ttask={task}",
        ])
        lines[-2:] = [f"{line}\tcrc32={zlib.crc32(line.encode()):08x}" for line in lines[-2:]]
        (history / "routing.log").write_text("\n".join(lines) + "\n")
        argv_log = Path(self.temp.name) / "reader-argv.jsonl"
        self.binary.write_text(
            "#!/usr/bin/env python3\nimport json, os, sys\n"
            f"with open({str(argv_log)!r}, 'a') as out: out.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            f"os.execv({str(reader)!r}, [{str(reader)!r}] + sys.argv[1:])\n"
        )
        herdr_log = Path(self.temp.name) / "herdr-argv.jsonl"
        fake = Path(self.env["HERDR_BIN_PATH"])
        fake.write_text(
            "#!/usr/bin/env python3\nimport json, os, sys\n"
            f"with open({str(herdr_log)!r}, 'a') as out: out.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "if os.environ.get('FAIL_HERDR'): sys.exit(99)\n"
            f"agents = [{{'agent': 'codex', 'agent_status': 'idle', 'name': 'mv-critic-target', 'pane_id': 'w1:p7', 'cwd': {str(project)!r}}},"
            f"{{'agent': 'codex', 'agent_status': 'idle', 'name': 'mv-critic-other', 'pane_id': 'w1:p8', 'cwd': {str(project)!r}}}]\n"
            "if sys.argv[1:] == ['agent', 'list']: result = {'agents': agents}\n"
            f"elif sys.argv[1:] == ['pane', 'get', 'w1:p7']: result = {{'pane': {{'pane_id': 'w1:p7', 'label': {task!r}}}}}\n"
            "else: sys.exit(98)\n"
            "print(json.dumps({'result': result}))\n"
        )
        def snapshot(path):
            return {str(p.relative_to(path)): p.read_bytes()
                    for p in path.rglob("*") if p.is_file()}

        before_project, before_state = snapshot(project), snapshot(self.state)
        entry = self._action("multiverse-inspect-task")
        for context in ({"focused_pane_id": "w1:p7"}, {"agent_name": "mv-critic-target"}):
            self.env["HERDR_PLUGIN_CONTEXT_JSON"] = json.dumps(context)
            result = self.run_entry(entry)
            self.assertEqual(result.returncode, 0, result.stderr)
            for text in (f"task: {task}", "role: critic", "status: done (recorded)",
                         "card: 20261204-b-aaaaaa", f"worktree: {project}", f"would close {task}"):
                self.assertIn(text, result.stdout)
            self.assertNotIn(other, result.stdout)
        self.env["HERDR_PLUGIN_CONTEXT_JSON"] = json.dumps({"focused_pane_id": "w1:p8"})
        result = self.run_entry(entry)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("status: done (unrecorded)", result.stdout)
        self.assertIn("reclaimable: no", result.stdout)
        self.env["FAIL_HERDR"] = "1"
        result = self.run_entry(entry)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("reclaimable: unknown", result.stdout)
        self.env.pop("FAIL_HERDR")
        self.env["HERDR_PLUGIN_CONTEXT_JSON"] = json.dumps({"focused_pane_id": "w9:p99"})
        result = self.run_entry(entry)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("found 0", result.stderr)
        result = self.run_entry(self._action("multiverse-reclaim-preview"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"would close {task}", result.stdout)
        self.assertEqual(snapshot(project), before_project)
        self.assertEqual(snapshot(self.state), before_state)
        calls = [json.loads(line) for line in argv_log.read_text().splitlines()]
        self.assertTrue(all("--yes" not in call for call in calls))
        self.assertIn(["tasks", "--read-only", "--reclaimable", "--", "sandbox"], calls)
        herdr_calls = [json.loads(line) for line in herdr_log.read_text().splitlines()]
        self.assertTrue(herdr_calls)
        # Reads only: a pane with half-typed text in it is kept.
        reads = (["agent", "list"], ["pane", "get"], ["pane", "read"])
        self.assertTrue(all(call[:2] in reads for call in herdr_calls), herdr_calls)

    def _dashboard_entry(self):
        return next(
            entry
            for entry in self.manifest["actions"]
            if entry["id"] == "multiverse-dashboard"
        )

    def _pickers_entry(self):
        return next(
            entry
            for entry in self.manifest["actions"]
            if entry["id"] == "multiverse-pickers"
        )

    def _run_pickers(self, env=None):
        return self.run_entry(self._pickers_entry(), env)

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
                    label="Multiverse Board",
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
                self._pane("w52:p99", "w52", label="Multiverse Board"),
                self._pane("w99:p1", "w99", label="Multiverse Board"),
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
            [self._pane("w52:p99", "w52", label="Multiverse Board")]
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
            [self._pane("w7:p3", "w7", label="Multiverse Board")],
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
            self._pane("w99:p1", "w99", label="Multiverse Board")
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

    def _path_herdr_env(self):
        """Env with no HERDR_BIN_PATH and the logging fake as `herdr` on PATH."""
        self._install_dashboard_herdr([])
        bindir = Path(self.temp.name) / "path-herdr"
        bindir.mkdir(exist_ok=True)
        shutil.copy2(Path(self.env["HERDR_BIN_PATH"]), bindir / "herdr")
        env = self.env.copy()
        env.pop("HERDR_BIN_PATH")
        env["PATH"] = str(bindir) + os.pathsep + env["PATH"]
        return env

    def test_dashboard_falls_back_to_path_herdr_without_bin_path(self):
        # Production behaviour: a real install finds Herdr on PATH when
        # HERDR_BIN_PATH is absent, as long as the test guard is off.
        for guard in (None, "", "0", " 0 "):
            with self.subTest(guard=guard):
                env = self._path_herdr_env()
                env.pop("MV_TEST_FORBID_REAL_HERDR")
                if guard is not None:
                    env["MV_TEST_FORBID_REAL_HERDR"] = guard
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

    def test_dashboard_refuses_bare_herdr_under_test_guard(self):
        # Mirrors mv-herdr's run.rs: any guard value but empty/`0` refuses
        # the bare `herdr` token before a single Herdr call.
        for guard in ("1", " 1 ", "yes"):
            with self.subTest(guard=guard):
                env = self._path_herdr_env()
                env["MV_TEST_FORBID_REAL_HERDR"] = guard
                result = self._run_dashboard(env)
                self.assertEqual(result.returncode, 3, result.stdout)
                self.assertIn("MV_TEST_FORBID_REAL_HERDR", result.stderr)
                self.assertEqual(self._herdr_argv_log(), [])
        # A HERDR_BIN_PATH fake is still used while the guard is set.
        self._install_dashboard_herdr([])
        result = self._run_dashboard()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self._herdr_argv_log()[0], "pane list")

    def test_pickers_opens_when_no_labeled_pane(self):
        self._install_dashboard_herdr(
            [
                self._pane("w51:p1", "w51"),
                self._pane("w52:p2", "w52", label="some other tab"),
            ]
        )
        trap_dir = Path(self.temp.name) / "path-trap-pickers"
        trap_dir.mkdir()
        trap_log = Path(self.temp.name) / "path-trap-pickers.log"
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
        result = self._run_pickers()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("opening multiverse pickers", result.stdout)
        lines = self._herdr_argv_log()
        self.assertEqual(lines[0], "pane list")
        self.assertEqual(
            lines[1],
            "plugin pane open --plugin multiverse --entrypoint pickers",
        )
        self.assertEqual(len(lines), 2)
        self._assert_no_close_or_kill(lines)
        self.assertFalse(trap_log.exists(), trap_log.read_text() if trap_log.exists() else "")

    def test_pickers_focuses_existing_labeled_pane(self):
        self._install_dashboard_herdr(
            [
                self._pane("w51:p1", "w51"),
                self._pane(
                    "w52:p99",
                    "w52",
                    label="Multiverse Pickers",
                ),
            ]
        )
        result = self._run_pickers()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("focusing w52:p99", result.stdout)
        lines = self._herdr_argv_log()
        self.assertEqual(lines, ["pane list", "plugin pane focus w52:p99"])
        self._assert_no_close_or_kill(lines)

    def test_pickers_prefers_current_workspace(self):
        self._install_dashboard_herdr(
            [
                self._pane("w52:p99", "w52", label="Multiverse Pickers"),
                self._pane("w99:p1", "w99", label="Multiverse Pickers"),
            ]
        )
        env = self.env.copy()
        env["HERDR_WORKSPACE_ID"] = "w99"
        result = self._run_pickers(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("focusing w99:p1", result.stdout)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w99:p1"],
        )

    def test_pickers_focuses_session_pane_when_workspace_has_none(self):
        self._install_dashboard_herdr(
            [self._pane("w52:p99", "w52", label="Multiverse Pickers")]
        )
        env = self.env.copy()
        env["HERDR_WORKSPACE_ID"] = "w1"
        result = self._run_pickers(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("focusing w52:p99", result.stdout)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w52:p99"],
        )

    def test_pickers_parses_pretty_json_and_real_0_9_5_capture(self):
        self._install_dashboard_herdr(
            [self._pane("w7:p3", "w7", label="Multiverse Pickers")],
            pretty=True,
        )
        result = self._run_pickers()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w7:p3"],
        )

        capture = json.loads((REPO / "fixtures/herdr/pane-list-0.9.5.json").read_text())
        capture["result"]["panes"].append(
            self._pane("w99:p1", "w99", label="Multiverse Pickers")
        )
        self._install_dashboard_herdr(
            None, raw=json.dumps(capture, separators=(",", ":"))
        )
        env = self.env.copy()
        env["HERDR_WORKSPACE_ID"] = "w99"
        result = self._run_pickers(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self._herdr_argv_log(),
            ["pane list", "plugin pane focus w99:p1"],
        )

    def test_pickers_falls_back_to_path_herdr_without_bin_path(self):
        for guard in (None, "", "0", " 0 "):
            with self.subTest(guard=guard):
                env = self._path_herdr_env()
                env.pop("MV_TEST_FORBID_REAL_HERDR")
                if guard is not None:
                    env["MV_TEST_FORBID_REAL_HERDR"] = guard
                result = self._run_pickers(env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("opening multiverse pickers", result.stdout)
                self.assertEqual(
                    self._herdr_argv_log(),
                    [
                        "pane list",
                        "plugin pane open --plugin multiverse --entrypoint pickers",
                    ],
                )

    def test_pickers_refuses_bare_herdr_under_test_guard(self):
        for guard in ("1", " 1 ", "yes"):
            with self.subTest(guard=guard):
                env = self._path_herdr_env()
                env["MV_TEST_FORBID_REAL_HERDR"] = guard
                result = self._run_pickers(env)
                self.assertEqual(result.returncode, 3, result.stdout)
                self.assertIn("MV_TEST_FORBID_REAL_HERDR", result.stderr)
                self.assertEqual(self._herdr_argv_log(), [])
        self._install_dashboard_herdr([])
        result = self._run_pickers()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self._herdr_argv_log()[0], "pane list")

    def test_reconcile_events_wake_status_file_gated_reconcile(self):
        log = self.state / "event-argv.jsonl"
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            f"log = Path({str(log)!r})\n"
            "with log.open('a') as out:\n"
            "    out.write(json.dumps({'argv': sys.argv[1:], 'env': {\n"
            "        'MULTIVERSE_CONFIG': os.environ.get('MULTIVERSE_CONFIG'),\n"
            "        'MULTIVERSE_STATE_DIR': os.environ.get('MULTIVERSE_STATE_DIR'),\n"
            "        'MULTIVERSE_READ_ONLY': os.environ.get('MULTIVERSE_READ_ONLY'),\n"
            "        'HERDR_BIN_PATH': os.environ.get('HERDR_BIN_PATH'),\n"
            "    }}) + '\\n')\n"
            "if sys.argv[1:4] == ['tasks', '--read-only', '--for-pane']:\n"
            "    pane = sys.argv[4]\n"
            "    fixtures = {\n"
            "        'w1:p7': ('20261204-critic-aaaaaa', 'sandbox', 'done (unrecorded)'),\n"
            "        'w1:p8': ('20261204-builder-bbbbbb', 'second project', 'done (unrecorded)'),\n"
            "        'w1:p9': ('20261204-scout-cccccc', 'sandbox', 'stalled (stalled)'),\n"
            "        'w1:p10': ('20261204-scout-dddddd', 'sandbox', 'done (recorded)'),\n"
            "        'w1:p11': ('20261204-builder-eeeeee', 'sandbox', 'done (unrecorded)'),\n"
            "    }\n"
            "    if pane not in fixtures:\n"
            "        sys.stderr.write(f'expected one task for pane {pane!r}; found 0\\n')\n"
            "        sys.exit(3)\n"
            "    task_id, project, status = fixtures[pane]\n"
            "    print(f'task: {task_id}')\n"
            "    print(f'project: {project}')\n"
            "    print(f'status: {status}')\n"
            "    sys.exit(0)\n"
            "if sys.argv[1:4] == ['tasks', '--reconcile', '--']:\n"
            "    assert 'MULTIVERSE_READ_ONLY' not in os.environ\n"
            "    print('reconciled ' + sys.argv[4])\n"
            "    sys.exit(int(os.environ.get('FIXTURE_RECONCILE_EXIT', '0')))\n"
            "if sys.argv[1:] == ['status', '--write', '--trigger', 'event']:\n"
            "    assert 'MULTIVERSE_READ_ONLY' not in os.environ\n"
            "    sys.exit(int(os.environ.get('FIXTURE_SNAPSHOT_EXIT', '0')))\n"
            "sys.exit(95)\n"
        )
        self.binary.chmod(0o755)

        def read_calls():
            if not log.exists():
                return []
            return [json.loads(line) for line in log.read_text().splitlines()]

        def clear_calls():
            if log.exists():
                log.unlink()

        def fire(event_name, payload, extra_env=None):
            env = self.env.copy()
            env.pop("HERDR_PLUGIN_CONTEXT_JSON", None)
            env["HERDR_PLUGIN_EVENT"] = event_name
            env["HERDR_PLUGIN_EVENT_JSON"] = json.dumps(payload)
            if extra_env:
                env.update(extra_env)
            return self.run_entry(self._event(event_name), env)

        # 1. Both registered events wake reconcile for an unrecorded task's project.
        for event_name, payload, expected_pane, expected_project in (
            (
                "pane.agent_status_changed",
                {
                    "event": "pane.agent_status_changed",
                    "data": {"pane_id": "w1:p7", "agent_status": "idle"},
                },
                "w1:p7",
                "sandbox",
            ),
            (
                "pane.exited",
                {"event": "pane.exited", "data": {"pane_id": "w1:p8"}},
                "w1:p8",
                "second project",
            ),
        ):
            with self.subTest(event=event_name):
                clear_calls()
                result = fire(event_name, payload)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = read_calls()
                self.assertEqual(
                    [c["argv"] for c in calls],
                    [
                        ["tasks", "--read-only", "--for-pane", expected_pane],
                        ["tasks", "--reconcile", "--", expected_project],
                        ["status", "--write", "--trigger", "event"],
                    ],
                )
                self.assertEqual(calls[0]["env"]["MULTIVERSE_READ_ONLY"], "1")
                self.assertIsNone(calls[1]["env"]["MULTIVERSE_READ_ONLY"])
                self.assertIsNone(calls[2]["env"]["MULTIVERSE_READ_ONLY"])
                for call in calls:
                    self.assertEqual(
                        call["env"]["MULTIVERSE_CONFIG"], str(self.config / "config.toml")
                    )
                    self.assertEqual(call["env"]["MULTIVERSE_STATE_DIR"], str(self.state))
                    self.assertEqual(call["env"]["HERDR_BIN_PATH"], self.env["HERDR_BIN_PATH"])

        # 2. Status-file gate: Herdr `done` label or pane exit without an
        #    unrecorded status file must never trigger reconcile.
        for event_name, payload in (
            (
                "pane.agent_status_changed",
                {"event": "pane.agent_status_changed", "data": {"pane_id": "w1:p9", "agent_status": "done"}},
            ),
            ("pane.exited", {"event": "pane.exited", "data": {"pane_id": "w1:p9"}}),
            (
                "pane.agent_status_changed",
                {"event": "pane.agent_status_changed", "data": {"pane_id": "w1:p10", "agent_status": "done"}},
            ),
            ("pane.exited", {"event": "pane.exited", "data": {"pane_id": "w99:p99"}}),
        ):
            with self.subTest(gated=event_name, pane=payload["data"]["pane_id"]):
                clear_calls()
                result = fire(event_name, payload)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = read_calls()
                self.assertEqual(len(calls), 1)
                self.assertEqual(calls[0]["argv"][:3], ["tasks", "--read-only", "--for-pane"])

        # 3. Cheap short-circuits: `working` status change and unsafe pane_id
        #    never even spawn the binary.
        for event_name, payload in (
            (
                "pane.agent_status_changed",
                {"event": "pane.agent_status_changed", "data": {"pane_id": "w1:p7", "agent_status": "working"}},
            ),
            (
                "pane.exited",
                {"event": "pane.exited", "data": {"pane_id": "$(touch surprise)"}},
            ),
        ):
            with self.subTest(short_circuit=payload["data"]):
                clear_calls()
                result = fire(event_name, payload)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(read_calls(), [])

        # 4. Debounce suppresses rapid repeat reconciles for the same task,
        #    while setting MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS=0 allows immediate re-run.
        clear_calls()
        r1 = fire(
            "pane.agent_status_changed",
            {"event": "pane.agent_status_changed", "data": {"pane_id": "w1:p11", "agent_status": "idle"}},
        )
        r2 = fire("pane.exited", {"event": "pane.exited", "data": {"pane_id": "w1:p11"}})
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertEqual(r2.returncode, 0, r2.stderr)
        reconcile_calls = [c["argv"] for c in read_calls() if "--reconcile" in c["argv"]]
        self.assertEqual(reconcile_calls, [["tasks", "--reconcile", "--", "sandbox"]])
        self.assertEqual(
            [c["argv"] for c in read_calls() if "--write" in c["argv"]],
            [["status", "--write", "--trigger", "event"]],
        )

        clear_calls()
        r3 = fire(
            "pane.exited",
            {"event": "pane.exited", "data": {"pane_id": "w1:p11"}},
            extra_env={"MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS": "0"},
        )
        self.assertEqual(r3.returncode, 0, r3.stderr)
        self.assertEqual(
            [c["argv"] for c in read_calls() if "--reconcile" in c["argv"]],
            [["tasks", "--reconcile", "--", "sandbox"]],
        )

        # A failed reconcile still refreshes the snapshot and keeps its exit
        # status; a snapshot failure is visible when reconciliation succeeded.
        for reconcile_exit, snapshot_exit, expected in ((3, 0, 3), (3, 1, 3), (0, 1, 1)):
            with self.subTest(reconcile_exit=reconcile_exit, snapshot_exit=snapshot_exit):
                clear_calls()
                result = fire(
                    "pane.exited", {"pane_id": "w1:p11"},
                    extra_env={
                        "MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS": "0",
                        "FIXTURE_RECONCILE_EXIT": str(reconcile_exit),
                        "FIXTURE_SNAPSHOT_EXIT": str(snapshot_exit),
                    },
                )
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertEqual(read_calls()[-1]["argv"], ["status", "--write", "--trigger", "event"])

        # 4b. Fallback selectors: HERDR_PANE_ID and HERDR_PLUGIN_CONTEXT_JSON
        #     work when HERDR_PLUGIN_EVENT_JSON has no pane_id.
        for label, extra in (
            ("HERDR_PANE_ID", {"HERDR_PANE_ID": "w1:p7", "MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS": "0"}),
            (
                "HERDR_PLUGIN_CONTEXT_JSON",
                {
                    "HERDR_PLUGIN_CONTEXT_JSON": json.dumps({"pane_id": "w1:p8"}),
                    "MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS": "0",
                },
            ),
        ):
            with self.subTest(fallback=label):
                clear_calls()
                result = fire("pane.exited", {}, extra_env=extra)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    len([c for c in read_calls() if "--reconcile" in c["argv"]]),
                    1,
                )

        # 4c. The debounce stamp is serialized by a per-task lock file. A
        #     lock held by a live process suppresses the wake (and is left
        #     alone); a lock whose pid is gone is stale and is replaced; and
        #     concurrent events for one task reconcile exactly once. With a
        #     60s window every later lock holder sees the first holder's
        #     stamp, so "exactly one" holds for any interleaving.
        stamp_dir = self.state / "reconcile-event"
        stamp = stamp_dir / "task-20261204-critic-aaaaaa.stamp"
        lock = stamp_dir / "task-20261204-critic-aaaaaa.stamp.lock"
        slow = {"MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS": "60"}
        status_idle = {
            "event": "pane.agent_status_changed",
            "data": {"pane_id": "w1:p7", "agent_status": "idle"},
        }

        def reset_stamp():
            stamp.unlink(missing_ok=True)
            lock.unlink(missing_ok=True)
            clear_calls()

        reset_stamp()
        stamp_dir.mkdir(exist_ok=True)
        lock.write_text(f"{os.getpid()}\n")
        result = fire("pane.agent_status_changed", status_idle, extra_env=slow)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([c for c in read_calls() if "--reconcile" in c["argv"]], [])
        self.assertEqual(lock.read_text(), f"{os.getpid()}\n")
        self.assertFalse(stamp.exists())

        reset_stamp()
        dead = subprocess.Popen(["/bin/sh", "-c", "exit 0"], stdin=subprocess.DEVNULL)
        self.addCleanup(self.stop_child, dead)
        dead.wait(timeout=30)
        lock.write_text(f"{dead.pid}\n")
        result = fire("pane.agent_status_changed", status_idle, extra_env=slow)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            [c["argv"] for c in read_calls() if "--reconcile" in c["argv"]],
            [["tasks", "--reconcile", "--", "sandbox"]],
        )
        self.assertFalse(lock.exists())
        self.assertTrue(stamp.exists())

        # A lock minutes old belongs to a reused pid, even a live one. A
        # takeover already in progress is left to finish.
        takeover = stamp_dir / (lock.name + ".takeover")
        for in_progress in (False, True):
            with self.subTest(old_lock_takeover_in_progress=in_progress):
                reset_stamp()
                lock.write_text(f"{os.getpid()}\n")
                old = time.time() - 600
                os.utime(lock, (old, old))
                if in_progress:
                    takeover.write_text(f"{os.getpid()}\n")
                result = fire("pane.agent_status_changed", status_idle, extra_env=slow)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    [c["argv"] for c in read_calls() if "--reconcile" in c["argv"]],
                    [] if in_progress else [["tasks", "--reconcile", "--", "sandbox"]],
                )
                self.assertEqual(lock.exists(), in_progress)
                self.assertEqual(takeover.exists(), in_progress)
        takeover.unlink()

        # A takeover left by a killed event never blocks the task: the next
        # event replaces the lock and clears the leftovers, however many
        # events were killed. One without a pid is stale only once it is old.
        next_takeover = stamp_dir / (takeover.name + ".next")
        dead_pid, live_pid = f"{dead.pid}\n", f"{os.getpid()}\n"
        for label, lock_pid, leftovers, recovers in (
            ("dead", dead_pid, ((takeover, dead_pid, 0),), True),
            (
                "two dead",
                dead_pid,
                ((takeover, dead_pid, 0), (next_takeover, dead_pid, 0)),
                True,
            ),
            ("reused pid", dead_pid, ((takeover, live_pid, 600),), True),
            ("old without pid", dead_pid, ((takeover, "", 600),), True),
            ("lock already gone", None, ((takeover, dead_pid, 0),), True),
            ("recent without pid", dead_pid, ((takeover, "", 0),), False),
            (
                "dead, then live",
                dead_pid,
                ((takeover, dead_pid, 0), (next_takeover, live_pid, 0)),
                False,
            ),
        ):
            with self.subTest(leftover_takeover=label):
                reset_stamp()
                if lock_pid is not None:
                    lock.write_text(lock_pid)
                for path, pid, age in leftovers:
                    path.write_text(pid)
                    os.utime(path, (time.time() - age, time.time() - age))
                result = fire("pane.agent_status_changed", status_idle, extra_env=slow)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    [c["argv"] for c in read_calls() if "--reconcile" in c["argv"]],
                    [["tasks", "--reconcile", "--", "sandbox"]] if recovers else [],
                )
                self.assertEqual(
                    sorted(p.name for p in stamp_dir.glob("*.lock*")),
                    []
                    if recovers
                    else sorted(p.name for p in (lock, *(entry[0] for entry in leftovers))),
                )
            for path in (takeover, next_takeover):
                path.unlink(missing_ok=True)

        # Writing a stamp removes other tasks' day-old ones, not recent ones.
        reset_stamp()
        expired = stamp_dir / "task-20261201-scout-ffffff.stamp"
        recent = stamp_dir / "task-20261203-scout-ffffff.stamp"
        for path, age in ((expired, 3 * 86400), (recent, 3600)):
            path.write_text("1\n")
            os.utime(path, (time.time() - age, time.time() - age))
        result = fire("pane.agent_status_changed", status_idle, extra_env=slow)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(expired.exists())
        self.assertTrue(recent.exists())
        self.assertTrue(stamp.exists())

        # Concurrent events, with no lock, with one dead holder they all see,
        # and with a dead takeover as well.
        for stale_lock, stale_takeover in ((False, False), (True, False), (True, True)):
            with self.subTest(
                race_with_stale_lock=stale_lock, stale_takeover=stale_takeover
            ):
                reset_stamp()
                if stale_lock:
                    lock.write_text(f"{dead.pid}\n")
                if stale_takeover:
                    takeover.write_text(f"{dead.pid}\n")
                procs = []
                for i in range(6):
                    env = self.env.copy()
                    env.pop("HERDR_PLUGIN_CONTEXT_JSON", None)
                    event_name = "pane.exited" if i % 2 else "pane.agent_status_changed"
                    payload = (
                        {"event": "pane.exited", "data": {"pane_id": "w1:p7"}}
                        if i % 2
                        else status_idle
                    )
                    env["HERDR_PLUGIN_EVENT"] = event_name
                    env["HERDR_PLUGIN_EVENT_JSON"] = json.dumps(payload)
                    env.update(slow)
                    proc = subprocess.Popen(
                        self._event(event_name)["command"], cwd=self.root, env=env,
                        text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL,
                    )
                    procs.append(proc)
                    self.addCleanup(self.stop_child, proc)
                for proc in procs:
                    _, err = proc.communicate(timeout=60)
                    self.assertEqual(proc.returncode, 0, err)
                self.assertEqual(
                    [c["argv"] for c in read_calls() if "--reconcile" in c["argv"]],
                    [["tasks", "--reconcile", "--", "sandbox"]],
                )
                self.assertEqual(
                    len([c for c in read_calls() if "--write" in c["argv"]]), 1
                )
                self.assertFalse(lock.exists())
                self.assertEqual(sorted(p.name for p in stamp_dir.glob("*.lock*")), [])

        # 5. Missing config/binary is a quiet no-op (never bootstraps);
        #    invalid plugin dir env exits 3; script never passes --yes.
        self.assertNotIn("--yes", (REPO / "scripts/reconcile-event.sh").read_text())
        for key in ("HERDR_PLUGIN_CONFIG_DIR", "HERDR_PLUGIN_STATE_DIR"):
            env = self.env.copy()
            env[key] = "relative/path"
            result = self.run_entry(self._event("pane.exited"), env)
            self.assertEqual(result.returncode, 3, result.stderr)
        (self.config / "config.toml").unlink()
        self.binary.unlink()
        result = fire("pane.exited", {"pane_id": "w1:p7"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("unexpected bootstrap", result.stderr)

    # Rehearsal scripts. Each run here is refused before it creates
    # anything, or runs only against fakes inside this test's own temp dir.

    def _rehearsal_env(self):
        tmp = Path(self.temp.name) / "rehearsal-tmp"
        tmp.mkdir(exist_ok=True)
        env = self.env.copy()
        env["TMPDIR"] = str(tmp)
        return env, tmp

    def _write_script(self, path, body):
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o755)
        return path

    def test_live_smoke_fails_closed_without_opt_in_or_under_test_guard(self):
        script = REPO / "scripts/rehearsal/live_smoke.sh"
        trap_dir = Path(self.temp.name) / "live-trap"
        trap_dir.mkdir()
        trap_log = Path(self.temp.name) / "live-trap.log"
        for name in ("herdr", "claude", "git"):
            self._write_script(
                trap_dir / name,
                f"printf '%s %s\\n' {name} \"$*\" >> {shlex.quote(str(trap_log))}\nexit 96\n",
            )
        bin_log = Path(self.temp.name) / "live-bin.log"
        fake_bin = self._write_script(
            Path(self.temp.name) / "live-multiverse",
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(bin_log))}\nexit 0\n",
        )
        base, tmp = self._rehearsal_env()
        base["PATH"] = str(trap_dir) + os.pathsep + base["PATH"]
        base.pop("HERDR_BIN_PATH")
        base.pop("MV_TEST_FORBID_REAL_HERDR")
        confirmed = ["--confirm-real-herdr", "--bin", str(fake_bin)]
        for label, extra, args, needle in (
            (
                "test guard beats both opt-ins",
                {"MV_TEST_FORBID_REAL_HERDR": "1", "MV_LIVE_SMOKE": "1"},
                confirmed,
                "MV_TEST_FORBID_REAL_HERDR",
            ),
            ("no MV_LIVE_SMOKE", {}, confirmed, "MV_LIVE_SMOKE=1"),
            ("MV_LIVE_SMOKE=0", {"MV_LIVE_SMOKE": "0"}, confirmed, "MV_LIVE_SMOKE=1"),
            (
                "no confirmation flag",
                {"MV_LIVE_SMOKE": "1"},
                ["--bin", str(fake_bin)],
                "--confirm-real-herdr",
            ),
        ):
            with self.subTest(case=label):
                env = base.copy()
                env.update(extra)
                result = subprocess.run(
                    [str(script), *args], cwd=self.temp.name, env=env,
                    text=True, capture_output=True, check=False, stdin=subprocess.DEVNULL, timeout=30,
                )
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("refusing to run", result.stderr)
                self.assertIn(needle, result.stderr)
                self.assertFalse(
                    trap_log.exists(), trap_log.read_text() if trap_log.exists() else ""
                )
                self.assertFalse(bin_log.exists())
                self.assertEqual(list(tmp.iterdir()), [])

    def test_install_rehearsal_runs_previous_and_current_manifest_commands(self):
        self._install_dashboard_herdr([])
        repo = Path(self.temp.name) / "rehearsal-source"
        scripts = repo / "scripts"
        (scripts / "tests").mkdir(parents=True)
        for path in (self.root / "scripts").glob("*.sh"):
            shutil.copy2(path, scripts)
        shutil.copy2(REPO / "scripts/tests/plugin_standin.py", scripts / "tests")
        self._write_script(
            scripts / "bootstrap-plugin.sh",
            'mkdir -p bin\n'
            'cp scripts/tests/plugin_standin.py bin/multiverse\n'
            'cp scripts/tests/rehearsal-cli.py bin/fixture-cli\n'
            'chmod +x bin/multiverse bin/fixture-cli\n',
        )
        fixture = scripts / "tests/rehearsal-cli.py"
        fixture.write_text(
            "#!/usr/bin/env python3\nimport pathlib, sys, tomllib\n"
            "root = pathlib.Path(__file__).resolve().parent.parent\n"
            "if sys.argv[1:] == ['--version']:\n"
            "    print('multiverse ' + tomllib.loads((root / 'herdr-plugin.toml').read_text())['version'])\n"
            "elif sys.argv[1:2] == ['projects']: print('rehearsal')\n"
            "elif sys.argv[1:2] in (['doctor'], ['start'], ['import-python']): sys.exit(1)\n"
        )
        fixture.chmod(0o755)
        current = (REPO / "herdr-plugin.toml").read_text()
        previous = current
        routes = {
            '["bin/multiverse", "plugin", "action"': '["scripts/plugin-action.sh"',
            '["bin/multiverse", "plugin", "inspect-task"]': '["scripts/inspect-task.sh"]',
            '["bin/multiverse", "plugin", "reclaim-preview"]': '["scripts/reclaim-preview.sh"]',
            '["bin/multiverse", "plugin", "event"]': '["scripts/reconcile-event.sh"]',
        }
        for pane in ("dashboard", "pickers"):
            routes[f'["bin/multiverse", "plugin", "open", "{pane}"]'] = f'["scripts/open-{pane}.sh"]'
            routes[f'["bin/multiverse", "plugin", "pane", "{pane}"]'] = f'["scripts/{pane}-pane.sh"]'
        for new, old in routes.items():
            previous = previous.replace(new, old)
        manifest = repo / "herdr-plugin.toml"
        manifest.write_text(previous)
        env, _ = self._rehearsal_env()
        def git(*words):
            subprocess.run(
                ["git", "-C", str(repo), "-c", "user.name=fixture",
                 "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false", *words],
                env=env, text=True, capture_output=True, check=True, timeout=30,
            )
        git("init", "-q")
        git("add", ".")
        git("commit", "-qm", "previous fixture")
        git("tag", "v0.1.89")
        manifest.write_text(current)
        git("add", "herdr-plugin.toml")
        git("commit", "-qm", "current fixture")
        result = subprocess.run(
            [str(REPO / "scripts/rehearsal/simulate-plugin-install.sh"),
             str(repo), env["HERDR_BIN_PATH"]],
            cwd=self.root, env=env, text=True, capture_output=True,
            check=False, stdin=subprocess.DEVNULL, timeout=120,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("install: v0.1.89", result.stdout)
        self.assertIn("update: HEAD", result.stdout)
        self.assertIn("['scripts/plugin-action.sh', 'doctor']", result.stdout)
        self.assertIn("['bin/multiverse', 'plugin', 'action', 'doctor']", result.stdout)
        self.assertIn("previous events still run", result.stdout)

    def test_rehearsal_fake_herdr_must_resolve_inside_checkout_under_test_guard(self):
        outside_dir = tempfile.TemporaryDirectory(prefix="mv-outside-herdr-")
        self.addCleanup(outside_dir.cleanup)
        outside = self._write_script(
            Path(outside_dir.name) / "herdr", "echo outside-herdr-ran >&2\nexit 96\n"
        )
        linked = Path(self.temp.name) / "linked-herdr"
        linked.symlink_to(outside)
        not_checkout = Path(self.temp.name) / "not-a-checkout"
        not_checkout.mkdir()
        (not_checkout / "herdr-plugin.toml").write_text("# fixture\n")
        config_dir = Path(self.temp.name) / "fleet-config"
        config_dir.mkdir()
        (config_dir / "config.toml").write_text("# fixture\n")
        fake_rust = self._write_script(
            Path(self.temp.name) / "rehearsal-multiverse", "echo rust-ran >&2\nexit 95\n"
        )
        missing_python_repo = Path(self.temp.name) / "no-python-reference"
        env, tmp = self._rehearsal_env()
        # Keep git from finding this checkout above the fixture: a guard
        # regression must stop at `git archive`, never build a plugin root.
        env["GIT_CEILING_DIRECTORIES"] = self.temp.name
        rehearsal = REPO / "scripts/rehearsal"
        for fake in (outside, linked):
            for name, args in (
                ("simulate-plugin-install.sh", [not_checkout, fake]),
                ("cutover.sh", [config_dir, fake_rust, fake]),
                (
                    "read_parity.sh",
                    [self.temp.name, config_dir, missing_python_repo, fake_rust, fake],
                ),
                (
                    "write_parity.sh",
                    [self.temp.name, config_dir, missing_python_repo, fake_rust, fake],
                ),
            ):
                with self.subTest(script=name, fake=fake.name):
                    result = subprocess.run(
                        [str(rehearsal / name), *map(str, args)], cwd=self.temp.name,
                        env=env, text=True, capture_output=True, check=False, stdin=subprocess.DEVNULL, timeout=30,
                    )
                    self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                    self.assertIn("refusing fake-herdr binary", result.stderr)
                    self.assertNotIn("outside-herdr-ran", result.stderr)
                    self.assertNotIn("rust-ran", result.stderr)
                    self.assertEqual(list(tmp.iterdir()), [])

    def test_cutover_rehearsal_keeps_project_path_with_spaces_whole(self):
        if shutil.which("rsync") is None:
            self.skipTest("rsync is not available")
        base = Path(self.temp.name)
        spaced = base / "project with spaces"
        plain = base / "plain"
        for project in (spaced, plain):
            (project / ".multiverse").mkdir(parents=True)
            (project / ".multiverse/routing.log").write_text("")
        config_dir = base / "fleet-config"
        config_dir.mkdir()
        (config_dir / "config.toml").write_text(
            f"[projects.spaced]\npath = {json.dumps(str(spaced))}\n\n"
            f"[projects.plain]\npath = {json.dumps(str(plain))}\n"
        )
        log = base / "rehearsal-calls.log"
        # Fake multiverse: `start <key>` makes one Herdr call through the
        # rehearsal's logging wrapper and reports whether the copied config
        # maps <key> to its sandbox copy (only true when the project was
        # copied whole).
        fake_rust = self._write_script(
            base / "rehearsal-multiverse",
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(log))}\n"
            'if [ "${1:-}" = start ]; then\n'
            '    "$HERDR_BIN_PATH" pane list >/dev/null\n'
            '    if grep -qF "\\"${HOME%/home}/projects/$2\\"" '
            '"$HOME/.config/multiverse/config.toml"; then\n'
            '        echo "mapped: $2"\n'
            "    fi\n"
            '    echo "  handoff: fake $2"\n'
            "fi\n"
            "exit 0\n",
        )
        # Inside this checkout, so the test guard in self.env accepts it.
        fake_herdr = self._write_script(base / "rehearsal-fake-herdr", "echo '{}'\n")
        env, tmp = self._rehearsal_env()
        result = subprocess.run(
            [
                str(REPO / "scripts/rehearsal/cutover.sh"),
                str(config_dir), str(fake_rust), str(fake_herdr),
            ],
            cwd=base, env=env, text=True, capture_output=True, check=False, stdin=subprocess.DEVNULL, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("WARNING", result.stderr)
        self.assertIn("mapped: spaced", result.stdout)
        self.assertIn("mapped: plain", result.stdout)
        self.assertIn("PASS: spaced: 1 Herdr call(s) recorded in the transcript", result.stdout)
        self.assertIn("overall: PASS", result.stdout)
        calls = log.read_text().splitlines()
        self.assertIn("start spaced", calls)
        self.assertIn("start plain", calls)
        self.assertEqual(list(tmp.iterdir()), [])

    def test_reconcile_events_with_real_cli_and_isolated_herdr(self):
        cli = self._require_multiverse_bin("check real event reconcile")
        project = Path(self.temp.name) / "project"
        history = project / ".multiverse"
        history.mkdir(parents=True)
        (self.config / "config.toml").write_text(
            f"[projects.sandbox]\npath = {json.dumps(str(project))}\n"
        )
        ambient = Path(self.temp.name) / "ambient"
        ambient.mkdir()
        self.env["MULTIVERSE_STATE_DIR"] = str(ambient)
        self.env["MULTIVERSE_CONFIG"] = str(ambient / "config.toml")
        snapshot = self.state / "status/status.json"

        def assert_snapshot():
            self.assertTrue(snapshot.is_file(), "event must refresh plugin-state snapshot")
            doc = json.loads(snapshot.read_text())
            self.assertEqual(doc["producer"]["trigger"], "event")
            self.assertEqual(doc["kind"], "multiverse.status")
            self.assertEqual(snapshot.stat().st_mode & 0o777, 0o600)
            # The reconcile writes project history; its status writer must not
            # write to config, ambient state, HOME, cwd, or project history.
            self.assertEqual(list(ambient.iterdir()), [])
            self.assertEqual(list(self.config.iterdir()), [self.config / "config.toml"])
            self.assertEqual(
                list(Path(self.temp.name).rglob("status.json")), [snapshot]
            )

        task_status_evt = "20261204-critic-111111"
        task_no_status = "20261204-critic-333333"
        lines = []
        for task_id, pane, name, write_status in (
            (task_status_evt, "w1:p7", "mv-critic-one", True),
            (task_no_status, "w1:p9", "mv-critic-three", False),
        ):
            lines.extend([
                f"2026-12-04T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=critic\tagent={name}",
                f"2026-12-04T00:01:00Z\tevent=started\ttask={task_id}\tpane={pane}",
            ])
            task_dir = history / "tasks" / task_id
            task_dir.mkdir(parents=True)
            if write_status:
                (task_dir / "result.md").write_text("# Result\nAll good.\n")
                (task_dir / "status").write_text("done\n")
        routing_log = history / "routing.log"
        routing_log.write_text("\n".join(lines) + "\n")

        self.binary.write_text(
            "#!/usr/bin/env python3\nimport os, sys\n"
            f"os.execv({str(cli)!r}, [{str(cli)!r}] + sys.argv[1:])\n"
        )
        self.binary.chmod(0o755)
        fake = Path(self.env["HERDR_BIN_PATH"])
        fake.write_text(
            "#!/usr/bin/env python3\nimport json, sys\n"
            f"agents = [{{'agent': 'codex', 'agent_status': 'idle', 'name': 'mv-critic-one', 'pane_id': 'w1:p7', 'cwd': {str(project)!r}}},"
            f"{{'agent': 'codex', 'agent_status': 'done', 'name': 'mv-critic-three', 'pane_id': 'w1:p9', 'cwd': {str(project)!r}}}]\n"
            "if sys.argv[1:] == ['agent', 'list']: print(json.dumps({'result': {'agents': agents}}))\n"
            "elif sys.argv[1:3] == ['pane', 'get']: print(json.dumps({'result': {'pane': {'pane_id': sys.argv[3], 'label': 'other'}}}))\n"
            "elif sys.argv[1:3] == ['pane', 'close']: print(json.dumps({'result': {'closed': True}}))\n"
            "else: sys.exit(98)\n"
        )
        fake.chmod(0o755)

        def fire(event_name, payload):
            env = self.env.copy()
            env.pop("HERDR_PLUGIN_CONTEXT_JSON", None)
            env["HERDR_PLUGIN_EVENT"] = event_name
            env["HERDR_PLUGIN_EVENT_JSON"] = json.dumps(payload)
            return self.run_entry(self._event(event_name), env)

        # Task with no status file must NOT be reconciled even when Herdr reports done or pane exits.
        r_no_status = fire(
            "pane.agent_status_changed",
            {"event": "pane.agent_status_changed", "data": {"pane_id": "w1:p9", "agent_status": "done"}},
        )
        self.assertEqual(r_no_status.returncode, 0, r_no_status.stderr)
        r_no_status_exit = fire("pane.exited", {"event": "pane.exited", "data": {"pane_id": "w1:p9"}})
        self.assertEqual(r_no_status_exit.returncode, 0, r_no_status_exit.stderr)
        self.assertNotIn("event=result", routing_log.read_text())
        self.assertFalse(snapshot.exists())

        # Firing pane.agent_status_changed reconciles task_status_evt (and any other ready task in project).
        r_status = fire(
            "pane.agent_status_changed",
            {"event": "pane.agent_status_changed", "data": {"pane_id": "w1:p7", "agent_status": "idle"}},
        )
        self.assertEqual(r_status.returncode, 0, r_status.stderr)
        log_text = routing_log.read_text()
        self.assertIn(f"event=result\ttask={task_status_evt}\tstatus=done\tstate=reconciled", log_text)
        self.assertNotIn(f"event=result\ttask={task_no_status}", log_text)
        assert_snapshot()
        snapshot.write_text("stale snapshot sentinel\n")

        # Add a fresh unrecorded task and prove pane.exited reconciles it too.
        task_exit_only = "20261204-critic-444444"
        with routing_log.open("a") as out:
            out.write(
                f"2026-12-04T00:05:00Z\tevent=dispatch\ttask={task_exit_only}\trole=critic\tagent=mv-critic-four\n"
                f"2026-12-04T00:06:00Z\tevent=started\ttask={task_exit_only}\tpane=w1:p12\n"
            )
        tdir = history / "tasks" / task_exit_only
        tdir.mkdir(parents=True)
        (tdir / "result.md").write_text("# Result\nDone on exit.\n")
        (tdir / "status").write_text("done\n")
        r_exit = fire("pane.exited", {"event": "pane.exited", "data": {"pane_id": "w1:p12"}})
        self.assertEqual(r_exit.returncode, 0, r_exit.stderr)
        log_text = routing_log.read_text()
        self.assertIn(f"event=result\ttask={task_exit_only}\tstatus=done\tstate=reconciled", log_text)
        self.assertNotIn(f"event=result\ttask={task_no_status}", log_text)
        assert_snapshot()

    def test_hub_start_board_tab_defaults_watch_opt_in_and_stale_reopen(self):
        cli = self._require_multiverse_bin("check hub start board tab")
        state_file = Path(self.temp.name) / "fake-herdr-hub-state.json"
        calls_file = Path(self.temp.name) / "fake-herdr-hub-calls.jsonl"
        state_file.write_text(json.dumps({
            "workspaces": [], "tabs": [], "panes": [], "next_id": 1,
        }))
        fake = Path(self.temp.name) / "fake-herdr-hub"
        fake.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            f"state_path = Path({str(state_file)!r})\n"
            f"calls_path = Path({str(calls_file)!r})\n"
            "argv = sys.argv[1:]\n"
            "with calls_path.open('a') as out: out.write(json.dumps(argv) + '\\n')\n"
            "state = json.loads(state_path.read_text())\n"
            "def save(): state_path.write_text(json.dumps(state))\n"
            "def opt(name):\n"
            "    if name in argv: return argv[argv.index(name) + 1]\n"
            "    return None\n"
            "if argv[:2] == ['workspace', 'list']:\n"
            "    print(json.dumps({'result': {'workspaces': state['workspaces']}}))\n"
            "elif argv[:2] == ['pane', 'list']:\n"
            "    ws = opt('--workspace')\n"
            "    panes = [p for p in state['panes'] if ws is None or p.get('workspace_id') == ws]\n"
            "    print(json.dumps({'result': {'panes': panes}}))\n"
            "elif argv[:2] == ['tab', 'list']:\n"
            "    ws = opt('--workspace')\n"
            "    tabs = [t for t in state['tabs'] if ws is None or t.get('workspace_id') == ws]\n"
            "    print(json.dumps({'result': {'tabs': tabs}}))\n"
            "elif argv[:2] == ['workspace', 'create']:\n"
            "    n = state['next_id']; state['next_id'] += 1\n"
            "    ws_id = f'w{n}'; tab_id = f'{ws_id}:t1'; pane_id = f'{ws_id}:p1'\n"
            "    ws = {'workspace_id': ws_id, 'label': opt('--label')}\n"
            "    tab = {'tab_id': tab_id, 'workspace_id': ws_id, 'label': '1', 'pane_count': 1}\n"
            "    pane = {'pane_id': pane_id, 'tab_id': tab_id, 'workspace_id': ws_id, 'foreground_cwd': opt('--cwd')}\n"
            "    state['workspaces'].append(ws); state['tabs'].append(tab); state['panes'].append(pane); save()\n"
            "    print(json.dumps({'result': {'workspace': ws, 'root_pane': pane}}))\n"
            "elif argv[:2] == ['tab', 'create']:\n"
            "    n = state['next_id']; state['next_id'] += 1\n"
            "    ws_id = opt('--workspace'); tab_id = f'{ws_id}:t{n}'; pane_id = f'{ws_id}:p{n}'\n"
            "    tab = {'tab_id': tab_id, 'workspace_id': ws_id, 'label': opt('--label'), 'pane_count': 1}\n"
            "    pane = {'pane_id': pane_id, 'tab_id': tab_id, 'workspace_id': ws_id, 'foreground_cwd': opt('--cwd')}\n"
            "    state['tabs'].append(tab); state['panes'].append(pane); save()\n"
            "    print(json.dumps({'result': {'tab': tab, 'root_pane': pane}}))\n"
            "elif argv[:2] == ['pane', 'rename']:\n"
            "    rest = [a for a in argv[2:] if a != '--']\n"
            "    for p in state['panes']:\n"
            "        if p['pane_id'] == rest[0]: p['label'] = rest[1]\n"
            "    save(); print(json.dumps({'result': {}}))\n"
            "elif argv[:2] == ['pane', 'run']:\n"
            "    print(json.dumps({'result': {}}))\n"
            "else:\n"
            "    sys.stderr.write(f'unexpected herdr argv: {argv}\\n'); sys.exit(98)\n"
        )
        fake.chmod(0o755)
        self.binary.write_text(
            "#!/usr/bin/env python3\nimport os, sys\n"
            f"os.execv({str(cli)!r}, [{str(cli)!r}] + sys.argv[1:])\n"
        )
        self.binary.chmod(0o755)

        config_path = self.config / "config.toml"
        config_path.write_text("[projects.multiverse]\nshort = \"mv\"\n")

        def run_cli(*args):
            env = self.env.copy()
            env["HERDR_BIN_PATH"] = str(fake)
            env["MULTIVERSE_ALLOW_TEMP_PROJECTS"] = "1"
            env["MULTIVERSE_CONFIG"] = str(config_path)
            env["MULTIVERSE_STATE_DIR"] = str(self.state)
            env.pop("MULTIVERSE_READ_ONLY", None)
            return subprocess.run(
                [str(cli), *args],
                cwd=self.temp.name,
                env=env,
                text=True,
                capture_output=True,
                check=False, stdin=subprocess.DEVNULL, timeout=30,
            )

        def read_calls():
            if not calls_file.exists():
                return []
            return [json.loads(line) for line in calls_file.read_text().splitlines()]

        # 1. Default hub start creates a 'board' tab & 'board' pane running board once (no --watch).
        r1 = run_cli("start", "multiverse")
        self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
        self.assertIn("board tab running", r1.stdout)
        calls1 = read_calls()
        self.assertTrue(all(c[:2] != ["plugin", "pane"] for c in calls1), calls1)
        tab_creates = [c for c in calls1 if c[:2] == ["tab", "create"]]
        self.assertEqual(len(tab_creates), 1, calls1)
        self.assertIn("board", tab_creates[0])
        pane_renames = [c for c in calls1 if c[:2] == ["pane", "rename"]]
        self.assertEqual(len(pane_renames), 1, calls1)
        self.assertEqual(pane_renames[0][-1], "board")
        pane_runs = [c for c in calls1 if c[:2] == ["pane", "run"]]
        self.assertEqual(len(pane_runs), 1, calls1)
        self.assertIn("board --all --read-only", pane_runs[0][-1])
        self.assertNotIn("--watch", pane_runs[0][-1])
        state = json.loads(state_file.read_text())
        board_panes = [p for p in state["panes"] if p.get("label") == "board"]
        self.assertEqual(len(board_panes), 1, state)

        # 2. Second start with live board pane leaves it alone.
        calls_file.unlink()
        r2 = run_cli("start", "multiverse")
        self.assertEqual(r2.returncode, 0, r2.stdout + r2.stderr)
        self.assertIn("board tab already open", r2.stdout)
        self.assertEqual([c for c in read_calls() if c[:2] == ["tab", "create"]], [])

        # 3. Stale record (pane gone, tab record still present) -> start --dashboard reopens with --watch.
        state = json.loads(state_file.read_text())
        state["panes"] = [p for p in state["panes"] if p.get("label") != "board"]
        state_file.write_text(json.dumps(state))
        calls_file.unlink()
        r3 = run_cli("start", "multiverse", "--dashboard")
        self.assertEqual(r3.returncode, 0, r3.stdout + r3.stderr)
        self.assertIn("board tab running", r3.stdout)
        calls3 = read_calls()
        pane_runs3 = [c for c in calls3 if c[:2] == ["pane", "run"]]
        self.assertEqual(len(pane_runs3), 1, calls3)
        self.assertIn("board --all --watch --read-only", pane_runs3[0][-1])
        pane_renames3 = [c for c in calls3 if c[:2] == ["pane", "rename"]]
        self.assertEqual(pane_renames3[-1][-1], "board")

        # 4. Config `[board].dashboard_tab = ["multiverse"]` adds --watch without the flag.
        state = json.loads(state_file.read_text())
        state["panes"] = [p for p in state["panes"] if p.get("label") != "board"]
        state_file.write_text(json.dumps(state))
        config_path.write_text(
            '[board]\ndashboard_tab = ["multiverse"]\n\n[projects.multiverse]\nshort = "mv"\n'
        )
        calls_file.unlink()
        r4 = run_cli("start", "multiverse")
        self.assertEqual(r4.returncode, 0, r4.stdout + r4.stderr)
        self.assertIn("board tab running", r4.stdout)
        pane_runs4 = [c for c in read_calls() if c[:2] == ["pane", "run"]]
        self.assertEqual(len(pane_runs4), 1)
        self.assertIn("board --all --watch --read-only", pane_runs4[0][-1])

    def test_one_shot_board_clears_screen_and_fits_real_tty_height(self):
        cli = self._require_multiverse_bin("check real tty board height/clear")
        project = Path(self.temp.name) / "board-proj"
        history = project / ".multiverse"
        history.mkdir(parents=True)
        config_path = self.config / "config.toml"
        config_path.write_text(f"[projects.sandbox]\npath = {json.dumps(str(project))}\n")
        seed_env = self.env.copy()
        seed_env["MULTIVERSE_CONFIG"] = str(config_path)
        seed_env["MULTIVERSE_STATE_DIR"] = str(self.state)
        seed_env.pop("MULTIVERSE_READ_ONLY", None)
        for idx in range(1, 16):
            added = subprocess.run(
                [str(cli), "backlog", "add", f"Backlog card {idx:02d}", "--why", "pty height test"],
                cwd=str(project),
                env=seed_env,
                text=True,
                capture_output=True,
                check=False, stdin=subprocess.DEVNULL, timeout=30,
            )
            self.assertEqual(added.returncode, 0, added.stderr)

        fake = Path(self.temp.name) / "fake-herdr-board"
        fake.write_text(
            "#!/usr/bin/env python3\nimport json, sys\n"
            "if sys.argv[1:] == ['agent', 'list']: print(json.dumps({'result': {'agents': []}}))\n"
            "else: sys.exit(98)\n"
        )
        fake.chmod(0o755)

        def run_in_pty(rows, cols, stale_lines):
            master, slave = pty.openpty()
            try:
                fcntl.ioctl(
                    slave,
                    termios.TIOCSWINSZ,
                    struct.pack("HHHH", rows, cols, 0, 0),
                )
                env = self.env.copy()
                env["HERDR_BIN_PATH"] = str(fake)
                env["MULTIVERSE_CONFIG"] = str(config_path)
                env["MULTIVERSE_STATE_DIR"] = str(self.state)
                env["TERM"] = "xterm-256color"
                env["LINES"] = str(stale_lines)
                env["COLUMNS"] = "180"
                def attach_tty():
                    os.setsid()
                    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

                with subprocess.Popen(
                    [str(cli), "board", "--all", "--read-only", "--no-reconcile", "--no-color"],
                    cwd=str(project),
                    env=env,
                    stdin=slave,
                    stdout=slave,
                    stderr=subprocess.PIPE,
                    preexec_fn=attach_tty,
                    close_fds=True,
                ) as proc:
                    os.close(slave)
                    slave = -1
                    chunks = []
                    deadline = time.monotonic() + 30
                    while time.monotonic() < deadline:
                        ready, _, _ = select.select([master], [], [], 5.0)
                        if not ready:
                            break
                        try:
                            data = os.read(master, 4096)
                        except OSError:
                            break
                        if not data:
                            break
                        chunks.append(data)
                    try:
                        _, stderr = proc.communicate(timeout=10)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.communicate(timeout=5)
                        self.fail("PTY board command timed out after 40s")
                    stderr = stderr.decode("utf-8", "replace")
                    rc = proc.returncode
                    self.assertEqual(rc, 0, stderr)
                    return b"".join(chunks).decode("utf-8", "replace")
            finally:
                if slave >= 0:
                    os.close(slave)
                os.close(master)

        clear_seq = "\x1b[2J\x1b[H"
        small_out = run_in_pty(rows=26, cols=100, stale_lines=99)
        self.assertTrue(
            small_out.startswith(clear_seq),
            f"expected clear sequence at start, got {small_out[:40]!r}",
        )
        small_lines = small_out[len(clear_seq):].replace("\r\n", "\n").splitlines()
        self.assertLessEqual(len(small_lines) + 1, 26, f"overflowed 26 rows: {len(small_lines)}")
        self.assertIn("more", small_out, "26-row window should truncate 15 cards")

        large_out = run_in_pty(rows=54, cols=100, stale_lines=20)
        self.assertTrue(
            large_out.startswith(clear_seq),
            f"expected clear sequence at start, got {large_out[:40]!r}",
        )
        large_lines = large_out[len(clear_seq):].replace("\r\n", "\n").splitlines()
        self.assertLessEqual(len(large_lines) + 1, 54, f"overflowed 54 rows: {len(large_lines)}")
        self.assertGreater(
            len(large_lines),
            len(small_lines),
            f"expected larger window to show more rows ({len(large_lines)} vs {len(small_lines)})",
        )

        # Piped (non-tty) output stays free of the clear sequence.
        env = self.env.copy()
        env["HERDR_BIN_PATH"] = str(fake)
        env["MULTIVERSE_CONFIG"] = str(config_path)
        env["MULTIVERSE_STATE_DIR"] = str(self.state)
        env["TERM"] = "xterm-256color"
        piped = subprocess.run(
            [str(cli), "board", "--all", "--read-only", "--no-reconcile", "--no-color"],
            cwd=str(project),
            env=env,
            text=True,
            capture_output=True,
            check=False, stdin=subprocess.DEVNULL, timeout=30,
        )
        self.assertEqual(piped.returncode, 0, piped.stderr)
        self.assertFalse(piped.stdout.startswith(clear_seq))


class CliResolverTests(unittest.TestCase):
    REAL_CLI_TESTS = (
        "test_task_actions_with_real_reader_and_isolated_herdr",
        "test_reconcile_events_with_real_cli_and_isolated_herdr",
        "test_hub_start_board_tab_defaults_watch_opt_in_and_stale_reopen",
        "test_one_shot_board_clears_screen_and_fits_real_tty_height",
    )

    def _make_executable(self, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/sh\nexit 0\n")
        path.chmod(0o755)
        return path

    def test_resolver_precedence(self):
        with tempfile.TemporaryDirectory(prefix="cli-resolver-") as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            custom_target = root / "custom-target"
            override_abs = self._make_executable(root / "pinned/multiverse")
            override_rel = self._make_executable(repo / "rel-bin/multiverse")
            custom_debug = self._make_executable(custom_target / "debug/multiverse")
            custom_release = self._make_executable(custom_target / "release/multiverse")
            repo_debug = self._make_executable(repo / "target/debug/multiverse")
            repo_release = self._make_executable(repo / "target/release/multiverse")
            repo_bin = self._make_executable(repo / "bin/multiverse")

            # 1. MULTIVERSE_TEST_BIN wins over everything else (absolute and relative).
            found, searched = resolve_multiverse_bin(
                env={
                    "MULTIVERSE_TEST_BIN": str(override_abs),
                    "CARGO_TARGET_DIR": str(custom_target),
                },
                repo=repo,
            )
            self.assertEqual(found, override_abs)
            self.assertEqual(searched, [override_abs])

            found, searched = resolve_multiverse_bin(
                env={
                    "MULTIVERSE_TEST_BIN": "rel-bin/multiverse",
                    "CARGO_TARGET_DIR": str(custom_target),
                },
                repo=repo,
            )
            self.assertEqual(found, override_rel)
            self.assertEqual(searched, [override_rel])

            # Nonexistent MULTIVERSE_TEST_BIN does not silently fall back.
            missing = root / "does-not-exist/multiverse"
            found, searched = resolve_multiverse_bin(
                env={
                    "MULTIVERSE_TEST_BIN": str(missing),
                    "CARGO_TARGET_DIR": str(custom_target),
                },
                repo=repo,
            )
            self.assertIsNone(found)
            self.assertEqual(searched, [missing])

            # 2. CARGO_TARGET_DIR/debug beats CARGO_TARGET_DIR/release, REPO/target, and REPO/bin.
            found, _ = resolve_multiverse_bin(
                env={"CARGO_TARGET_DIR": str(custom_target)},
                repo=repo,
            )
            self.assertEqual(found, custom_debug)

            # Relative CARGO_TARGET_DIR resolves against repo.
            rel_target = self._make_executable(repo / "alt-target/release/multiverse")
            found, _ = resolve_multiverse_bin(
                env={"CARGO_TARGET_DIR": "alt-target"},
                repo=repo,
            )
            self.assertEqual(found, rel_target)

            # 3. CARGO_TARGET_DIR/release beats REPO/target/debug and REPO/bin when debug is absent.
            custom_debug.unlink()
            found, _ = resolve_multiverse_bin(
                env={"CARGO_TARGET_DIR": str(custom_target)},
                repo=repo,
            )
            self.assertEqual(found, custom_release)

            # 4. Empty CARGO_TARGET_DIR falls back to REPO/bin/multiverse (not REPO/target).
            custom_release.unlink()
            found, searched = resolve_multiverse_bin(
                env={"CARGO_TARGET_DIR": str(custom_target)},
                repo=repo,
            )
            self.assertEqual(found, repo_bin)
            self.assertEqual(
                searched,
                [custom_debug, custom_release, repo_bin],
            )

            # 5. Without CARGO_TARGET_DIR: REPO/target/debug -> /release -> REPO/bin/multiverse.
            found, _ = resolve_multiverse_bin(env={}, repo=repo)
            self.assertEqual(found, repo_debug)

            # Non-executable debug file is skipped in favor of executable release binary.
            repo_debug.chmod(0o644)
            found, _ = resolve_multiverse_bin(env={}, repo=repo)
            self.assertEqual(found, repo_release)
            repo_debug.unlink()

            found, _ = resolve_multiverse_bin(env={}, repo=repo)
            self.assertEqual(found, repo_release)

            repo_release.unlink()
            found, _ = resolve_multiverse_bin(env={}, repo=repo)
            self.assertEqual(found, repo_bin)

            repo_bin.unlink()
            found, searched = resolve_multiverse_bin(env={}, repo=repo)
            self.assertIsNone(found)
            self.assertEqual(searched, [repo_debug, repo_release, repo_bin])

    def test_require_mode_fails_with_nonexistent_multiverse_test_bin(self):
        with tempfile.TemporaryDirectory(prefix="cli-require-") as tmp:
            missing = Path(tmp) / "no-such-multiverse"

            def run_real_cli_tests(env_overrides):
                env = os.environ.copy()
                env.pop("CI", None)
                env.pop("MV_TEST_PLUGIN_REQUIRE_CLI", None)
                env.pop("CARGO_TARGET_DIR", None)
                env["MULTIVERSE_TEST_BIN"] = str(missing)
                env.update(env_overrides)
                result = unittest.TestResult()
                with mock.patch.dict(os.environ, env, clear=True):
                    for name in self.REAL_CLI_TESTS:
                        PluginTests(name).run(result)
                return result

            for label, overrides in (
                ("MV_TEST_PLUGIN_REQUIRE_CLI=1", {"MV_TEST_PLUGIN_REQUIRE_CLI": "1"}),
                ("CI=true", {"CI": "true"}),
            ):
                with self.subTest(require=label):
                    result = run_real_cli_tests(overrides)
                    self.assertEqual(result.errors, [], result.errors)
                    self.assertEqual(result.skipped, [], result.skipped)
                    self.assertEqual(len(result.failures), len(self.REAL_CLI_TESTS))
                    for _, trace in result.failures:
                        self.assertIn(str(missing), trace)
                        self.assertIn("MV_TEST_PLUGIN_REQUIRE_CLI=1", trace)

            for label, overrides in (
                ("unset", {}),
                ("CI=false", {"CI": "false", "MV_TEST_PLUGIN_REQUIRE_CLI": "0"}),
            ):
                with self.subTest(optional=label):
                    result = run_real_cli_tests(overrides)
                    self.assertEqual(result.errors, [], result.errors)
                    self.assertEqual(result.failures, [], result.failures)
                    self.assertEqual(len(result.skipped), len(self.REAL_CLI_TESTS))
                    for _, reason in result.skipped:
                        self.assertIn(str(missing), reason)


def load_tests(loader, tests, _pattern):
    # Pass top_level_dir on every discover: Python 3.12 keeps the first
    # call's top-level directory, so a later start dir outside it fails
    # with "Start directory is not importable".
    tests_dir = REPO / "scripts/tests"
    # Keep bootstrap lifecycle regressions in the plugin boundary check.
    tests.addTests(loader.discover(str(tests_dir), pattern="test_bootstrap.py", top_level_dir=str(tests_dir)))
    # Keep signed-release bootstrap regressions (local mirror, gh absent) there too.
    tests.addTests(loader.discover(str(tests_dir), pattern="test_bootstrap_signed.py", top_level_dir=str(tests_dir)))
    # Keep private-name regressions (git-grep ERE validity) in the plugin boundary check.
    tests.addTests(loader.discover(str(tests_dir), pattern="test_private_names.py", top_level_dir=str(tests_dir)))
    # Compare the plugin scripts with `multiverse plugin` on the real CLI.
    tests.addTests(loader.discover(str(tests_dir), pattern="test_plugin_parity.py", top_level_dir=str(tests_dir)))
    # Keep changelog-fragment-collector regressions in the plugin boundary check.
    tests.addTests(
        loader.discover(
            str(REPO / "scripts/release"),
            pattern="test_collect_changelog.py",
            top_level_dir=str(REPO / "scripts/release"),
        )
    )
    # Keep local signed-gate regressions in the required plugin boundary check.
    tests.addTests(
        loader.discover(
            str(REPO / "scripts/ci"),
            pattern="test_gate.py",
            top_level_dir=str(REPO / "scripts/ci"),
        )
    )
    # Keep self-hosted host-role coordinator regressions in the required plugin
    # boundary check (python3 only; fake ssh, no cargo).
    tests.addTests(
        loader.discover(
            str(REPO / "scripts/ci"),
            pattern="test_orchestrate.py",
            top_level_dir=str(REPO / "scripts/ci"),
        )
    )
    # Keep GitHub Actions self-hosted hygiene in the required plugin boundary
    # check (python3 stdlib only; line-based workflow text, no cargo).
    tests.addTests(
        loader.discover(
            str(REPO / "scripts/ci"),
            pattern="test_workflows.py",
            top_level_dir=str(REPO / "scripts/ci"),
        )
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
        "covered by CI's real macOS releases job; run scripts/tests/test_release.py directly"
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
    program = unittest.main(exit=False)
    skipped = len(program.result.skipped)
    if skipped:
        sys.stderr.write(f"SKIP: {skipped} test(s) skipped\n")
    sys.exit(0 if program.result.wasSuccessful() else 1)
