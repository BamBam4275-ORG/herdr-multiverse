#!/usr/bin/env python3
"""Local gate and signed-receipt regressions.

Uses isolated throwaway git repos and PATH shims for cargo/rustc/python3 so
these tests never run real cargo and never mutate the checkout.

Schema and policy tests run using real minisign when installed, or a
deterministic minisign PATH shim when absent, so every schema/expiry/order/
artifact rejection executes on every host. Real cryptographic minisign tests
skip only when minisign is absent and MV_TEST_REQUIRE_MINISIGN is unset, and
print a visible SKIP count.

Run with: python3 scripts/ci/test_gate.py
"""

from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


REPO = Path(__file__).resolve().parents[2]
GATE = REPO / "scripts/ci/gate.sh"
VERIFY = REPO / "scripts/ci/verify-gate.sh"
PRE_PUSH = REPO / "scripts/hooks/pre-push"
CHECK_PRIVATE_NAMES = REPO / "scripts/check-private-names.sh"
GITLEAKS_VERSION_SCRIPT = REPO / "scripts/release/gitleaks-version.sh"

REQUIRED_NAMES = (
    "cargo-build",
    "cargo-fmt",
    "cargo-clippy",
    "cargo-test",
    "conformance",
    "cargo-doc",
    "cargo-deny",
    "test-plugin",
    "private-names",
)

EXPECTED_SHIM_CHECKS = (
    "cargo build --workspace --locked",
    "cargo fmt --all -- --check",
    "cargo clippy --workspace --all-targets --all-features --locked -- -D warnings",
    "cargo test --workspace --all-features --locked --no-fail-fast",
    "python3 conformance/run_all.py",
    "cargo doc --workspace --all-features --no-deps --locked",
    "cargo deny check",
    "python3 scripts/test_plugin.py",
)

FAIL_ENV_BY_INDEX = (
    "MV_GATE_TEST_EXIT_BUILD",
    "MV_GATE_TEST_EXIT_FMT",
    "MV_GATE_TEST_EXIT_CLIPPY",
    "MV_GATE_TEST_EXIT_TEST",
    "MV_GATE_TEST_EXIT_CONFORMANCE",
    "MV_GATE_TEST_EXIT_DOC",
    "MV_GATE_TEST_EXIT_DENY",
    "MV_GATE_TEST_EXIT_PLUGIN",
)

HAVE_MINISIGN = shutil.which("minisign") is not None
_MINISIGN_SKIPS = 0


def setUpModule():
    global _MINISIGN_SKIPS
    _MINISIGN_SKIPS = 0


def tearDownModule():
    if _MINISIGN_SKIPS:
        sys.stderr.write(
            f"SKIP: {_MINISIGN_SKIPS} minisign test(s) skipped in "
            "scripts/ci/test_gate.py (minisign not installed; set "
            "MV_TEST_REQUIRE_MINISIGN=1 to fail instead)\n"
        )


def _minisign_required(env=None):
    env = os.environ if env is None else env
    raw = env.get("MV_TEST_REQUIRE_MINISIGN", "").strip().lower()
    return bool(raw) and raw not in ("0", "false")


def _path_without(*binaries):
    """PATH entries that do not contain any executable named in `binaries`."""
    parts = []
    for part in os.environ.get("PATH", os.defpath).split(os.pathsep):
        if part and not any((Path(part) / binary).exists() for binary in binaries):
            parts.append(part)
    return os.pathsep.join(parts)


def _utc_iso(dt):
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _set_receipt_times(data, stamp):
    """Set started_at, finished_at, and created_at to one timestamp, keeping
    the receipt consistent with what gate.sh writes."""
    data["started_at"] = stamp
    data["finished_at"] = stamp
    data["created_at"] = stamp


class _GateFixtureBase(unittest.TestCase):
    """Shared isolated fixture: clean throwaway git repo, cargo/rustc/python3/date
    shims, private-names deny-list, and optional deterministic minisign shim
    (used only when subclasses opt in and real minisign is absent)."""

    USE_MINISIGN_SHIM_IF_ABSENT = True

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mv-gate-test-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.home = self.work / "home"
        self.home.mkdir()
        self.receipts = self.work / "receipts"
        self.receipts.mkdir()
        self.keys = self.work / "keys"
        self.keys.mkdir()
        self.tools = self.work / "tools"
        self.tools.mkdir()
        self.artifacts_dir = self.work / "artifacts"
        self.artifacts_dir.mkdir()
        self.check_log_path = self.work / "checks.log"
        self.env_log_path = self.work / "env.log"
        self.key_file = self.keys / "gate.key"
        self.pub_file = self.keys / "gate.pub"
        self.private_names_file = self.work / "private-names.txt"
        self.private_names_file.write_text("# fixture deny-list\nExampleForbiddenGateToken\n")
        fake_herdr = self.home / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\nexit 99\n")
        fake_herdr.chmod(0o755)
        self._write_shims()
        self.repo = self._make_clean_repo()
        self.gate_script = self.repo / "scripts/ci/gate.sh"
        self.verify_script = self.repo / "scripts/ci/verify-gate.sh"
        path_tail = _path_without("cargo", "rustc")
        if self.USE_MINISIGN_SHIM_IF_ABSENT and not HAVE_MINISIGN:
            self._write_minisign_shim()
        self.env = {
            "PATH": str(self.tools) + os.pathsep + path_tail,
            "HOME": str(self.home),
            "TMPDIR": str(self.work),
            "REAL_PYTHON": sys.executable,
            "MV_GATE_TEST_LOG": str(self.check_log_path),
            "MV_GATE_TEST_ENV_LOG": str(self.env_log_path),
            # An hour old, so verify-gate.sh's own clock read may step back
            # without putting the receipt in the future.
            "MV_GATE_TEST_DATE": _utc_iso(datetime.now(timezone.utc) - timedelta(hours=1)),
            "MV_GATE_KEY_FILE": str(self.key_file),
            "MV_GATE_RECEIPT_DIR": str(self.receipts),
            "MV_GATE_HOST_ROLE": "test-runner",
            "MV_PRIVATE_NAMES": str(self.private_names_file),
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.work / "plugin-config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.work / "plugin-state"),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_AUTHOR_NAME": "Gate Test",
            "GIT_AUTHOR_EMAIL": "gate-test@example.invalid",
            "GIT_COMMITTER_NAME": "Gate Test",
            "GIT_COMMITTER_EMAIL": "gate-test@example.invalid",
        }
        (self.work / "plugin-config").mkdir()
        (self.work / "plugin-state").mkdir()
        self._write_placeholder_key()

    def _make_clean_repo(self):
        repo = self.work / "gate-repo"
        (repo / "scripts/ci").mkdir(parents=True)
        shutil.copy2(GATE, repo / "scripts/ci/gate.sh")
        shutil.copy2(VERIFY, repo / "scripts/ci/verify-gate.sh")
        shutil.copy2(CHECK_PRIVATE_NAMES, repo / "scripts/check-private-names.sh")
        (repo / ".gitignore").write_text("/target/\n/bin/\n/.multiverse/\n__pycache__/\nignored.tmp\n")
        (repo / "note.txt").write_text("clean fixture source\n")
        git_env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": str(self.home),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "Gate Test",
            "GIT_AUTHOR_EMAIL": "gate-test@example.invalid",
            "GIT_COMMITTER_NAME": "Gate Test",
            "GIT_COMMITTER_EMAIL": "gate-test@example.invalid",
        }
        subprocess.run(
            ["git", "init", "-q", "-b", "main", str(repo)],
            env=git_env,
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        subprocess.run(
            ["git", "-C", str(repo), "config", "commit.gpgsign", "false"],
            env=git_env,
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        subprocess.run(
            ["git", "-C", str(repo), "add", "-A"],
            env=git_env,
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        subprocess.run(
            ["git", "-C", str(repo), "commit", "-q", "-m", "fixture"],
            env=git_env,
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        return repo

    def _write_shims(self):
        """cargo/python3/rustc shims: record check argv, fake --version/-vV,
        never invoke a real build. The date shim gives gate.sh one fixed
        stamp, so a host clock stepping back mid-run cannot put finished_at
        before started_at."""
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ] || [ "$1" = "-V" ]; then\n'
            '    printf "cargo 1.99.1 (test)\\n"\n'
            "    exit 0\n"
            "fi\n"
            'printf "cargo %s\\n" "$*" >> "$MV_GATE_TEST_LOG"\n'
            'case "$*" in\n'
            '  "build --workspace --locked")\n'
            '    exit "${MV_GATE_TEST_EXIT_BUILD:-0}" ;;\n'
            '  "fmt --all -- --check")\n'
            '    exit "${MV_GATE_TEST_EXIT_FMT:-0}" ;;\n'
            '  "clippy --workspace --all-targets --all-features --locked -- -D warnings")\n'
            '    exit "${MV_GATE_TEST_EXIT_CLIPPY:-0}" ;;\n'
            '  "test --workspace --all-features --locked --no-fail-fast")\n'
            '    exit "${MV_GATE_TEST_EXIT_TEST:-0}" ;;\n'
            '  "doc --workspace --all-features --no-deps --locked")\n'
            '    printf "RUSTDOCFLAGS=%s\\n" "${RUSTDOCFLAGS-}" >> "$MV_GATE_TEST_ENV_LOG"\n'
            '    exit "${MV_GATE_TEST_EXIT_DOC:-0}" ;;\n'
            '  "deny check")\n'
            '    exit "${MV_GATE_TEST_EXIT_DENY:-0}" ;;\n'
            "  *)\n"
            '    printf "cargo shim: unexpected invocation: cargo %s\\n" "$*" >&2\n'
            "    exit 99 ;;\n"
            "esac\n"
        )
        cargo.chmod(0o755)
        python3 = self.tools / "python3"
        python3.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ] || [ "$1" = "-V" ]; then\n'
            '    printf "Python 3.12.0\\n"\n'
            "    exit 0\n"
            "fi\n"
            'if [ "$1" = "-" ] || [ "$1" = "-c" ]; then\n'
            '    exec "$REAL_PYTHON" "$@"\n'
            "fi\n"
            'printf "python3 %s\\n" "$*" >> "$MV_GATE_TEST_LOG"\n'
            'case "$1" in\n'
            "  conformance/run_all.py|*/conformance/run_all.py)\n"
            '    exit "${MV_GATE_TEST_EXIT_CONFORMANCE:-0}" ;;\n'
            "  scripts/test_plugin.py|*/scripts/test_plugin.py)\n"
            '    printf "MV_TEST_PLUGIN_REQUIRE_CLI=%s\\n" '
            '"${MV_TEST_PLUGIN_REQUIRE_CLI-}" >> "$MV_GATE_TEST_ENV_LOG"\n'
            '    exit "${MV_GATE_TEST_EXIT_PLUGIN:-0}" ;;\n'
            "  *)\n"
            '    printf "python3 shim: unexpected invocation: python3 %s\\n" "$*" >&2\n'
            "    exit 99 ;;\n"
            "esac\n"
        )
        python3.chmod(0o755)
        rustc = self.tools / "rustc"
        rustc.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ] || [ "$1" = "-V" ]; then\n'
            '    printf "rustc 1.99.1 (test)\\n"\n'
            "    exit 0\n"
            "fi\n"
            'if [ "$1" = "-vV" ]; then\n'
            '    printf "rustc 1.99.1 (test)\\nhost: x86_64-unknown-linux-gnu\\n"\n'
            "    exit 0\n"
            "fi\n"
            'printf "rustc shim: unexpected invocation: rustc %s\\n" "$*" >&2\n'
            "exit 99\n"
        )
        rustc.chmod(0o755)
        date = self.tools / "date"
        date.write_text(
            "#!/bin/sh\n"
            'if [ "$*" = "-u +%Y-%m-%dT%H:%M:%SZ" ]; then\n'
            '    printf "%s\\n" "$MV_GATE_TEST_DATE"\n'
            "    exit 0\n"
            "fi\n"
            'printf "date shim: unexpected invocation: date %s\\n" "$*" >&2\n'
            "exit 99\n"
        )
        date.chmod(0o755)

    def _write_minisign_shim(self):
        """Deterministic minisign shim for schema/policy tests when real
        minisign is absent from the host."""
        minisign = self.tools / "minisign"
        minisign.write_text(
            f"#!{sys.executable}\n"
            "import hashlib, os, secrets, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "def opt(flag):\n"
            "    i = args.index(flag)\n"
            "    return args[i + 1]\n"
            "if '-G' in args:\n"
            "    token = secrets.token_hex(16)\n"
            "    Path(opt('-p')).write_text(f'untrusted comment: test pub\\n{token}\\n')\n"
            "    Path(opt('-s')).write_text(f'untrusted comment: test sec\\n{token}\\n')\n"
            "    sys.exit(0)\n"
            "if '-S' in args:\n"
            "    if os.environ.get('MV_GATE_TEST_FAIL_SIGN') == '1':\n"
            "        sys.stderr.write('minisign shim: forced signing failure\\n')\n"
            "        sys.exit(1)\n"
            "    token = Path(opt('-s')).read_text().splitlines()[-1].strip()\n"
            "    payload = Path(opt('-m')).read_bytes()\n"
            "    sig = hashlib.sha256(token.encode() + b':' + payload).hexdigest()\n"
            "    Path(opt('-x')).write_text(f'untrusted comment: test sig\\n{sig}\\n')\n"
            "    sys.exit(0)\n"
            "if '-Vm' in args:\n"
            "    msg = opt('-Vm')\n"
            "    token = Path(opt('-p')).read_text().splitlines()[-1].strip()\n"
            "    payload = Path(msg).read_bytes()\n"
            "    want = hashlib.sha256(token.encode() + b':' + payload).hexdigest()\n"
            "    got = Path(opt('-x')).read_text().splitlines()[-1].strip()\n"
            "    sys.exit(0 if got == want else 1)\n"
            "sys.stderr.write(f'minisign shim: unexpected args {args}\\n')\n"
            "sys.exit(99)\n"
        )
        minisign.chmod(0o755)

    def _write_placeholder_key(self):
        self.key_file.write_text("placeholder-not-a-minisign-key\n")
        self.key_file.chmod(0o600)

    def gate_env(self, extra=None, unset=()):
        """Isolated environment overlaid with this test's fixtures."""
        env = os.environ.copy()
        for var in (
            "HERDR_PANE_ID",
            "HERDR_SOCKET_PATH",
            "MV_REQUIRE_GATE",
            "MV_TEST_PLUGIN_REQUIRE_CLI",
            "MV_GATE_MAX_AGE_HOURS",
            "MV_GATE_MAX_RUN_HOURS",
            "MV_GATE_ARTIFACTS",
            "MV_GATE_ARTIFACTS_DIR",
            "MV_GATE_PUBLIC_KEY",
            "MV_GATE_TARGET",
            "MV_PRIVATE_NAMES",
            "MV_GATE_TEST_FAIL_SIGN",
        ):
            env.pop(var, None)
        env.update(self.env)
        if extra:
            env.update(extra)
        for var in unset:
            env.pop(var, None)
        return env

    def run_gate(self, extra=None, unset=()):
        """Run gate.sh from the throwaway repo with fixture PATH/env."""
        if self.check_log_path.exists():
            self.check_log_path.unlink()
        if self.env_log_path.exists():
            self.env_log_path.unlink()
        return subprocess.run(
            ["sh", str(self.gate_script)],
            cwd=str(self.repo),
            env=self.gate_env(extra=extra, unset=unset),
            text=True,
            capture_output=True,
            check=False, stdin=subprocess.DEVNULL, timeout=30,
        )

    def run_verify(self, commit, pubkey=None, extra=None, unset=()):
        """Run verify-gate.sh for `commit` using this test's receipt dir."""
        args = ["sh", str(self.verify_script), commit]
        if pubkey is not None:
            args.append(str(pubkey))
        return subprocess.run(
            args,
            cwd=str(self.repo),
            env=self.gate_env(extra=extra, unset=unset),
            text=True,
            capture_output=True,
            check=False, stdin=subprocess.DEVNULL, timeout=30,
        )

    def check_log(self):
        if not self.check_log_path.exists():
            return []
        return self.check_log_path.read_text().splitlines()

    def env_log(self):
        if not self.env_log_path.exists():
            return []
        return self.env_log_path.read_text().splitlines()

    def head_commit(self):
        return subprocess.check_output(
            ["git", "-C", str(self.repo), "rev-parse", "HEAD"],
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        ).strip()

    def receipt_path(self, commit=None):
        return self.receipts / (commit or self.head_commit()) / "receipt.json"

    def assert_no_key_leak(self, result):
        """Key file contents must never appear on stdout or stderr."""
        combined = result.stdout + result.stderr
        if self.key_file.exists():
            body = self.key_file.read_text()
            if body.strip() and "placeholder" not in body:
                self.assertNotIn(body, combined)
                for line in body.splitlines():
                    if len(line) >= 16:
                        self.assertNotIn(line, combined)

    def assert_no_receipt(self, commit=None):
        path = self.receipt_path(commit)
        self.assertFalse(path.exists(), path)
        self.assertFalse(Path(str(path) + ".minisig").exists())

    def require_minisign(self, env=None):
        """Skip, or fail when MV_TEST_REQUIRE_MINISIGN is set, when real
        minisign is not on PATH."""
        global _MINISIGN_SKIPS
        if HAVE_MINISIGN:
            return
        message = (
            "minisign is not installed; install minisign to run "
            "real cryptographic signed-receipt tests"
        )
        if _minisign_required(env=env):
            self.fail(message + " (MV_TEST_REQUIRE_MINISIGN is set)")
        _MINISIGN_SKIPS += 1
        self.skipTest(message)

    def generate_keypair(self, dest=None, require_real=False):
        """Throwaway unencrypted keypair in `dest` or self.keys."""
        if require_real:
            self.require_minisign()
        dest = dest or self.keys
        dest.mkdir(parents=True, exist_ok=True)
        pub = dest / "gate.pub"
        sec = dest / "gate.key"
        result = subprocess.run(
            ["minisign", "-G", "-p", str(pub), "-s", str(sec), "-W"],
            capture_output=True,
            text=True,
            check=False,
            env=self.gate_env(), stdin=subprocess.DEVNULL, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        sec.chmod(0o600)
        self.pub_file = pub
        self.key_file = sec
        self.env["MV_GATE_KEY_FILE"] = str(sec)
        return pub, sec

    def sign_receipt(self, receipt, secret):
        """Re-sign `receipt` with `secret` after a test mutates it."""
        sig = Path(str(receipt) + ".minisig")
        result = subprocess.run(
            ["minisign", "-S", "-s", str(secret), "-m", str(receipt), "-x", str(sig)],
            capture_output=True,
            text=True,
            check=False,
            env=self.gate_env(),
            stdin=subprocess.DEVNULL, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class GateTests(_GateFixtureBase):
    """scripts/ci/gate.sh flow, clean-tree enforcement, private-names, and
    artifact capture."""

    def test_scripts_are_valid_posix_sh(self):
        """sh -n accepts every shell script this slice writes or wires."""
        for path in (GATE, VERIFY, PRE_PUSH, CHECK_PRIVATE_NAMES):
            with self.subTest(path=str(path.relative_to(REPO))):
                result = subprocess.run(
                    ["sh", "-n", str(path)],
                    text=True,
                    capture_output=True,
                    check=False, stdin=subprocess.DEVNULL, timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_every_check_runs_once_in_order(self):
        """Every required check runs once in canonical order, receipt carries
        required metadata, and verify-gate.sh accepts it."""
        pub, _sec = self.generate_keypair()
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_no_key_leak(result)
        self.assertEqual(self.check_log(), list(EXPECTED_SHIM_CHECKS), result.stderr)
        for line in EXPECTED_SHIM_CHECKS:
            self.assertEqual(self.check_log().count(line), 1, line)
        self.assertIn("RUSTDOCFLAGS=-D warnings", self.env_log())
        self.assertIn("MV_TEST_PLUGIN_REQUIRE_CLI=1", self.env_log())
        receipt = json.loads(self.receipt_path().read_text())
        self.assertEqual(receipt["schema_version"], 1)
        self.assertEqual(receipt["commit"], self.head_commit())
        self.assertEqual(receipt["host_role"], "test-runner")
        self.assertEqual(receipt["target"], "x86_64-unknown-linux-gnu")
        self.assertTrue(receipt["created_at"].endswith("Z"))
        self.assertTrue(receipt["toolchain"]["rustc"])
        self.assertTrue(receipt["toolchain"]["cargo"])
        self.assertTrue(receipt["toolchain"]["python3"])
        names = [item["name"] for item in receipt["commands"]]
        self.assertEqual(names, list(REQUIRED_NAMES))
        self.assertTrue(all(item["exit_code"] == 0 for item in receipt["commands"]))
        verified = self.run_verify(self.head_commit(), pub)
        self.assertEqual(verified.returncode, 0, verified.stdout + verified.stderr)

    def test_dirty_tracked_file_refused_before_any_check(self):
        """Both unstaged and staged modifications to a tracked file are
        refused before any check runs and write no receipt."""
        self.generate_keypair()
        note = self.repo / "note.txt"
        note.write_text("modified tracked source\n")
        unstaged = self.run_gate()
        self.assertEqual(unstaged.returncode, 2, unstaged.stdout + unstaged.stderr)
        self.assertIn("dirty", unstaged.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

        subprocess.run(
            ["git", "-C", str(self.repo), "add", "note.txt"],
            env=self.gate_env(),
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        staged = self.run_gate()
        self.assertEqual(staged.returncode, 2, staged.stdout + staged.stderr)
        self.assertIn("dirty", staged.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

    def test_untracked_file_refused_before_any_check_while_ignored_allowed(self):
        """An untracked non-ignored file is refused before any check runs; a
        gitignored file is still allowed."""
        pub, _sec = self.generate_keypair()
        untracked = self.repo / "stray-untracked.txt"
        untracked.write_text("not committed\n")
        result = self.run_gate()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("dirty", result.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

        untracked.unlink()
        (self.repo / "ignored.tmp").write_text("gitignored build scratch\n")
        clean = self.run_gate()
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        verified = self.run_verify(self.head_commit(), pub)
        self.assertEqual(verified.returncode, 0, verified.stdout + verified.stderr)

    def test_nonzero_stops_and_writes_no_receipt(self):
        """Any nonzero check stops the gate, skips later checks, and writes
        no receipt."""
        self.generate_keypair()
        for index, fail_env in enumerate(FAIL_ENV_BY_INDEX):
            with self.subTest(fail=EXPECTED_SHIM_CHECKS[index]):
                extra = {fail_env: "3"}
                result = self.run_gate(extra=extra)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertEqual(self.check_log(), list(EXPECTED_SHIM_CHECKS[: index + 1]))
                self.assert_no_receipt()
                self.assert_no_key_leak(result)

    def test_private_names_hit_and_invalid_ere_fail_and_write_no_receipt(self):
        """A private-name match or invalid regex fails the private-names gate
        check and writes no receipt."""
        self.generate_keypair()
        self.private_names_file.write_text("clean fixture source\n")
        hit = self.run_gate()
        self.assertEqual(hit.returncode, 1, hit.stdout + hit.stderr)
        self.assertIn("check-private-names", hit.stderr)
        self.assertEqual(self.check_log(), list(EXPECTED_SHIM_CHECKS))
        self.assert_no_receipt()

        self.private_names_file.write_text("zzzunmatched(\n")
        invalid = self.run_gate()
        self.assertEqual(invalid.returncode, 1, invalid.stdout + invalid.stderr)
        self.assertIn("check-private-names", invalid.stderr)
        self.assert_no_receipt()

    def test_private_names_unset_missing_or_empty_refused(self):
        """gate.sh refuses to silently skip private-names when the deny-list
        is unset, missing, or empty."""
        self.generate_keypair()
        unset_res = self.run_gate(unset=("MV_PRIVATE_NAMES",))
        self.assertEqual(unset_res.returncode, 2, unset_res.stdout + unset_res.stderr)
        self.assertIn("MV_PRIVATE_NAMES", unset_res.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

        missing_res = self.run_gate(extra={"MV_PRIVATE_NAMES": str(self.work / "no-such.txt")})
        self.assertEqual(missing_res.returncode, 2, missing_res.stdout + missing_res.stderr)
        self.assertIn("MV_PRIVATE_NAMES", missing_res.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

        empty_file = self.work / "empty-names.txt"
        empty_file.write_text("# comment only\n\n")
        empty_res = self.run_gate(extra={"MV_PRIVATE_NAMES": str(empty_file)})
        self.assertEqual(empty_res.returncode, 2, empty_res.stdout + empty_res.stderr)
        self.assertIn("MV_PRIVATE_NAMES", empty_res.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

    def test_group_readable_key_refused(self):
        """A group-readable MV_GATE_KEY_FILE is refused before any check
        and writes no receipt."""
        self.generate_keypair()
        self.key_file.chmod(0o640)
        result = self.run_gate()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("group or other", result.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()
        self.assert_no_key_leak(result)

    def test_missing_minisign_refuses_before_checks_and_writes_no_receipt(self):
        """When minisign is absent from PATH, gate.sh fails closed before
        running checks and writes no receipt."""
        no_minisign_tools = self.work / "tools-no-minisign"
        no_minisign_tools.mkdir()
        for name in ("cargo", "rustc", "python3"):
            shutil.copy2(self.tools / name, no_minisign_tools / name)
        path_no_ms = str(no_minisign_tools) + os.pathsep + _path_without("cargo", "rustc", "minisign")
        result = self.run_gate(extra={"PATH": path_no_ms})
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("minisign is not installed", result.stderr)
        self.assertEqual(self.check_log(), [])
        self.assert_no_receipt()

    def test_minisign_sign_failure_removes_unsigned_receipt(self):
        """If minisign fails to sign after checks pass, no unsigned receipt
        remains on disk."""
        self.generate_keypair()
        if HAVE_MINISIGN:
            # Corrupt key file so real minisign -S exits nonzero.
            self.key_file.write_text("not-a-valid-minisign-secret-key\n")
            self.key_file.chmod(0o600)
            extra = {}
        else:
            extra = {"MV_GATE_TEST_FAIL_SIGN": "1"}
        result = self.run_gate(extra=extra)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("minisign failed to sign", result.stderr)
        self.assertEqual(self.check_log(), list(EXPECTED_SHIM_CHECKS))
        self.assert_no_receipt()

    def test_artifacts_recorded_and_verified(self):
        """Optional MV_GATE_ARTIFACTS are SHA-256 hashed into the receipt and
        verified against disk by verify-gate.sh."""
        pub, _sec = self.generate_keypair()
        art = self.artifacts_dir / "dist/multiverse.tar.gz"
        art.parent.mkdir(parents=True, exist_ok=True)
        art.write_bytes(b"fixture release archive bytes\n")
        extra = {
            "MV_GATE_ARTIFACTS_DIR": str(self.artifacts_dir),
            "MV_GATE_ARTIFACTS": "dist/multiverse.tar.gz",
        }
        result = self.run_gate(extra=extra)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        receipt = json.loads(self.receipt_path().read_text())
        self.assertEqual(len(receipt["artifacts"]), 1)
        self.assertEqual(receipt["artifacts"][0]["path"], "dist/multiverse.tar.gz")
        self.assertEqual(len(receipt["artifacts"][0]["sha256"]), 64)
        verified = self.run_verify(self.head_commit(), pub, extra=extra)
        self.assertEqual(verified.returncode, 0, verified.stdout + verified.stderr)

    def test_require_minisign_env_controls_skip_vs_fail(self):
        """When minisign is absent, MV_TEST_REQUIRE_MINISIGN=1 turns the skip
        into a failure; when unset, it skips."""
        with mock.patch(f"{__name__}.HAVE_MINISIGN", False):
            with self.assertRaises(self.failureException):
                self.require_minisign(env={"MV_TEST_REQUIRE_MINISIGN": "1"})
            before = _MINISIGN_SKIPS
            with self.assertRaises(unittest.SkipTest):
                self.require_minisign(env={})
            self.assertEqual(_MINISIGN_SKIPS, before + 1)
            # Undo the synthetic counter bump from this unit check.
            globals()["_MINISIGN_SKIPS"] = before


class ReceiptSchemaTests(_GateFixtureBase):
    """Re-signed negative tests proving verify-gate.sh enforces every schema,
    ordering, toolchain, target, age, run duration, and artifact rule."""

    @classmethod
    def setUpClass(cls):
        """Run gate.sh once to produce a canonical signed receipt template
        that each schema-rejection test deep-copies, mutates, re-signs, and
        verifies."""
        super().setUpClass()
        cls._shared = _GateFixtureBase("__init__")
        cls._shared.setUp()
        cls._base_pub, cls._base_sec = cls._shared.generate_keypair()
        res = cls._shared.run_gate()
        if res.returncode != 0:
            cls._shared.doCleanups()
            raise RuntimeError(f"base gate.sh failed: {res.stdout}\n{res.stderr}")
        cls._base_receipt = cls._shared.receipt_path()
        cls._base_data = json.loads(cls._base_receipt.read_text())
        cls._base_commit = cls._shared.head_commit()

    @classmethod
    def tearDownClass(cls):
        if hasattr(cls, "_shared"):
            cls._shared.doCleanups()
        super().tearDownClass()

    def setUp(self):
        self.work = self._shared.work
        self.receipts = self._shared.receipts
        self.artifacts_dir = self._shared.artifacts_dir
        self.repo = self._shared.repo
        self.gate_script = self._shared.gate_script
        self.verify_script = self._shared.verify_script
        self.env = dict(self._shared.env)
        self.key_file = self._shared.key_file
        self.pub_file = self._shared.pub_file
        self.check_log_path = self._shared.check_log_path
        self.env_log_path = self._shared.env_log_path

    def _write_and_verify(self, data, extra=None, expected_code=1, base_override=None):
        pub, sec, receipt = base_override or (
            self._base_pub,
            self._base_sec,
            self._base_receipt,
        )
        receipt.write_text(json.dumps(data, indent=2) + "\n")
        self.sign_receipt(receipt, sec)
        verified = self.run_verify(self._base_commit, pub, extra=extra)
        self.assertEqual(verified.returncode, expected_code, verified.stdout + verified.stderr)
        return verified

    def _mutate_and_verify(self, mutator, extra=None, expected_code=1, base_data=None, base_override=None):
        data = json.loads(json.dumps(self._base_data if base_data is None else base_data))
        mutator(data)
        return self._write_and_verify(
            data, extra=extra, expected_code=expected_code, base_override=base_override
        )

    def test_wrong_commit_rejected(self):
        self._write_and_verify(self._base_data, expected_code=0)
        other = "0" * 40
        other_dir = self.receipts / other
        other_dir.mkdir(exist_ok=True)
        shutil.copy2(self._base_receipt, other_dir / "receipt.json")
        shutil.copy2(
            Path(str(self._base_receipt) + ".minisig"),
            other_dir / "receipt.json.minisig",
        )
        verified = self.run_verify(other, self._base_pub)
        self.assertEqual(verified.returncode, 1, verified.stdout + verified.stderr)
        self.assertIn("commit mismatch", verified.stderr)

    def test_unknown_schema_rejected(self):
        for bad in (99, 0, True, "1"):
            with self.subTest(schema_version=bad):
                res = self._mutate_and_verify(lambda d, v=bad: d.__setitem__("schema_version", v))
                self.assertIn("unknown schema_version", res.stderr)

    def test_missing_command_rejected(self):
        def drop_one(d):
            d["commands"] = [item for item in d["commands"] if item["name"] != "test-plugin"]

        res = self._mutate_and_verify(drop_one)
        self.assertIn("missing required command", res.stderr)

    def test_reordered_commands_rejected(self):
        def swap_two(d):
            d["commands"][0], d["commands"][1] = d["commands"][1], d["commands"][0]

        res = self._mutate_and_verify(swap_two)
        self.assertIn("out of canonical order", res.stderr)

    def test_duplicate_command_rejected(self):
        def dup_one(d):
            d["commands"].append(dict(d["commands"][0]))

        res = self._mutate_and_verify(dup_one)
        self.assertIn("duplicate command", res.stderr)

    def test_unknown_command_rejected(self):
        def add_unknown(d):
            d["commands"].append({"name": "extra-unapproved", "command": "true", "exit_code": 0})

        res = self._mutate_and_verify(add_unknown)
        self.assertIn("unknown command", res.stderr)

    def test_altered_command_text_rejected(self):
        def alter_cmd(d):
            d["commands"][0]["command"] = "cargo build --workspace"

        res = self._mutate_and_verify(alter_cmd)
        self.assertIn("command text mismatch", res.stderr)

    def test_nonzero_and_bool_exit_code_rejected(self):
        res_nz = self._mutate_and_verify(lambda d: d["commands"][0].__setitem__("exit_code", 1))
        self.assertIn("did not exit 0", res_nz.stderr)
        res_bool = self._mutate_and_verify(
            lambda d: d["commands"][0].__setitem__("exit_code", False)
        )
        self.assertIn("exit_code must be an integer", res_bool.stderr)

    def test_empty_or_missing_host_role_rejected(self):
        res_missing = self._mutate_and_verify(lambda d: d.pop("host_role"))
        self.assertIn("host_role", res_missing.stderr)
        for bad in ("", "   ", 42):
            with self.subTest(host_role=bad):
                res = self._mutate_and_verify(lambda d, v=bad: d.__setitem__("host_role", v))
                self.assertIn("host_role", res.stderr)

    def test_empty_missing_or_unavailable_toolchain_rejected(self):
        res_missing = self._mutate_and_verify(lambda d: d.pop("toolchain"))
        self.assertIn("toolchain", res_missing.stderr)
        for key, bad in (
            ("rustc", ""),
            ("cargo", "   "),
            ("python3", "unavailable"),
            ("rustc", None),
        ):
            with self.subTest(key=key, bad=bad):
                res = self._mutate_and_verify(
                    lambda d, k=key, v=bad: d["toolchain"].__setitem__(k, v)
                )
                self.assertIn(f"toolchain.{key}", res.stderr)

    def test_missing_or_invalid_target_rejected(self):
        res_missing = self._mutate_and_verify(lambda d: d.pop("target"))
        self.assertIn("target", res_missing.stderr)
        for bad in ("", "   ", "linux", "x86_64-linux", "bad triple here"):
            with self.subTest(target=bad):
                res = self._mutate_and_verify(lambda d, v=bad: d.__setitem__("target", v))
                self.assertIn("target must be a valid target triple", res.stderr)

    def test_stale_created_at_rejected_by_default_72h(self):
        stale = _utc_iso(datetime.now(timezone.utc) - timedelta(hours=73))
        res = self._mutate_and_verify(lambda d: _set_receipt_times(d, stale))
        self.assertIn("expired", res.stderr)

        fresh_enough = _utc_iso(datetime.now(timezone.utc) - timedelta(hours=71))
        self._mutate_and_verify(
            lambda d: _set_receipt_times(d, fresh_enough), expected_code=0
        )

    def test_custom_max_age_hours_and_invalid_values(self):
        two_hours_ago = _utc_iso(datetime.now(timezone.utc) - timedelta(hours=2))
        self._mutate_and_verify(
            lambda d: _set_receipt_times(d, two_hours_ago), expected_code=0
        )

        expired = self.run_verify(
            self._base_commit, self._base_pub, extra={"MV_GATE_MAX_AGE_HOURS": "1"}
        )
        self.assertEqual(expired.returncode, 1, expired.stdout + expired.stderr)
        self.assertIn("expired", expired.stderr)

        for bad in ("0", "-4", "nan", "inf", "abc"):
            with self.subTest(max_age=bad):
                inv = self.run_verify(
                    self._base_commit, self._base_pub, extra={"MV_GATE_MAX_AGE_HOURS": bad}
                )
                self.assertEqual(inv.returncode, 2, inv.stdout + inv.stderr)
                self.assertIn("MV_GATE_MAX_AGE_HOURS", inv.stderr)

    def test_future_and_malformed_created_at_rejected(self):
        future = _utc_iso(datetime.now(timezone.utc) + timedelta(hours=1))
        res_future = self._mutate_and_verify(lambda d: d.__setitem__("created_at", future))
        self.assertIn("in the future", res_future.stderr)

        for bad in ("", "2026-12-07", "2026-12-07T00:00:00+00:00", 12345):
            with self.subTest(created_at=bad):
                res = self._mutate_and_verify(lambda d, v=bad: d.__setitem__("created_at", v))
                self.assertIn("created_at", res.stderr)

    def test_created_at_must_equal_finished_at(self):
        now = datetime.now(timezone.utc)
        finished = _utc_iso(now - timedelta(hours=1))
        for created in (
            _utc_iso(now - timedelta(hours=1, seconds=1)),
            _utc_iso(now - timedelta(minutes=59)),
        ):
            with self.subTest(created_at=created):

                def mismatch(d, c=created):
                    _set_receipt_times(d, finished)
                    d["created_at"] = c

                res = self._mutate_and_verify(mismatch)
                self.assertIn("created_at does not match finished_at", res.stderr)

        # A fresh created_at must not launder an arbitrarily old finished_at.
        def old_finished(d):
            _set_receipt_times(d, "2001-01-01T00:00:00Z")
            d["created_at"] = _utc_iso(now)

        res_old = self._mutate_and_verify(old_finished)
        self.assertIn("created_at does not match finished_at", res_old.stderr)

    def test_future_started_and_finished_at_rejected(self):
        now = datetime.now(timezone.utc)
        past = _utc_iso(now - timedelta(minutes=10))
        future = _utc_iso(now + timedelta(hours=1))

        def future_started(d):
            _set_receipt_times(d, past)
            d["started_at"] = future

        res_started = self._mutate_and_verify(future_started)
        self.assertIn("started_at is in the future", res_started.stderr)

        def future_finished(d):
            _set_receipt_times(d, past)
            d["finished_at"] = future

        res_finished = self._mutate_and_verify(future_finished)
        self.assertIn("finished_at is in the future", res_finished.stderr)

        # Even with created_at kept equal, a far-future finish is refused.
        res_both = self._mutate_and_verify(lambda d: _set_receipt_times(d, future))
        self.assertIn("is in the future", res_both.stderr)

    def test_started_at_after_finished_at_rejected(self):
        now = datetime.now(timezone.utc)
        finished = _utc_iso(now - timedelta(hours=1))

        def inverted(d):
            _set_receipt_times(d, finished)
            d["started_at"] = _utc_iso(now - timedelta(minutes=30))

        res = self._mutate_and_verify(inverted)
        self.assertIn("finished_at precedes started_at", res.stderr)

    def test_ancient_started_at_rejected(self):
        """A validly signed receipt with started_at far in the past and a
        fresh created_at/finished_at is refused by the default run bound."""
        now = datetime.now(timezone.utc)

        def ancient(d):
            _set_receipt_times(d, _utc_iso(now))
            d["started_at"] = "2001-01-01T00:00:00Z"

        res = self._mutate_and_verify(ancient)
        self.assertIn("started_at is more than", res.stderr)
        self.assertIn("24h before finished_at", res.stderr)

    def test_started_at_run_duration_boundaries(self):
        """started_at exactly MV_GATE_MAX_RUN_HOURS before finished_at
        verifies; one second beyond is refused. Default bound is 24h."""
        now = datetime.now(timezone.utc)
        finished = now - timedelta(minutes=5)
        finished_s = _utc_iso(finished)

        def at_default_bound(d):
            _set_receipt_times(d, finished_s)
            d["started_at"] = _utc_iso(finished - timedelta(hours=24))

        self._mutate_and_verify(at_default_bound, expected_code=0)

        def over_default_bound(d):
            _set_receipt_times(d, finished_s)
            d["started_at"] = _utc_iso(finished - timedelta(hours=24, seconds=1))

        res_over = self._mutate_and_verify(over_default_bound)
        self.assertIn("started_at is more than", res_over.stderr)
        self.assertIn("24h before finished_at", res_over.stderr)

        def at_custom_bound(d):
            _set_receipt_times(d, finished_s)
            d["started_at"] = _utc_iso(finished - timedelta(hours=2))

        self._mutate_and_verify(
            at_custom_bound, extra={"MV_GATE_MAX_RUN_HOURS": "2"}, expected_code=0
        )

        def over_custom_bound(d):
            _set_receipt_times(d, finished_s)
            d["started_at"] = _utc_iso(finished - timedelta(hours=2, seconds=1))

        res_custom = self._mutate_and_verify(
            over_custom_bound, extra={"MV_GATE_MAX_RUN_HOURS": "2"}
        )
        self.assertIn("started_at is more than", res_custom.stderr)
        self.assertIn("2h before finished_at", res_custom.stderr)

        for bad in ("0", "-4", "nan", "inf", "abc"):
            with self.subTest(max_run=bad):
                inv = self.run_verify(
                    self._base_commit,
                    self._base_pub,
                    extra={"MV_GATE_MAX_RUN_HOURS": bad},
                )
                self.assertEqual(inv.returncode, 2, inv.stdout + inv.stderr)
                self.assertIn("MV_GATE_MAX_RUN_HOURS", inv.stderr)

    def test_started_at_must_satisfy_age_check(self):
        """Even when run duration is within MV_GATE_MAX_RUN_HOURS, started_at
        older than MV_GATE_MAX_AGE_HOURS is refused."""
        now = datetime.now(timezone.utc)
        finished_s = _utc_iso(now)
        extra = {"MV_GATE_MAX_RUN_HOURS": "168"}

        def stale_start(d):
            _set_receipt_times(d, finished_s)
            d["started_at"] = _utc_iso(now - timedelta(hours=73))

        res = self._mutate_and_verify(stale_start, extra=extra)
        self.assertIn("started_at is expired", res.stderr)
        self.assertIn("72h", res.stderr)

        def fresh_enough_start(d):
            _set_receipt_times(d, finished_s)
            d["started_at"] = _utc_iso(now - timedelta(hours=71))

        self._mutate_and_verify(fresh_enough_start, extra=extra, expected_code=0)

    def test_consistent_receipt_times_verify(self):
        now = datetime.now(timezone.utc)

        def consistent(d):
            _set_receipt_times(d, _utc_iso(now - timedelta(minutes=5)))
            d["started_at"] = _utc_iso(now - timedelta(minutes=50))

        self._mutate_and_verify(consistent, expected_code=0)
        # started_at == finished_at == created_at is also valid.
        self._mutate_and_verify(
            lambda d: _set_receipt_times(d, _utc_iso(now)), expected_code=0
        )

    def test_artifact_schema_and_hash_rejections(self):
        art = self.artifacts_dir / "pkg.tar.gz"
        art.write_bytes(b"original artifact payload\n")
        art_env = {
            "MV_GATE_ARTIFACTS_DIR": str(self.artifacts_dir),
            "MV_GATE_ARTIFACTS": "pkg.tar.gz",
        }
        res_gate = self.run_gate(extra=art_env)
        self.assertEqual(res_gate.returncode, 0, res_gate.stdout + res_gate.stderr)
        art_base = json.loads(self._base_receipt.read_text())

        res_type = self._mutate_and_verify(
            lambda d: d.__setitem__("artifacts", {"pkg.tar.gz": "0" * 64}),
            extra=art_env,
            base_data=art_base,
        )
        self.assertIn("artifacts must be a list", res_type.stderr)

        res_no_hash = self._mutate_and_verify(
            lambda d: d["artifacts"][0].pop("sha256"),
            extra=art_env,
            base_data=art_base,
        )
        self.assertIn("sha256", res_no_hash.stderr)

        res_bad_hash = self._mutate_and_verify(
            lambda d: d["artifacts"][0].__setitem__("sha256", "not-a-sha256"),
            extra=art_env,
            base_data=art_base,
        )
        self.assertIn("sha256", res_bad_hash.stderr)

        res_traversal = self._mutate_and_verify(
            lambda d: d["artifacts"][0].__setitem__("path", "../escape.tar.gz"),
            extra=art_env,
            base_data=art_base,
        )
        self.assertIn("relative without '..'", res_traversal.stderr)

        # Restore valid artifact receipt, then tamper with and delete the file on disk.
        self._write_and_verify(art_base, extra=art_env, expected_code=0)
        art.write_bytes(b"tampered artifact payload\n")
        changed = self.run_verify(self._base_commit, self._base_pub, extra=art_env)
        self.assertEqual(changed.returncode, 1, changed.stdout + changed.stderr)
        self.assertIn("artifact hash mismatch", changed.stderr)

        art.unlink()
        missing = self.run_verify(self._base_commit, self._base_pub, extra=art_env)
        self.assertEqual(missing.returncode, 1, missing.stdout + missing.stderr)
        self.assertIn("artifact file missing", missing.stderr)


class RealMinisignTests(_GateFixtureBase):
    """End-to-end cryptographic verification using the real minisign binary.

    Never installs a minisign shim; skips only when minisign is absent and
    MV_TEST_REQUIRE_MINISIGN is unset.
    """

    USE_MINISIGN_SHIM_IF_ABSENT = False

    def test_real_minisign_gate_and_verify(self):
        pub, _sec = self.generate_keypair(require_real=True)
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_no_key_leak(result)
        verified = self.run_verify(self.head_commit(), pub)
        self.assertEqual(verified.returncode, 0, verified.stdout + verified.stderr)

    def test_real_minisign_altered_receipt_rejected(self):
        pub, _sec = self.generate_keypair(require_real=True)
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        receipt = self.receipt_path()
        payload = receipt.read_bytes()
        self.assertTrue(payload)
        receipt.write_bytes(bytes([payload[0] ^ 0x01]) + payload[1:])
        verified = self.run_verify(self.head_commit(), pub)
        self.assertNotEqual(verified.returncode, 0, verified.stdout + verified.stderr)
        self.assertIn("signature verification failed", verified.stderr)

    def test_real_minisign_wrong_public_key_rejected(self):
        self.generate_keypair(require_real=True)
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        other = self.work / "other-keys"
        other.mkdir()
        other_pub, _other_sec = self.generate_keypair(dest=other, require_real=True)
        verified = self.run_verify(self.head_commit(), other_pub)
        self.assertNotEqual(verified.returncode, 0, verified.stdout + verified.stderr)
        self.assertIn("signature verification failed", verified.stderr)


MISSING_PUBKEY_ERROR = (
    "verify-gate: no gate public key: pass PUBLIC_KEY, set MV_GATE_PUBLIC_KEY, "
    "or commit docs/release/keys/gate.pub (operator step)"
)


class PublicKeyResolutionTests(_GateFixtureBase):
    """verify-gate.sh key resolution: argument, MV_GATE_PUBLIC_KEY, then
    the tracked docs/release/keys/gate.pub default."""

    def test_env_var_key_used_when_no_argument(self):
        """MV_GATE_PUBLIC_KEY is used when PUBLIC_KEY is omitted."""
        pub, _sec = self.generate_keypair()
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        verified = self.run_verify(
            self.head_commit(), extra={"MV_GATE_PUBLIC_KEY": str(pub)}
        )
        self.assertEqual(verified.returncode, 0, verified.stdout + verified.stderr)
        self.assert_no_key_leak(verified)

    def test_argument_wins_over_env_var(self):
        """An explicit PUBLIC_KEY argument is used even when
        MV_GATE_PUBLIC_KEY points at a different key."""
        pub_a, _sec_a = self.generate_keypair()
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        other = self.work / "other-keys"
        other.mkdir()
        pub_b, _sec_b = self.generate_keypair(dest=other)
        extra = {"MV_GATE_PUBLIC_KEY": str(pub_b)}
        verified = self.run_verify(self.head_commit(), pub_a, extra=extra)
        self.assertEqual(verified.returncode, 0, verified.stdout + verified.stderr)
        env_only = self.run_verify(self.head_commit(), extra=extra)
        self.assertEqual(env_only.returncode, 1, env_only.stdout + env_only.stderr)
        self.assertIn("signature verification failed", env_only.stderr)
        self.assert_no_key_leak(verified)
        self.assert_no_key_leak(env_only)

    def test_neither_present_and_no_tracked_default_errors(self):
        """No argument, no MV_GATE_PUBLIC_KEY, and no tracked default
        exits 1 with the actionable missing-key message."""
        verified = self.run_verify("0" * 40)
        self.assertEqual(verified.returncode, 1, verified.stdout + verified.stderr)
        self.assertIn(MISSING_PUBKEY_ERROR, verified.stderr)
        self.assertNotIn("public key file is missing", verified.stderr)
        self.assert_no_key_leak(verified)

    def test_env_var_missing_file_gives_same_error(self):
        """MV_GATE_PUBLIC_KEY pointing at a missing file exits 1 with the
        same message and does not print the path."""
        missing = self.work / "no-such-gate.pub"
        verified = self.run_verify(
            "0" * 40, extra={"MV_GATE_PUBLIC_KEY": str(missing)}
        )
        self.assertEqual(verified.returncode, 1, verified.stdout + verified.stderr)
        self.assertIn(MISSING_PUBKEY_ERROR, verified.stderr)
        self.assertNotIn(str(missing), verified.stderr)
        self.assertNotIn("public key file is missing", verified.stderr)
        self.assert_no_key_leak(verified)


class PrePushGateTests(unittest.TestCase):
    """pre-push honors MV_REQUIRE_GATE=1 before the gitleaks scan."""

    def setUp(self):
        """Throwaway repo with the real pre-push hook and a stub gitleaks."""
        self.temp = tempfile.TemporaryDirectory(prefix="mv-gate-pre-push-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.home = self.work / "home"
        self.home.mkdir()
        self.tools = self.work / "tools"
        self.tools.mkdir()
        self.gitleaks_log = self.work / "gitleaks.log"
        gitleaks = self.tools / "gitleaks"
        gitleaks.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "version" ]; then\n'
            '    printf "8.30.1\\n"\n'
            "    exit 0\n"
            "fi\n"
            'if [ -n "${GITLEAKS_LOG:-}" ]; then\n'
            '    printf "gitleaks %s\\n" "$*" >> "$GITLEAKS_LOG"\n'
            "fi\n"
            "exit 0\n"
        )
        gitleaks.chmod(0o755)
        fake_herdr = self.home / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\nexit 99\n")
        fake_herdr.chmod(0o755)
        self.env = {
            "PATH": str(self.tools) + os.pathsep + _path_without("gitleaks"),
            "HOME": str(self.home),
            "TMPDIR": str(self.work),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_AUTHOR_NAME": "Hook Test",
            "GIT_AUTHOR_EMAIL": "hook-test@example.invalid",
            "GIT_COMMITTER_NAME": "Hook Test",
            "GIT_COMMITTER_EMAIL": "hook-test@example.invalid",
            "GITLEAKS_LOG": str(self.gitleaks_log),
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.work / "plugin-config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.work / "plugin-state"),
            "MV_GATE_RECEIPT_DIR": str(self.work / "receipts"),
        }
        (self.work / "plugin-config").mkdir()
        (self.work / "plugin-state").mkdir()
        (self.work / "receipts").mkdir()

    def git_env(self, extra=None):
        """Isolated env for git/hook invocations."""
        env = os.environ.copy()
        for var in (
            "HERDR_PANE_ID",
            "HERDR_SOCKET_PATH",
            "MV_PRIVATE_NAMES",
            "MV_REQUIRE_GATE",
            "MV_GATE_PUBLIC_KEY",
            "MULTIVERSE_STATE_DIR",
            "MULTIVERSE_CONFIG",
            "MULTIVERSE_INVOCATION",
        ):
            env.pop(var, None)
        env.update(self.env)
        if extra:
            env.update(extra)
        return env

    def git(self, repo, args, extra=None, check=True):
        return subprocess.run(
            ["git", "-C", str(repo), *args],
            env=self.git_env(extra),
            text=True,
            capture_output=True,
            check=check, stdin=subprocess.DEVNULL, timeout=30,
        )

    def make_repo(self, with_verify=True):
        """Throwaway repo with pre-push installed and a bare origin."""
        repo = self.work / "hook checkout's files"
        if repo.exists():
            shutil.rmtree(repo)
        (repo / "scripts/hooks").mkdir(parents=True)
        (repo / "scripts/release").mkdir(parents=True)
        shutil.copy2(PRE_PUSH, repo / "scripts/hooks/pre-push")
        shutil.copy2(REPO / "scripts/hooks/install.sh", repo / "scripts/hooks/install.sh")
        shutil.copy2(CHECK_PRIVATE_NAMES, repo / "scripts/check-private-names.sh")
        shutil.copy2(GITLEAKS_VERSION_SCRIPT, repo / "scripts/release/gitleaks-version.sh")
        if with_verify:
            (repo / "scripts/ci").mkdir(parents=True)
            shutil.copy2(VERIFY, repo / "scripts/ci/verify-gate.sh")
        (repo / ".gitleaks.toml").write_text("title = 'fixture'\n")
        (repo / "note.txt").write_text("fixture commit\n")
        env = self.git_env()
        subprocess.run(
            ["git", "init", "-q", "-b", "main"],
            cwd=repo,
            env=env,
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        self.git(repo, ["config", "user.name", "Hook Test"])
        self.git(repo, ["config", "user.email", "hook-test@example.invalid"])
        self.git(repo, ["config", "commit.gpgsign", "false"])
        self.git(repo, ["add", "note.txt", "scripts", ".gitleaks.toml"])
        self.git(repo, ["commit", "-q", "-m", "fixture"])
        subprocess.run(
            ["sh", str(repo / "scripts/hooks/install.sh")],
            cwd=repo,
            env=env,
            text=True,
            capture_output=True,
            check=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        remote = self.work / "remote.git"
        if remote.exists():
            shutil.rmtree(remote)
        subprocess.run(
            ["git", "init", "-q", "--bare", "-b", "main", str(remote)],
            env=env,
            check=True,
            capture_output=True,
            text=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        self.git(repo, ["remote", "add", "origin", str(remote)])
        return repo

    def push(self, repo, extra=None):
        """Push repo HEAD to origin, resetting the gitleaks log first."""
        if self.gitleaks_log.exists():
            self.gitleaks_log.unlink()
        return subprocess.run(
            ["git", "-C", str(repo), "push", "origin", "HEAD:main"],
            env=self.git_env(extra),
            text=True,
            capture_output=True,
            check=False, stdin=subprocess.DEVNULL, timeout=30,
        )

    def test_temporary_opt_in_allows_push_while_require_gate_unset(self):
        """Temporary opt-in behavior (deferred until the operator provisions
        the gate keypair): leaving MV_REQUIRE_GATE unset still allows pushing
        without a receipt. Invert this test when enforcement becomes
        unconditional."""
        repo = self.make_repo()
        result = self.push(repo)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(self.gitleaks_log.exists())
        self.assertIn("gitleaks", self.gitleaks_log.read_text())

    def test_require_gate_without_receipt_refuses(self):
        """MV_REQUIRE_GATE=1 with no receipt refuses the push and does not
        run gitleaks for that ref."""
        repo = self.make_repo()
        result = self.push(repo, extra={"MV_REQUIRE_GATE": "1"})
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("gate receipt", result.stderr)
        self.assertFalse(self.gitleaks_log.exists())

    def test_require_gate_without_verify_script_refuses(self):
        """MV_REQUIRE_GATE=1 with verify-gate.sh missing refuses the push."""
        repo = self.make_repo(with_verify=False)
        result = self.push(repo, extra={"MV_REQUIRE_GATE": "1"})
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("verify-gate.sh is missing", result.stderr)


class KeyModeTests(unittest.TestCase):
    """Sanity-check the group-readable mode bits the gate refuses."""

    def test_group_read_is_group_accessible(self):
        with tempfile.TemporaryDirectory(prefix="mv-gate-mode-") as tmp:
            path = Path(tmp) / "key"
            path.write_text("x\n")
            path.chmod(0o640)
            mode = path.stat().st_mode
            self.assertTrue(mode & stat.S_IRGRP)
            self.assertFalse(mode & stat.S_IRWXO)


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    program = unittest.main(exit=False)
    skipped = len(program.result.skipped)
    if skipped:
        sys.stderr.write(f"SKIP: {skipped} test(s) skipped\n")
    sys.exit(0 if program.result.wasSuccessful() else 1)
