#!/usr/bin/env python3
"""Self-hosted orchestration coordinator regressions.

Uses PATH shims for ssh and, for --remote, cargo/python3 so these tests
never open a real network connection and never run cargo.

Run with: python3 scripts/ci/test_orchestrate.py
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


REPO = Path(__file__).resolve().parents[2]
ORCHESTRATE = REPO / "scripts/ci/orchestrate.sh"

ROLES = ("linux-build", "mac-runner", "windows-build")

ROLE_CHECKS = {
    "linux-build": [
        "cargo-fmt",
        "cargo-clippy",
        "cargo-test",
        "cargo-build",
        "cargo-doc",
        "cargo-deny",
        "conformance",
        "private-names",
        "msrv",
    ],
    "mac-runner": [
        "cargo-fmt",
        "cargo-clippy",
        "cargo-test",
        "cargo-build",
        "test-plugin",
        "test-export",
    ],
    "windows-build": [],
}

ROLE_TARGETS = {
    "linux-build": [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
    ],
    "mac-runner": [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ],
    "windows-build": [],
}

ALL_TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
)

COMMIT = "0123456789abcdef0123456789abcdef01234567"

FORBIDDEN_PLAN_TOKENS = (
    "runs-on",
    "GITHUB_",
    "GH_TOKEN",
    "OIDC",
    "oidc",
    "id-token",
    "actions/cache",
    "actions/upload-artifact",
    "actions/download-artifact",
    "api.github.com",
    "gh api",
    "ubuntu-latest",
    "macos-latest",
)


SCRUBBED_ENV_EXACT = (
    "GH_REPO",
    "GH_TOKEN",
    "MV_GATE_ARTIFACTS",
    "MV_GATE_ARTIFACTS_DIR",
    "MV_GATE_HOST_ROLE",
    "MV_GATE_KEY_FILE",
    "MV_GATE_RECEIPT_DIR",
    "MV_GATE_TARGET",
    "MV_PRIVATE_NAMES",
    "MV_TEST_PLUGIN_REQUIRE_CLI",
    "REAL_PYTHON",
    "RUSTDOCFLAGS",
    "RUSTUP_TOOLCHAIN",
    "SSH_PRIVATE_KEY",
)

SCRUBBED_ENV_PREFIXES = (
    "GITHUB_",
    "MV_ORCH_",
    "ORCH_",
)


def _scrubbed_env():
    """Copy os.environ without variables inspected by orchestrate.sh, gate.sh, or test shims."""
    return {
        key: value
        for key, value in os.environ.items()
        if key not in SCRUBBED_ENV_EXACT and not key.startswith(SCRUBBED_ENV_PREFIXES)
    }


def _path_without(*binaries):
    parts = []
    for part in os.environ.get("PATH", os.defpath).split(os.pathsep):
        if part and not any((Path(part) / binary).exists() for binary in binaries):
            parts.append(part)
    return os.pathsep.join(parts)


def complete_result(role, commit=COMMIT, fail=None, omit=None):
    """Build a per-role result object. `fail` is ('check'|'target', name);
    `omit` is the same shape and drops that assigned item."""
    checks = []
    for name in ROLE_CHECKS[role]:
        if omit == ("check", name):
            continue
        code = 1 if fail == ("check", name) else 0
        checks.append({"name": name, "exit_code": code})
    targets = []
    for triple in ROLE_TARGETS[role]:
        if omit == ("target", triple):
            continue
        code = 1 if fail == ("target", triple) else 0
        targets.append({"triple": triple, "exit_code": code})
    status = "ok"
    if any(item["exit_code"] != 0 for item in checks + targets):
        status = "failed"
    complete = omit is None
    return {
        "schema_version": 1,
        "role": role,
        "commit": commit,
        "complete": complete,
        "status": status,
        "checks": checks,
        "targets": targets,
    }


class _OrchFixtureBase(unittest.TestCase):
    """Isolated temp dir, fake ssh, and operator host env."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mv-orch-test-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.home = self.work / "home"
        self.home.mkdir()
        self.tools = self.work / "tools"
        self.tools.mkdir()
        self.results = self.work / "results"
        self.results.mkdir()
        self.ssh_log_path = self.work / "ssh.log"
        fake_herdr = self.home / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\nexit 99\n")
        fake_herdr.chmod(0o755)
        self._write_fake_ssh()
        self.env = {
            "PATH": str(self.tools) + os.pathsep + os.environ.get("PATH", os.defpath),
            "HOME": str(self.home),
            "TMPDIR": str(self.work),
            "MV_ORCH_TEST_SSH_LOG": str(self.ssh_log_path),
            "MV_ORCH_HOST_MAC_RUNNER": "orch-mac",
            "MV_ORCH_HOST_LINUX_BUILD": "orch-linux",
            "MV_ORCH_HOST_WINDOWS_BUILD": "orch-win",
            "MV_ORCH_REMOTE_DIR": "/opt/src/checkout",
            "MV_ORCH_RESULT_DIR": str(self.results),
            "MV_ORCH_COMMIT": COMMIT,
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.work / "plugin-config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.work / "plugin-state"),
        }
        (self.work / "plugin-config").mkdir()
        (self.work / "plugin-state").mkdir()

    def _write_fake_ssh(self):
        ssh = self.tools / "ssh"
        ssh.write_text(
            f"#!{sys.executable}\n"
            "import json, os, re, sys\n"
            "from pathlib import Path\n"
            "\n"
            "args = sys.argv[1:]\n"
            "Path(os.environ['MV_ORCH_TEST_SSH_LOG']).open('a').write(\n"
            "    json.dumps(args) + '\\n'\n"
            ")\n"
            "for leaked in ('GITHUB_TOKEN', 'GH_TOKEN', 'GITHUB_ACTIONS', 'GITHUB_OUTPUT'):\n"
            "    if os.environ.get(leaked):\n"
            "        sys.stderr.write(f'fake-ssh: GitHub env leaked: {leaked}\\n')\n"
            "        sys.exit(2)\n"
            "for arg in args:\n"
            "    if arg in ('-i', '--identity') or arg.startswith('-i') and arg != '-o':\n"
            "        if arg.startswith('-o'):\n"
            "            continue\n"
            "        sys.stderr.write('fake-ssh: identity flag forbidden\\n')\n"
            "        sys.exit(2)\n"
            "remote = args[-1] if args else ''\n"
            "match = re.search(r\"MV_ORCH_ROLE='([^']+)'\", remote)\n"
            "role = match.group(1) if match else ''\n"
            "match = re.search(r\"MV_ORCH_COMMIT='([^']+)'\", remote)\n"
            "if not match:\n"
            "    sys.stderr.write('fake-ssh: MV_ORCH_COMMIT missing from remote command\\n')\n"
            "    sys.exit(2)\n"
            "commit = match.group(1)\n"
            "if os.environ.get('MV_ORCH_TEST_MISSING_ROLE') == role:\n"
            "    sys.stderr.write(f'fake-ssh: simulated failure for {role}\\n')\n"
            "    sys.exit(1)\n"
            "if os.environ.get('MV_ORCH_TEST_EMPTY_ROLE') == role:\n"
            "    sys.exit(0)\n"
            "if os.environ.get('MV_ORCH_TEST_INVALID_JSON_ROLE') == role:\n"
            "    sys.stdout.write('not-valid-json{\\n')\n"
            "    sys.exit(0)\n"
            "checks = {\n"
            "    'linux-build': "
            + repr(ROLE_CHECKS["linux-build"])
            + ",\n"
            "    'mac-runner': "
            + repr(ROLE_CHECKS["mac-runner"])
            + ",\n"
            "    'windows-build': [],\n"
            "}\n"
            "targets = {\n"
            "    'linux-build': "
            + repr(ROLE_TARGETS["linux-build"])
            + ",\n"
            "    'mac-runner': "
            + repr(ROLE_TARGETS["mac-runner"])
            + ",\n"
            "    'windows-build': [],\n"
            "}\n"
            "omit_kind = os.environ.get('MV_ORCH_TEST_PARTIAL_KIND', '')\n"
            "omit_name = os.environ.get('MV_ORCH_TEST_PARTIAL_NAME', '')\n"
            "partial_role = os.environ.get('MV_ORCH_TEST_PARTIAL_ROLE', '')\n"
            "force_complete = os.environ.get('MV_ORCH_TEST_FORCE_COMPLETE') == '1'\n"
            "fail_kind = os.environ.get('MV_ORCH_TEST_FAIL_KIND', '')\n"
            "fail_name = os.environ.get('MV_ORCH_TEST_FAIL_NAME', '')\n"
            "fail_role = os.environ.get('MV_ORCH_TEST_FAIL_ROLE', '')\n"
            "check_items = []\n"
            "for name in checks.get(role, []):\n"
            "    if partial_role == role and omit_kind == 'check' and omit_name == name:\n"
            "        continue\n"
            "    code = 1 if fail_role == role and fail_kind == 'check' and fail_name == name else 0\n"
            "    check_items.append({'name': name, 'exit_code': code})\n"
            "target_items = []\n"
            "for triple in targets.get(role, []):\n"
            "    if partial_role == role and omit_kind == 'target' and omit_name == triple:\n"
            "        continue\n"
            "    code = 1 if fail_role == role and fail_kind == 'target' and fail_name == triple else 0\n"
            "    target_items.append({'triple': triple, 'exit_code': code})\n"
            "status = 'failed' if any(i['exit_code'] != 0 for i in check_items + target_items) else 'ok'\n"
            "complete = True if force_complete else not (partial_role == role and omit_name)\n"
            "bad_exit_role = os.environ.get('MV_ORCH_TEST_BAD_EXIT_CODE_ROLE', '')\n"
            "bad_exit_kind = os.environ.get('MV_ORCH_TEST_BAD_EXIT_CODE_KIND', '')\n"
            "bad_exit_raw = os.environ.get('MV_ORCH_TEST_BAD_EXIT_CODE_VALUE', '')\n"
            "if bad_exit_role == role and bad_exit_raw:\n"
            "    bad_val = json.loads(bad_exit_raw)\n"
            "    if bad_exit_kind == 'check' and check_items:\n"
            "        check_items[0]['exit_code'] = bad_val\n"
            "    elif bad_exit_kind == 'target' and target_items:\n"
            "        target_items[0]['exit_code'] = bad_val\n"
            "out_role = role\n"
            "if os.environ.get('MV_ORCH_TEST_BAD_ROLE_TARGET') == role:\n"
            "    out_role = os.environ.get('MV_ORCH_TEST_BAD_ROLE_VALUE', 'wrong-role')\n"
            "out_commit = commit\n"
            "if os.environ.get('MV_ORCH_TEST_BAD_COMMIT_ROLE') == role:\n"
            "    out_commit = os.environ.get('MV_ORCH_TEST_BAD_COMMIT_VALUE', 'deadbeef')\n"
            "schema_ver = 2 if os.environ.get('MV_ORCH_TEST_BAD_SCHEMA_ROLE') == role else 1\n"
            "result = {\n"
            "    'schema_version': schema_ver,\n"
            "    'role': out_role,\n"
            "    'commit': out_commit,\n"
            "    'complete': complete,\n"
            "    'status': status,\n"
            "    'checks': check_items,\n"
            "    'targets': target_items,\n"
            "}\n"
            "sys.stdout.write(json.dumps(result, indent=2) + '\\n')\n"
        )
        ssh.chmod(0o755)

    def orch_env(self, extra=None, unset=()):
        env = _scrubbed_env()
        env.update(self.env)
        if extra:
            env.update(extra)
        for var in unset:
            env.pop(var, None)
        return env

    def run_orch(self, args=None, extra=None, unset=()):
        if self.ssh_log_path.exists():
            self.ssh_log_path.unlink()
        argv = ["sh", str(ORCHESTRATE)]
        if args:
            argv.extend(args)
        return subprocess.run(
            argv,
            cwd=str(REPO),
            env=self.orch_env(extra=extra, unset=unset),
            text=True,
            capture_output=True,
            check=False,
        )

    def ssh_invocations(self):
        if not self.ssh_log_path.exists():
            return []
        return [json.loads(line) for line in self.ssh_log_path.read_text().splitlines() if line.strip()]

    def aggregate_path(self):
        return self.results / "aggregate.json"

    def role_result_path(self, role):
        return self.results / f"{role}.json"


class PlanTests(_OrchFixtureBase):
    def test_plan_maps_each_target_and_check_to_a_capable_role(self):
        result = self.run_orch(["--plan"])
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        self.assertEqual(plan["schema_version"], 1)
        roles = {entry["role"]: entry for entry in plan["roles"]}
        self.assertEqual(set(roles), set(ROLES))
        seen_targets = []
        for role in ROLES:
            entry = roles[role]
            check_names = [item["name"] for item in entry["checks"]]
            triples = [item["triple"] for item in entry["targets"]]
            self.assertEqual(check_names, ROLE_CHECKS[role])
            self.assertEqual(triples, ROLE_TARGETS[role])
            for item in entry["checks"]:
                self.assertTrue(item["command"])
            for item in entry["targets"]:
                self.assertEqual(item["command"], f"sh scripts/build.sh {item['triple']}")
            seen_targets.extend(triples)
        self.assertEqual(sorted(seen_targets), sorted(ALL_TARGETS))
        self.assertEqual(len(seen_targets), len(set(seen_targets)))

    def test_plan_does_not_use_hosted_ci_features(self):
        result = self.run_orch(["--plan"])
        self.assertEqual(result.returncode, 0, result.stderr)
        blob = result.stdout + result.stderr
        for token in FORBIDDEN_PLAN_TOKENS:
            self.assertNotIn(token, blob)

    def test_plan_does_not_need_hosts(self):
        result = self.run_orch(
            ["--plan"],
            unset=(
                "MV_ORCH_HOST_MAC_RUNNER",
                "MV_ORCH_HOST_LINUX_BUILD",
                "MV_ORCH_HOST_WINDOWS_BUILD",
                "MV_ORCH_REMOTE_DIR",
                "MV_ORCH_RESULT_DIR",
            ),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.ssh_log_path.exists())

    def test_script_has_no_hosted_runner_or_artifact_wiring(self):
        text = ORCHESTRATE.read_text()
        self.assertNotIn("runs-on:", text)
        self.assertNotIn("actions/cache", text)
        self.assertNotIn("actions/upload-artifact", text)
        self.assertNotIn("actions/download-artifact", text)
        self.assertNotIn("id-token", text)
        self.assertNotIn("api.github.com", text)
        self.assertNotIn("gh release", text)
        self.assertNotIn("ubuntu-latest", text)
        self.assertNotIn("macos-latest", text)


class CoordinatorTests(_OrchFixtureBase):
    def test_success_writes_aggregate(self):
        result = self.run_orch()
        self.assertEqual(result.returncode, 0, result.stderr)
        aggregate = json.loads(self.aggregate_path().read_text())
        self.assertEqual(aggregate["status"], "ok")
        self.assertEqual(aggregate["commit"], COMMIT)
        self.assertEqual(aggregate["roles"], list(ROLES))
        for role in ("linux-build", "mac-runner"):
            self.assertTrue(self.role_result_path(role).is_file())
            host = json.loads(self.role_result_path(role).read_text())
            self.assertTrue(host["complete"])
            self.assertEqual(host["status"], "ok")
            self.assertEqual(host, aggregate["results"][role])
        self.assertFalse(self.role_result_path("windows-build").exists())
        win = aggregate["results"]["windows-build"]
        self.assertEqual(win["status"], "skipped")
        self.assertEqual(win["skipped"], "no assigned work")
        self.assertTrue(win["complete"])
        self.assertEqual(win["checks"], [])
        self.assertEqual(win["targets"], [])
        invocations = self.ssh_invocations()
        self.assertEqual(len(invocations), 2)
        hosts = {inv[inv.index("--") + 1] for inv in invocations}
        self.assertEqual(hosts, {"orch-mac", "orch-linux"})
        for inv in invocations:
            self.assertIn("-n", inv)
            self.assertIn("BatchMode=yes", inv)
            self.assertIn("ClearAllForwardings=yes", inv)
            self.assertNotIn("-i", inv)
            self.assertFalse(any(arg.startswith("-i") and arg != "-o" and not arg.startswith("-o") for arg in inv))

    def test_partial_result_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_PARTIAL_ROLE": "linux-build",
                "MV_ORCH_TEST_PARTIAL_KIND": "check",
                "MV_ORCH_TEST_PARTIAL_NAME": "cargo-deny",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("partial host result", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_complete_true_omitted_check_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_PARTIAL_ROLE": "linux-build",
                "MV_ORCH_TEST_PARTIAL_KIND": "check",
                "MV_ORCH_TEST_PARTIAL_NAME": "cargo-deny",
                "MV_ORCH_TEST_FORCE_COMPLETE": "1",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("checks incomplete", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_complete_true_omitted_target_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_PARTIAL_ROLE": "mac-runner",
                "MV_ORCH_TEST_PARTIAL_KIND": "target",
                "MV_ORCH_TEST_PARTIAL_NAME": "x86_64-apple-darwin",
                "MV_ORCH_TEST_FORCE_COMPLETE": "1",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("targets incomplete", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_missing_role_refused(self):
        result = self.run_orch(unset=("MV_ORCH_HOST_LINUX_BUILD",))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("missing role", result.stderr)
        self.assertIn("linux-build", result.stderr)
        self.assertFalse(self.aggregate_path().exists())
        self.assertEqual(self.ssh_invocations(), [])

    def test_windows_role_optional_and_skipped_when_unset(self):
        result = self.run_orch(unset=("MV_ORCH_HOST_WINDOWS_BUILD",))
        self.assertEqual(result.returncode, 0, result.stderr)
        aggregate = json.loads(self.aggregate_path().read_text())
        self.assertEqual(aggregate["status"], "ok")
        self.assertEqual(aggregate["results"]["windows-build"]["skipped"], "no assigned work")
        hosts = {inv[inv.index("--") + 1] for inv in self.ssh_invocations()}
        self.assertEqual(hosts, {"orch-mac", "orch-linux"})

    def test_shared_host_with_empty_role_allowed(self):
        result = self.run_orch(extra={"MV_ORCH_HOST_WINDOWS_BUILD": "orch-linux"})
        self.assertEqual(result.returncode, 0, result.stderr)
        aggregate = json.loads(self.aggregate_path().read_text())
        self.assertEqual(aggregate["status"], "ok")
        self.assertEqual(aggregate["results"]["windows-build"]["skipped"], "no assigned work")
        hosts = {inv[inv.index("--") + 1] for inv in self.ssh_invocations()}
        self.assertEqual(hosts, {"orch-mac", "orch-linux"})

    def test_ssh_failure_is_missing_host_result(self):
        result = self.run_orch(extra={"MV_ORCH_TEST_MISSING_ROLE": "mac-runner"})
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("missing host result", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())
        self.assertFalse(self.role_result_path("mac-runner").exists())

    def test_empty_stdout_is_missing_result(self):
        result = self.run_orch(extra={"MV_ORCH_TEST_EMPTY_ROLE": "mac-runner"})
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("empty host result", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_failed_check_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_FAIL_ROLE": "mac-runner",
                "MV_ORCH_TEST_FAIL_KIND": "check",
                "MV_ORCH_TEST_FAIL_NAME": "cargo-test",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("check failed", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_failed_target_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_FAIL_ROLE": "linux-build",
                "MV_ORCH_TEST_FAIL_KIND": "target",
                "MV_ORCH_TEST_FAIL_NAME": "x86_64-unknown-linux-gnu",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("target failed", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_commit_mismatch_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_BAD_COMMIT_ROLE": "linux-build",
                "MV_ORCH_TEST_BAD_COMMIT_VALUE": "fedcba9876543210fedcba9876543210fedcba98",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("commit mismatch", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_role_mismatch_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_BAD_ROLE_TARGET": "mac-runner",
                "MV_ORCH_TEST_BAD_ROLE_VALUE": "linux-build",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("role mismatch", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_schema_mismatch_blocks_aggregation(self):
        result = self.run_orch(extra={"MV_ORCH_TEST_BAD_SCHEMA_ROLE": "linux-build"})
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("schema_version", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_invalid_json_blocks_aggregation(self):
        result = self.run_orch(extra={"MV_ORCH_TEST_INVALID_JSON_ROLE": "mac-runner"})
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("not valid JSON", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_non_integer_check_exit_code_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_BAD_EXIT_CODE_ROLE": "linux-build",
                "MV_ORCH_TEST_BAD_EXIT_CODE_KIND": "check",
                "MV_ORCH_TEST_BAD_EXIT_CODE_VALUE": "false",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("exit_code must be an integer", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_non_integer_target_exit_code_blocks_aggregation(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_TEST_BAD_EXIT_CODE_ROLE": "mac-runner",
                "MV_ORCH_TEST_BAD_EXIT_CODE_KIND": "target",
                "MV_ORCH_TEST_BAD_EXIT_CODE_VALUE": '"0"',
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("exit_code must be an integer", result.stderr)
        self.assertIn("refusing to aggregate", result.stderr)
        self.assertFalse(self.aggregate_path().exists())

    def test_key_in_environment_refused(self):
        result = self.run_orch(extra={"SSH_PRIVATE_KEY": "would-be-secret"})
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("key in the environment", result.stderr)
        self.assertNotIn("would-be-secret", result.stdout)
        self.assertNotIn("would-be-secret", result.stderr)
        self.assertFalse(self.aggregate_path().exists())
        self.assertEqual(self.ssh_invocations(), [])

    def test_github_token_is_unset_before_ssh(self):
        result = self.run_orch(extra={"GITHUB_TOKEN": "ghs-not-for-ssh"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("ghs-not-for-ssh", result.stdout)
        self.assertNotIn("ghs-not-for-ssh", result.stderr)
        self.assertNotIn("GitHub env leaked", result.stderr)

    def test_duplicate_host_refused(self):
        result = self.run_orch(
            extra={
                "MV_ORCH_HOST_MAC_RUNNER": "shared-host",
                "MV_ORCH_HOST_LINUX_BUILD": "shared-host",
            }
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("distinct host", result.stderr)
        self.assertFalse(self.aggregate_path().exists())
        self.assertEqual(self.ssh_invocations(), [])

    def test_config_file_supplies_hosts(self):
        config = self.work / "orch.conf"
        config.write_text(
            "# operator file, never committed\n"
            "mac-runner = cfg-mac\n"
            "linux-build=cfg-linux\n"
            "windows-build = cfg-win\n"
            "remote-dir = /var/src/checkout\n"
        )
        result = self.run_orch(
            extra={"MV_ORCH_CONFIG": str(config)},
            unset=(
                "MV_ORCH_HOST_MAC_RUNNER",
                "MV_ORCH_HOST_LINUX_BUILD",
                "MV_ORCH_HOST_WINDOWS_BUILD",
                "MV_ORCH_REMOTE_DIR",
            ),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        hosts = {inv[inv.index("--") + 1] for inv in self.ssh_invocations()}
        self.assertEqual(hosts, {"cfg-mac", "cfg-linux"})

    def test_env_overrides_config_file(self):
        config = self.work / "orch.conf"
        config.write_text(
            "mac-runner = cfg-mac\n"
            "linux-build = cfg-linux\n"
            "windows-build = cfg-win\n"
            "remote-dir = /var/src/checkout\n"
        )
        result = self.run_orch(extra={"MV_ORCH_CONFIG": str(config)})
        self.assertEqual(result.returncode, 0, result.stderr)
        hosts = {inv[inv.index("--") + 1] for inv in self.ssh_invocations()}
        self.assertEqual(hosts, {"orch-mac", "orch-linux"})

    def test_coordinator_remote_command_carries_commit(self):
        result = self.run_orch()
        self.assertEqual(result.returncode, 0, result.stderr)
        invocations = self.ssh_invocations()
        self.assertEqual(len(invocations), 2)
        for inv in invocations:
            remote = inv[-1]
            self.assertIn("MV_ORCH_COMMIT=", remote)
            self.assertIn(f"MV_ORCH_COMMIT='{COMMIT}'", remote)

    def test_ssh_passes_n_to_protect_stdin(self):
        result = self.run_orch()
        self.assertEqual(result.returncode, 0, result.stderr)
        invocations = self.ssh_invocations()
        self.assertEqual(len(invocations), 2)
        for inv in invocations:
            self.assertIn("-n", inv)

    def test_coordinator_normalizes_local_short_sha(self):
        head = subprocess.run(
            ["git", "-C", str(REPO), "rev-parse", "HEAD"],
            text=True,
            capture_output=True,
            check=True,
        ).stdout.strip()
        short = head[:12]
        result = self.run_orch(extra={"MV_ORCH_COMMIT": short})
        self.assertEqual(result.returncode, 0, result.stderr)
        for inv in self.ssh_invocations():
            remote = inv[-1]
            self.assertIn(f"MV_ORCH_COMMIT='{head}'", remote)
        aggregate = json.loads(self.aggregate_path().read_text())
        self.assertEqual(aggregate["commit"], head)


class RemoteRoleTests(unittest.TestCase):
    """--remote with cargo/python3/build.sh shims, no real toolchain."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mv-orch-remote-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.tools = self.work / "tools"
        self.tools.mkdir()
        self.check_log_path = self.work / "checks.log"
        self.env_log_path = self.work / "env.log"
        self.repo = self.work / "checkout"
        (self.repo / "scripts/ci").mkdir(parents=True)
        (self.repo / "scripts/release").mkdir()
        (self.repo / "conformance").mkdir()
        shutil.copy2(ORCHESTRATE, self.repo / "scripts/ci/orchestrate.sh")
        (self.repo / "scripts/build.sh").write_text(
            "#!/bin/sh\n"
            'if [ "${MV_ORCH_TEST_NOISY_STDOUT:-}" = "1" ]; then\n'
            '    printf "build.sh stdout noise: %s\\n" "$*"\n'
            "fi\n"
            'printf "sh scripts/build.sh %s\\n" "$*" >> "$MV_ORCH_TEST_LOG"\n'
            "exit 0\n"
        )
        (self.repo / "scripts/build.sh").chmod(0o755)
        (self.repo / "scripts/check-private-names.sh").write_text(
            "#!/bin/sh\n"
            'if [ "${MV_ORCH_TEST_NOISY_STDOUT:-}" = "1" ]; then\n'
            '    printf "private-names stdout noise\\n"\n'
            "fi\n"
            'printf "sh scripts/check-private-names.sh\\n" >> "$MV_ORCH_TEST_LOG"\n'
            "exit 0\n"
        )
        (self.repo / "Cargo.toml").write_text(
            '[workspace.package]\nversion = "0.0.0"\nrust-version = "1.99"\n'
        )
        (self.repo / "conformance/run_all.py").write_text("print('fixture')\n")
        (self.repo / "scripts/test_plugin.py").write_text("print('fixture')\n")
        (self.repo / "scripts/release/test_export.py").write_text("print('fixture')\n")
        self.private_names = self.work / "private-names.txt"
        self.private_names.write_text("# fixture\nExampleForbiddenOrchToken\n")
        self._write_shims()
        fake_herdr = self.work / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\nexit 99\n")
        fake_herdr.chmod(0o755)
        (self.work / "home").mkdir()
        self.repo_commit = self._init_git_repo()
        self.env = {
            "PATH": str(self.tools) + os.pathsep + _path_without("cargo", "rustc"),
            "HOME": str(self.work / "home"),
            "TMPDIR": str(self.work),
            "REAL_PYTHON": sys.executable,
            "MV_ORCH_TEST_LOG": str(self.check_log_path),
            "MV_ORCH_TEST_ENV_LOG": str(self.env_log_path),
            "MV_ORCH_COMMIT": self.repo_commit,
            "MV_PRIVATE_NAMES": str(self.private_names),
            "HERDR_BIN_PATH": str(fake_herdr),
        }

    def _git(self, *args):
        env = _scrubbed_env()
        env["HOME"] = str(self.work / "home")
        env["GIT_CONFIG_NOSYSTEM"] = "1"
        return subprocess.run(
            ["git", "-C", str(self.repo), "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *args],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )

    def _init_git_repo(self):
        self._git("init", "-q")
        self._git("config", "user.name", "Orch Fixture")
        self._git("config", "user.email", "orch-fixture@example.invalid")
        self._git("add", "-A")
        self._git("commit", "-q", "-m", "fixture")
        return self._git("rev-parse", "HEAD").stdout.strip()

    def _write_shims(self):
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'printf "RUSTUP_TOOLCHAIN=%s\\n" "${RUSTUP_TOOLCHAIN-}" >> "$MV_ORCH_TEST_ENV_LOG"\n'
            'printf "RUSTDOCFLAGS=%s\\n" "${RUSTDOCFLAGS-}" >> "$MV_ORCH_TEST_ENV_LOG"\n'
            'printf "MV_GATE_HOST_ROLE=%s\\n" "${MV_GATE_HOST_ROLE-}" >> "$MV_ORCH_TEST_ENV_LOG"\n'
            'if [ "${MV_ORCH_TEST_NOISY_STDOUT:-}" = "1" ]; then\n'
            '    printf "cargo stdout noise: %s\\n" "$*"\n'
            "fi\n"
            'if [ -n "${RUSTDOCFLAGS-}" ]; then\n'
            '    printf "RUSTDOCFLAGS=%s cargo %s\\n" "$RUSTDOCFLAGS" "$*" >> "$MV_ORCH_TEST_LOG"\n'
            'elif [ -n "${RUSTUP_TOOLCHAIN-}" ]; then\n'
            '    printf "RUSTUP_TOOLCHAIN=%s cargo %s\\n" "$RUSTUP_TOOLCHAIN" "$*" >> "$MV_ORCH_TEST_LOG"\n'
            "else\n"
            '    printf "cargo %s\\n" "$*" >> "$MV_ORCH_TEST_LOG"\n'
            "fi\n"
            'case "$*" in\n'
            '  "build --workspace --locked") exit 0 ;;\n'
            '  "fmt --all -- --check") exit 0 ;;\n'
            '  "clippy --workspace --all-targets --all-features --locked -- -D warnings") exit 0 ;;\n'
            '  "test --workspace --all-features --locked --no-fail-fast") exit 0 ;;\n'
            '  "doc --workspace --all-features --no-deps --locked") exit 0 ;;\n'
            '  "deny check") exit 0 ;;\n'
            "  *)\n"
            '    printf "cargo shim: unexpected invocation: cargo %s\\n" "$*" >&2\n'
            "    exit 99 ;;\n"
            "esac\n"
        )
        cargo.chmod(0o755)
        python3 = self.tools / "python3"
        python3.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "-" ] || [ "$1" = "-c" ]; then\n'
            '    exec "$REAL_PYTHON" "$@"\n'
            "fi\n"
            'if [ "${MV_ORCH_TEST_NOISY_STDOUT:-}" = "1" ]; then\n'
            '    printf "python3 stdout noise: %s\\n" "$1"\n'
            "fi\n"
            'if [ -n "${MV_TEST_PLUGIN_REQUIRE_CLI-}" ]; then\n'
            '    printf "MV_TEST_PLUGIN_REQUIRE_CLI=%s python3 %s\\n" "$MV_TEST_PLUGIN_REQUIRE_CLI" "$*" >> "$MV_ORCH_TEST_LOG"\n'
            "else\n"
            '    printf "python3 %s\\n" "$*" >> "$MV_ORCH_TEST_LOG"\n'
            "fi\n"
            'case "$1" in\n'
            "  conformance/run_all.py|*/conformance/run_all.py)\n"
            "    exit 0 ;;\n"
            "  scripts/test_plugin.py|*/scripts/test_plugin.py)\n"
            '    printf "MV_TEST_PLUGIN_REQUIRE_CLI=%s\\n" '
            '"${MV_TEST_PLUGIN_REQUIRE_CLI-}" >> "$MV_ORCH_TEST_ENV_LOG"\n'
            "    exit 0 ;;\n"
            "  scripts/release/test_export.py|*/scripts/release/test_export.py)\n"
            "    exit 0 ;;\n"
            "  *)\n"
            '    printf "python3 shim: unexpected invocation: python3 %s\\n" "$*" >&2\n'
            "    exit 99 ;;\n"
            "esac\n"
        )
        python3.chmod(0o755)

    def run_remote(self, role, extra=None, unset=()):
        if self.check_log_path.exists():
            self.check_log_path.unlink()
        if self.env_log_path.exists():
            self.env_log_path.unlink()
        env = _scrubbed_env()
        env.update(self.env)
        env["MV_ORCH_ROLE"] = role
        if extra:
            env.update(extra)
        for var in unset:
            env.pop(var, None)
        return subprocess.run(
            ["sh", str(self.repo / "scripts/ci/orchestrate.sh"), "--remote"],
            cwd=str(self.repo),
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )

    def plan_commands_for_role(self, role, msrv="1.99"):
        env = _scrubbed_env()
        env.update(self.env)
        plan_proc = subprocess.run(
            ["sh", str(self.repo / "scripts/ci/orchestrate.sh"), "--plan"],
            cwd=str(self.repo),
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        plan = json.loads(plan_proc.stdout)
        by_role = {entry["role"]: entry for entry in plan["roles"]}
        entry = by_role[role]
        cmds = [item["command"].replace("<rust-version>", msrv) for item in entry["checks"]]
        cmds.extend(item["command"] for item in entry["targets"])
        return cmds

    def check_log(self):
        if not self.check_log_path.exists():
            return []
        return self.check_log_path.read_text().splitlines()

    def test_mac_runner_runs_assigned_checks_and_apple_targets(self):
        result = self.run_remote("mac-runner")
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["role"], "mac-runner")
        self.assertEqual(payload["commit"], self.repo_commit)
        self.assertTrue(payload["complete"])
        self.assertEqual(payload["status"], "ok")
        self.assertEqual([item["name"] for item in payload["checks"]], ROLE_CHECKS["mac-runner"])
        self.assertEqual([item["triple"] for item in payload["targets"]], ROLE_TARGETS["mac-runner"])
        log = self.check_log()
        self.assertEqual(log, self.plan_commands_for_role("mac-runner"))
        self.assertNotIn("python3 conformance/run_all.py", log)
        self.assertTrue(any(line.endswith("MV_TEST_PLUGIN_REQUIRE_CLI=1") for line in self.env_log_path.read_text().splitlines()))

    def test_linux_build_runs_assigned_checks_and_linux_targets(self):
        result = self.run_remote("linux-build")
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["role"], "linux-build")
        self.assertEqual(payload["commit"], self.repo_commit)
        self.assertTrue(payload["complete"])
        self.assertEqual([item["name"] for item in payload["checks"]], ROLE_CHECKS["linux-build"])
        self.assertEqual([item["triple"] for item in payload["targets"]], ROLE_TARGETS["linux-build"])
        log = self.check_log()
        self.assertEqual(log, self.plan_commands_for_role("linux-build"))
        self.assertNotIn("MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py", log)
        env_log = self.env_log_path.read_text()
        self.assertIn("RUSTDOCFLAGS=-D warnings", env_log)
        self.assertIn("RUSTUP_TOOLCHAIN=1.99", env_log)

    def test_parent_env_does_not_leak_into_remote_checks(self):
        """Revert: drop _scrubbed_env() or MV_GATE_* entries -> fails with leaked parent env in check/env logs."""
        with mock.patch.dict(
            os.environ,
            {
                "MV_TEST_PLUGIN_REQUIRE_CLI": "1",
                "MV_GATE_HOST_ROLE": "bogus",
                "RUSTDOCFLAGS": "-D leaked",
                "RUSTUP_TOOLCHAIN": "leaked-toolchain",
            },
        ):
            for role in ("mac-runner", "linux-build"):
                with self.subTest(role=role):
                    result = self.run_remote(role)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(self.check_log(), self.plan_commands_for_role(role))
                    env_lines = self.env_log_path.read_text().splitlines()
                    self.assertIn("MV_GATE_HOST_ROLE=", env_lines)
                    self.assertNotIn("MV_GATE_HOST_ROLE=bogus", env_lines)

    def test_remote_noisy_stdout_does_not_corrupt_json(self):
        for role in ("mac-runner", "linux-build"):
            result = self.run_remote(role, extra={"MV_ORCH_TEST_NOISY_STDOUT": "1"})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("stdout noise", result.stdout)
            payload = json.loads(result.stdout)
            self.assertEqual(payload["role"], role)
            self.assertEqual(payload["commit"], self.repo_commit)
            self.assertEqual(payload["status"], "ok")
            self.assertIn("cargo stdout noise:", result.stderr)
            self.assertIn("python3 stdout noise:", result.stderr)
            self.assertIn("build.sh stdout noise:", result.stderr)
            if role == "linux-build":
                self.assertIn("private-names stdout noise", result.stderr)

    def test_remote_commit_mismatch_refused(self):
        (self.repo / "other.txt").write_text("other\n")
        self._git("add", "other.txt")
        self._git("commit", "-q", "-m", "other")
        result = self.run_remote("mac-runner", extra={"MV_ORCH_COMMIT": self.repo_commit})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("does not match", result.stderr)
        self.assertEqual(self.check_log(), [])

    def test_remote_reports_own_head_when_commit_unset(self):
        result = self.run_remote("mac-runner", unset=("MV_ORCH_COMMIT",))
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        head = self._git("rev-parse", "HEAD").stdout.strip()
        self.assertEqual(payload["commit"], head)
        self.assertEqual(payload["commit"], self.repo_commit)

    def test_remote_short_sha_of_head_passes(self):
        short = self.repo_commit[:12]
        result = self.run_remote("mac-runner", extra={"MV_ORCH_COMMIT": short})
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["commit"], self.repo_commit)

    def test_remote_tag_pointing_at_head_passes(self):
        self._git("tag", "orch-head")
        result = self.run_remote("mac-runner", extra={"MV_ORCH_COMMIT": "orch-head"})
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["commit"], self.repo_commit)

    def test_remote_short_sha_of_other_commit_refused(self):
        (self.repo / "other.txt").write_text("other\n")
        self._git("add", "other.txt")
        self._git("commit", "-q", "-m", "other")
        other = self._git("rev-parse", "HEAD").stdout.strip()
        self.assertNotEqual(other, self.repo_commit)
        short = self.repo_commit[:12]
        result = self.run_remote("mac-runner", extra={"MV_ORCH_COMMIT": short})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("does not match", result.stderr)
        self.assertEqual(self.check_log(), [])

    def test_remote_unresolvable_commit_refused(self):
        result = self.run_remote("mac-runner", extra={"MV_ORCH_COMMIT": "not-a-commit"})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("does not resolve", result.stderr)
        self.assertEqual(self.check_log(), [])

    def test_remote_dirty_tree_refused(self):
        (self.repo / "untracked.tmp").write_text("dirty\n")
        result = self.run_remote("mac-runner")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("dirty", result.stderr)
        self.assertEqual(self.check_log(), [])

    def test_msrv_lookup_failure_does_not_run_cargo_build(self):
        (self.repo / "Cargo.toml").write_text('[workspace.package]\nversion = "0.0.0"\n')
        self._git("add", "Cargo.toml")
        self._git("commit", "-q", "-m", "drop rust-version")
        new_commit = self._git("rev-parse", "HEAD").stdout.strip()
        result = self.run_remote("linux-build", extra={"MV_ORCH_COMMIT": new_commit})
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["status"], "failed")
        checks_by_name = {item["name"]: item["exit_code"] for item in payload["checks"]}
        self.assertEqual(checks_by_name["msrv"], 1)
        self.assertIn("rust-version missing", result.stderr)
        build_calls = [line for line in self.check_log() if "build --workspace --locked" in line]
        self.assertEqual(build_calls, ["cargo build --workspace --locked"])

    def test_windows_build_is_complete_with_no_assigned_work(self):
        result = self.run_remote("windows-build")
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["role"], "windows-build")
        self.assertEqual(payload["commit"], self.repo_commit)
        self.assertTrue(payload["complete"])
        self.assertEqual(payload["status"], "ok")
        self.assertEqual(payload["checks"], [])
        self.assertEqual(payload["targets"], [])
        self.assertEqual(self.check_log(), self.plan_commands_for_role("windows-build"))

    def test_unknown_role_refused(self):
        result = self.run_remote("hosted-runner")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("MV_ORCH_ROLE", result.stderr)


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    program = unittest.main(exit=False)
    skipped = len(program.result.skipped)
    if skipped:
        sys.stderr.write(f"SKIP: {skipped} test(s) skipped\n")
    sys.exit(0 if program.result.wasSuccessful() else 1)
