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
