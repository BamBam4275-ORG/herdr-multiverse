#!/bin/sh
# Unused by the current manifest; retained for old callers, removed next release.
# Event hook for `pane.agent_status_changed` and `pane.exited` (herdr-plugin.toml).
# Herdr 0.9.5 has no interval event; this only wakes `multiverse tasks --reconcile`
# sooner for the pane's project and never infers completion from Herdr's agent
# status label. The task's status file stays the gate. After reconcile, refresh
# the fleet snapshot in plugin state under the same debounce.
# Herdr 0.9.5 contract: https://herdr.dev/tui/docs/plugins/#commands-and-environment
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PLUGIN_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
BIN="$PLUGIN_ROOT/bin/multiverse"

# Managed hooks always use Herdr's config/state, never standalone ambient overrides.
case "${HERDR_PLUGIN_CONFIG_DIR:-}" in
    /*) ;;
    *) echo "reconcile-event: HERDR_PLUGIN_CONFIG_DIR must be an absolute directory" >&2; exit 3 ;;
esac
case "${HERDR_PLUGIN_STATE_DIR:-}" in
    /*) ;;
    *) echo "reconcile-event: HERDR_PLUGIN_STATE_DIR must be an absolute directory" >&2; exit 3 ;;
esac

MULTIVERSE_CONFIG="$HERDR_PLUGIN_CONFIG_DIR/config.toml"
MULTIVERSE_STATE_DIR="$HERDR_PLUGIN_STATE_DIR"
# Quiet no-op before first configuration or binary build; never fall back to
# a global config or trigger a background bootstrap on pane events.
if [ ! -r "$MULTIVERSE_CONFIG" ] || [ ! -f "$MULTIVERSE_CONFIG" ]; then
    exit 0
fi
if [ ! -x "$BIN" ]; then
    exit 0
fi

event_name=${HERDR_PLUGIN_EVENT:-}
case "$event_name" in
    ""|pane.agent_status_changed|pane.exited) ;;
    *) exit 0 ;;
esac

# Extract the pane selector and optional Herdr agent status label from the
# event payload (falling back to HERDR_PANE_ID, then context JSON). Refuse
# values outside ASCII identifiers rather than interpreting escapes or shell syntax.
parsed=$(awk '
    function field(src, key,    pat, rest) {
        if (src == "") return ""
        pat = "\"" key "\"[ \t\r\n]*:[ \t\r\n]*\"[^\"]*\""
        if (!match(src, pat)) return ""
        rest = substr(src, RSTART, RLENGTH)
        sub(/^[^:]*:[ \t\r\n]*"/, "", rest)
        sub(/"$/, "", rest)
        if (rest !~ /^[A-Za-z0-9_:.-]+$/) return ""
        return rest
    }
    function valid(val) {
        return (val ~ /^[A-Za-z0-9_:.-]+$/) ? val : ""
    }
    BEGIN {
        ev = ENVIRON["HERDR_PLUGIN_EVENT_JSON"]
        ctx = ENVIRON["HERDR_PLUGIN_CONTEXT_JSON"]
        status = field(ev, "agent_status")
        if (status == "") status = field(ev, "status")
        pane = field(ev, "pane_id")
        if (pane == "") pane = field(ev, "agent_name")
        if (pane == "") pane = valid(ENVIRON["HERDR_PANE_ID"])
        if (pane == "") pane = field(ctx, "pane_id")
        if (pane == "") pane = field(ctx, "focused_pane_id")
        if (pane == "") pane = field(ctx, "agent_name")
        printf "%s\t%s\n", pane, status
        exit 0
    }
')
tab=$(printf '\t')
selector=${parsed%%"$tab"*}
agent_status=${parsed#*"$tab"}

if [ -z "$selector" ]; then
    exit 0
fi

# `tasks --reconcile` always skips live `working` panes; short-circuit early
# before spawning the binary. Any other label (idle, done, blocked, unknown,
# absent) still checks the status file below — never infer completion from it.
if [ "$event_name" = "pane.agent_status_changed" ] && [ "$agent_status" = "working" ]; then
    exit 0
fi

export MULTIVERSE_CONFIG MULTIVERSE_STATE_DIR
# shellcheck disable=SC2089
MULTIVERSE_INVOCATION="'$(printf '%s' "$BIN" | sed "s/'/'\\\\''/g")'"
# shellcheck disable=SC2090
export MULTIVERSE_INVOCATION

# Read-only lookup maps the pane to its project and checks whether a terminal
# status file is present and still unrecorded. Non-task panes exit 3 here and
# never reach Herdr or reconcile.
inspect_out=$(MULTIVERSE_READ_ONLY=1 "$BIN" tasks --read-only --for-pane "$selector" 2>/dev/null) || exit 0

meta=$(printf '%s\n' "$inspect_out" | awk '
    /^task: / && task == "" { task = substr($0, 7) }
    /^project: / && proj == "" { proj = substr($0, 10) }
    /^status: / && st == "" { st = substr($0, 9) }
    END { printf "%s\t%s\t%s\n", task, proj, st }
')
task_id=${meta%%"$tab"*}
rest=${meta#*"$tab"}
project=${rest%%"$tab"*}
status_line=${rest#*"$tab"}

if [ -z "$project" ]; then
    exit 0
fi

# Status-file gate: only wake reconcile when the task has a terminal status
# file that is not yet recorded in routing.log.
case "$status_line" in
    *" (unrecorded)") ;;
    *) exit 0 ;;
esac

# Debounce rapid repeat wakes for the same task (e.g. status change immediately
# followed by pane exit, or a dirty lane that reconcile keeps unrecorded).
# The stamp check-and-update is serialized by an atomic per-task lock file
# (a hard link to a pid file written first, so the lock never exists without
# its owner's pid). Two concurrent events for one task therefore cannot both
# read a stale stamp and both reconcile. An event that finds the lock held by
# a live process exits 0: that holder either reconciles now or saw a fresh
# stamp, so this wake is covered either way. A lock whose pid is gone, or that
# is minutes old (it is held only for this check, so its pid was reused), is
# stale. Only the event that links the takeover file may replace it, and only
# after re-reading it, so a second event cannot remove the replacement. A
# takeover file goes stale the same way when its event is killed. It is not
# removed on sight, since a second event could then remove the live one that
# follows it: the next event links the next name instead, and whoever gets the
# lock removes them all.
debounce_secs=${MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS:-5}
case "$debounce_secs" in
    ''|*[!0-9]*) debounce_secs=5 ;;
esac
# Takes a lock or takeover file. False when it is already gone: its holder has
# just covered this wake.
lock_is_stale() {
    [ -z "$(find "$1" -mmin +2 2>/dev/null)" ] || return 0
    holder=$(sed -n '1p' "$1" 2>/dev/null || printf '')
    case "$holder" in
        ''|*[!0-9]*) return 1 ;;
    esac
    ! kill -0 "$holder" 2>/dev/null
}
if [ "$debounce_secs" -gt 0 ]; then
    stamp_dir="$HERDR_PLUGIN_STATE_DIR/reconcile-event"
    mkdir -p "$stamp_dir"
    key=$(printf '%s' "${task_id:-$selector}" | LC_ALL=C tr -c 'A-Za-z0-9_.-' '_')
    stamp_file="$stamp_dir/task-$key.stamp"
    lock_file="$stamp_file.lock"
    lock_tmp="$lock_file.$$"
    trap 'rm -f "$lock_tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    printf '%s\n' "$$" >"$lock_tmp"
    if ! ln "$lock_tmp" "$lock_file" 2>/dev/null; then
        lock_is_stale "$lock_file" || exit 0
        takeover_file="$lock_file.takeover"
        until ln "$lock_tmp" "$takeover_file" 2>/dev/null; do
            lock_is_stale "$takeover_file" || exit 0
            takeover_file="$takeover_file.next"
        done
        trap 'rm -f "$lock_tmp" "$takeover_file"' EXIT
        lock_is_stale "$lock_file" || exit 0
        rm -f "$lock_file"
        ln "$lock_tmp" "$lock_file" 2>/dev/null || exit 0
    fi
    trap 'rm -f "$lock_tmp" "$lock_file"' EXIT
    rm -f "$lock_tmp" "${lock_file:?}.takeover"*
    now=$(date +%s)
    if [ -r "$stamp_file" ]; then
        last=$(sed -n '1p' "$stamp_file" 2>/dev/null || printf '')
        case "$last" in
            ''|*[!0-9]*) last=0 ;;
        esac
        if [ "$now" -ge "$last" ] && [ $((now - last)) -lt "$debounce_secs" ]; then
            exit 0
        fi
    fi
    tmp_stamp="$stamp_file.tmp.$$"
    printf '%s\n' "$now" >"$tmp_stamp"
    mv "$tmp_stamp" "$stamp_file"
    # Each task leaves one stamp, useless once its debounce has passed. This
    # also clears a lock or takeover file left by a killed event.
    find "$stamp_dir" -type f -name 'task-*' -mtime +0 -exec rm -f {} + 2>/dev/null || :
    rm -f "$lock_file"
    trap - EXIT HUP INT TERM
fi

unset MULTIVERSE_READ_ONLY
# Refresh even when reconcile fails, while preserving its exit status.
reconcile_status=0
"$BIN" tasks --reconcile -- "$project" || reconcile_status=$?
snapshot_status=0
"$BIN" status --write --trigger event || snapshot_status=$?
if [ "$reconcile_status" -ne 0 ]; then
    exit "$reconcile_status"
fi
exit "$snapshot_status"
