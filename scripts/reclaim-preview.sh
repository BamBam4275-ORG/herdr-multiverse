#!/bin/sh
# Explicitly enumerate the fleet: tasks' reclaim preview otherwise scopes to
# cwd or refuses an implicit fleet-wide operation. All calls remain readers.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
projects=$("$SCRIPT_DIR/plugin-action.sh" projects --names)
if [ -z "$projects" ]; then
    echo "reclaim-preview: no projects configured"
    exit 0
fi
printf '%s\n' "$projects" | while IFS= read -r project; do
    printf '\nReclaim preview: %s\n' "$project"
    "$SCRIPT_DIR/plugin-action.sh" tasks --read-only --reclaimable -- "$project"
done
