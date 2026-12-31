#!/bin/sh
# Unused by the current manifest; retained for old callers, removed next release.
# Open or focus the one-shot Multiverse pickers pane (herdr-plugin.toml
# [[panes]] id = "pickers", title = "Multiverse Pickers").
#
# Idempotent: if a pickers pane is already open in the current workspace,
# focus it; otherwise focus one already open in this session; otherwise
# open a new one. Uses only `herdr plugin pane` and read-only `herdr pane
# list`. Never closes or kills anything. Focusing the plugin pane is not
# the same as focusing a listed agent picker — that is `multiverse pickers
# --focus`, which never types into the target pane.
#
# Herdr runs this from the plugin directory; derive paths from this script
# the same way plugin-action.sh does. Talk to Herdr through HERDR_BIN_PATH
# when set (Herdr injects it); otherwise the bare `herdr` token, unless the
# test guard MV_TEST_FORBID_REAL_HERDR is set (any value but empty or `0`,
# the same rule as mv-herdr's run.rs): then a bare `herdr` is refused with
# exit 3 before anything runs, so a test can never reach a real Herdr on PATH.
# POSIX sh. https://herdr.dev/tui/docs/plugins/#commands-and-environment
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PLUGIN_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
cd "$PLUGIN_ROOT"

PLUGIN_ID=multiverse
ENTRYPOINT=pickers
# Must match [[panes]] title. Herdr copies that onto the pane label when
# the pickers pane opens (finish_plugin_pane_open / set_manual_label).
PICKERS_LABEL="Multiverse Pickers"

if [ -n "${HERDR_BIN_PATH:-}" ]; then
    HERDR=$HERDR_BIN_PATH
else
    HERDR=herdr
fi
forbid_real_herdr=$(printf '%s' "${MV_TEST_FORBID_REAL_HERDR:-}" | tr -d ' \t\r\n')
if [ "$HERDR" = herdr ] && [ -n "$forbid_real_herdr" ] && [ "$forbid_real_herdr" != 0 ]; then
    echo "open-pickers: refusing the bare \`herdr\` token: HERDR_BIN_PATH is unset/blank and MV_TEST_FORBID_REAL_HERDR forbids falling back to a real herdr on PATH" >&2
    exit 3
fi

# This action never reaches plugin-action.sh, which warns for the others.
BIN="$PLUGIN_ROOT/bin/multiverse"
if [ -r "$SCRIPT_DIR/warn-version-drift.sh" ]; then
    # shellcheck source=scripts/warn-version-drift.sh
    . "$SCRIPT_DIR/warn-version-drift.sh"
    warn_version_drift || :
fi

# stdin: `herdr pane list` JSON (compact or pretty). stdout: one
# "workspace_id<TAB>pane_id" line per pane whose label is PICKERS_LABEL.
# Walks the "panes" array so nested objects (scroll, agent_session) cannot
# steal a pane_id, and field order inside a pane object does not matter.
pickers_panes() {
    awk -v title="$PICKERS_LABEL" '
    {
        src = src $0
    }
    function skip_ws(s, i,    n, c) {
        n = length(s)
        while (i <= n) {
            c = substr(s, i, 1)
            if (c != " " && c != "\t" && c != "\n" && c != "\r") break
            i++
        }
        return i
    }
    function json_string_value(s, key,    pat, p, rest, j, c, out, esc, nrest) {
        pat = "\"" key "\""
        p = index(s, pat)
        if (p == 0) return ""
        rest = substr(s, p + length(pat))
        j = 1
        nrest = length(rest)
        while (j <= nrest && substr(rest, j, 1) ~ /[ \t\n\r]/) j++
        if (substr(rest, j, 1) != ":") return ""
        j++
        while (j <= nrest && substr(rest, j, 1) ~ /[ \t\n\r]/) j++
        if (substr(rest, j, 1) != "\"") return ""
        j++
        out = ""
        esc = 0
        for (; j <= nrest; j++) {
            c = substr(rest, j, 1)
            if (esc) { out = out c; esc = 0; continue }
            if (c == "\\") { esc = 1; continue }
            if (c == "\"") return out
            out = out c
        }
        return ""
    }
    END {
        k = index(src, "\"panes\"")
        if (k == 0) exit 0
        i = k + 7
        i = skip_ws(src, i)
        if (substr(src, i, 1) != ":") exit 0
        i++
        i = skip_ws(src, i)
        if (substr(src, i, 1) != "[") exit 0
        i++
        n = length(src)
        in_str = 0
        esc = 0
        depth = 0
        obj = ""
        collecting = 0
        for (; i <= n; i++) {
            c = substr(src, i, 1)
            if (collecting) obj = obj c
            if (in_str) {
                if (esc) { esc = 0; continue }
                if (c == "\\") { esc = 1; continue }
                if (c == "\"") in_str = 0
                continue
            }
            if (c == "\"") { in_str = 1; continue }
            if (c == "{") {
                if (depth == 0) {
                    collecting = 1
                    obj = "{"
                }
                depth++
                continue
            }
            if (c == "}") {
                depth--
                if (depth == 0 && collecting) {
                    lab = json_string_value(obj, "label")
                    pid = json_string_value(obj, "pane_id")
                    ws = json_string_value(obj, "workspace_id")
                    if (lab == title && pid != "") {
                        print ws "\t" pid
                    }
                    collecting = 0
                    obj = ""
                }
                continue
            }
            if (c == "]" && depth == 0) break
        }
    }
    '
}

pick_pane_id() {
    current=${HERDR_WORKSPACE_ID:-}
    first=
    in_ws=
    while IFS="$(printf '\t')" read -r ws pid; do
        [ -n "$pid" ] || continue
        if [ -z "$first" ]; then
            first=$pid
        fi
        if [ -n "$current" ] && [ "$ws" = "$current" ]; then
            in_ws=$pid
            break
        fi
    done
    if [ -n "$in_ws" ]; then
        printf '%s\n' "$in_ws"
    elif [ -n "$first" ]; then
        printf '%s\n' "$first"
    fi
}

list_json=$("$HERDR" pane list) || {
    echo "open-pickers: herdr pane list failed" >&2
    exit 1
}

pane_id=$(printf '%s\n' "$list_json" | pickers_panes | pick_pane_id)

if [ -n "$pane_id" ]; then
    echo "open-pickers: focusing $pane_id"
    exec "$HERDR" plugin pane focus "$pane_id"
fi

echo "open-pickers: opening $PLUGIN_ID $ENTRYPOINT"
exec "$HERDR" plugin pane open --plugin "$PLUGIN_ID" --entrypoint "$ENTRYPOINT"
