#!/bin/sh
# Unused by the current manifest; retained for old callers, removed next release.
# Print the board once, then leave a prompt even if the report fails.
# Run plugin-action as a child so its managed-action exports stay there.
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
# open-dashboard.sh has already warned about a version mismatch, and the board
# clears the screen, so a warning here would be lost.
MULTIVERSE_PLUGIN_VERSION_CHECKED=1 "$SCRIPT_DIR/plugin-action.sh" board --all --read-only
if [ -n "${SHELL:-}" ] && [ -f "$SHELL" ] && [ -x "$SHELL" ]; then
    exec "$SHELL" -i
fi
exec /bin/sh -i
