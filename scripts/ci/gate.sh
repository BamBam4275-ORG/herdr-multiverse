#!/bin/sh
# Run the required local checks from AGENTS.md (plus release export and
# private-names checks) and write a minisign-signed receipt for the current
# HEAD commit. Fails closed if the index or tracked worktree differs from
# HEAD, if untracked non-ignored files exist, or if any check exits nonzero,
# writing no receipt in those cases.
#
# Usage: scripts/ci/gate.sh
#
# Required environment:
#   MV_GATE_KEY_FILE     minisign secret key: a regular file with no
#                        group/other permission bits. The path and file
#                        contents are never printed.
#   MV_GATE_RECEIPT_DIR  directory that receives <commit>/receipt.json
#                        and receipt.json.minisig
#   MV_GATE_HOST_ROLE    nonempty capability role recorded in the receipt
#   MV_PRIVATE_NAMES     path to a non-empty private-names deny-list file
#                        (falls back to $HOME/.config/multiverse/private-names.txt
#                        when present; fails closed if neither exists or is empty)
#
# Optional environment:
#   MV_GATE_TARGET         explicit target triple (default: rustc -vV host:)
#   MV_GATE_ARTIFACTS      newline-separated relative paths of build artifacts
#                          to SHA-256 hash into the receipt's artifacts list
#   MV_GATE_ARTIFACTS_DIR  root directory for MV_GATE_ARTIFACTS (default: repo root)
#
# POSIX sh only.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)
cd "$REPO_ROOT"

die() {
    printf '%s\n' "$1" >&2
    exit "${2:-2}"
}

# Refuse before any check runs: a missing/unsafe key must not be used, and
# must not be printed. [ -f ] follows symlinks; [ -L ] rejects them so the
# mode check applies to the key file itself.
if [ -z "${MV_GATE_KEY_FILE:-}" ]; then
    die "gate: MV_GATE_KEY_FILE is unset"
fi
if [ ! -f "$MV_GATE_KEY_FILE" ] || [ -L "$MV_GATE_KEY_FILE" ]; then
    die "gate: MV_GATE_KEY_FILE is not a regular file"
fi
if [ -n "$(find "$MV_GATE_KEY_FILE" \( \
        -perm -g=r -o -perm -g=w -o -perm -g=x -o \
        -perm -o=r -o -perm -o=w -o -perm -o=x \) -print)" ]; then
    die "gate: MV_GATE_KEY_FILE is accessible by group or other"
fi

if [ -z "${MV_GATE_RECEIPT_DIR:-}" ]; then
    die "gate: MV_GATE_RECEIPT_DIR is unset"
fi
if [ -z "$(printf '%s' "${MV_GATE_HOST_ROLE:-}" | tr -d ' \t\r\n')" ]; then
    die "gate: MV_GATE_HOST_ROLE is unset or blank"
fi

if ! command -v minisign >/dev/null 2>&1; then
    die "gate: minisign is not installed -- cannot sign a receipt"
fi

# Resolve the private-names deny-list from MV_PRIVATE_NAMES or the standard
# operator path, failing closed so the private-names gate check never skips.
if [ -z "${MV_PRIVATE_NAMES:-}" ] && [ -n "${HOME:-}" ] \
        && [ -f "$HOME/.config/multiverse/private-names.txt" ]; then
    MV_PRIVATE_NAMES="$HOME/.config/multiverse/private-names.txt"
    export MV_PRIVATE_NAMES
fi
if [ -z "${MV_PRIVATE_NAMES:-}" ]; then
    die "gate: MV_PRIVATE_NAMES is unset -- private-names scan cannot skip"
fi
if [ ! -f "$MV_PRIVATE_NAMES" ]; then
    die "gate: MV_PRIVATE_NAMES file not found -- private-names scan cannot skip"
fi
if [ -z "$(grep -vE '^[[:space:]]*(#|$)' "$MV_PRIVATE_NAMES" || true)" ]; then
    die "gate: MV_PRIVATE_NAMES file has no entries -- private-names scan cannot skip"
fi

COMMIT=$(git -C "$REPO_ROOT" rev-parse HEAD) || die "gate: could not resolve HEAD"
if [ -z "$COMMIT" ]; then
    die "gate: HEAD commit is empty"
fi

# Fail closed unless index and tracked worktree match HEAD and no untracked
# non-ignored files exist, so a receipt never certifies an untested tree.
if ! TREE_STATUS=$(git -C "$REPO_ROOT" status --porcelain --untracked-files=all); then
    die "gate: could not inspect working tree status"
fi
if [ -n "$TREE_STATUS" ]; then
    die "gate: working tree or index is dirty -- commit or remove changes before running the gate"
fi

CMD_LOG=$(mktemp "${TMPDIR:-/tmp}/mv-gate-cmds.XXXXXX")
RECEIPT_TMP=""
trap 'rm -f "$CMD_LOG" "$RECEIPT_TMP"' 0
trap 'exit 1' HUP INT TERM

tool_version() {
    cmd=$1
    if ! command -v "$cmd" >/dev/null 2>&1; then
        printf '%s' ""
        return 0
    fi
    ver=$("$cmd" --version 2>&1) || true
    printf '%s\n' "$ver" | {
        IFS= read -r line || true
        printf '%s' "$line"
    }
}

GATE_RUSTC=$(tool_version rustc)
GATE_CARGO=$(tool_version cargo)
GATE_PYTHON3=$(tool_version python3)
if [ -z "$(printf '%s' "$GATE_RUSTC" | tr -d ' \t\r\n')" ] \
        || [ -z "$(printf '%s' "$GATE_CARGO" | tr -d ' \t\r\n')" ] \
        || [ -z "$(printf '%s' "$GATE_PYTHON3" | tr -d ' \t\r\n')" ]; then
    die "gate: could not determine required toolchain versions (rustc, cargo, python3)"
fi

if [ -n "${MV_GATE_TARGET:-}" ]; then
    GATE_TARGET=$MV_GATE_TARGET
else
    GATE_TARGET=$(rustc -vV 2>/dev/null | awk '/^host:/ { print $2; exit }')
fi
if [ -z "$(printf '%s' "${GATE_TARGET:-}" | tr -d ' \t\r\n')" ]; then
    die "gate: could not determine target triple"
fi

GATE_STARTED=$(date -u +%Y-%m-%dT%H:%M:%SZ)

# Columns: name, exit_code, command. Command is last so it may contain tabs.
record_command() {
    printf '%s\t%s\t%s\n' "$1" "$3" "$2" >> "$CMD_LOG"
}

run_check() {
    name=$1
    display=$2
    shift 2
    printf '%s\n' "== $display =="
    set +e
    "$@"
    code=$?
    set -e
    if [ "$code" -ne 0 ]; then
        printf 'gate: %s failed (exit %s)\n' "$name" "$code" >&2
        exit 1
    fi
    record_command "$name" "$display" "$code"
}

# Required set and order: AGENTS.md, plus scripts/test_plugin.py with
# MV_TEST_PLUGIN_REQUIRE_CLI=1, scripts/release/test_export.py, and
# scripts/check-private-names.sh. Names and commands are the canonical
# ordered list verify-gate.sh requires.
run_check cargo-build \
    "cargo build --workspace --locked" \
    cargo build --workspace --locked

run_check cargo-fmt \
    "cargo fmt --all -- --check" \
    cargo fmt --all -- --check

run_check cargo-clippy \
    "cargo clippy --workspace --all-targets --all-features --locked -- -D warnings" \
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

run_check cargo-test \
    "cargo test --workspace --all-features --locked --no-fail-fast" \
    cargo test --workspace --all-features --locked --no-fail-fast

run_check conformance \
    "python3 conformance/run_all.py" \
    python3 conformance/run_all.py

printf '%s\n' "== RUSTDOCFLAGS=-D warnings cargo doc --workspace --all-features --no-deps --locked =="
set +e
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
doc_code=$?
set -e
if [ "$doc_code" -ne 0 ]; then
    printf 'gate: cargo-doc failed (exit %s)\n' "$doc_code" >&2
    exit 1
fi
record_command cargo-doc \
    "RUSTDOCFLAGS=-D warnings cargo doc --workspace --all-features --no-deps --locked" \
    "$doc_code"

run_check cargo-deny \
    "cargo deny check" \
    cargo deny check

printf '%s\n' "== MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py =="
set +e
MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py
plugin_code=$?
set -e
if [ "$plugin_code" -ne 0 ]; then
    printf 'gate: test-plugin failed (exit %s)\n' "$plugin_code" >&2
    exit 1
fi
record_command test-plugin \
    "MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py" \
    "$plugin_code"

run_check test-export \
    "python3 scripts/release/test_export.py" \
    python3 scripts/release/test_export.py

# Guard again right before execution so a removed/emptied deny-list cannot
# silently turn check-private-names.sh into a skip mid-run.
if [ ! -f "$MV_PRIVATE_NAMES" ] \
        || [ -z "$(grep -vE '^[[:space:]]*(#|$)' "$MV_PRIVATE_NAMES" || true)" ]; then
    die "gate: MV_PRIVATE_NAMES became unavailable before private-names scan" 1
fi
run_check private-names \
    "sh scripts/check-private-names.sh" \
    sh scripts/check-private-names.sh

# Refuse to sign if checks mutated the tracked tree, created unignored files,
# or moved HEAD.
AFTER_COMMIT=$(git -C "$REPO_ROOT" rev-parse HEAD) || die "gate: could not re-read HEAD" 1
if [ "$AFTER_COMMIT" != "$COMMIT" ]; then
    die "gate: HEAD changed during gate checks" 1
fi
if ! AFTER_STATUS=$(git -C "$REPO_ROOT" status --porcelain --untracked-files=all); then
    die "gate: could not re-inspect working tree status" 1
fi
if [ -n "$AFTER_STATUS" ]; then
    die "gate: working tree became dirty during gate checks" 1
fi

GATE_FINISHED=$(date -u +%Y-%m-%dT%H:%M:%SZ)
GATE_CREATED=$GATE_FINISHED

umask 077
receipt_dir="$MV_GATE_RECEIPT_DIR/$COMMIT"
mkdir -p "$receipt_dir"
receipt="$receipt_dir/receipt.json"
receipt_tmp="$receipt_dir/receipt.json.tmp"
RECEIPT_TMP=$receipt_tmp
sig="$receipt.minisig"

export GATE_COMMIT="$COMMIT"
export GATE_HOST_ROLE="$MV_GATE_HOST_ROLE"
export GATE_TARGET
export GATE_CREATED
export GATE_STARTED
export GATE_FINISHED
export GATE_RUSTC
export GATE_CARGO
export GATE_PYTHON3
export GATE_CMD_LOG="$CMD_LOG"
export GATE_ARTIFACTS="${MV_GATE_ARTIFACTS:-}"
export GATE_ARTIFACTS_DIR="${MV_GATE_ARTIFACTS_DIR:-$REPO_ROOT}"

python3 - "$receipt_tmp" <<'PY'
import hashlib
import json
import os
import sys
from pathlib import Path

commands = []
cmd_log = Path(os.environ["GATE_CMD_LOG"])
if cmd_log.exists() and cmd_log.stat().st_size:
    for line in cmd_log.read_text().splitlines():
        name, code, command = line.split("\t", 2)
        commands.append(
            {"name": name, "command": command, "exit_code": int(code)}
        )

receipt = {
    "schema_version": 1,
    "commit": os.environ["GATE_COMMIT"],
    "host_role": os.environ["GATE_HOST_ROLE"],
    "target": os.environ["GATE_TARGET"],
    "created_at": os.environ["GATE_CREATED"],
    "started_at": os.environ["GATE_STARTED"],
    "finished_at": os.environ["GATE_FINISHED"],
    "toolchain": {
        "rustc": os.environ["GATE_RUSTC"],
        "cargo": os.environ["GATE_CARGO"],
        "python3": os.environ["GATE_PYTHON3"],
    },
    "commands": commands,
}

raw_artifacts = os.environ.get("GATE_ARTIFACTS", "")
artifact_lines = [line.strip() for line in raw_artifacts.splitlines() if line.strip()]
if artifact_lines:
    root = Path(os.environ["GATE_ARTIFACTS_DIR"]).resolve()
    seen = set()
    artifacts = []
    for rel in artifact_lines:
        rel_path = Path(rel)
        if rel_path.is_absolute() or ".." in rel_path.parts:
            sys.stderr.write(f"gate: artifact path must be relative without '..': {rel}\n")
            sys.exit(2)
        if rel in seen:
            sys.stderr.write(f"gate: duplicate artifact path: {rel}\n")
            sys.exit(2)
        seen.add(rel)
        full = (root / rel_path).resolve()
        try:
            full.relative_to(root)
        except ValueError:
            sys.stderr.write(f"gate: artifact escapes artifact root: {rel}\n")
            sys.exit(2)
        if not full.is_file():
            sys.stderr.write(f"gate: artifact file not found: {rel}\n")
            sys.exit(1)
        digest = hashlib.sha256(full.read_bytes()).hexdigest()
        artifacts.append({"path": rel, "sha256": digest})
    receipt["artifacts"] = artifacts

Path(sys.argv[1]).write_text(json.dumps(receipt, indent=2) + "\n")
PY

mv "$receipt_tmp" "$receipt"

# stdin from /dev/null so a password-protected key fails closed instead of
# hanging for a prompt. Do not print the key path or its contents.
set +e
minisign -S -s "$MV_GATE_KEY_FILE" -m "$receipt" -x "$sig" </dev/null
sign_code=$?
set -e
if [ "$sign_code" -ne 0 ]; then
    rm -f "$receipt" "$sig"
    die "gate: minisign failed to sign the receipt" 1
fi

printf 'gate: signed receipt for %s\n' "$COMMIT"
