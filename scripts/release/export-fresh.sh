#!/bin/sh
# RETIRED from release use after the 2026-12-19 direct-push cutover.
# Retained for legacy CI and signed-gate regressions; do not use for releases.
# Current flow and hook setup: scripts/release/README.md.
#
# Exports the tracked tree at HEAD into a brand-new, history-free git repo
# and verifies that export is fit to publish as this project's public
# mirror: one fresh commit, no prior history.
#
# `git archive HEAD` only ever emits tracked, committed content, so
# untracked and gitignored paths (.multiverse/, the conformance/history
# corpus, a local config.toml) can never leak into the export no matter
# what sits in this working tree or index. Nothing below reads the working
# tree directly.
#
# This script never adds a remote and never pushes. Publishing the result
# to GitHub is a separate, deliberate step the operator takes by hand.
#
# POSIX sh only.
#
# Usage:
#   scripts/release/export-fresh.sh OUTPUT_DIR
#
#   OUTPUT_DIR is created if missing and must be empty.
#
# Required environment (the new repo's single commit identity — this
# script hardcodes no name or email of its own):
#   GIT_AUTHOR_NAME, GIT_AUTHOR_EMAIL,
#   GIT_COMMITTER_NAME, GIT_COMMITTER_EMAIL
#
# Optional environment:
#   MV_EXPORT_LOG_DIR       absolute persistent log directory; defaults to
#                           ${XDG_STATE_HOME:-$HOME/.local/state}/multiverse/export-logs.
#   MV_PRIVATE_NAMES        inherited by the private-names check below exactly
#                           as scripts/check-private-names.sh already defines
#                           it: unset skips that check.
#   MV_EXPORT_VERIFY        unset or 'local' (default) runs every check
#                           locally; 'remote' streams the exported commit over
#                           ssh to run cargo build, cargo test, and conformance
#                           (plus gitleaks when an eligible binary is on the
#                           remote PATH) on a remote host while keeping light
#                           checks local.
#   MV_EXPORT_VERIFY_HOST   ssh destination (e.g. build-host); required when
#                           MV_EXPORT_VERIFY=remote.
#   MV_EXPORT_VERIFY_DIR    remote base directory (e.g. /srv/verify); required
#                           when MV_EXPORT_VERIFY=remote. Each run takes an
#                           atomic lock at <dir>/mv-export.lock, extracts to
#                           <dir>/mv-export, and removes both afterward.
#   MV_EXPORT_VERIFY_CARGO_HOME
#                           optional remote CARGO_HOME override (e.g.
#                           /var/cache/cargo-home) when MV_EXPORT_VERIFY=remote;
#                           unset leaves the remote host's own environment and
#                           cargo config untouched.
#   MV_EXPORT_VERIFY_TARGET_DIR
#                           optional remote CARGO_TARGET_DIR override (e.g.
#                           /var/cache/cargo-target) when MV_EXPORT_VERIFY=remote;
#                           unset leaves the remote host's own environment and
#                           cargo config untouched.
#
# Exit status: 0 export produced and every check passed, 1 a verification
# step failed, 2 usage/setup error.

set -eu

OUT_DIR=${1:-}

# Keep logs outside the disposable export, including when sync-public calls us.
# Validate the override before creating anything or running any checks.
LOG_DIR=${MV_EXPORT_LOG_DIR-${XDG_STATE_HOME:-$HOME/.local/state}/multiverse/export-logs}
case "$LOG_DIR" in
    /*) ;;
    *) echo "export-fresh: log directory must be absolute" >&2; exit 2 ;;
esac
saved_umask=$(umask)
umask 077
if ! mkdir -p "$LOG_DIR" || ! chmod 700 "$LOG_DIR"; then
    echo "export-fresh: could not create log directory $LOG_DIR" >&2
    exit 1
fi
LOG_DIR=$(CDPATH='' cd -- "$LOG_DIR" && pwd -P)
if [ -n "$OUT_DIR" ] && [ -d "$OUT_DIR" ]; then
    _out=$(CDPATH='' cd -- "$OUT_DIR" && pwd -P)
    case "$LOG_DIR/" in
        "$_out/"*)
            echo "export-fresh: log directory must be outside the export directory" >&2
            exit 2
            ;;
    esac
fi
if ! LOG_FILE=$(mktemp "$LOG_DIR/export.XXXXXX") || ! chmod 600 "$LOG_FILE"; then
    echo "export-fresh: could not create log file in $LOG_DIR" >&2
    exit 1
fi
CAPTURE_DIR=""
OUT_TEE=""
ERR_TEE=""
ARCHIVE=""
REMOTE_CLEANUP_READY=0
SUMMARY=""
finish() {
    _exit_status=$?
    trap - 0 HUP INT TERM
    set +e
    if [ "$REMOTE_CLEANUP_READY" -eq 1 ]; then
        cleanup_remote_work || :
    fi
    if [ -n "$ARCHIVE" ]; then rm -f "$ARCHIVE"; fi
    if [ -n "$OUT_TEE" ]; then
        # Close every FIFO writer before waiting for tee to drain. Its status
        # can fail a successful run, but must not hide the export's own status.
        exec 1>&3 2>&4 3>&- 4>&-
        wait "$OUT_TEE" || { [ "$_exit_status" -ne 0 ] || _exit_status=1; }
        wait "$ERR_TEE" || { [ "$_exit_status" -ne 0 ] || _exit_status=1; }
    fi
    if [ -n "$CAPTURE_DIR" ]; then rm -rf "$CAPTURE_DIR"; fi
    # Drain both streams before the summary so even a caller merging them
    # sees the failed check names and log path at the end of its output.
    {
        if [ -n "$SUMMARY" ]; then printf '\n%s\n' "$SUMMARY"; fi
        if [ -n "${failures:-}" ]; then printf '%s' "$failures"; fi
        printf 'log: %s\n' "$LOG_FILE"
    } | tee -a "$LOG_FILE" || { [ "$_exit_status" -ne 0 ] || _exit_status=1; }
    exit "$_exit_status"
}
trap finish 0
interrupted=0
trap 'interrupted=1' HUP INT TERM
if ! CAPTURE_DIR=$(mktemp -d "$LOG_DIR/.capture.XXXXXX") ||
    ! mkfifo "$CAPTURE_DIR/stdout" "$CAPTURE_DIR/stderr"; then
    echo "export-fresh: could not create log capture pipes" | tee -a "$LOG_FILE" >&2
    exit 1
fi
# Separate readers preserve the caller's stdout/stderr streams. Both append
# to the same log; neither is a pipeline around the exporter. Ignore signals
# in the readers so they drain output from the export's termination trap.
exec 3>&1 4>&2
(trap '' HUP INT TERM; exec tee -a "$LOG_FILE" < "$CAPTURE_DIR/stdout" >&3 2>&4) &
OUT_TEE=$!
(trap '' HUP INT TERM; exec tee -a "$LOG_FILE" < "$CAPTURE_DIR/stderr" >&4 2>&4) &
ERR_TEE=$!
exec > "$CAPTURE_DIR/stdout" 2> "$CAPTURE_DIR/stderr"
umask "$saved_umask"
trap 'exit 1' HUP INT TERM
if [ "$interrupted" -eq 1 ]; then exit 1; fi

if [ -z "$OUT_DIR" ]; then
    echo "usage: $0 OUTPUT_DIR" >&2
    exit 2
fi

if [ -z "${GIT_AUTHOR_NAME:-}" ] || [ -z "${GIT_AUTHOR_EMAIL:-}" ] ||
    [ -z "${GIT_COMMITTER_NAME:-}" ] || [ -z "${GIT_COMMITTER_EMAIL:-}" ]; then
    echo "export-fresh: GIT_AUTHOR_NAME, GIT_AUTHOR_EMAIL, GIT_COMMITTER_NAME, GIT_COMMITTER_EMAIL must all be set" >&2
    exit 2
fi

VERIFY_MODE=${MV_EXPORT_VERIFY:-}
REMOTE_HOST=""
REMOTE_BASE=""
REMOTE_CARGO_HOME=""
REMOTE_TARGET_DIR=""
case "$VERIFY_MODE" in
    ''|local)
        VERIFY_MODE=local
        ;;
    remote)
        REMOTE_HOST=${MV_EXPORT_VERIFY_HOST:-}
        REMOTE_BASE=${MV_EXPORT_VERIFY_DIR:-}
        REMOTE_CARGO_HOME=${MV_EXPORT_VERIFY_CARGO_HOME:-}
        REMOTE_TARGET_DIR=${MV_EXPORT_VERIFY_TARGET_DIR:-}
        if [ -z "$REMOTE_HOST" ] || [ -z "$REMOTE_BASE" ]; then
            echo "export-fresh: MV_EXPORT_VERIFY=remote requires MV_EXPORT_VERIFY_HOST and MV_EXPORT_VERIFY_DIR" >&2
            exit 2
        fi
        case "$REMOTE_HOST" in
            *[![:space:]]*) ;;
            *)
                echo "export-fresh: MV_EXPORT_VERIFY_HOST must not be blank" >&2
                exit 2
                ;;
        esac
        case "$REMOTE_BASE" in
            *[![:space:]]*) ;;
            *)
                echo "export-fresh: MV_EXPORT_VERIFY_DIR must not be blank" >&2
                exit 2
                ;;
        esac
        if [ -n "$REMOTE_CARGO_HOME" ]; then
            case "$REMOTE_CARGO_HOME" in
                *[![:space:]]*) ;;
                *)
                    echo "export-fresh: MV_EXPORT_VERIFY_CARGO_HOME must not be blank" >&2
                    exit 2
                    ;;
            esac
        fi
        if [ -n "$REMOTE_TARGET_DIR" ]; then
            case "$REMOTE_TARGET_DIR" in
                *[![:space:]]*) ;;
                *)
                    echo "export-fresh: MV_EXPORT_VERIFY_TARGET_DIR must not be blank" >&2
                    exit 2
                    ;;
            esac
        fi
        while [ "${REMOTE_BASE%/}" != "$REMOTE_BASE" ]; do
            REMOTE_BASE=${REMOTE_BASE%/}
        done
        if [ -z "$REMOTE_BASE" ]; then
            echo "export-fresh: MV_EXPORT_VERIFY_DIR must not be '/'" >&2
            exit 2
        fi
        if ! command -v ssh >/dev/null 2>&1; then
            echo "export-fresh: MV_EXPORT_VERIFY=remote requires ssh on PATH" >&2
            exit 2
        fi
        ;;
    *)
        echo "export-fresh: unsupported MV_EXPORT_VERIFY='$VERIFY_MODE' (expected unset, 'local', or 'remote')" >&2
        exit 2
        ;;
esac

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PLUGIN_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)

mkdir -p "$OUT_DIR"
OUT_DIR=$(CDPATH='' cd -- "$OUT_DIR" && pwd)
if [ -n "$(find "$OUT_DIR" -mindepth 1 -maxdepth 1 2>/dev/null)" ]; then
    echo "export-fresh: $OUT_DIR is not empty" >&2
    exit 2
fi

note() { printf '%s\n' "$1"; }
ok() { printf 'PASS: %s\n' "$1"; }
bad() {
    printf 'FAIL: %s\n' "$1"
    failures="${failures}FAIL: $1
"
    fail=1
}
fail=0
failures=""

# $1=have $2=want, each "MAJOR.MINOR.PATCH" -- true if have >= want.
# Pure parameter expansion, no external tools, so this never depends on
# what else happens to be on PATH.
version_ge() {
    have_major=${1%%.*}; have_rest=${1#*.}
    have_minor=${have_rest%%.*}; have_patch=${have_rest#*.}
    want_major=${2%%.*}; want_rest=${2#*.}
    want_minor=${want_rest%%.*}; want_patch=${want_rest#*.}
    [ "$have_major" -gt "$want_major" ] 2>/dev/null && return 0
    [ "$have_major" -lt "$want_major" ] 2>/dev/null && return 1
    [ "$have_minor" -gt "$want_minor" ] 2>/dev/null && return 0
    [ "$have_minor" -lt "$want_minor" ] 2>/dev/null && return 1
    [ "$have_patch" -ge "$want_patch" ] 2>/dev/null
}

# Pure POSIX sh single-quoting, no external tools.
sh_quote() {
    _sq_in=$1
    _sq_out="'"
    while :; do
        case "$_sq_in" in
            *"'"*)
                _sq_out="${_sq_out}${_sq_in%%"'"*}'\\''"
                _sq_in=${_sq_in#*"'"}
                ;;
            *)
                _sq_out="${_sq_out}${_sq_in}'"
                break
                ;;
        esac
    done
    printf '%s' "$_sq_out"
}

# Pure POSIX sh snippet run inside remote `sh -c` to unset every exported
# HERDR_* variable without depending on non-POSIX shell extensions or external
# utilities.
UNSET_HERDR_SH='for _v in $(export -p | while IFS= read -r _l; do case "$_l" in ("export HERDR_"*) _n=${_l#"export "}; _n=${_n%%=*}; case "$_n" in (*[!A-Za-z0-9_]*) ;; (*) printf "%s\n" "$_n" ;; esac ;; esac; done); do unset "$_v"; done'

REMOTE_ARCHIVE=""
REMOTE_UPLOADED=0
REMOTE_LOCKED=0
REMOTE_BASE_Q=""
REMOTE_WORK=""
REMOTE_WORK_Q=""
REMOTE_LOCK=""
REMOTE_LOCK_Q=""
REMOTE_CARGO_EXPORTS=""

# Removes the remote mv-export directory (if unpacked) and releases the
# mv-export.lock directory (if acquired). Always attempts lock release even
# if workspace removal fails. Returns nonzero if either remote removal fails
# (any nonzero ssh status, including a 255 transport failure). The normal
# path turns that into a failed "remote cleanup" check; the EXIT trap only
# runs on an abnormal exit that has already failed, so it stays best-effort.
cleanup_remote_work() {
    _cleanup_rc=0
    if [ -n "$REMOTE_ARCHIVE" ]; then
        rm -f "$REMOTE_ARCHIVE"
        REMOTE_ARCHIVE=""
    fi
    if [ "$REMOTE_UPLOADED" -eq 1 ]; then
        REMOTE_UPLOADED=0
        _rm_script="rm -rf -- $REMOTE_WORK_Q"
        if ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$_rm_script")" </dev/null; then
            :
        else
            _rm_status=$?
            echo "export-fresh: could not remove remote directory $REMOTE_WORK on $REMOTE_HOST (ssh exit $_rm_status)" >&2
            _cleanup_rc=1
        fi
    fi
    if [ "$REMOTE_LOCKED" -eq 1 ]; then
        REMOTE_LOCKED=0
        _unlock_script="rmdir -- $REMOTE_LOCK_Q"
        if ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$_unlock_script")" </dev/null; then
            :
        else
            _unlock_status=$?
            echo "export-fresh: could not remove remote verify lock $REMOTE_LOCK on $REMOTE_HOST (ssh exit $_unlock_status); if no export is running, remove it manually on $REMOTE_HOST: rmdir -- $REMOTE_LOCK_Q" >&2
            _cleanup_rc=1
        fi
    fi
    return "$_cleanup_rc"
}

run_remote_step() {
    _step_cmd=$1
    _inner="$UNSET_HERDR_SH; ${REMOTE_CARGO_EXPORTS}cd -- $REMOTE_WORK_Q && CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 $_step_cmd"
    ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$_inner")" </dev/null
}

REMOTE_CLEANUP_READY=1

note "== exporting tracked tree at HEAD =="
# POSIX pipelines report only the last command's status. Stage the archive
# first so successful extraction cannot hide a failed git archive.
ARCHIVE=$(mktemp "${TMPDIR:-/tmp}/multiverse-export.XXXXXX")
if ! (cd "$PLUGIN_ROOT" && git archive --output="$ARCHIVE" HEAD) ||
    ! tar -x -f "$ARCHIVE" -C "$OUT_DIR"; then
    echo "export-fresh: could not archive $PLUGIN_ROOT into $OUT_DIR" >&2
    exit 1
fi
rm -f "$ARCHIVE"
ARCHIVE=""
ok "exported $(git -C "$PLUGIN_ROOT" rev-parse --short HEAD) into $OUT_DIR"

note "== changelog.d fragments collected =="
# A fragment left uncollected (collect-changelog.sh not run before the
# release's changelog.d move -- see docs/release/publishing-checklist.md
# section 5 step 1) would otherwise ship into the public tree unchanged,
# since git archive HEAD exports whatever is tracked.
if [ -d "$OUT_DIR/changelog.d" ]; then
    LEFTOVER=$(find "$OUT_DIR/changelog.d" -mindepth 1 -maxdepth 1 ! -name 'README.md')
else
    LEFTOVER=""
fi
if [ -n "$LEFTOVER" ]; then
    echo "export-fresh: changelog.d/ still holds uncollected fragment(s) -- run scripts/release/collect-changelog.sh first:" >&2
    printf '%s\n' "$LEFTOVER" >&2
    bad "changelog.d fragments collected"
else
    ok "changelog.d fragments collected"
fi

note "== starting fresh history =="
git -C "$OUT_DIR" init -q -b main
git -C "$OUT_DIR" add -A
git -C "$OUT_DIR" commit -q -m "chore: initial public release"
ok "single commit on main ($(git -C "$OUT_DIR" rev-parse --short HEAD))"

# Captured now, right after the only commit this script makes, so that a
# check phase below which writes into an already-committed file -- not just
# produces new, disposable build output -- is caught before publish instead
# of silently surviving sync-public.sh's later `git clean`, which only
# removes untracked/ignored paths. --untracked-files=no on purpose: build
# output that isn't yet gitignored must not make this a false positive.
BEFORE_STATUS=$(git -C "$OUT_DIR" status --porcelain --untracked-files=no)
BEFORE_TREE=$(git -C "$OUT_DIR" rev-parse HEAD^{tree})

if [ "$VERIFY_MODE" = remote ]; then
    REMOTE_BASE_Q=$(sh_quote "$REMOTE_BASE")
    REMOTE_WORK="$REMOTE_BASE/mv-export"
    REMOTE_WORK_Q=$(sh_quote "$REMOTE_WORK")
    REMOTE_LOCK="$REMOTE_BASE/mv-export.lock"
    REMOTE_LOCK_Q=$(sh_quote "$REMOTE_LOCK")
    REMOTE_CARGO_EXPORTS=""
    if [ -n "$REMOTE_CARGO_HOME" ]; then
        REMOTE_CARGO_EXPORTS="${REMOTE_CARGO_EXPORTS}export CARGO_HOME=$(sh_quote "$REMOTE_CARGO_HOME"); "
    fi
    if [ -n "$REMOTE_TARGET_DIR" ]; then
        REMOTE_CARGO_EXPORTS="${REMOTE_CARGO_EXPORTS}export CARGO_TARGET_DIR=$(sh_quote "$REMOTE_TARGET_DIR"); "
    fi

    REMOTE_LOCKED=0
    REMOTE_UPLOADED=0

    # Guard the shared remote workspace with an atomic mkdir lock; never wait
    # or steal an existing lock.
    _lock_script="mkdir -p -- $REMOTE_BASE_Q || exit 2; if _lock_err=\$(mkdir -- $REMOTE_LOCK_Q 2>&1); then exit 0; fi; if [ -e $REMOTE_LOCK_Q ] || [ -L $REMOTE_LOCK_Q ]; then exit 3; fi; printf '%s\\n' \"\$_lock_err\" >&2; exit 2"
    if ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$_lock_script")" </dev/null; then
        _lock_status=0
    else
        _lock_status=$?
    fi
    if [ "$_lock_status" -eq 3 ]; then
        echo "export-fresh: remote verify lock $REMOTE_LOCK is already held on $REMOTE_HOST (another export may be running); refusing without waiting. If the lock is stale after a crash, remove it manually on $REMOTE_HOST: rmdir -- $REMOTE_LOCK_Q" >&2
        exit 1
    elif [ "$_lock_status" -ne 0 ]; then
        echo "export-fresh: could not acquire remote verify lock $REMOTE_LOCK on $REMOTE_HOST (ssh exit $_lock_status)" >&2
        exit 1
    fi
    REMOTE_LOCKED=1

    REMOTE_ARCHIVE=$(mktemp "${TMPDIR:-/tmp}/multiverse-remote-export.XXXXXX")
    if ! git -C "$OUT_DIR" archive --output="$REMOTE_ARCHIVE" HEAD; then
        echo "export-fresh: could not archive export commit for remote verify" >&2
        exit 1
    fi
    REMOTE_UPLOADED=1
    UNPACK_SCRIPT="rm -rf -- $REMOTE_WORK_Q && mkdir -p -- $REMOTE_WORK_Q && cd -- $REMOTE_WORK_Q && tar -x"
    if ! ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$UNPACK_SCRIPT")" < "$REMOTE_ARCHIVE"; then
        echo "export-fresh: could not stream export to $REMOTE_HOST:$REMOTE_WORK" >&2
        exit 1
    fi
    rm -f "$REMOTE_ARCHIVE"
    REMOTE_ARCHIVE=""

    note "== cargo build --locked =="
    if run_remote_step "cargo build --locked"; then
        ok "cargo build --locked"
    else
        bad "cargo build --locked"
    fi

    note "== cargo test --workspace --locked =="
    if run_remote_step "cargo test --workspace --locked"; then
        ok "cargo test --workspace --locked"
    else
        bad "cargo test --workspace --locked"
    fi

    note "== conformance/run_all.py =="
    if run_remote_step "python3 conformance/run_all.py"; then
        ok "conformance/run_all.py"
    else
        bad "conformance/run_all.py"
    fi
else
    note "== cargo build --locked =="
    if (cd "$OUT_DIR" && cargo build --locked); then
        ok "cargo build --locked"
    else
        bad "cargo build --locked"
    fi

    note "== cargo test --workspace --locked =="
    if (cd "$OUT_DIR" && cargo test --workspace --locked); then
        ok "cargo test --workspace --locked"
    else
        bad "cargo test --workspace --locked"
    fi

    note "== conformance/run_all.py =="
    if (cd "$OUT_DIR" && python3 conformance/run_all.py); then
        ok "conformance/run_all.py"
    else
        bad "conformance/run_all.py"
    fi
fi

note "== private-names check =="
if (cd "$OUT_DIR" && ./scripts/check-private-names.sh); then
    ok "check-private-names.sh"
else
    bad "check-private-names.sh"
fi

note "== gitleaks dir scan =="
# Minimum-version check, not exact: brew (and other package managers) track
# upstream continuously and will drift ahead of this pin between bumps, so
# an exact match here reproduces the very failure this pin exists to fix
# (see 20261115-b-d23447). A minimum still refuses anything older than what
# .gitleaks.toml has actually been verified against. Never fall back to Docker.
. "$SCRIPT_DIR/gitleaks-version.sh"
gitleaks_done=0
if [ "$VERIFY_MODE" = remote ]; then
    # The probe always prints exactly one marker line, 'present <version>' or
    # 'absent', and exits 0. Only that proven answer may fall back to local
    # gitleaks: any nonzero ssh status (255 is a transport failure) or an
    # unrecognized reply fails the scan instead of being read as 'absent'.
    _gl_probe="$UNSET_HERDR_SH; if command -v gitleaks >/dev/null 2>&1; then printf 'present %s\\n' \"\$(gitleaks version 2>/dev/null)\"; else printf 'absent\\n'; fi"
    if _gl_reply=$(ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$_gl_probe")" </dev/null); then
        _gl_status=0
    else
        _gl_status=$?
    fi
    if [ "$_gl_status" -ne 0 ]; then
        gitleaks_done=1
        echo "export-fresh: could not probe for gitleaks on $REMOTE_HOST (ssh exit $_gl_status); not falling back to local gitleaks" >&2
        bad "gitleaks dir scan"
    else
        case "$_gl_reply" in
            absent)
                ;;
            "present "*)
                remote_gitleaks_version=${_gl_reply#present }
                remote_gitleaks_version=${remote_gitleaks_version#v}
                if [ -n "$remote_gitleaks_version" ] && version_ge "$remote_gitleaks_version" "$GITLEAKS_VERSION"; then
                    gitleaks_done=1
                    _gl_scan="$UNSET_HERDR_SH; cd -- $REMOTE_WORK_Q && gitleaks dir . --config .gitleaks.toml -v"
                    if ssh -o BatchMode=yes -o ClearAllForwardings=yes -- "$REMOTE_HOST" "sh -c $(sh_quote "$_gl_scan")" </dev/null; then
                        ok "gitleaks dir scan"
                    else
                        bad "gitleaks dir scan"
                    fi
                else
                    echo "export-fresh: remote gitleaks on $REMOTE_HOST is v${remote_gitleaks_version:-unknown} (< v$GITLEAKS_VERSION); falling back to local gitleaks" >&2
                fi
                ;;
            *)
                gitleaks_done=1
                echo "export-fresh: unrecognized gitleaks probe reply from $REMOTE_HOST; not falling back to local gitleaks" >&2
                bad "gitleaks dir scan"
                ;;
        esac
    fi
fi
if [ "$gitleaks_done" -eq 0 ]; then
    if command -v gitleaks >/dev/null 2>&1; then
        found_version=$(gitleaks version 2>/dev/null || true)
        found_version=${found_version#v}
        if ! version_ge "$found_version" "$GITLEAKS_VERSION"; then
            echo "export-fresh: local gitleaks is v${found_version:-unknown}, this export requires >= v$GITLEAKS_VERSION -- install gitleaks >= v$GITLEAKS_VERSION (https://github.com/gitleaks/gitleaks/releases), then retry." >&2
            bad "gitleaks dir scan"
        elif gitleaks dir "$OUT_DIR" --config "$OUT_DIR/.gitleaks.toml" -v; then
            ok "gitleaks dir scan"
        else
            bad "gitleaks dir scan"
        fi
    else
        echo "export-fresh: gitleaks is not installed -- install gitleaks >= v$GITLEAKS_VERSION (https://github.com/gitleaks/gitleaks/releases), then retry." >&2
        bad "gitleaks dir scan"
    fi
fi

if [ "$VERIFY_MODE" = remote ]; then
    note "== remote cleanup =="
    if cleanup_remote_work; then
        ok "remote cleanup"
    else
        bad "remote cleanup"
    fi
fi

note "== tracked tree unchanged by checks =="
AFTER_STATUS=$(git -C "$OUT_DIR" status --porcelain --untracked-files=no)
AFTER_TREE=$(git -C "$OUT_DIR" rev-parse HEAD^{tree})
if [ "$AFTER_STATUS" = "$BEFORE_STATUS" ] && [ "$AFTER_TREE" = "$BEFORE_TREE" ]; then
    ok "tracked tree unchanged by checks"
else
    bad "tracked tree unchanged by checks -- a build/test/conformance/scan step modified a committed file"
fi

if [ "$fail" -eq 0 ]; then
    SUMMARY="overall: PASS -- export at $OUT_DIR"
else
    SUMMARY="overall: FAIL -- export at $OUT_DIR"
fi
exit "$fail"
