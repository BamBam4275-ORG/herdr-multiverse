#!/bin/sh
# Verify a minisign-signed gate receipt for COMMIT.
#
# Usage: scripts/ci/verify-gate.sh COMMIT [PUBLIC_KEY]
#
# PUBLIC_KEY resolution order: the explicit argument, then
# MV_GATE_PUBLIC_KEY (an absolute path), then docs/release/keys/gate.pub
# relative to the repository root. Receipts are read from
# $MV_GATE_RECEIPT_DIR/<commit>/receipt.json and receipt.json.minisig.
#
# Optional environment:
#   MV_GATE_MAX_AGE_HOURS  maximum receipt age in hours (default: 72)
#   MV_GATE_MAX_RUN_HOURS  maximum finished_at - started_at in hours (default: 24)
#   MV_GATE_ARTIFACTS_DIR  root directory for verifying any receipt artifacts
#                          entries (default: repository root)
#   MV_GATE_PUBLIC_KEY     absolute path to the gate public key, used when
#                          PUBLIC_KEY is omitted
#
# POSIX sh only.
set -eu

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo "usage: $0 COMMIT [PUBLIC_KEY]" >&2
    exit 2
fi

COMMIT=$1

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)

if [ -z "${MV_GATE_RECEIPT_DIR:-}" ]; then
    echo "verify-gate: MV_GATE_RECEIPT_DIR is unset" >&2
    exit 2
fi

if [ -n "${2:-}" ]; then
    PUBKEY=$2
elif [ -n "${MV_GATE_PUBLIC_KEY:-}" ]; then
    PUBKEY=$MV_GATE_PUBLIC_KEY
else
    PUBKEY="$REPO_ROOT/docs/release/keys/gate.pub"
fi

if [ ! -f "$PUBKEY" ]; then
    echo "verify-gate: no gate public key: pass PUBLIC_KEY, set MV_GATE_PUBLIC_KEY, or commit docs/release/keys/gate.pub (operator step)" >&2
    exit 1
fi

receipt="$MV_GATE_RECEIPT_DIR/$COMMIT/receipt.json"
sig="$receipt.minisig"

if [ ! -f "$receipt" ]; then
    echo "verify-gate: receipt is missing" >&2
    exit 1
fi
if [ ! -f "$sig" ]; then
    echo "verify-gate: receipt signature is missing" >&2
    exit 1
fi

if ! command -v minisign >/dev/null 2>&1; then
    echo "verify-gate: minisign is not installed -- cannot verify the receipt" >&2
    exit 2
fi

set +e
minisign -Vm "$receipt" -p "$PUBKEY" -x "$sig"
sig_code=$?
set -e
if [ "$sig_code" -ne 0 ]; then
    echo "verify-gate: signature verification failed" >&2
    exit 1
fi

ARTIFACT_ROOT="${MV_GATE_ARTIFACTS_DIR:-$REPO_ROOT}"

python3 - "$receipt" "$COMMIT" "$ARTIFACT_ROOT" <<'PY'
from datetime import datetime, timedelta, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import re
import sys

EXPECTED_COMMANDS = (
    ("cargo-build", "cargo build --workspace --locked"),
    ("cargo-fmt", "cargo fmt --all -- --check"),
    (
        "cargo-clippy",
        "cargo clippy --workspace --all-targets --all-features --locked -- -D warnings",
    ),
    ("cargo-test", "cargo test --workspace --all-features --locked --no-fail-fast"),
    ("conformance", "python3 conformance/run_all.py"),
    (
        "cargo-doc",
        "RUSTDOCFLAGS=-D warnings cargo doc --workspace --all-features --no-deps --locked",
    ),
    ("cargo-deny", "cargo deny check"),
    ("test-plugin", "MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py"),
    ("test-export", "python3 scripts/release/test_export.py"),
    ("private-names", "sh scripts/check-private-names.sh"),
)
REQUIRED_FIELDS = (
    "schema_version",
    "commit",
    "host_role",
    "target",
    "created_at",
    "started_at",
    "finished_at",
    "toolchain",
    "commands",
)
REQUIRED_TOOLCHAIN_KEYS = ("rustc", "cargo", "python3")
TARGET_TRIPLE_RE = re.compile(r"^[A-Za-z0-9_]+-[A-Za-z0-9_]+-[A-Za-z0-9_-]+$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
MAX_FUTURE_SKEW_SECONDS = 300


def fail(message, code=1):
    sys.stderr.write(f"verify-gate: {message}\n")
    sys.exit(code)


def parse_utc_timestamp(value, field_name):
    if not isinstance(value, str) or not value:
        fail(f"{field_name} must be a nonempty UTC timestamp string")
    try:
        dt = datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")
    except ValueError:
        fail(f"{field_name} is not a valid UTC ISO-8601 timestamp (YYYY-MM-DDTHH:MM:SSZ)")
    return dt.replace(tzinfo=timezone.utc)


raw_max_age = os.environ.get("MV_GATE_MAX_AGE_HOURS", "")
if raw_max_age == "":
    max_age_hours = 72.0
else:
    try:
        max_age_hours = float(raw_max_age)
    except ValueError:
        fail("MV_GATE_MAX_AGE_HOURS must be a positive number", code=2)
    if not math.isfinite(max_age_hours) or max_age_hours <= 0:
        fail("MV_GATE_MAX_AGE_HOURS must be a positive number", code=2)

raw_max_run = os.environ.get("MV_GATE_MAX_RUN_HOURS", "")
if raw_max_run == "":
    max_run_hours = 24.0
else:
    try:
        max_run_hours = float(raw_max_run)
    except ValueError:
        fail("MV_GATE_MAX_RUN_HOURS must be a positive number", code=2)
    if not math.isfinite(max_run_hours) or max_run_hours <= 0:
        fail("MV_GATE_MAX_RUN_HOURS must be a positive number", code=2)

path = Path(sys.argv[1])
want_commit = sys.argv[2]
artifact_root = Path(sys.argv[3]).resolve()

try:
    data = json.loads(path.read_text())
except (OSError, ValueError) as error:
    fail(f"receipt is not valid JSON: {error}")

if not isinstance(data, dict):
    fail("receipt is not a JSON object")

missing_fields = [name for name in REQUIRED_FIELDS if name not in data]
if missing_fields:
    fail(f"receipt missing required field(s): {', '.join(missing_fields)}")

schema_version = data.get("schema_version")
if isinstance(schema_version, bool) or schema_version != 1:
    fail("unknown schema_version")

commit = data.get("commit")
if not isinstance(commit, str) or not commit or commit != want_commit:
    fail("commit mismatch")

host_role = data.get("host_role")
if not isinstance(host_role, str) or not host_role.strip():
    fail("host_role must be a nonempty string")

target = data.get("target")
if not isinstance(target, str) or not TARGET_TRIPLE_RE.match(target):
    fail("target must be a valid target triple")

created_at = parse_utc_timestamp(data.get("created_at"), "created_at")
started_at = parse_utc_timestamp(data.get("started_at"), "started_at")
finished_at = parse_utc_timestamp(data.get("finished_at"), "finished_at")

now = datetime.now(timezone.utc)
for field_name, value in (
    ("created_at", created_at),
    ("started_at", started_at),
    ("finished_at", finished_at),
):
    if value - now > timedelta(seconds=MAX_FUTURE_SKEW_SECONDS):
        fail(f"receipt {field_name} is in the future")
# gate.sh stamps created_at from finished_at, so a receipt whose two differ
# was not produced by gate.sh; tying them makes the created_at age check
# below bound finished_at too.
if created_at != finished_at:
    fail("created_at does not match finished_at")
if finished_at < started_at:
    fail("finished_at precedes started_at")
if finished_at - started_at > timedelta(hours=max_run_hours):
    fail(f"started_at is more than {max_run_hours:g}h before finished_at")
if now - created_at > timedelta(hours=max_age_hours):
    fail(f"receipt is expired (older than {max_age_hours:g}h)")
if now - started_at > timedelta(hours=max_age_hours):
    fail(f"receipt started_at is expired (older than {max_age_hours:g}h)")

toolchain = data.get("toolchain")
if not isinstance(toolchain, dict):
    fail("toolchain must be a JSON object")
for key in REQUIRED_TOOLCHAIN_KEYS:
    val = toolchain.get(key)
    if not isinstance(val, str) or not val.strip() or val.strip().lower() == "unavailable":
        fail(f"toolchain.{key} must be a nonempty version string")
for key, val in toolchain.items():
    if not isinstance(key, str) or not key.strip() or not isinstance(val, str) or not val.strip():
        fail("toolchain entries must be nonempty strings")

commands = data.get("commands")
if not isinstance(commands, list):
    fail("commands is not a list")

expected_map = dict(EXPECTED_COMMANDS)
expected_names = [name for name, _ in EXPECTED_COMMANDS]

seen_names = set()
observed_names = []
observed_commands = {}
for item in commands:
    if not isinstance(item, dict):
        fail("command entry is not an object")
    name = item.get("name")
    if not isinstance(name, str) or not name.strip():
        fail("command entry missing name")
    if name in seen_names:
        fail(f"duplicate command entry: {name}")
    seen_names.add(name)
    if name not in expected_map:
        fail(f"unknown command entry: {name}")
    command_text = item.get("command")
    if not isinstance(command_text, str) or not command_text.strip():
        fail(f"command entry missing command text: {name}")
    exit_code = item.get("exit_code")
    if isinstance(exit_code, bool) or not isinstance(exit_code, int):
        fail(f"command exit_code must be an integer: {name}")
    if exit_code != 0:
        fail(f"required command did not exit 0: {name}")
    observed_names.append(name)
    observed_commands[name] = command_text

missing = [name for name in expected_names if name not in seen_names]
if missing:
    fail(f"missing required command(s): {', '.join(missing)}")

if observed_names != expected_names:
    fail("commands are out of canonical order")

for name, expected_cmd in EXPECTED_COMMANDS:
    if observed_commands[name] != expected_cmd:
        fail(f"command text mismatch for {name}")

if "artifacts" in data:
    artifacts = data["artifacts"]
    if not isinstance(artifacts, list):
        fail("artifacts must be a list")
    seen_paths = set()
    for entry in artifacts:
        if not isinstance(entry, dict):
            fail("artifact entry is not an object")
        rel = entry.get("path")
        if not isinstance(rel, str) or not rel.strip() or "\x00" in rel:
            fail("artifact entry missing valid path")
        rel_path = Path(rel)
        if rel_path.is_absolute() or ".." in rel_path.parts:
            fail(f"artifact path must be relative without '..': {rel}")
        if rel in seen_paths:
            fail(f"duplicate artifact path: {rel}")
        seen_paths.add(rel)
        digest = entry.get("sha256")
        if not isinstance(digest, str) or not SHA256_RE.match(digest):
            fail(f"artifact entry has missing or invalid sha256: {rel}")
        full = (artifact_root / rel_path).resolve()
        try:
            full.relative_to(artifact_root)
        except ValueError:
            fail(f"artifact path escapes artifact root: {rel}")
        if not full.is_file():
            fail(f"artifact file missing: {rel}")
        actual = hashlib.sha256(full.read_bytes()).hexdigest()
        if actual != digest:
            fail(f"artifact hash mismatch for {rel}")
PY
