#!/bin/sh
# Unused by the current manifest; retained for old callers, removed next release.
# Pane-context report. Herdr stores stdout/stderr in its plugin command log:
# https://herdr.dev/tui/docs/plugins/#commands-and-environment
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
# Read the context snapshot, not the invoking shell's potentially stale pane.
# Pane IDs and dispatched agent names are ASCII identifiers. Refuse other
# values rather than interpreting JSON escapes or shell syntax as identifiers.
selector=$(printf '%s\n' "${HERDR_PLUGIN_CONTEXT_JSON:-}" | awk '
    { src = src $0 }
    function field(key,    pat, rest) {
        pat = "\"" key "\"[ \t\r\n]*:[ \t\r\n]*\"[^\"]*\""
        if (!match(src, pat)) return ""
        rest = substr(src, RSTART, RLENGTH)
        sub(/^[^:]*:[ \t\r\n]*"/, "", rest)
        sub(/"$/, "", rest)
        if (rest !~ /^[A-Za-z0-9_:.-]+$/) return ""
        return rest
    }
    END {
        pane = field("focused_pane_id")
        if (pane == "") pane = field("pane_id")
        if (pane == "") pane = field("agent_name")
        if (pane != "") print pane
    }
')
if [ -z "$selector" ]; then
    echo "inspect-task: context has no focused pane ID or agent name" >&2
    exit 3
fi
exec "$SCRIPT_DIR/plugin-action.sh" tasks --read-only --for-pane "$selector"
