#!/bin/sh
# Rehearses `herdr plugin install`/`action invoke` against this checkout
# WITHOUT ever touching a real Herdr: everything below runs against a
# freshly cloned temp "plugin root", isolated config/state/home
# directories, and a caller-supplied fake Herdr binary for $HERDR_BIN_PATH.
#
# It rehearses an install of v0.1.89, then an update to HEAD, matching the plugin contract
# (https://herdr.dev/tui/docs/plugins/#commands-and-environment):
#   Archive the previous ref (MV_REHEARSAL_PREVIOUS_REF, default v0.1.89)
#   and HEAD into separate plugin roots. Build each with no runtime env,
#   then run every manifest action, pane and event on isolated shared state.
#   Keep the old installation and invoke its event again after the update.
#
# This is a simulation, not an install: it proves the manifest's own
# commands behave as documented. It cannot prove how the real Herdr binary
# parses herdr-plugin.toml, renders the action menu, enforces
# min_herdr_version, or manages install/link/uninstall lifecycle state —
# only a real `herdr plugin install`/`link` can.
#
# Usage:
#   scripts/rehearsal/simulate-plugin-install.sh <repo-checkout> <fake-herdr-binary>
#
# <repo-checkout>     path to a herdr-multiverse git checkout (this repo).
# <fake-herdr-binary>  path to an executable used as $HERDR_BIN_PATH for
#                      every action invocation (e.g. mv-herdr's fake-herdr).
#                      While MV_TEST_FORBID_REAL_HERDR is set, it must
#                      resolve to a file inside this script's checkout.
#
# Leaves no trace outside a self-deleting mktemp -d work directory.

set -u

if [ $# -ne 2 ]; then
    echo "usage: $0 <repo-checkout> <fake-herdr-binary>" >&2
    exit 2
fi

REPO=$1
FAKE_HERDR=$2

case "$REPO" in
    /*) ;;
    *) echo "repo-checkout must be an absolute path" >&2; exit 2 ;;
esac
case "$FAKE_HERDR" in
    /*) ;;
    *) echo "fake-herdr-binary must be an absolute path" >&2; exit 2 ;;
esac
[ -f "$REPO/herdr-plugin.toml" ] || { echo "$REPO does not look like the plugin checkout (no herdr-plugin.toml)" >&2; exit 2; }
[ -x "$FAKE_HERDR" ] || { echo "$FAKE_HERDR is not an executable file" >&2; exit 2; }

# This script's own checkout, where a test-guarded fake Herdr must live.
SELF_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd -P)
# Test guard (the same rule as crates/mv-herdr/src/run.rs): while
# MV_TEST_FORBID_REAL_HERDR is set to anything but empty or `0`, the
# caller-supplied fake Herdr must resolve, symlinks followed, to a file
# inside this checkout, so a real `herdr` passed in by mistake is refused
# before any CLI invocation.
forbids_real_herdr() {
    herdr_guard=$(printf '%s' "${MV_TEST_FORBID_REAL_HERDR:-}" | tr -d ' \t\r\n')
    [ -n "$herdr_guard" ] && [ "$herdr_guard" != 0 ]
}
resolve_file() {
    herdr_target=$1
    herdr_hops=0
    while [ -h "$herdr_target" ]; do
        herdr_hops=$((herdr_hops + 1))
        [ "$herdr_hops" -le 40 ] || return 1
        # shellcheck disable=SC2012 # POSIX has no readlink; parse ls's "-> target"
        herdr_link=$(ls -ld -- "$herdr_target" | sed 's/^.* -> //')
        case "$herdr_link" in
            /*) herdr_target=$herdr_link ;;
            *) herdr_target=$(dirname -- "$herdr_target")/$herdr_link ;;
        esac
    done
    herdr_dir=$(CDPATH='' cd -- "$(dirname -- "$herdr_target")" 2>/dev/null && pwd -P) || return 1
    printf '%s/%s\n' "$herdr_dir" "$(basename -- "$herdr_target")"
}
if forbids_real_herdr; then
    herdr_resolved=$(resolve_file "$FAKE_HERDR") || herdr_resolved=
    case "$herdr_resolved" in
        "$SELF_ROOT"/*) ;;
        *)
            echo "refusing fake-herdr binary $FAKE_HERDR: MV_TEST_FORBID_REAL_HERDR is set and it does not resolve inside this checkout ($SELF_ROOT)" >&2
            exit 2
            ;;
    esac
fi

# Python reads the argv arrays without shell evaluation and owns only the
# temporary directory it creates. The shell above keeps the shared fake guard.
exec python3 "$SELF_ROOT/scripts/rehearsal/simulate_plugin_install.py" "$REPO" "$FAKE_HERDR"
