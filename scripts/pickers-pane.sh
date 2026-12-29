#!/bin/sh
# Print the open-picker list once, then leave a prompt even if the report fails.
# On a tty, a numbered prompt focuses the chosen pane via `pickers --focus`
# (herdr agent focus only — never agent prompt, never keystrokes into the
# target). Resolve the number against this printed snapshot (column 3 is the
# pane id), never a later rescan, so a picker that opens, closes, or reorders
# while the prompt is open cannot steal the selection. Run plugin-action as
# a child so its managed-action exports stay there. POSIX sh.
#
# On a tty the open decision cards follow the pickers. dN hands that row's
# card id (column 3) to `pickers --answer`, which shows the card, takes the
# answer, confirms it and records it; this script never sees the answer. That
# command also refuses to run for an agent. Its checks stop accidents, not a
# program acting as the user.
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
# open-pickers.sh has already warned about a version mismatch, so every call
# below is marked as checked. Mark each call, not the shell this script leaves.
report=$(MULTIVERSE_PLUGIN_VERSION_CHECKED=1 "$SCRIPT_DIR/plugin-action.sh" pickers) || :
[ -n "$report" ] && printf '%s\n' "$report"
if [ -t 0 ]; then
    decisions=$(MULTIVERSE_PLUGIN_VERSION_CHECKED=1 "$SCRIPT_DIR/plugin-action.sh" pickers --decisions) || :
    [ -n "$decisions" ] && printf '%s\n' "$decisions"
    printf 'Select 1-9 to focus a picker, d1-d9 to answer a decision, or q to quit: ' >&2
    IFS= read -r choice || choice=
    case "$choice" in
        q|Q|'') ;;
        d*)
            card=$(printf '%s\n' "$decisions" | awk -v n="$choice" '$1 == n { print $3; exit }')
            if [ -n "$card" ]; then
                MULTIVERSE_PLUGIN_VERSION_CHECKED=1 "$SCRIPT_DIR/plugin-action.sh" pickers --answer "$card" || :
            else
                printf 'No decision %s in this list.\n' "$choice" >&2
            fi
            ;;
        *)
            pane=$(printf '%s\n' "$report" | awk -v n="$choice" '$1 == n { print $3; exit }')
            if [ -n "$pane" ]; then
                MULTIVERSE_PLUGIN_VERSION_CHECKED=1 "$SCRIPT_DIR/plugin-action.sh" pickers --focus "$pane" || :
            fi
            ;;
    esac
fi
if [ -n "${SHELL:-}" ] && [ -f "$SHELL" ] && [ -x "$SHELL" ]; then
    exec "$SHELL" -i
fi
exec /bin/sh -i
