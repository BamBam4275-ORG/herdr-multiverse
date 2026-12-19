#!/usr/bin/env python3
"""RETIRED export-flow regressions, retained for legacy CI and signed gates.

The release flow is now direct-push; see scripts/release/README.md.
Build/conformance/scan commands below are fixtures.
"""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest


SCRIPT = Path(__file__).with_name("export-fresh.sh")


class ExportFixture(unittest.TestCase):
    """Shared fixture: a synthetic source checkout plus fixture `git`,
    `cargo`, `python3`, and `gitleaks` stand-ins on PATH, so export/sync
    behavior can be exercised without a real build, conformance run, or
    scan."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mv-export-test-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.source = self.work / "source checkout's files"
        (self.source / "scripts/release").mkdir(parents=True)
        for name in ("export-fresh.sh", "sync-public.sh", "gitleaks-version.sh"):
            shutil.copy2(SCRIPT.with_name(name), self.source / "scripts/release" / name)
        (self.source / "README.md").write_text("public source\n")
        (self.source / "Cargo.toml").write_text('[workspace.package]\nversion = "0.2.0"\n')
        (self.source / "herdr-plugin.toml").write_text('version = "0.2.0"\n')
        (self.source / ".gitignore").write_text(".multiverse/\nevidence/\nconfig.toml\ntarget/\n")
        check = self.source / "scripts/check-private-names.sh"
        check.write_text(
            '#!/bin/sh\n'
            'printf "private-names %s\\n" "$(pwd)" >> "$CHECK_LOG"\n'
            '[ "${FAIL_CHECK:-}" != private-names ]\n'
        )
        check.chmod(0o755)
        tools = self.work / "tools"
        tools.mkdir()
        for name in ("chmod", "dirname", "find", "mkdir", "mkfifo", "mktemp", "rm", "rsync", "sh", "tar", "tee"):
            (tools / name).symlink_to(shutil.which(name))
        git = tools / "git"
        git.write_text(
            '#!/bin/sh\n'
            'if [ "${FAIL_STATUS:-}" = 1 ] && [ "${3:-}" = status ]; then\n'
            '    echo "fixture status failure" >&2\n    exit 42\nfi\n'
            '"$REAL_GIT" "$@"\nrc=$?\n'
            'if [ "$1" = archive ] && [ "${PAUSE_ARCHIVE:-}" = 1 ]; then\n'
            '    exec "$REAL_PYTHON" -c \'import os, pathlib, time; '
            'print("waiting stdout", flush=True); '
            'pathlib.Path(os.environ["READY_FILE"]).touch(); time.sleep(30)\'\nfi\n'
            'if [ "$1" = archive ] && [ "${FAIL_ARCHIVE:-}" = 1 ] && [ "$rc" -eq 0 ]; then\n'
            '    exit 41\nfi\nexit "$rc"\n'
        )
        git.chmod(0o755)
        for name in ("cargo", "python3"):
            tool = tools / name
            tool.write_text(
                '#!/bin/sh\n'
                'if [ "$1" = - ]; then exec "$REAL_PYTHON" "$@"; fi\n'
                f'check="{name} $*"\n'
                'printf "%s\\n" "$check" >> "$CHECK_LOG"\n'
                'printf "stdout: %s\\n" "$check"\n'
                'printf "stderr: %s\\n" "$check" >&2\n'
                'mkdir -p target\nprintf "artifact\\n" > target/build-output\n'
                'printf "artifact\\n" > untracked-check-output\n'
                '[ "${FAIL_CHECK:-}" != "$check" ]\n'
            )
            tool.chmod(0o755)
        scanner = self.work / "scanner"
        scanner.mkdir()
        gitleaks = scanner / "gitleaks"
        gitleaks.write_text(
            '#!/bin/sh\n'
            'if [ "$1" = version ]; then printf "8.30.1\\n"; exit 0; fi\n'
            'printf "gitleaks %s\\n" "$*" >> "$CHECK_LOG"\n'
            '[ "${FAIL_CHECK:-}" != gitleaks ]\n'
        )
        gitleaks.chmod(0o755)
        self.tools_dir = tools
        self.scanner_dir = scanner
        self.env = {
            "PATH": f"{tools}:{scanner}",
            "HOME": str(self.work),
            "TMPDIR": str(self.work),
            "MV_EXPORT_LOG_DIR": str(self.work / "export logs"),
            "REAL_GIT": shutil.which("git"),
            "REAL_PYTHON": sys.executable,
            "CHECK_LOG": str(self.work / "checks.log"),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "Export Test",
            "GIT_AUTHOR_EMAIL": "export-test@example.invalid",
            "GIT_COMMITTER_NAME": "Export Test",
            "GIT_COMMITTER_EMAIL": "export-test@example.invalid",
        }
        self.git(self.source, "init", "-q", "-b", "main")
        self.git(self.source, "add", "-A")
        self.git(self.source, "commit", "-q", "-m", "source fixture")
        self.output = self.work / "public export's files"

    def git(self, cwd, *args):
        """Run the real `git` (not the fixture one on PATH) against `cwd`
        and return its stripped stdout."""
        return subprocess.check_output(
            [self.env["REAL_GIT"], *args], cwd=cwd, env=self.env, text=True,
        ).strip()

    def export(self, merge_stderr=False):
        """Run export-fresh.sh against the fixture source, writing to
        self.output."""
        result = subprocess.run(
            ["sh", str(self.source / "scripts/release/export-fresh.sh"), str(self.output)],
            env=self.env, text=True, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT if merge_stderr else subprocess.PIPE, check=False,
        )
        if merge_stderr:
            result.stderr = ""
        return result

    def assert_complete_log(self, result, failed_checks=()):
        """Check the final summary and persistent capture, outside the export."""
        lines = result.stdout.splitlines()
        self.assertTrue(lines[-1].startswith("log: "), result.stdout + result.stderr)
        log = Path(lines[-1].removeprefix("log: "))
        self.assertTrue(log.is_absolute())
        self.assertFalse(log.is_relative_to(self.output))
        self.assertEqual(log.stat().st_mode & 0o777, 0o600)
        self.assertEqual(log.parent.stat().st_mode & 0o777, 0o700)
        content = log.read_text()
        for line in (result.stdout + result.stderr).splitlines():
            self.assertIn(line, content)
        if failed_checks:
            self.assertEqual(
                lines[-len(failed_checks) - 1:-1],
                [f"FAIL: {check}" for check in failed_checks],
            )
            self.assertIn("overall: FAIL", lines[-len(failed_checks) - 2])
        self.assertEqual(list(log.parent.glob(".capture.*")), [])
        self.assertEqual(list(self.work.glob("multiverse-export.*")), [])
        self.assertEqual(list(self.work.glob("multiverse-remote-export.*")), [])
        return log

    def assert_middle_failure_log(self, result):
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        check = "cargo test --workspace --locked"
        log = self.assert_complete_log(result, [check])
        self.assertIn(f"stdout: {check}", log.read_text())
        self.assertIn(f"stderr: {check}", log.read_text())
        self.assertIn("PASS: conformance/run_all.py", result.stdout)
        return log

    def interrupt_export(self, sig, ready):
        """Interrupt only this fixture process group after its check is live."""
        self.env["READY_FILE"] = str(ready)
        ready.unlink(missing_ok=True)
        process = subprocess.Popen(
            ["sh", str(self.source / "scripts/release/export-fresh.sh"), str(self.output)],
            env=self.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            deadline = time.monotonic() + 10
            while not ready.exists() and process.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertTrue(ready.exists(), "fixture check did not start")
            # Output reaches the caller while the check is still running.
            seen = ""
            while "waiting stdout" not in seen:
                seen += process.stdout.readline()
            os.killpg(process.pid, sig)
            stdout, stderr = process.communicate(timeout=10)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.communicate()
        result = subprocess.CompletedProcess(process.args, process.returncode, seen + stdout, stderr)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        log = self.assert_complete_log(result)
        self.assertIn("waiting stdout", log.read_text())
        return log

    def install_failing_docker(self):
        """Install a fake `docker` binary in its own dir and return
        `(docker_dir, marker_path)`. If `docker` is ever invoked, it records
        its arguments to `marker_path` and exits 99."""
        docker_dir = self.work / "docker-tools"
        docker_dir.mkdir(exist_ok=True)
        marker = self.work / "docker-invoked.log"
        docker = docker_dir / "docker"
        docker.write_text(
            '#!/bin/sh\n'
            f'printf "docker %s\\n" "$*" >> "{marker}"\n'
            'echo "docker must never be invoked by export-fresh.sh: $*" >&2\n'
            'exit 99\n'
        )
        docker.chmod(0o755)
        return docker_dir, marker

    def install_fake_ssh(
        self,
        fail_local_heavy=True,
        remote_gitleaks_version=None,
        remote_ambient_env=None,
    ):
        """Install a fake `ssh` on PATH that logs argv and stdin and runs
        the remote command locally in a temp dir with remote stand-ins for
        `cargo`, `python3`, and optionally `gitleaks`. When `fail_local_heavy`
        is True, replace local `cargo` and conformance `python3` with
        stand-ins that fail loudly if invoked locally.

        Setting `FAKE_SSH_FAIL_ON` in `self.env` simulates a transport
        failure on one call: an all-digit value matches the 1-based call
        index, anything else matches a substring of the remote command. The
        matching call is still logged (with `transport_failed`), but exits
        255 without running the remote command."""
        ssh_dir = self.work / "ssh-bin"
        ssh_dir.mkdir(exist_ok=True)
        remote_tools = self.work / "remote-tools"
        remote_tools.mkdir(exist_ok=True)
        remote_home = self.work / "remote-home"
        remote_home.mkdir(exist_ok=True)
        ssh_stdin_dir = self.work / "ssh-stdin"
        ssh_stdin_dir.mkdir(exist_ok=True)
        ssh_log = self.work / "ssh-calls.jsonl"
        remote_check_log = self.work / "remote-checks.jsonl"

        for name in ("dirname", "find", "mkdir", "mktemp", "rm", "rmdir", "sh", "tar"):
            link = remote_tools / name
            if not link.exists():
                link.symlink_to(shutil.which(name))

        remote_tool_helper = remote_tools / "_remote_tool.py"
        remote_tool_helper.write_text(
            "import json, os, pathlib, sys, time\n"
            "tool = sys.argv[1]\n"
            "args = sys.argv[2:]\n"
            "cmd = f'{tool} ' + ' '.join(args) if args else tool\n"
            "readme = pathlib.Path('README.md')\n"
            "herdr_vars = sorted(k for k in os.environ if k.startswith('HERDR_'))\n"
            "target_dir = os.environ.get('CARGO_TARGET_DIR', '')\n"
            "if tool in ('cargo', 'python3') and target_dir:\n"
            "    p = pathlib.Path(target_dir)\n"
            "    p.mkdir(parents=True, exist_ok=True)\n"
            "    (p / 'cached-artifact').write_text('incremental\\n')\n"
            "record = {\n"
            "    'cmd': cmd,\n"
            "    'cwd': os.getcwd(),\n"
            "    'readme': readme.read_text() if readme.exists() else None,\n"
            "    'cargo_home': os.environ.get('CARGO_HOME', ''),\n"
            "    'cargo_target_dir': target_dir,\n"
            "    'cargo_build_build_dir': os.environ.get('CARGO_BUILD_BUILD_DIR', ''),\n"
            "    'cargo_build_jobs': os.environ.get('CARGO_BUILD_JOBS', ''),\n"
            "    'rust_test_threads': os.environ.get('RUST_TEST_THREADS', ''),\n"
            "    'herdr_vars': herdr_vars,\n"
            "}\n"
            "with open(os.environ['REMOTE_CHECK_LOG'], 'a') as fh:\n"
            "    fh.write(json.dumps(record) + '\\n')\n"
            "print(f'stdout: {cmd}', flush=True)\n"
            "print(f'stderr: {cmd}', file=sys.stderr, flush=True)\n"
            "if os.environ.get('PAUSE_REMOTE_CHECK') == cmd:\n"
            "    print('waiting stdout', flush=True)\n"
            "    pathlib.Path(os.environ['READY_FILE']).touch()\n"
            "    time.sleep(30)\n"
            "if os.environ.get('FAIL_REMOTE_CHECK') == cmd:\n"
            "    sys.exit(1)\n"
        )
        for name in ("cargo", "python3"):
            tool = remote_tools / name
            tool.write_text(
                '#!/bin/sh\n'
                f'exec "$REAL_PYTHON" "{remote_tool_helper}" "{name}" "$@"\n'
            )
            tool.chmod(0o755)

        remote_gitleaks = remote_tools / "gitleaks"
        if remote_gitleaks_version is not None:
            remote_gitleaks.write_text(
                '#!/bin/sh\n'
                f'if [ "$1" = version ]; then printf "{remote_gitleaks_version}\\n"; exit 0; fi\n'
                f'exec "$REAL_PYTHON" "{remote_tool_helper}" "gitleaks" "$@"\n'
            )
            remote_gitleaks.chmod(0o755)
        elif remote_gitleaks.exists():
            remote_gitleaks.unlink()

        ssh_helper = ssh_dir / "_fake_ssh.py"
        ssh_helper.write_text(
            "import json, os, pathlib, subprocess, sys\n"
            "argv = sys.argv[1:]\n"
            "stdin_bytes = sys.stdin.buffer.read()\n"
            "log_path = pathlib.Path(os.environ['SSH_LOG'])\n"
            "stdin_dir = pathlib.Path(os.environ['SSH_STDIN_DIR'])\n"
            "call_idx = len(log_path.read_text().splitlines()) + 1 if log_path.exists() else 1\n"
            "stdin_file = stdin_dir / f'call-{call_idx}.stdin'\n"
            "stdin_file.write_bytes(stdin_bytes)\n"
            "i = 0\n"
            "while i < len(argv):\n"
            "    if argv[i] == '--':\n"
            "        i += 1\n"
            "        break\n"
            "    if argv[i] == '-o':\n"
            "        i += 2\n"
            "        continue\n"
            "    if argv[i].startswith('-'):\n"
            "        i += 1\n"
            "        continue\n"
            "    break\n"
            "host = argv[i] if i < len(argv) else ''\n"
            "remote_cmd = ' '.join(argv[i + 1:])\n"
            "fail_on = os.environ.get('FAKE_SSH_FAIL_ON', '')\n"
            "transport_failed = bool(fail_on) and (\n"
            "    call_idx == int(fail_on) if fail_on.isdigit() else fail_on in remote_cmd\n"
            ")\n"
            "with open(log_path, 'a') as fh:\n"
            "    fh.write(json.dumps({\n"
            "        'argv': argv,\n"
            "        'host': host,\n"
            "        'remote_cmd': remote_cmd,\n"
            "        'stdin_len': len(stdin_bytes),\n"
            "        'stdin_file': str(stdin_file),\n"
            "        'transport_failed': transport_failed,\n"
            "    }) + '\\n')\n"
            "if transport_failed:\n"
            "    sys.stderr.write(f'ssh: connect to host {host}: Connection refused\\n')\n"
            "    sys.exit(255)\n"
            "remote_env = dict(os.environ)\n"
            "remote_env['PATH'] = os.environ['REMOTE_TOOLS_DIR']\n"
            "remote_env['HOME'] = os.environ['REMOTE_HOME']\n"
            "for k in ('CARGO_HOME', 'CARGO_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR'):\n"
            "    remote_env.pop(k, None)\n"
            "ambient = os.environ.get('REMOTE_AMBIENT_ENV_JSON')\n"
            "if ambient:\n"
            "    remote_env.update(json.loads(ambient))\n"
            "proc = subprocess.run(\n"
            "    ['/bin/sh', '-c', remote_cmd],\n"
            "    input=stdin_bytes,\n"
            "    cwd=os.environ['REMOTE_HOME'],\n"
            "    env=remote_env,\n"
            ")\n"
            "sys.exit(proc.returncode)\n"
        )
        fake_ssh = ssh_dir / "ssh"
        fake_ssh.write_text(
            '#!/bin/sh\n'
            f'exec "$REAL_PYTHON" "{ssh_helper}" "$@"\n'
        )
        fake_ssh.chmod(0o755)

        if fail_local_heavy:
            local_cargo = self.tools_dir / "cargo"
            local_cargo.write_text(
                '#!/bin/sh\n'
                'echo "local cargo must not be invoked in remote mode: $*" >&2\n'
                'exit 99\n'
            )
            local_cargo.chmod(0o755)
            local_py = self.tools_dir / "python3"
            local_py.write_text(
                '#!/bin/sh\n'
                'if [ "$1" = - ]; then exec "$REAL_PYTHON" "$@"; fi\n'
                'echo "local python3 heavy step must not be invoked in remote mode: $*" >&2\n'
                'exit 99\n'
            )
            local_py.chmod(0o755)

        self.env["PATH"] = f"{ssh_dir}:{self.env['PATH']}"
        self.env["SSH_LOG"] = str(ssh_log)
        self.env["SSH_STDIN_DIR"] = str(ssh_stdin_dir)
        self.env["REMOTE_TOOLS_DIR"] = str(remote_tools)
        self.env["REMOTE_HOME"] = str(remote_home)
        self.env["REMOTE_CHECK_LOG"] = str(remote_check_log)
        if remote_ambient_env is not None:
            self.env["REMOTE_AMBIENT_ENV_JSON"] = json.dumps(remote_ambient_env)
        else:
            self.env.pop("REMOTE_AMBIENT_ENV_JSON", None)
        return ssh_log, remote_check_log, remote_home


class ExportTests(ExportFixture):
    """export-fresh.sh against the fixture source checkout."""

    def test_success_exports_only_head_with_fresh_history_and_no_remote(self):
        """Uncommitted, untracked, and gitignored paths never reach the
        export; the result is a single fresh commit on main with no
        remote, and the source checkout's own git config is untouched."""
        original_config = (self.source / ".git/config").read_bytes()
        (self.source / "README.md").write_text("uncommitted change\n")
        for name in (".multiverse/private", "evidence/private", "config.toml", "untracked"):
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("must stay local\n")
        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.output / "README.md").read_text(), "public source\n")
        for name in (".multiverse", "evidence", "config.toml", "untracked"):
            self.assertFalse((self.output / name).exists(), name)
        self.assertEqual(self.git(self.output, "rev-list", "--count", "HEAD"), "1")
        self.assertEqual(self.git(self.output, "branch", "--show-current"), "main")
        self.assertEqual(self.git(self.output, "remote"), "")
        self.assertEqual((self.source / ".git/config").read_bytes(), original_config)

    def test_middle_failure_keeps_diagnostics_and_repeats_check_in_tail(self):
        self.env["FAIL_CHECK"] = "cargo test --workspace --locked"
        self.assert_middle_failure_log(self.export(merge_stderr=True))

    def test_multiple_failures_are_repeated_in_order(self):
        self.env["FAIL_CHECK"] = "cargo test --workspace --locked"
        self.env["PATH"] = str(self.tools_dir)
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assert_complete_log(result, ["cargo test --workspace --locked", "gitleaks dir scan"])

    def test_passing_logs_are_complete_private_and_unique(self):
        first = self.export()
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        first_log = self.assert_complete_log(first)
        self.assertIn("overall: PASS", first_log.read_text())
        self.output = self.work / "another export"
        second = self.export()
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        self.assertNotEqual(first_log, self.assert_complete_log(second))
        self.assertTrue(first_log.exists())

    def test_default_log_directory_uses_temporary_state_or_home(self):
        del self.env["MV_EXPORT_LOG_DIR"]
        for state_home in (None, str(self.work / "state")):
            with self.subTest(state_home=state_home):
                if state_home:
                    self.env["XDG_STATE_HOME"] = state_home
                self.output = self.work / ("state export" if state_home else "home export")
                result = self.export()
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                log = self.assert_complete_log(result)
                root = Path(state_home) if state_home else self.work / ".local/state"
                self.assertEqual(log.parent, (root / "multiverse/export-logs").resolve())

    def test_relative_log_directory_refused_before_work(self):
        self.env["MV_EXPORT_LOG_DIR"] = "relative-logs"
        result = self.export()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("must be absolute", result.stderr)
        self.assertFalse(self.output.exists())
        self.assertFalse(Path(self.env["CHECK_LOG"]).exists())

    def test_unusable_log_directory_refused_before_checks(self):
        blocked = self.work / "regular-file"
        blocked.write_text("not a directory")
        self.env["MV_EXPORT_LOG_DIR"] = str(blocked / "logs")
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not create log directory", result.stderr)
        self.assertFalse(self.output.exists())
        self.assertFalse(Path(self.env["CHECK_LOG"]).exists())

    def test_log_directory_inside_export_refused(self):
        self.env["MV_EXPORT_LOG_DIR"] = str(self.output / "logs")
        result = self.export()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("outside the export", result.stderr)
        self.assertFalse(list(self.output.rglob("export.*")))
        self.assertFalse(Path(self.env["CHECK_LOG"]).exists())

    def test_setup_error_keeps_log_path_and_original_exit_status(self):
        del self.env["GIT_AUTHOR_NAME"]
        result = self.export()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assert_complete_log(result)
        self.assertIn("must all be set", result.stderr)
        self.assertFalse(self.output.exists())

    def test_unexpected_fatal_exit_preserves_status_and_diagnostics(self):
        self.env["FAIL_STATUS"] = "1"
        result = self.export()
        self.assertEqual(result.returncode, 42, result.stdout + result.stderr)
        log = self.assert_complete_log(result)
        self.assertIn("fixture status failure", log.read_text())

    def test_signals_remove_capture_and_archive_and_keep_streamed_log(self):
        cargo = self.tools_dir / "cargo"
        cargo.write_text(
            '#!/bin/sh\n'
            'exec "$REAL_PYTHON" -c \'import os, pathlib, time; '
            'print("waiting stdout", flush=True); '
            'print("waiting stderr", file=__import__("sys").stderr, flush=True); '
            'pathlib.Path(os.environ["READY_FILE"]).touch(); time.sleep(30)\'\n'
        )
        ready = self.work / "ready"
        self.env["READY_FILE"] = str(ready)
        for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig):
                self.output = self.work / f"signal-export-{sig}"
                log = self.interrupt_export(sig, ready)
                self.assertIn("waiting stderr", log.read_text())

    def test_interrupt_during_archive_removes_temporary_archive(self):
        self.env["PAUSE_ARCHIVE"] = "1"
        self.interrupt_export(signal.SIGTERM, self.work / "archive-ready")
        self.assertFalse((self.output / ".git").exists())

    def test_archive_failure_after_valid_output_stops_before_commit_or_checks(self):
        """A `git archive` failure reported only after it already produced
        readable output still aborts before the new repo is committed or
        any check runs, and leaves no temp archive behind."""
        self.env["FAIL_ARCHIVE"] = "1"
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not archive", result.stderr)
        self.assert_complete_log(result)
        self.assertFalse((self.output / ".git").exists())
        self.assertFalse((self.work / "checks.log").exists())
        self.assertEqual(list(self.work.glob("multiverse-export.*")), [])

    def test_wrong_local_gitleaks_version_refused(self):
        """A local gitleaks older than the pinned minimum fails the export,
        names both the found and required versions, and never invokes docker."""
        docker_dir, docker_marker = self.install_failing_docker()
        gitleaks = self.scanner_dir / "gitleaks"
        gitleaks.write_text(
            '#!/bin/sh\nif [ "$1" = version ]; then printf "8.18.1\\n"; exit 0; fi\nexit 1\n'
        )
        gitleaks.chmod(0o755)
        self.env["PATH"] = f"{self.tools_dir}:{self.scanner_dir}:{docker_dir}"
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertFalse(docker_marker.exists(), "docker must never be invoked")
        self.assertIn("8.18.1", result.stderr)
        self.assertIn("8.30.1", result.stderr)
        self.assertNotIn("docker", result.stderr.lower())
        self.assertIn("FAIL: gitleaks dir scan", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)

    def test_newer_local_gitleaks_version_accepted(self):
        """A local gitleaks newer than the pin is accepted, not just an
        exact match."""
        # Minimum-version, not exact-match: a locally-installed gitleaks
        # newer than the pin (as brew's continuously-updated formula will be
        # between pin bumps) must still be allowed to run the export.
        gitleaks = self.scanner_dir / "gitleaks"
        gitleaks.write_text(
            '#!/bin/sh\n'
            'if [ "$1" = version ]; then printf "9.0.0\\n"; exit 0; fi\n'
            'printf "gitleaks %s\\n" "$*" >> "$CHECK_LOG"\n'
            '[ "${FAIL_CHECK:-}" != gitleaks ]\n'
        )
        gitleaks.chmod(0o755)
        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            (self.work / "checks.log").read_text().splitlines()[-1],
            f"gitleaks dir {self.output} --config {self.output}/.gitleaks.toml -v",
        )

    def test_missing_gitleaks_refuses_and_never_invokes_docker(self):
        """With no gitleaks binary on PATH -- even when docker IS on PATH --
        the export never invokes docker and fails with an install message
        naming the pinned minimum version."""
        docker_dir, docker_marker = self.install_failing_docker()
        self.env["PATH"] = f"{self.tools_dir}:{docker_dir}"
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertFalse(docker_marker.exists(), "docker must never be invoked")
        self.assertIn("FAIL: gitleaks dir scan", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        self.assertIn("install", result.stderr.lower())
        self.assertIn("8.30.1", result.stderr)
        self.assertNotIn("docker", result.stderr.lower())

    def test_scanner_missing_export_fails(self):
        """With no gitleaks on PATH, the export fails outright with an install
        message naming the minimum version rather than silently skipping the
        secrets scan."""
        self.env["PATH"] = str(self.tools_dir)
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("install", result.stderr.lower())
        self.assertIn("8.30.1", result.stderr)
        self.assertNotIn("docker", result.stderr.lower())
        self.assertIn("FAIL: gitleaks dir scan", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)

    def test_leftover_changelog_fragment_refuses_export(self):
        """A changelog.d/ fragment still tracked at HEAD -- a release that
        skipped scripts/release/collect-changelog.sh -- refuses the export
        instead of shipping the fragment into the public tree."""
        (self.source / "changelog.d").mkdir()
        (self.source / "changelog.d/README.md").write_text("fragment docs\n")
        (self.source / "changelog.d/20261118-test.added.md").write_text("- test fragment\n")
        self.git(self.source, "add", "-A")
        self.git(self.source, "commit", "-q", "-m", "add uncollected fragment")
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("changelog.d", result.stderr)
        self.assertIn("20261118-test.added.md", result.stderr)
        self.assertIn("FAIL: changelog.d fragments collected", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)

    def test_changelog_d_with_only_readme_passes(self):
        """changelog.d/ holding only README.md -- the fully-collected
        state -- does not trip the uncollected-fragment guard."""
        (self.source / "changelog.d").mkdir()
        (self.source / "changelog.d/README.md").write_text("fragment docs\n")
        self.git(self.source, "add", "-A")
        self.git(self.source, "commit", "-q", "-m", "changelog.d with readme only")
        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("PASS: changelog.d fragments collected", result.stdout)

    def test_check_phase_modifying_a_committed_file_refuses_the_export(self):
        """A build/test/conformance/scan step that edits an already-
        committed file -- rather than only producing new, disposable build
        output -- fails the export even though every individual check it
        ran still reported success on its own."""
        cargo = self.tools_dir / "cargo"
        cargo.write_text(
            '#!/bin/sh\n'
            'printf "modified during checks\\n" > README.md\n'
            'mkdir -p target\nprintf "artifact\\n" > target/build-output\n'
            'exit 0\n'
        )
        cargo.chmod(0o755)
        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("FAIL: tracked tree unchanged by checks", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)


class SyncTests(ExportFixture):
    """sync-public.sh against a fixture public clone with an existing
    v0.1.0 release, cloned from a local bare origin (no network)."""

    def setUp(self):
        super().setUp()
        self.origin = self.work / "origin.git"
        self.git(self.work, "init", "--bare", "-q", "-b", "main", str(self.origin))
        self.git(self.work, "clone", "-q", str(self.origin), str(self.output))
        (self.output / "README.md").write_text("old release\n")
        (self.output / "obsolete.txt").write_text("remove at next release\n")
        self.git(self.output, "add", "-A")
        self.git(self.output, "commit", "-q", "-m", "initial public release")
        self.git(self.output, "tag", "-a", "v0.1.0", "-m", "initial release")
        self.git(self.output, "push", "-q", "origin", "main", "v0.1.0")
        self.initial_head = self.git(self.output, "rev-parse", "HEAD")
        self.initial_tag = self.git(self.output, "rev-parse", "v0.1.0")

    def sync(self, version="0.2.0", target=None):
        """Run sync-public.sh against the fixture public clone (or
        `target`, when the test needs a different directory)."""
        return subprocess.run(
            ["sh", str(self.source / "scripts/release/sync-public.sh"),
             str(self.output if target is None else target), version],
            env=self.env, text=True, capture_output=True, check=False,
        )

    def assert_unchanged(self):
        """Assert the public clone's history, tags, and working tree are
        exactly as `setUp` left them, and no temp export/sync dir survived."""
        self.assertEqual(self.git(self.output, "rev-parse", "HEAD"), self.initial_head)
        self.assertEqual(self.git(self.output, "rev-parse", "v0.1.0"), self.initial_tag)
        self.assertEqual(self.git(self.output, "tag", "--list", "v0.2.0"), "")
        self.assertEqual((self.output / "README.md").read_text(), "old release\n")
        self.assertTrue((self.output / "obsolete.txt").exists())
        self.assertEqual(list(self.work.glob("multiverse-sync.*")), [])
        self.assertEqual(list(self.work.glob("multiverse-export.*")), [])

    def test_success_preserves_history_tags_identity_and_only_prints_push(self):
        """A full sync adds exactly one commit and tag on top of the
        existing release history, uses the supplied identity, replaces the
        tracked tree, pushes nothing, and only prints the push command."""
        config = (self.output / ".git/config").read_bytes()
        source_config = (self.source / ".git/config").read_bytes()
        self.env["GIT_AUTHOR_NAME"] = "Release Author"
        self.env["GIT_COMMITTER_NAME"] = "Release Committer"
        (self.source / "README.md").write_text("uncommitted source change\n")
        for name in ("untracked", ".multiverse/private", "config.toml"):
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("local only\n")
        result = self.sync()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git(self.output, "rev-parse", "HEAD^"), self.initial_head)
        self.assertEqual(self.git(self.output, "rev-list", "--count", "HEAD"), "2")
        self.assertEqual(self.git(self.output, "rev-parse", "v0.1.0"), self.initial_tag)
        self.assertEqual(self.git(self.output, "cat-file", "-t", "v0.2.0"), "tag")
        self.assertEqual(self.git(self.output, "rev-parse", "v0.2.0^{}"),
                         self.git(self.output, "rev-parse", "HEAD"))
        self.assertEqual(self.git(self.output, "log", "-1", "--format=%s"), "release: v0.2.0")
        self.assertEqual(self.git(self.output, "log", "-1", "--format=%an|%ae|%cn|%ce"),
                         "Release Author|export-test@example.invalid|"
                         "Release Committer|export-test@example.invalid")
        self.assertEqual(self.git(self.output, "for-each-ref", "--format=%(taggername)",
                                  "refs/tags/v0.2.0"), "Release Committer")
        self.assertEqual(self.git(self.output, "branch", "--show-current"), "main")
        self.assertEqual((self.output / "README.md").read_text(), "public source\n")
        self.assertFalse((self.output / "obsolete.txt").exists())
        for name in ("untracked", ".multiverse", "config.toml", "target", "untracked-check-output"):
            self.assertFalse((self.output / name).exists(), name)
        self.assertEqual(self.git(self.output, "status", "--porcelain"), "")
        self.assertEqual((self.output / ".git/config").read_bytes(), config)
        self.assertEqual((self.source / ".git/config").read_bytes(), source_config)
        self.assertEqual(self.git(self.origin, "rev-parse", "main"), self.initial_head)
        self.assertEqual(self.git(self.origin, "tag", "--list", "v0.2.0"), "")
        self.assertEqual(result.stdout.splitlines()[-1], "git push origin main v0.2.0")
        log_lines = (self.work / "checks.log").read_text().splitlines()
        self.assertEqual(log_lines[:3], [
            "cargo build --locked", "cargo test --workspace --locked",
            "python3 conformance/run_all.py",
        ])
        self.assertEqual(len(log_lines), 5)
        # The inner export-fresh.sh run scans a disposable mktemp directory,
        # not self.output -- assert the private-names cwd and the gitleaks
        # scan dir/--config agree with each other (and are not the public
        # clone itself), so a regression that drops --config or points
        # either check at the wrong directory would fail here.
        private_names_line, gitleaks_line = log_lines[3], log_lines[4]
        self.assertTrue(private_names_line.startswith("private-names "))
        scanned_dir = private_names_line[len("private-names "):]
        self.assertNotEqual(scanned_dir, str(self.output))
        self.assertEqual(
            gitleaks_line,
            f"gitleaks dir {scanned_dir} --config {scanned_dir}/.gitleaks.toml -v",
        )
        self.assertEqual(list(self.work.glob("multiverse-sync.*")), [])

    def test_dirty_clone_refused_before_export(self):
        """An unstaged, staged, or untracked change in the public clone
        refuses the sync before the (costly) export ever runs."""
        for kind in ("unstaged", "staged", "untracked"):
            with self.subTest(kind=kind):
                dirty = self.output / ("untracked" if kind == "untracked" else "README.md")
                dirty.write_text("keep this edit\n")
                if kind == "staged":
                    self.git(self.output, "add", "README.md")
                result = self.sync()
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("uncommitted changes", result.stderr)
                self.assertEqual(dirty.read_text(), "keep this edit\n")
                self.assertFalse((self.work / "checks.log").exists())
                self.git(self.output, "reset", "--hard", "HEAD")
                if kind == "untracked":
                    dirty.unlink()
                self.assert_unchanged()

    def test_ahead_main_preserved_and_same_size_timestamp_content_replaced(self):
        """A local commit ahead of origin/main is preserved, and content
        is still replaced even when the stale file matches the new one's
        size and mtime (rsync --checksum, not a quick size/time compare)."""
        readme = self.output / "README.md"
        readme.write_text("stale content\n")
        self.assertEqual(readme.stat().st_size, (self.source / "README.md").stat().st_size)
        self.git(self.output, "add", "README.md")
        self.git(self.output, "commit", "-q", "-m", "local commit ahead of origin")
        ahead = self.git(self.output, "rev-parse", "HEAD")
        stamp = int(self.git(self.source, "log", "-1", "--format=%ct"))
        os.utime(readme, (stamp, stamp))
        result = self.sync()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(readme.read_text(), "public source\n")
        self.assertEqual(self.git(self.output, "rev-parse", "HEAD^"), ahead)
        self.assertEqual(self.git(self.origin, "rev-parse", "main"), self.initial_head)

    def test_branch_and_detached_head_refused(self):
        """A public clone on a topic branch or in detached-HEAD state is
        refused; only main is a valid target."""
        for branch in ("topic", "--detach"):
            with self.subTest(branch=branch):
                if branch == "topic":
                    self.git(self.output, "checkout", "-q", "-b", branch)
                else:
                    self.git(self.output, "checkout", "-q", "--detach")
                result = self.sync()
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("must be on main", result.stderr)
                self.assertFalse((self.work / "checks.log").exists())
                self.assert_unchanged()
                self.git(self.output, "checkout", "-q", "main")

    def test_status_command_failure_stops_before_export(self):
        """A failing `git status` in the public clone aborts the sync with
        its own error before the export runs, leaving the clone untouched."""
        self.env["FAIL_STATUS"] = "1"
        result = self.sync()
        self.assertEqual(result.returncode, 42, result.stdout + result.stderr)
        self.assertIn("fixture status failure", result.stderr)
        self.assertFalse((self.work / "checks.log").exists())
        self.assert_unchanged()

    def test_behind_and_diverged_main_refused_after_fetch(self):
        """The sync fetches origin/main fresh before comparing, and
        refuses both a clone that is behind it and one that has since
        diverged from it."""
        other = self.work / "other"
        self.git(self.work, "clone", "-q", str(self.origin), str(other))
        (other / "remote-file").write_text("new remote commit\n")
        self.git(other, "add", "-A")
        self.git(other, "commit", "-q", "-m", "remote advanced")
        self.git(other, "push", "-q", "origin", "main")
        self.assertEqual(self.git(self.output, "rev-parse", "origin/main"), self.initial_head)
        result = self.sync()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("behind origin/main", result.stderr)
        self.assert_unchanged()
        (self.output / "local-file").write_text("local divergence\n")
        self.git(self.output, "add", "-A")
        self.git(self.output, "commit", "-q", "-m", "local advanced")
        local_head = self.git(self.output, "rev-parse", "HEAD")
        result = self.sync()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("has diverged", result.stderr)
        self.assertEqual(self.git(self.output, "rev-parse", "HEAD"), local_head)
        self.assertFalse((self.work / "checks.log").exists())

    def test_each_export_check_failure_keeps_clone_unchanged(self):
        """A failure in any one of the export's checks (build, test,
        conformance, private-names, gitleaks) leaves the public clone
        exactly as it was."""
        for check in ("cargo build --locked", "cargo test --workspace --locked",
                      "python3 conformance/run_all.py", "private-names", "gitleaks"):
            with self.subTest(check=check):
                self.env["FAIL_CHECK"] = check
                result = self.sync()
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("overall: FAIL", result.stdout)
                self.assert_unchanged()

    def test_check_phase_modifying_a_committed_file_keeps_clone_unchanged(self):
        """A build/test/conformance/scan step inside the disposable inner
        export that edits an already-committed file is refused before the
        public clone's tracked tree is ever replaced -- the scenario
        sync-public.sh's own `git clean` (untracked/ignored paths only)
        cannot catch on its own."""
        cargo = self.tools_dir / "cargo"
        cargo.write_text(
            '#!/bin/sh\n'
            'printf "modified during checks\\n" > README.md\n'
            'exit 0\n'
        )
        cargo.chmod(0o755)
        result = self.sync()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("overall: FAIL", result.stdout)
        self.assert_unchanged()

    def test_middle_failure_log_survives_disposable_export_removal(self):
        self.env["FAIL_CHECK"] = "cargo test --workspace --locked"
        result = self.sync()
        log = self.assert_middle_failure_log(result)
        exported = next(line.removeprefix("overall: FAIL -- export at ")
                        for line in result.stdout.splitlines() if line.startswith("overall: FAIL"))
        self.assertFalse(Path(exported).exists())
        self.assertEqual(list(self.work.glob("multiverse-sync.*")), [])
        self.assertTrue(log.exists())
        self.assert_unchanged()

    def test_archive_failure_keeps_clone_unchanged(self):
        """An archive failure inside the inner export-fresh.sh run leaves
        the public clone exactly as it was."""
        self.env["FAIL_ARCHIVE"] = "1"
        result = self.sync()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not archive", result.stderr)
        self.assertFalse((self.work / "checks.log").exists())
        self.assert_unchanged()

    def test_both_manifest_versions_must_match_argument(self):
        """A mismatch between the requested version and either manifest's
        own version (Cargo.toml or herdr-plugin.toml) refuses the sync."""
        for name in ("Cargo.toml", "herdr-plugin.toml"):
            with self.subTest(manifest=name):
                path = self.source / name
                original = path.read_text()
                path.write_text(original.replace("0.2.0", "0.3.0"))
                self.git(self.source, "add", name)
                self.git(self.source, "commit", "-q", "-m", "mismatched version")
                result = self.sync()
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("version mismatch", result.stderr)
                self.assert_unchanged()
                path.write_text(original)
                self.git(self.source, "add", name)
                self.git(self.source, "commit", "-q", "-m", "restore version")

    def test_existing_tag_refused(self):
        """A public clone that already has the requested release's tag is
        refused rather than overwriting it."""
        self.git(self.output, "tag", "-a", "v0.2.0", "-m", "already released")
        tag = self.git(self.output, "rev-parse", "v0.2.0")
        result = self.sync()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("already exists", result.stderr)
        self.assertEqual(self.git(self.output, "rev-parse", "v0.2.0"), tag)
        self.assertEqual(self.git(self.output, "rev-parse", "HEAD"), self.initial_head)
        self.assertFalse((self.work / "checks.log").exists())

    def test_missing_identity_and_invalid_version_refused(self):
        """Any missing git identity variable, or a version string that
        isn't a bare, unprefixed release version, refuses the sync."""
        for name in ("GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL",
                     "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL"):
            with self.subTest(identity=name):
                value = self.env.pop(name)
                result = self.sync()
                self.env[name] = value
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("must all be set", result.stderr)
                self.assert_unchanged()
        for version in ("", "v0.2.0", "0.2.0;echo", "../main"):
            with self.subTest(version=version):
                result = self.sync(version)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assert_unchanged()
        self.assertFalse((self.work / "checks.log").exists())

    def test_source_checkout_and_subdirectory_targets_refused(self):
        """The public clone target must be separate from the source
        checkout: the source itself, and a path nested inside either
        checkout, are both refused."""
        for target in (self.source, self.output / ".git", self.source / "scripts"):
            with self.subTest(target=target):
                result = self.sync(target=target)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assert_unchanged()
        self.assertFalse((self.work / "checks.log").exists())

    def test_cargo_uses_stable_per_destination_build_cache(self):
        """Repeated syncs to one public clone (including through a symlink)
        pass one stable CARGO_BUILD_BUILD_DIR and CARGO_TARGET_DIR under the
        user's cache dir -- outside both the disposable export dir and
        ~/.cargo/shared-build -- distinct per destination, honoring
        XDG_CACHE_HOME and overriding ambient Cargo build/target vars."""
        env_log = self.work / "cargo-env.log"
        self.env["CARGO_ENV_LOG"] = str(env_log)
        for name in ("cargo", "python3"):
            tool = self.tools_dir / name
            tool.write_text(
                '#!/bin/sh\n'
                'if [ "$1" = - ]; then exec "$REAL_PYTHON" "$@"; fi\n'
                f'printf "%s\\t%s\\t%s\\t%s\\n" "{name} $*" "$(pwd)" '
                '"${CARGO_BUILD_BUILD_DIR:-}" "${CARGO_TARGET_DIR:-}" >> "$CARGO_ENV_LOG"\n'
                f'printf "{name} %s\\n" "$*" >> "$CHECK_LOG"\n'
                'mkdir -p target\nprintf "artifact\\n" > target/build-output\n'
                'exit 0\n'
            )
            tool.chmod(0o755)

        def read_records():
            records = [line.split("\t") for line in env_log.read_text().splitlines()]
            env_log.unlink()
            return records

        def bump_version(version):
            for manifest in ("Cargo.toml", "herdr-plugin.toml"):
                path = self.source / manifest
                lines = path.read_text().splitlines()
                path.write_text(
                    "\n".join(
                        f'version = "{version}"' if line.startswith("version = ") else line
                        for line in lines
                    ) + "\n"
                )
            self.git(self.source, "add", "Cargo.toml", "herdr-plugin.toml")
            self.git(self.source, "commit", "-q", "-m", f"bump to {version}")

        # First release against self.output (default HOME/.cache).
        first = self.sync("0.2.0")
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        first_records = read_records()
        self.assertEqual(
            [rec[0] for rec in first_records],
            ["cargo build --locked", "cargo test --workspace --locked", "python3 conformance/run_all.py"],
        )
        first_pwds = {rec[1] for rec in first_records}
        first_builds = {rec[2] for rec in first_records}
        first_targets = {rec[3] for rec in first_records}
        self.assertEqual(len(first_pwds), 1)
        self.assertEqual(len(first_builds), 1)
        self.assertEqual(len(first_targets), 1)
        first_pwd = Path(next(iter(first_pwds)))
        first_build = next(iter(first_builds))
        first_target = next(iter(first_targets))
        self.assertTrue(first_build, "CARGO_BUILD_BUILD_DIR must be set")
        self.assertTrue(first_target, "CARGO_TARGET_DIR must be set")
        self.assertNotEqual(first_build, first_target)
        expected_prefix = str(self.work / ".cache/multiverse/sync-public") + "/"
        self.assertTrue(first_build.startswith(expected_prefix), first_build)
        self.assertTrue(first_target.startswith(expected_prefix), first_target)
        self.assertFalse(Path(first_build).is_relative_to(first_pwd))
        self.assertFalse(Path(first_target).is_relative_to(first_pwd))
        self.assertNotIn("shared-build", first_build)
        self.assertNotIn("shared-build", first_target)
        self.assertFalse((self.work / ".cargo/shared-build").exists())

        # Second release against the same destination via a symlink alias:
        # disposable export dir changes, build/target cache stays identical.
        bump_version("0.3.0")
        alias = self.work / "public-alias"
        alias.symlink_to(self.output)
        second = self.sync("0.3.0", target=alias)
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        second_records = read_records()
        second_pwd = Path(second_records[0][1])
        self.assertNotEqual(second_pwd, first_pwd)
        self.assertEqual({rec[2] for rec in second_records}, {first_build})
        self.assertEqual({rec[3] for rec in second_records}, {first_target})

        # Distinct destination gets its own distinct cache directory.
        other_clone = self.work / "second public clone"
        self.git(self.work, "clone", "-q", str(self.origin), str(other_clone))
        other = self.sync("0.3.0", target=other_clone)
        self.assertEqual(other.returncode, 0, other.stdout + other.stderr)
        other_records = read_records()
        other_build = other_records[0][2]
        other_target = other_records[0][3]
        self.assertTrue(other_build.startswith(expected_prefix), other_build)
        self.assertTrue(other_target.startswith(expected_prefix), other_target)
        self.assertNotEqual(other_build, first_build)
        self.assertNotEqual(other_target, first_target)

        # XDG_CACHE_HOME relocates the cache root (normalizing trailing slash),
        # and ambient CARGO_BUILD_BUILD_DIR / CARGO_TARGET_DIR are overridden.
        bump_version("0.4.0")
        xdg_cache = self.work / "xdg cache"
        self.env["XDG_CACHE_HOME"] = f"{xdg_cache}/"
        self.env["CARGO_BUILD_BUILD_DIR"] = "/ambient/stale/build"
        self.env["CARGO_TARGET_DIR"] = "/ambient/stale/target"
        third = self.sync("0.4.0")
        self.assertEqual(third.returncode, 0, third.stdout + third.stderr)
        third_records = read_records()
        third_build = third_records[0][2]
        third_target = third_records[0][3]
        first_rel = first_build[len(expected_prefix):]
        first_target_rel = first_target[len(expected_prefix):]
        self.assertEqual(third_build, f"{xdg_cache}/multiverse/sync-public/{first_rel}")
        self.assertEqual(third_target, f"{xdg_cache}/multiverse/sync-public/{first_target_rel}")
        self.assertNotIn("//", third_build)
        self.assertNotIn("//", third_target)

    def test_remote_mode_sync_skips_local_cache_and_runs_heavy_checks_over_ssh(self):
        """In remote verify mode, sync-public.sh runs the heavy checks over
        ssh without invoking local cargo, creating a local build cache, or
        creating <dir>/target on the remote host, and still prepares the
        public clone commit and tag cleanly."""
        host_cargo_home = self.work / "host-sync-cargo-home"
        host_cargo_target = self.work / "host-sync-cargo-target"
        ssh_log, remote_check_log, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_ambient_env={
                "CARGO_HOME": str(host_cargo_home),
                "CARGO_TARGET_DIR": str(host_cargo_target),
            },
        )
        remote_dir = self.work / "remote sync verify's dir"
        xdg_cache = self.work / "xdg-cache"
        self.env["XDG_CACHE_HOME"] = str(xdg_cache)
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["HERDR_BIN_PATH"] = "/must/not/reach/remote"
        self.env["HERDR_SOCKET_PATH"] = "/must/not/reach/remote"

        result = self.sync("0.2.0")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git(self.output, "rev-list", "--count", "HEAD"), "2")
        self.assertEqual(self.git(self.output, "log", "-1", "--format=%s"), "release: v0.2.0")
        self.assertEqual(self.git(self.output, "cat-file", "-t", "v0.2.0"), "tag")
        self.assertEqual(result.stdout.splitlines()[-1], "git push origin main v0.2.0")

        # No local Cargo build cache directory created or used.
        self.assertFalse((xdg_cache / "multiverse").exists())
        self.assertFalse((self.work / ".cache/multiverse").exists())

        # Heavy checks ran over ssh with HERDR_* unset and remote host env untouched.
        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(
            [rec["cmd"] for rec in remote_records],
            ["cargo build --locked", "cargo test --workspace --locked", "python3 conformance/run_all.py"],
        )
        for rec in remote_records:
            self.assertEqual(rec["herdr_vars"], [])
            self.assertEqual(rec["cargo_build_jobs"], "4")
            self.assertEqual(rec["rust_test_threads"], "4")
            self.assertEqual(rec["cargo_home"], str(host_cargo_home))
            self.assertEqual(rec["cargo_target_dir"], str(host_cargo_target))
            self.assertEqual(rec["readme"], "public source\n")

        # Remote mv-export and lock cleaned up; nothing created <dir>/target.
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertFalse((remote_dir / "target").exists())
        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        self.assertEqual(len(ssh_calls), 8)
        self.assertTrue(all(call["host"] == "build-host" for call in ssh_calls))
        for call in ssh_calls:
            self.assertNotIn("CARGO_TARGET_DIR", call["remote_cmd"])
            self.assertNotIn("CARGO_HOME", call["remote_cmd"])
            self.assertNotIn("CARGO_BUILD_BUILD_DIR", call["remote_cmd"])

    def test_remote_mode_sync_failure_keeps_clone_unchanged(self):
        """A failing remote check during sync-public.sh aborts with FAIL,
        cleans up the remote export dir, creates no local build cache or
        remote target dir, and leaves the public clone untouched."""
        _, _, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote-sync-fail"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["FAIL_REMOTE_CHECK"] = "cargo test --workspace --locked"

        result = self.sync("0.2.0")
        self.assert_middle_failure_log(result)
        self.assertEqual(list(self.work.glob("multiverse-sync.*")), [])
        self.assertIn("FAIL: cargo test --workspace --locked", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        self.assert_unchanged()
        self.assertFalse((self.work / ".cache/multiverse").exists())
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertFalse((remote_dir / "target").exists())


class RemoteVerifyTests(ExportFixture):
    """Opt-in remote verify mode (MV_EXPORT_VERIFY=remote) for export-fresh.sh."""

    def test_remote_mode_runs_heavy_steps_via_ssh_and_not_locally(self):
        """Remote mode streams the export commit via ssh, runs the three
        heavy checks remotely with HERDR_* unset and resource caps, leaves the
        remote host's own Cargo environment untouched (never setting a target
        dir or unsetting CARGO_BUILD_BUILD_DIR, and never creating
        <dir>/target), removes the temporary remote export dir, and falls back
        to local gitleaks when none is on the remote PATH."""
        host_cargo_home = self.work / "host-cargo-home"
        host_cargo_target = self.work / "host-cargo-target"
        host_cargo_build = self.work / "host-cargo-build"
        ssh_log, remote_check_log, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_ambient_env={
                "CARGO_HOME": str(host_cargo_home),
                "CARGO_TARGET_DIR": str(host_cargo_target),
                "CARGO_BUILD_BUILD_DIR": str(host_cargo_build),
            },
        )
        remote_dir = self.work / "remote verify's dir"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["HERDR_BIN_PATH"] = "/must/not/reach/remote"
        self.env["HERDR_SOCKET_PATH"] = "/must/not/reach/remote"

        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for expected in (
            "PASS: cargo build --locked",
            "PASS: cargo test --workspace --locked",
            "PASS: conformance/run_all.py",
            "PASS: check-private-names.sh",
            "PASS: gitleaks dir scan",
            "PASS: remote cleanup",
            "PASS: tracked tree unchanged by checks",
            f"overall: PASS -- export at {self.output}",
        ):
            self.assertIn(expected, result.stdout)

        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        # lock, unpack, cargo build, cargo test, conformance, remote gitleaks probe, cleanup rm, cleanup rmdir
        self.assertEqual(len(ssh_calls), 8)
        self.assertTrue(all(call["host"] == "build-host" for call in ssh_calls))
        # Remote commands must never set CARGO_TARGET_DIR/CARGO_HOME or unset
        # CARGO_BUILD_BUILD_DIR unless explicitly overridden via env vars.
        for call in ssh_calls:
            self.assertNotIn("CARGO_TARGET_DIR", call["remote_cmd"])
            self.assertNotIn("CARGO_HOME", call["remote_cmd"])
            self.assertNotIn("CARGO_BUILD_BUILD_DIR", call["remote_cmd"])
            self.assertNotIn("/target", call["remote_cmd"])
        # Lock call passes empty stdin; unpack call streams the git archive; later calls pass empty stdin.
        self.assertEqual(ssh_calls[0]["stdin_len"], 0)
        self.assertGreater(ssh_calls[1]["stdin_len"], 0)
        with tarfile.open(ssh_calls[1]["stdin_file"], "r:") as tf:
            self.assertIn("README.md", tf.getnames())
            self.assertEqual(tf.extractfile("README.md").read(), b"public source\n")
        for call in ssh_calls[2:]:
            self.assertEqual(call["stdin_len"], 0)

        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(
            [rec["cmd"] for rec in remote_records],
            ["cargo build --locked", "cargo test --workspace --locked", "python3 conformance/run_all.py"],
        )
        remote_cwds = {rec["cwd"] for rec in remote_records}
        self.assertEqual(len(remote_cwds), 1)
        remote_work = Path(next(iter(remote_cwds)))
        self.assertEqual(remote_work, (remote_dir / "mv-export").resolve())
        self.assertFalse(remote_work.exists(), "remote mv-export dir must be removed after checks")
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertFalse((remote_dir / "target").exists())

        for rec in remote_records:
            self.assertEqual(rec["readme"], "public source\n")
            self.assertEqual(rec["cargo_build_jobs"], "4")
            self.assertEqual(rec["rust_test_threads"], "4")
            self.assertEqual(rec["cargo_home"], str(host_cargo_home))
            self.assertEqual(rec["cargo_target_dir"], str(host_cargo_target))
            self.assertEqual(rec["cargo_build_build_dir"], str(host_cargo_build))
            self.assertEqual(rec["herdr_vars"], [])

        # Local checks log only has light checks (private-names and local gitleaks fallback).
        local_logs = (self.work / "checks.log").read_text().splitlines()
        self.assertEqual(len(local_logs), 2)
        self.assertTrue(local_logs[0].startswith("private-names "))
        self.assertTrue(local_logs[1].startswith("gitleaks dir "))
        self.assertEqual(list(self.work.glob("multiverse-remote-export.*")), [])

    def test_remote_mode_cargo_home_and_target_dir_overrides(self):
        """When optional MV_EXPORT_VERIFY_CARGO_HOME and
        MV_EXPORT_VERIFY_TARGET_DIR are set, remote build/test/conformance
        commands export CARGO_HOME and CARGO_TARGET_DIR (without unsetting
        CARGO_BUILD_BUILD_DIR or creating <dir>/target)."""
        host_cargo_home = self.work / "host-default-cargo-home"
        host_cargo_target = self.work / "host-default-target"
        host_cargo_build = self.work / "host-default-build"
        override_cargo_home = self.work / "override cargo's home"
        override_target_dir = self.work / "override target's dir"
        ssh_log, remote_check_log, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_ambient_env={
                "CARGO_HOME": str(host_cargo_home),
                "CARGO_TARGET_DIR": str(host_cargo_target),
                "CARGO_BUILD_BUILD_DIR": str(host_cargo_build),
            },
        )
        remote_dir = self.work / "remote-override-verify"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["MV_EXPORT_VERIFY_CARGO_HOME"] = str(override_cargo_home)
        self.env["MV_EXPORT_VERIFY_TARGET_DIR"] = str(override_target_dir)

        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        # Calls 2..4 are cargo build, cargo test, conformance.
        for call in ssh_calls[2:5]:
            self.assertIn("export CARGO_HOME=", call["remote_cmd"])
            self.assertIn("export CARGO_TARGET_DIR=", call["remote_cmd"])
            self.assertNotIn("CARGO_BUILD_BUILD_DIR", call["remote_cmd"])
        # Lock, unpack, gitleaks probe, and cleanup must not set Cargo vars or <dir>/target.
        for call in (ssh_calls[0], ssh_calls[1], ssh_calls[5], ssh_calls[6], ssh_calls[7]):
            self.assertNotIn("CARGO_TARGET_DIR", call["remote_cmd"])
            self.assertNotIn("CARGO_HOME", call["remote_cmd"])

        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(len(remote_records), 3)
        for rec in remote_records:
            self.assertEqual(rec["cargo_home"], str(override_cargo_home))
            self.assertEqual(rec["cargo_target_dir"], str(override_target_dir))
            self.assertEqual(rec["cargo_build_build_dir"], str(host_cargo_build))
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertFalse((remote_dir / "target").exists())
        self.assertTrue((override_target_dir / "cached-artifact").exists())

    def test_remote_mode_runs_gitleaks_remotely_when_remote_binary_qualifies(self):
        """In remote mode, when a gitleaks binary at or above the pinned
        minimum is on the remote PATH, gitleaks scans the streamed tree on the
        remote host with the same PASS line without needing local gitleaks or
        docker."""
        docker_dir, docker_marker = self.install_failing_docker()
        ssh_log, remote_check_log, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_gitleaks_version="8.30.1",
        )
        # Drop local scanner_dir from PATH and expose failing docker instead.
        ssh_dir = self.work / "ssh-bin"
        self.env["PATH"] = f"{ssh_dir}:{self.tools_dir}:{docker_dir}"
        remote_dir = self.work / "remote-gitleaks-pass"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["HERDR_BIN_PATH"] = "/must/not/reach/remote"

        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(docker_marker.exists(), "docker must never be invoked")
        self.assertIn("PASS: gitleaks dir scan", result.stdout)
        self.assertIn(f"overall: PASS -- export at {self.output}", result.stdout)

        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(
            [rec["cmd"] for rec in remote_records],
            [
                "cargo build --locked",
                "cargo test --workspace --locked",
                "python3 conformance/run_all.py",
                "gitleaks dir . --config .gitleaks.toml -v",
            ],
        )
        # Remote gitleaks ran in the exact streamed export tree with HERDR_* unset.
        self.assertEqual(len({rec["cwd"] for rec in remote_records}), 1)
        self.assertEqual(remote_records[-1]["readme"], "public source\n")
        self.assertEqual(remote_records[-1]["herdr_vars"], [])
        # Local checks log only has private-names (gitleaks ran remotely).
        local_logs = (self.work / "checks.log").read_text().splitlines()
        self.assertEqual(len(local_logs), 1)
        self.assertTrue(local_logs[0].startswith("private-names "))
        # Streamed directory cleaned up after remote gitleaks finished.
        self.assertEqual(list(remote_dir.iterdir()), [])
        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        # lock, unpack, cargo build, cargo test, conformance, probe, remote gitleaks, cleanup rm, cleanup rmdir
        self.assertEqual(len(ssh_calls), 9)

    def test_remote_mode_remote_gitleaks_failure_does_not_fall_back_to_local(self):
        """When remote gitleaks is eligible and its scan fails, export-fresh.sh
        reports FAIL: gitleaks dir scan and does not fall back to local
        gitleaks."""
        _, remote_check_log, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_gitleaks_version="9.0.0",
        )
        remote_dir = self.work / "remote-gitleaks-fail"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["FAIL_REMOTE_CHECK"] = "gitleaks dir . --config .gitleaks.toml -v"

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("FAIL: gitleaks dir scan", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(remote_records[-1]["cmd"], "gitleaks dir . --config .gitleaks.toml -v")
        local_logs = (self.work / "checks.log").read_text().splitlines()
        self.assertEqual(len(local_logs), 1)
        self.assertTrue(local_logs[0].startswith("private-names "))
        self.assertEqual(list(remote_dir.iterdir()), [])

    def test_remote_mode_old_remote_gitleaks_falls_back_to_local(self):
        """When the remote host only has an older gitleaks binary, remote mode
        falls back to an eligible local gitleaks binary."""
        _, remote_check_log, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_gitleaks_version="8.18.1",
        )
        remote_dir = self.work / "remote-gitleaks-old"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)

        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("PASS: gitleaks dir scan", result.stdout)
        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(
            [rec["cmd"] for rec in remote_records],
            ["cargo build --locked", "cargo test --workspace --locked", "python3 conformance/run_all.py"],
        )
        local_logs = (self.work / "checks.log").read_text().splitlines()
        self.assertEqual(len(local_logs), 2)
        self.assertTrue(local_logs[1].startswith("gitleaks dir "))
        self.assertEqual(list(remote_dir.iterdir()), [])

    def test_remote_mode_no_gitleaks_anywhere_refuses_and_never_invokes_docker(self):
        """When neither remote nor local PATH has an eligible gitleaks binary,
        remote mode refuses with FAIL: gitleaks dir scan and an install message
        naming the minimum version, never invokes docker, and still cleans up."""
        docker_dir, docker_marker = self.install_failing_docker()
        _, _, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_gitleaks_version=None,
        )
        ssh_dir = self.work / "ssh-bin"
        self.env["PATH"] = f"{ssh_dir}:{self.tools_dir}:{docker_dir}"
        remote_dir = self.work / "remote-gitleaks-missing"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertFalse(docker_marker.exists(), "docker must never be invoked")
        self.assertIn("FAIL: gitleaks dir scan", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        self.assertIn("install", result.stderr.lower())
        self.assertIn("8.30.1", result.stderr)
        self.assertNotIn("docker", result.stderr.lower())
        self.assertEqual(list(remote_dir.iterdir()), [])

    def test_remote_mode_missing_host_or_dir_refused(self):
        """MV_EXPORT_VERIFY=remote without HOST or DIR (or with invalid
        values) refuses with exit 2 and never calls ssh or creates output."""
        ssh_log, _, _ = self.install_fake_ssh(fail_local_heavy=True)
        cases = [
            ("missing_both", {"MV_EXPORT_VERIFY": "remote"}),
            ("missing_dir", {"MV_EXPORT_VERIFY": "remote", "MV_EXPORT_VERIFY_HOST": "build-host"}),
            ("missing_host", {"MV_EXPORT_VERIFY": "remote", "MV_EXPORT_VERIFY_DIR": "/srv/verify"}),
            ("blank_host", {"MV_EXPORT_VERIFY": "remote", "MV_EXPORT_VERIFY_HOST": "   ", "MV_EXPORT_VERIFY_DIR": "/srv/verify"}),
            ("root_dir", {"MV_EXPORT_VERIFY": "remote", "MV_EXPORT_VERIFY_HOST": "build-host", "MV_EXPORT_VERIFY_DIR": "/"}),
            ("blank_cargo_home", {"MV_EXPORT_VERIFY": "remote", "MV_EXPORT_VERIFY_HOST": "build-host", "MV_EXPORT_VERIFY_DIR": "/srv/verify", "MV_EXPORT_VERIFY_CARGO_HOME": "   "}),
            ("blank_target_dir", {"MV_EXPORT_VERIFY": "remote", "MV_EXPORT_VERIFY_HOST": "build-host", "MV_EXPORT_VERIFY_DIR": "/srv/verify", "MV_EXPORT_VERIFY_TARGET_DIR": "   "}),
            ("invalid_mode", {"MV_EXPORT_VERIFY": "bogus"}),
        ]
        tracked_keys = (
            "MV_EXPORT_VERIFY",
            "MV_EXPORT_VERIFY_HOST",
            "MV_EXPORT_VERIFY_DIR",
            "MV_EXPORT_VERIFY_CARGO_HOME",
            "MV_EXPORT_VERIFY_TARGET_DIR",
        )
        for label, extra in cases:
            with self.subTest(case=label):
                saved = {k: self.env.get(k) for k in tracked_keys}
                for k in saved:
                    self.env.pop(k, None)
                self.env.update(extra)
                try:
                    result = self.export()
                finally:
                    for k, v in saved.items():
                        if v is None:
                            self.env.pop(k, None)
                        else:
                            self.env[k] = v
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertTrue(result.stderr.strip(), "refusal must print a clear message")
                self.assertFalse(ssh_log.exists(), "ssh must not be invoked on invalid config")
                self.assertFalse(self.output.exists(), "output dir must not be created on setup error")

    def test_remote_cargo_test_failure_yields_fail_and_cleans_up(self):
        """A failing remote `cargo test --workspace --locked` produces the
        same FAIL check line and overall FAIL status as local mode, still
        removes the remote mv-export working directory and lock, and never
        creates <dir>/target."""
        _, _, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote-fail"
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)
        self.env["FAIL_REMOTE_CHECK"] = "cargo test --workspace --locked"

        result = self.export()
        self.assert_middle_failure_log(result)
        self.assertIn("PASS: cargo build --locked", result.stdout)
        self.assertIn("FAIL: cargo test --workspace --locked", result.stdout)
        self.assertIn("PASS: conformance/run_all.py", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertFalse((remote_dir / "target").exists())

    def test_remote_interruption_releases_lock_and_keeps_log(self):
        self.install_fake_ssh()
        remote_dir = self.work / "remote-interrupted"
        self.enable_remote_mode(remote_dir)
        self.env["PAUSE_REMOTE_CHECK"] = "cargo test --workspace --locked"
        log = self.interrupt_export(signal.SIGTERM, self.work / "remote-ready")
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertIn("stderr: cargo test --workspace --locked", log.read_text())

    def enable_remote_mode(self, remote_dir):
        """Point export-fresh.sh at the fake ssh host and `remote_dir`."""
        self.env["MV_EXPORT_VERIFY"] = "remote"
        self.env["MV_EXPORT_VERIFY_HOST"] = "build-host"
        self.env["MV_EXPORT_VERIFY_DIR"] = str(remote_dir)

    def install_recording_local_gitleaks(self):
        """Replace the local fixture `gitleaks` with an eligible one that
        records every invocation, `version` included, and return the
        record's path."""
        marker = self.work / "local-gitleaks-invoked.log"
        gitleaks = self.scanner_dir / "gitleaks"
        gitleaks.write_text(
            '#!/bin/sh\n'
            f'printf "%s\\n" "$*" >> "{marker}"\n'
            'if [ "$1" = version ]; then printf "8.30.1\\n"; fi\n'
        )
        gitleaks.chmod(0o755)
        return marker

    def test_remote_gitleaks_probe_transport_failure_fails_without_local_fallback(self):
        """An ssh transport failure (exit 255) on the remote gitleaks probe
        is not proof the remote host lacks gitleaks: the scan fails, overall
        FAIL, and the eligible local gitleaks is never invoked.

        Revert mutation: restoring the probe to `ssh ... || true` (an empty
        reply read as 'absent') runs the local gitleaks and passes overall,
        failing this test."""
        ssh_log, _, _ = self.install_fake_ssh(
            fail_local_heavy=True,
            remote_gitleaks_version="8.30.1",
        )
        local_gitleaks = self.install_recording_local_gitleaks()
        remote_dir = self.work / "remote-probe-transport-failure"
        self.enable_remote_mode(remote_dir)
        self.env["FAKE_SSH_FAIL_ON"] = "command -v gitleaks"

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("FAIL: gitleaks dir scan", result.stdout)
        self.assertNotIn("PASS: gitleaks dir scan", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        self.assertIn("ssh exit 255", result.stderr)
        self.assertFalse(local_gitleaks.exists(), "local gitleaks must not run after a failed probe")
        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        failed = [call for call in ssh_calls if call["transport_failed"]]
        self.assertEqual(len(failed), 1)
        self.assertIn("command -v gitleaks", failed[0]["remote_cmd"])
        self.assertFalse(any("gitleaks dir" in call["remote_cmd"] for call in ssh_calls))
        self.assertIn("PASS: remote cleanup", result.stdout)
        self.assertEqual(list(remote_dir.iterdir()), [])

    def test_remote_unpack_transport_failure_stops_before_heavy_steps(self):
        """An ssh transport failure (exit 255) while streaming the export
        fails the run (exit 1, never overall PASS) before any remote build,
        test, or conformance step, and only the best-effort trap cleanup
        follows.

        Revert mutation: ignoring the unpack ssh status (`ssh ... || true`
        or dropping its `exit 1`) runs the heavy steps over ssh, failing
        the call-count and no-build-heading assertions."""
        ssh_log, remote_check_log, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote-unpack-transport-failure"
        self.enable_remote_mode(remote_dir)
        self.env["FAKE_SSH_FAIL_ON"] = "tar -x"

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("overall: PASS", result.stdout)
        self.assertNotIn("== cargo build --locked ==", result.stdout)
        self.assertIn("could not stream export to build-host:", result.stderr)
        self.assertFalse(remote_check_log.exists(), "no remote check may run after a failed unpack")
        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        # lock, failed unpack, then the EXIT trap's best-effort rm -rf and rmdir
        self.assertEqual(len(ssh_calls), 4)
        self.assertFalse(ssh_calls[0]["transport_failed"])
        self.assertIn("mv-export.lock", ssh_calls[0]["remote_cmd"])
        self.assertTrue(ssh_calls[1]["transport_failed"])
        self.assertIn("tar -x", ssh_calls[1]["remote_cmd"])
        self.assertIn("rm -rf", ssh_calls[2]["remote_cmd"])
        self.assertNotIn("tar -x", ssh_calls[2]["remote_cmd"])
        self.assertIn("rmdir", ssh_calls[3]["remote_cmd"])
        self.assertEqual(list(remote_dir.iterdir()), [])
        self.assertEqual(list(self.work.glob("multiverse-remote-export.*")), [])

    def test_remote_heavy_step_transport_failure_fails_that_check(self):
        """An ssh transport failure (exit 255) on the remote
        `cargo test --workspace --locked` step fails that check and the
        run, while the other heavy steps and the cleanup still pass.

        Revert mutation: discarding run_remote_step's ssh status (e.g.
        `... </dev/null || :`) reports PASS for the step that never ran,
        failing this test."""
        ssh_log, remote_check_log, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote-step-transport-failure"
        self.enable_remote_mode(remote_dir)
        self.env["FAKE_SSH_FAIL_ON"] = "cargo test"

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("PASS: cargo build --locked", result.stdout)
        self.assertIn("FAIL: cargo test --workspace --locked", result.stdout)
        self.assertIn("PASS: conformance/run_all.py", result.stdout)
        self.assertIn("PASS: remote cleanup", result.stdout)
        self.assertIn("overall: FAIL", result.stdout)
        remote_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(
            [rec["cmd"] for rec in remote_records],
            ["cargo build --locked", "python3 conformance/run_all.py"],
        )
        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        self.assertEqual([call["transport_failed"] for call in ssh_calls].count(True), 1)
        self.assertEqual(list(remote_dir.iterdir()), [])

    def test_remote_cleanup_transport_failure_fails_overall(self):
        """When only the final cleanup rm ssh fails (exit 255), every check
        still passes and the lock is released, but `FAIL: remote cleanup`
        makes overall FAIL, the error names mv-export left behind, and the
        EXIT trap does not retry it.

        Revert mutation: restoring cleanup_remote_work to only warn (with
        the normal path ignoring its status) prints overall PASS while
        mv-export stays behind, failing this test."""
        ssh_log, _, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote-cleanup-transport-failure"
        self.enable_remote_mode(remote_dir)
        # lock, unpack, cargo build, cargo test, conformance, gitleaks probe, cleanup rm, cleanup rmdir
        self.env["FAKE_SSH_FAIL_ON"] = "7"

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        for expected in (
            "PASS: cargo build --locked",
            "PASS: cargo test --workspace --locked",
            "PASS: conformance/run_all.py",
            "PASS: check-private-names.sh",
            "PASS: gitleaks dir scan",
            "FAIL: remote cleanup",
            "PASS: tracked tree unchanged by checks",
            f"overall: FAIL -- export at {self.output}",
        ):
            self.assertIn(expected, result.stdout)
        self.assertNotIn("overall: PASS", result.stdout)
        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        self.assertEqual(len(ssh_calls), 8)
        self.assertTrue(ssh_calls[6]["transport_failed"])
        self.assertIn("rm -rf", ssh_calls[6]["remote_cmd"])
        self.assertNotIn("tar -x", ssh_calls[6]["remote_cmd"])
        self.assertFalse(ssh_calls[7]["transport_failed"])
        self.assertIn("rmdir", ssh_calls[7]["remote_cmd"])
        left_behind = list(remote_dir.iterdir())
        self.assertEqual(left_behind, [remote_dir / "mv-export"])
        self.assertIn(f"could not remove remote directory {left_behind[0]}", result.stderr)
        self.assertIn("ssh exit 255", result.stderr)

    def test_remote_workspace_path_is_fixed_across_commits(self):
        """Two remote exports of different commits both unpack and run checks
        in the single fixed <dir>/mv-export path so Cargo's shared build-dir
        reuses one build tree.

        Revert note: restoring per-commit mv-export-<commit>-<pid> workspace
        paths makes the two runs use different cwds, failing this test."""
        _, remote_check_log, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote fixed's dir"
        self.enable_remote_mode(remote_dir)

        first_commit = self.git(self.source, "rev-parse", "HEAD")
        first = self.export()
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        first_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        remote_check_log.unlink()
        self.assertEqual(
            {rec["cwd"] for rec in first_records},
            {str((remote_dir / "mv-export").resolve())},
        )
        self.assertEqual({rec["readme"] for rec in first_records}, {"public source\n"})
        self.assertEqual(list(remote_dir.iterdir()), [])

        (self.source / "README.md").write_text("second release commit\n")
        self.git(self.source, "add", "README.md")
        self.git(self.source, "commit", "-q", "-m", "second commit")
        second_commit = self.git(self.source, "rev-parse", "HEAD")
        self.assertNotEqual(first_commit, second_commit)

        self.output = self.work / "public export's second files"
        second = self.export()
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        second_records = [json.loads(line) for line in remote_check_log.read_text().splitlines()]
        self.assertEqual(
            {rec["cwd"] for rec in second_records},
            {str((remote_dir / "mv-export").resolve())},
        )
        self.assertEqual({rec["readme"] for rec in second_records}, {"second release commit\n"})
        self.assertEqual(list(remote_dir.iterdir()), [])

    def test_remote_held_lock_refuses_before_unpack_and_leaves_state_untouched(self):
        """A pre-existing <dir>/mv-export.lock refuses before any unpack,
        prints the exact rmdir command for a stale lock, and leaves both the
        lock and any existing mv-export workspace completely untouched.

        Revert note: skipping the atomic mkdir lock check or removing an
        unowned lock in the EXIT trap unpacks over or deletes the lock/sentinel,
        failing this test."""
        ssh_log, remote_check_log, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote lock's dir"
        lock_dir = remote_dir / "mv-export.lock"
        existing_work = remote_dir / "mv-export"
        lock_dir.mkdir(parents=True)
        existing_work.mkdir(parents=True)
        sentinel = existing_work / "in-flight.txt"
        sentinel.write_text("do not touch\n")
        self.enable_remote_mode(remote_dir)

        result = self.export()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("overall: PASS", result.stdout)
        self.assertNotIn("== cargo build --locked ==", result.stdout)
        expected_quoted = "'" + str(lock_dir).replace("'", "'\\''") + "'"
        self.assertIn(f"rmdir -- {expected_quoted}", result.stderr)
        self.assertIn("already held", result.stderr)
        self.assertFalse(remote_check_log.exists(), "no remote check may run when lock is held")

        ssh_calls = [json.loads(line) for line in ssh_log.read_text().splitlines()]
        self.assertEqual(len(ssh_calls), 1, "only the lock probe ssh call may run")
        self.assertEqual(ssh_calls[0]["stdin_len"], 0)
        self.assertIn("BatchMode=yes", ssh_calls[0]["argv"])
        self.assertIn("ClearAllForwardings=yes", ssh_calls[0]["argv"])
        self.assertNotIn("tar -x", ssh_calls[0]["remote_cmd"])
        self.assertNotIn("rm -rf", ssh_calls[0]["remote_cmd"])
        self.assertTrue(lock_dir.is_dir(), "held lock must not be removed automatically")
        self.assertEqual(sentinel.read_text(), "do not touch\n")
        self.assertEqual(list(self.work.glob("multiverse-remote-export.*")), [])

    def test_remote_lock_released_on_success_check_failure_and_cleanup_failure(self):
        """The remote mv-export.lock is released on a passing run, on a
        failing remote check, and even when remote workspace cleanup fails.

        Revert note: omitting rmdir from cleanup_remote_work or skipping
        rmdir after rm -rf fails leaves mv-export.lock behind, failing this test."""
        _, _, _ = self.install_fake_ssh(fail_local_heavy=True)
        remote_dir = self.work / "remote-lock-release"
        lock_dir = remote_dir / "mv-export.lock"
        work_dir = remote_dir / "mv-export"
        self.enable_remote_mode(remote_dir)

        with self.subTest(outcome="success"):
            self.output = self.work / "out-lock-success"
            result = self.export()
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertFalse(lock_dir.exists(), "lock must be released on success")
            self.assertFalse(work_dir.exists())

        with self.subTest(outcome="failing_check"):
            self.output = self.work / "out-lock-check-fail"
            self.env["FAIL_REMOTE_CHECK"] = "cargo test --workspace --locked"
            try:
                result = self.export()
            finally:
                self.env.pop("FAIL_REMOTE_CHECK", None)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("FAIL: cargo test --workspace --locked", result.stdout)
            self.assertFalse(lock_dir.exists(), "lock must be released on failing check")
            self.assertFalse(work_dir.exists())

        with self.subTest(outcome="cleanup_failure"):
            self.output = self.work / "out-lock-cleanup-fail"
            real_rm = shutil.which("rm")
            remote_rm = Path(self.env["REMOTE_TOOLS_DIR"]) / "rm"
            remote_rm.unlink()
            remote_rm.write_text(
                '#!/bin/sh\n'
                f'if [ -f "{work_dir}/README.md" ]; then\n'
                '    echo "simulated remote rm failure" >&2\n'
                '    exit 1\n'
                'fi\n'
                f'exec "{real_rm}" "$@"\n'
            )
            remote_rm.chmod(0o755)
            result = self.export()
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("FAIL: remote cleanup", result.stdout)
            self.assertIn("overall: FAIL", result.stdout)
            self.assertFalse(lock_dir.exists(), "lock must be released even when rm -rf fails")
            self.assertTrue(work_dir.is_dir(), "simulated rm failure should leave mv-export behind")

    def test_remote_cleanup_failure_still_fails_run(self):
        """A remote cleanup failure — whether rm -rf exits nonzero on the
        remote host or rmdir fails to release the lock — reports FAIL: remote
        cleanup and exits 1 with overall: FAIL.

        Revert note: ignoring rm -rf or rmdir status in cleanup_remote_work
        reports PASS: remote cleanup and overall PASS, failing this test."""
        with self.subTest(failure="rm_nonzero"):
            _, _, _ = self.install_fake_ssh(fail_local_heavy=True)
            remote_dir = self.work / "remote-cleanup-rm-fail"
            work_dir = remote_dir / "mv-export"
            lock_dir = remote_dir / "mv-export.lock"
            self.enable_remote_mode(remote_dir)
            self.output = self.work / "out-cleanup-rm-fail"
            real_rm = shutil.which("rm")
            remote_rm = Path(self.env["REMOTE_TOOLS_DIR"]) / "rm"
            remote_rm.unlink()
            remote_rm.write_text(
                '#!/bin/sh\n'
                f'if [ -f "{work_dir}/README.md" ]; then\n'
                '    echo "cannot unlink workspace" >&2\n'
                '    exit 1\n'
                'fi\n'
                f'exec "{real_rm}" "$@"\n'
            )
            remote_rm.chmod(0o755)

            result = self.export()
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("FAIL: remote cleanup", result.stdout)
            self.assertIn("overall: FAIL", result.stdout)
            self.assertNotIn("overall: PASS", result.stdout)
            self.assertIn(f"could not remove remote directory {work_dir}", result.stderr)
            self.assertFalse(lock_dir.exists())

        with self.subTest(failure="rmdir_transport_fail"):
            # Restore real rm symlink and fail the rmdir lock-release call.
            remote_rm = Path(self.env["REMOTE_TOOLS_DIR"]) / "rm"
            remote_rm.unlink()
            remote_rm.symlink_to(shutil.which("rm"))
            remote_dir = self.work / "remote-cleanup-rmdir-fail"
            lock_dir = remote_dir / "mv-export.lock"
            self.enable_remote_mode(remote_dir)
            self.output = self.work / "out-cleanup-rmdir-fail"
            self.env["FAKE_SSH_FAIL_ON"] = "rmdir --"
            try:
                result = self.export()
            finally:
                self.env.pop("FAKE_SSH_FAIL_ON", None)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("FAIL: remote cleanup", result.stdout)
            self.assertIn("overall: FAIL", result.stdout)
            self.assertNotIn("overall: PASS", result.stdout)
            self.assertIn(f"could not remove remote verify lock {lock_dir}", result.stderr)
            expected_quoted = "'" + str(lock_dir).replace("'", "'\\''") + "'"
            self.assertIn(f"rmdir -- {expected_quoted}", result.stderr)
            self.assertTrue(lock_dir.is_dir())

    def test_default_mode_unchanged_with_ssh_on_path(self):
        """When MV_EXPORT_VERIFY is unset, export-fresh.sh runs all checks
        locally and never invokes ssh, keeping default behavior unchanged."""
        ssh_log, remote_check_log, _ = self.install_fake_ssh(fail_local_heavy=False)

        result = self.export()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(ssh_log.exists(), "default mode must never call ssh")
        self.assertFalse(remote_check_log.exists(), "default mode must never run remote checks")
        log_lines = (self.work / "checks.log").read_text().splitlines()
        self.assertEqual(log_lines[:3], [
            "cargo build --locked",
            "cargo test --workspace --locked",
            "python3 conformance/run_all.py",
        ])
        self.assertEqual(len(log_lines), 5)
        self.assertIn(f"overall: PASS -- export at {self.output}", result.stdout)


if __name__ == "__main__":
    unittest.main()
