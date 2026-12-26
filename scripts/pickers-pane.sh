#!/bin/sh
# Print the open-picker list once, then leave a prompt even if the report fails.
# On a tty, a numbered prompt focuses the chosen pane via `pickers --focus`
# (herdr pane focus only — never agent prompt, never keystrokes into the
# target). Run plugin-action as a child so its managed-action exports stay
# there. POSIX sh.
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
"$SCRIPT_DIR/plugin-action.sh" pickers
if [ -t 0 ]; then
    printf 'Select 1-9, or q to quit: ' >&2
    IFS= read -r choice || choice=
    case "$choice" in
        q|Q|'') ;;
        *)
            "$SCRIPT_DIR/plugin-action.sh" pickers --focus "$choice" || :
            ;;
    esac
fi
if [ -n "${SHELL:-}" ] && [ -f "$SHELL" ] && [ -x "$SHELL" ]; then
    exec "$SHELL" -i
fi
exec /bin/sh -i
