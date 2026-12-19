#!/bin/sh
# Print the board once, then leave a prompt even if the report fails.
# Run plugin-action as a child so its managed-action exports stay there.
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
"$SCRIPT_DIR/plugin-action.sh" board --all --read-only
if [ -n "${SHELL:-}" ] && [ -f "$SHELL" ] && [ -x "$SHELL" ]; then
    exec "$SHELL" -i
fi
exec /bin/sh -i
