#!/bin/sh
# Unused by the current manifest; retained for old callers, removed next release.
# Explicitly enumerate the fleet: tasks' reclaim preview otherwise scopes to
# cwd or refuses an implicit fleet-wide operation. All calls remain readers.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
projects=$("$SCRIPT_DIR/plugin-action.sh" projects --names)
# That call has already warned about a version mismatch (warn-version-drift.sh).
MULTIVERSE_PLUGIN_VERSION_CHECKED=1
export MULTIVERSE_PLUGIN_VERSION_CHECKED
if [ -z "$projects" ]; then
    echo "reclaim-preview: no projects configured"
    exit 0
fi
# One failing project must not hide the rest: finish the list, then exit with
# the first failure. The braces keep `status` in the pipeline's subshell.
printf '%s\n' "$projects" | {
    status=0
    while IFS= read -r project; do
        printf '\nReclaim preview: %s\n' "$project"
        code=0
        "$SCRIPT_DIR/plugin-action.sh" tasks --read-only --reclaimable -- "$project" || code=$?
        if [ "$code" -ne 0 ]; then
            echo "reclaim-preview: $project failed (exit $code)" >&2
            [ "$status" -ne 0 ] || status=$code
        fi
    done
    exit "$status"
}
