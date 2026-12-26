#!/bin/sh
# Full fleet gate. Run from the checked-out commit on a build host through
# `multiverse heavy run --pool local -- sh scripts/gate.sh`.
# CARGO_HOME, RUSTUP_HOME, CARGO_TARGET_DIR and CARGO_BUILD_BUILD_DIR are
# inherited unchanged. MV_GATE_FIXTURE_PARENT defaults to HOME; it must be
# outside temporary/shared-build trees, with private ancestors (see
# docs/configuration.md, "Running the heavy_suite integration tests").
# This gate does not sign receipts or install/publish anything.
set -eu

die() {
    printf 'gate: %s\n' "$1" >&2
    exit 2
}

[ "$#" -eq 0 ] || die 'usage: sh scripts/gate.sh (no arguments)'

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)
cd "$REPO_ROOT"

# Keep this guard identical in both deploy entry points. The inline Python
# bounds the whole Git process group, including a stalled transport/helper.
check_main_ancestor() {
    python3 - "$1" "$2" "$3" <<'PY'
import datetime
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import uuid

root, revision, entry = sys.argv[1:]
run_id = entry + "-" + uuid.uuid4().hex
private_ref = "refs/multiverse/deploy-guard/" + run_id + "/main"
env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GIT_ASKPASS="true",
           SSH_ASKPASS="true", GCM_INTERACTIVE="never", GIT_SSH_VARIANT="ssh",
           GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=10 -o ConnectionAttempts=1")


def git(*args):
    proc = subprocess.Popen(["git", "-C", root, *args], env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, start_new_session=True)
    try:
        out, err = proc.communicate(timeout=30)
    except BaseException:
        # Kill only this command's session, never another invocation's Git.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.communicate()
        raise
    result = subprocess.CompletedProcess(proc.args, proc.returncode, out, err)
    result.check_returncode()
    return out.strip()


try:
    record_dir = Path(git("rev-parse", "--git-path", "multiverse-deploy-guard"))
    if not record_dir.is_absolute():
        record_dir = Path(root) / record_dir
except (OSError, subprocess.SubprocessError):
    sys.exit(entry + ": cannot locate Git guard records; refusing")

commit = None
main_commit = None
allowed = False
reason = "cannot resolve the requested commit"
try:
    commit = git("rev-parse", "--verify", revision)
    reason = "origin/main unavailable after two fetch attempts"
    for attempt in range(2):
        try:
            git("fetch", "--quiet", "--no-tags", "--no-write-fetch-head",
                "--refmap=", "--no-recurse-submodules", "--no-auto-maintenance",
                "--no-prune", "--no-prune-tags", "origin",
                "+refs/heads/main:" + private_ref)
            break
        except (OSError, subprocess.SubprocessError):
            if attempt == 1:
                raise
            time.sleep(5)
    main_commit = git("rev-parse", "--verify", private_ref + "^{commit}")
    reason = "commit is not an ancestor of freshly fetched origin/main"
    git("merge-base", "--is-ancestor", commit, main_commit)
    allowed = True
    reason = "commit is an ancestor of freshly fetched origin/main"
except (OSError, subprocess.SubprocessError):
    pass
finally:
    try:
        git("update-ref", "-d", private_ref)
    except (OSError, subprocess.SubprocessError):
        allowed = False
        reason = "cannot remove the private main ref; refusing"

record = dict(entry=entry, revision=revision, commit=commit,
              main_commit=main_commit, result="allowed" if allowed else "refused",
              reason=reason, checked_at=datetime.datetime.now(datetime.timezone.utc).isoformat())
try:
    record_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    record_path = record_dir / (run_id + ".json")
    with record_path.open("x", encoding="utf-8") as stream:
        json.dump(record, stream, indent=2)
        stream.write("\n")
except OSError:
    sys.exit(entry + ": cannot record the main-ancestor check; refusing")
print(entry + ": " + reason + "; record: " + str(record_path),
      file=sys.stdout if allowed else sys.stderr)
sys.exit(0 if allowed else 1)
PY
}

check_main_ancestor "$REPO_ROOT" 'HEAD^{commit}' gate

# Respect a smaller operator cap, and refuse an accidental unbounded run.
CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
RUST_TEST_THREADS=${RUST_TEST_THREADS:-4}
case "$CARGO_BUILD_JOBS" in
    1|2|3|4) ;;
    *) die 'CARGO_BUILD_JOBS must be between 1 and 4' ;;
esac
case "$RUST_TEST_THREADS" in
    1|2|3|4) ;;
    *) die 'RUST_TEST_THREADS must be between 1 and 4' ;;
esac
export CARGO_BUILD_JOBS RUST_TEST_THREADS

fixture_parent=${MV_GATE_FIXTURE_PARENT:-${HOME:-}}
case "$fixture_parent" in
    /*) ;;
    *) die 'MV_GATE_FIXTURE_PARENT (or HOME) must be an absolute directory' ;;
esac
[ -d "$fixture_parent" ] || die 'fixture parent must already exist'
fixture_parent=$(CDPATH='' cd -- "$fixture_parent" && pwd -P)

# Never adopt an inherited fixture root: cleanup owns only this mktemp child.
# Do not chmod the parent or remove anything else in it.
umask 077
fixture_root=$(mktemp -d "$fixture_parent/mv-gate.XXXXXX")
cleanup() {
    gate_status=$?
    trap - 0
    if ! rm -rf -- "$fixture_root"; then
        printf 'gate: could not remove its fixture root: %s\n' "$fixture_root" >&2
        if [ "$gate_status" -eq 0 ]; then gate_status=1; fi
    fi
    exit "$gate_status"
}
trap cleanup 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

MV_HEAVY_SUITE_FIXTURE_ROOT=$fixture_root
MV_REQUIRE_HEAVY_SUITE_INTEGRATION=1
export MV_HEAVY_SUITE_FIXTURE_ROOT MV_REQUIRE_HEAVY_SUITE_INTEGRATION

run_check() {
    printf '\n== %s ==\n' "$*"
    "$@"
}

run_check cargo build --workspace --locked
run_check cargo fmt --all -- --check
run_check cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
run_check cargo test --workspace --all-features --locked --no-fail-fast
# Keep the dedicated broker result visible, and never let a capability skip
# stand in for its positive supervisor fixtures.
run_check cargo test -p mv-cli --features test-heavy-suite --test heavy_suite --locked
run_check python3 conformance/run_all.py
RUSTDOCFLAGS='-D warnings'
export RUSTDOCFLAGS
run_check cargo doc --workspace --all-features --no-deps --locked
run_check cargo deny check
MV_TEST_PLUGIN_REQUIRE_CLI=1
export MV_TEST_PLUGIN_REQUIRE_CLI
run_check python3 -B scripts/test_plugin.py
run_check python3 -B scripts/release/test_install_local.py

printf '\ngate: all checks passed\n'
