#!/bin/sh
# Post-release local install: one idempotent, cold-start-capable command
# after a release tag's GitHub Release is published.
#
# Usage:
#   install-local.sh [--dry-run] [--link PATH] VERSION
#
#   VERSION     tagged release, with or without a leading v (1.2.3 or v1.2.3)
#   --link PATH symlink to point at the installed bin (or set MULTIVERSE_LINK)
#   --dry-run   print the actions only; write nothing
#   --help      show this help
#
# Requires Git and Python 3. Checks the local release tag against freshly
# fetched origin/main and records the decision in this checkout's Git directory
# before any install step. Dry runs skip the check, fetch and record.
# Waits until no `multiverse sweep --tick` is running, runs
# `herdr plugin install BamBam4275-ORG/herdr-multiverse --ref vX.Y.Z --yes`
# (up to 3 attempts on transient git fetch errors), selects the
# github-installations checkout whose binary reports that version (never by
# mtime alone: a rollback installs an older binary), atomically re-points
# --link, runs `timer refresh`, and keeps two install directories: the new one
# and the one --link pointed at before (for rollback), or the newest other one
# when --link had no previous install here. Never deletes the current link
# target.
#
# If no checkout reports the version, it fails before --link is touched. If
# `timer refresh` fails after the re-point, --link goes back to its previous
# target (when it had one that still exists), `timer refresh` is retried there
# best effort, nothing is pruned, and the exit code is 1. A recovery marker
# under the install root forces the next run to reinstall through Herdr, whose
# plugin still uses the failed upgrade. Success clears the marker.
#
# HERDR_BIN_PATH overrides `herdr`. MULTIVERSE_INSTALL_ROOT overrides the
# github-installations directory (default
# $HOME/.config/herdr/plugins/github-installations).
# MULTIVERSE_SWEEP_WAIT_SECONDS (default 120) and
# MULTIVERSE_SWEEP_POLL_SECONDS (default 1) bound the sweep wait.
#
# POSIX sh only. Exit 0 on success, 1 on operational failure, 2 on usage.
set -eu

REPO='BamBam4275-ORG/herdr-multiverse'
WAIT_SECONDS=${MULTIVERSE_SWEEP_WAIT_SECONDS:-120}
POLL_SECONDS=${MULTIVERSE_SWEEP_POLL_SECONDS:-1}
NL='
'

usage() {
    printf '%s\n' "usage: install-local.sh [--dry-run] [--link PATH] VERSION" >&2
}

help() {
    printf '%s\n' \
        'Install a published Multiverse GitHub Release on this machine.' \
        '' \
        'Usage:' \
        '  install-local.sh [--dry-run] [--link PATH] VERSION' \
        '' \
        '  VERSION     tagged release, with or without a leading v' \
        '  --link PATH symlink to re-point (or set MULTIVERSE_LINK); required,' \
        '              absolute; no default machine path' \
        '  --dry-run   print the actions only; write nothing' \
        '  --help      show this help' \
        '' \
        'Environment:' \
        '  HERDR_BIN_PATH              herdr executable (default: herdr)' \
        '  MULTIVERSE_LINK             symlink path if --link is omitted' \
        '  MULTIVERSE_INSTALL_ROOT     github-installations directory' \
        '  MULTIVERSE_SWEEP_WAIT_SECONDS   wait timeout (default 120)' \
        '  MULTIVERSE_SWEEP_POLL_SECONDS   poll interval (default 1)'
}

die() {
    printf 'install-local: %s\n' "$1" >&2
    exit "${2:-1}"
}

is_nonneg_int() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

is_transient() {
    case "$1" in
        *'invalid index-pack output'*) return 0 ;;
        *'RPC failed'*) return 0 ;;
        *'early EOF'*) return 0 ;;
        *'The remote end hung up'*) return 0 ;;
        *'Connection reset'*) return 0 ;;
        *'unable to access'*) return 0 ;;
    esac
    return 1
}

install_dir_of() {
    bin_dir=$(CDPATH='' cd -- "$(dirname -- "$1")" && pwd -P) || return 1
    CDPATH='' cd -- "$bin_dir/../.." && pwd -P
}

find_newest() {
    newest=
    for bin in "$INSTALL_ROOT"/multiverse-*/*/checkout/bin/multiverse; do
        [ -e "$bin" ] || continue
        if [ -d "$bin" ]; then
            continue
        fi
        if [ -z "$newest" ] || [ "$bin" -nt "$newest" ]; then
            newest=$bin
        fi
    done
    if [ -n "$newest" ]; then
        resolve_bin "$newest"
    fi
}

resolve_bin() {
    real_dir=$(CDPATH='' cd -- "$(dirname -- "$1")" && pwd -P) || return 1
    printf '%s/%s\n' "$real_dir" "$(basename -- "$1")"
}

reported_version() {
    ver=$("$1" --version 2>/dev/null) || return 1
    printf '%s\n' "$ver"
}

is_requested() {
    [ "$(reported_version "$1" || true)" = "multiverse $VERSION" ]
}

# Every installed bin, one per line.
list_installs() {
    for bin in "$INSTALL_ROOT"/multiverse-*/*/checkout/bin/multiverse; do
        if [ -e "$bin" ] && [ ! -d "$bin" ]; then
            printf '%s\n' "$bin"
        fi
    done
}

# The install that reports VERSION, or nothing. $1 is list_installs from before
# `herdr plugin install`: an install it does not name wins, because that is the
# one herdr now runs and an older copy of VERSION may have the same mtime. The
# newest breaks any other tie.
find_requested() {
    fresh=
    known=
    for bin in "$INSTALL_ROOT"/multiverse-*/*/checkout/bin/multiverse; do
        if [ ! -e "$bin" ] || [ -d "$bin" ] || ! is_requested "$bin"; then
            continue
        fi
        case "$NL$1$NL" in
            *"$NL$bin$NL"*)
                if [ -z "$known" ] || [ "$bin" -nt "$known" ]; then
                    known=$bin
                fi
                ;;
            *)
                if [ -z "$fresh" ] || [ "$bin" -nt "$fresh" ]; then
                    fresh=$bin
                fi
                ;;
        esac
    done
    requested=${fresh:-$known}
    if [ -n "$requested" ]; then
        resolve_bin "$requested"
    fi
}

# True when $LINK already points at an install that reports VERSION.
link_is_requested() {
    [ -e "$LINK" ] || return 1
    for bin in "$INSTALL_ROOT"/multiverse-*/*/checkout/bin/multiverse; do
        if [ "$bin" -ef "$LINK" ]; then
            is_requested "$bin"
            return
        fi
    done
    return 1
}

DRY_RUN=0
LINK=${MULTIVERSE_LINK:-}
VERSION_ARG=
seen_pos=0

while [ $# -gt 0 ]; do
    case "$1" in
        -h|--help)
            help
            exit 0
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --link)
            [ $# -ge 2 ] || { usage; die '--link needs an absolute path' 2; }
            LINK=$2
            shift 2
            ;;
        --link=*)
            LINK=${1#--link=}
            shift
            ;;
        --)
            shift
            break
            ;;
        -*)
            usage
            die "unknown option: $1" 2
            ;;
        *)
            seen_pos=$((seen_pos + 1))
            case $seen_pos in
                1) VERSION_ARG=$1 ;;
                *)
                    usage
                    die "unexpected argument: $1" 2
                    ;;
            esac
            shift
            ;;
    esac
done

while [ $# -gt 0 ]; do
    seen_pos=$((seen_pos + 1))
    case $seen_pos in
        1) VERSION_ARG=$1 ;;
        *)
            usage
            die "unexpected argument: $1" 2
            ;;
    esac
    shift
done

if [ -z "$VERSION_ARG" ]; then
    usage
    exit 2
fi
if [ -z "$LINK" ]; then
    usage
    die 'set --link PATH or MULTIVERSE_LINK (absolute symlink path; no default)' 2
fi

case "$LINK" in
    /*) ;;
    *) die "--link must be an absolute path" 2 ;;
esac

case "$VERSION_ARG" in
    [vV]*) VERSION=${VERSION_ARG#?} ;;
    *) VERSION=$VERSION_ARG ;;
esac
if ! printf '%s\n' "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.~]+)?$'; then
    die "invalid version: $VERSION_ARG" 2
fi
REF=v$VERSION

is_nonneg_int "$WAIT_SECONDS" || die "MULTIVERSE_SWEEP_WAIT_SECONDS must be a non-negative integer"
is_nonneg_int "$POLL_SECONDS" || die "MULTIVERSE_SWEEP_POLL_SECONDS must be a non-negative integer"
# A zero poll with a positive timeout would never advance elapsed.
if [ "$WAIT_SECONDS" -gt 0 ] && [ "$POLL_SECONDS" -eq 0 ]; then
    POLL_SECONDS=1
fi

HERDR=${HERDR_BIN_PATH:-herdr}
INSTALL_ROOT=${MULTIVERSE_INSTALL_ROOT:-"$HOME/.config/herdr/plugins/github-installations"}

if [ -d "$INSTALL_ROOT" ]; then
    INSTALL_ROOT=$(CDPATH='' cd -- "$INSTALL_ROOT" && pwd -P)
fi

wait_for_sweep() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf 'would wait until no multiverse sweep --tick process is running (timeout %ss)\n' "$WAIT_SECONDS"
        return 0
    fi
    if ! command -v pgrep >/dev/null 2>&1; then
        return 0
    fi
    elapsed=0
    while :; do
        if pgrep -f 'multiverse sweep --tick' >/dev/null 2>&1; then
            if [ "$elapsed" -ge "$WAIT_SECONDS" ]; then
                die "multiverse sweep --tick is still running after ${WAIT_SECONDS}s; retry when it exits"
            fi
            sleep "$POLL_SECONDS"
            elapsed=$((elapsed + POLL_SECONDS))
        else
            return 0
        fi
    done
}

run_herdr_install() {
    attempt=1
    while [ "$attempt" -le 3 ]; do
        set +e
        out=$("$HERDR" plugin install "$REPO" --ref "$REF" --yes 2>&1)
        status=$?
        set -e
        if [ "$status" -eq 0 ]; then
            if [ -n "$out" ]; then
                printf '%s\n' "$out"
            fi
            return 0
        fi
        if is_transient "$out" && [ "$attempt" -lt 3 ]; then
            printf 'install-local: transient git fetch error; retrying (%s/3)\n' "$attempt" >&2
            if [ -n "$out" ]; then
                printf '%s\n' "$out" >&2
            fi
            sleep 1
            attempt=$((attempt + 1))
            continue
        fi
        if [ -n "$out" ]; then
            printf '%s\n' "$out" >&2
        fi
        if [ "$attempt" -ge 3 ]; then
            die "herdr plugin install failed after 3 attempts"
        fi
        die "herdr plugin install failed (exit $status)"
    done
    die "herdr plugin install failed after 3 attempts"
}

swap_link() {
    link_dir=$(dirname -- "$LINK")
    mkdir -p "$link_dir"
    tmp=$link_dir/.multiverse.new.$$
    if [ -e "$tmp" ] || [ -L "$tmp" ]; then
        die "temporary name already exists: $tmp"
    fi
    ln -s "$1" "$tmp"
    mv -f "$tmp" "$LINK"
}

point_link() {
    bin=$1
    if [ -e "$LINK" ] && [ ! -L "$LINK" ]; then
        die "$LINK exists and is not a symlink; this script only re-points a symlink"
    fi
    if [ -e "$LINK" ] && [ "$LINK" -ef "$bin" ]; then
        return 0
    fi
    swap_link "$bin"
}

# Path of a symlink text read from $LINK; a relative one is relative to its
# directory.
link_text_path() {
    case "$1" in
        /*) printf '%s\n' "$1" ;;
        *) printf '%s/%s\n' "$(dirname -- "$LINK")" "$1" ;;
    esac
}

# Undo point_link after a failed step, then exit 1. $1 is the failure, $2 the
# new bin, $3 the link text from before the re-point (empty if there was none).
roll_back() {
    printf 'install-local: %s\n' "$1" >&2
    # A re-run would no-op on this link, so name the step that is still owed.
    kept="$LINK points at $2; retry with: $LINK timer refresh"
    if [ -z "$3" ]; then
        die "cannot roll back: $LINK had no previous target; $kept"
    fi
    previous=$(link_text_path "$3")
    if [ ! -e "$previous" ]; then
        die "cannot roll back: previous target $3 no longer exists; $kept"
    fi
    if [ "$previous" -ef "$2" ]; then
        die "cannot roll back: the previous target is the new install; $kept"
    fi
    # Restoring the link does not restore Herdr's installed plugin.
    : > "$INSTALL_ROOT/.install-local-recovery"
    swap_link "$3" || die "rollback failed: could not re-point $LINK at $3"
    if ! "$LINK" timer refresh; then
        printf 'install-local: timer refresh also failed on the restored link\n' >&2
    fi
    printf 'rolled back to %s\n' "$3"
    exit 1
}

# Keep the install $LINK points at and one more: the install it pointed at
# before this run ($1 is that link text, empty if there was none), else the
# newest other one. Newest alone is not enough: an install that was rolled back
# is newer than the last good one.
prune_old() {
    previous=
    if [ -n "$1" ]; then
        previous=$(link_text_path "$1")
    fi
    keep_previous=
    keep_newest=
    for bin in "$INSTALL_ROOT"/multiverse-*/*/checkout/bin/multiverse; do
        [ -e "$bin" ] || continue
        if [ -d "$bin" ] || [ "$bin" -ef "$LINK" ]; then
            continue
        fi
        if [ -n "$previous" ] && [ "$bin" -ef "$previous" ]; then
            keep_previous=$bin
        fi
        if [ -z "$keep_newest" ] || [ "$bin" -nt "$keep_newest" ]; then
            keep_newest=$bin
        fi
    done
    keep_other=${keep_previous:-$keep_newest}
    for bin in "$INSTALL_ROOT"/multiverse-*/*/checkout/bin/multiverse; do
        [ -e "$bin" ] || continue
        if [ -d "$bin" ] || [ "$bin" -ef "$LINK" ]; then
            continue
        fi
        if [ -n "$keep_other" ] && [ "$bin" -ef "$keep_other" ]; then
            continue
        fi
        dir=$(install_dir_of "$bin") || die "cannot resolve install directory for $bin"
        case "$dir" in
            "$INSTALL_ROOT"/*) ;;
            *) die "refusing to remove $dir (outside install root)" ;;
        esac
        # A symlinked checkout can resolve to a folder that holds other
        # installs. Remove only the folder this path itself names.
        if [ "$dir" != "${bin%/checkout/bin/multiverse}" ]; then
            die "refusing to remove $dir (not the install directory of $bin)"
        fi
        rm -rf -- "${dir:?}"
        printf 'removed %s\n' "$dir"
        parent=$(dirname -- "$dir")
        rmdir "$parent" 2>/dev/null || :
    done
}

# Keep this guard identical in both deploy entry points. The inline Python
# bounds the whole Git process group, including a stalled transport/helper.
check_main_ancestor() {
    python3 - "$1" "$2" "$3" <<'PY'
import datetime
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import uuid

root, revision, entry = sys.argv[1:]
run_id = entry + "-" + uuid.uuid4().hex
private_ref = "refs/multiverse/deploy-guard/" + run_id + "/main"
env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GIT_ASKPASS="true",
           SSH_ASKPASS="true", GCM_INTERACTIVE="never", GIT_SSH_VARIANT="ssh",
           GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=10 -o ConnectionAttempts=1")


def git(*args):
    proc = subprocess.Popen(["git", "-C", root, *args], env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, start_new_session=True)
    try:
        out, err = proc.communicate(timeout=30)
    except BaseException:
        # Kill only this command's session, never another invocation's Git.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.communicate()
        raise
    result = subprocess.CompletedProcess(proc.args, proc.returncode, out, err)
    result.check_returncode()
    return out.strip()


try:
    record_dir = Path(git("rev-parse", "--git-path", "multiverse-deploy-guard"))
    if not record_dir.is_absolute():
        record_dir = Path(root) / record_dir
except (OSError, subprocess.SubprocessError):
    sys.exit(entry + ": cannot locate Git guard records; refusing")

commit = None
main_commit = None
allowed = False
reason = "cannot resolve the requested commit"
try:
    commit = git("rev-parse", "--verify", revision)
    reason = "origin/main unavailable after two fetch attempts"
    for attempt in range(2):
        try:
            git("fetch", "--quiet", "--no-tags", "--no-write-fetch-head",
                "--refmap=", "--no-recurse-submodules", "--no-auto-maintenance",
                "--no-prune", "--no-prune-tags", "origin",
                "+refs/heads/main:" + private_ref)
            break
        except (OSError, subprocess.SubprocessError):
            if attempt == 1:
                raise
            time.sleep(5)
    main_commit = git("rev-parse", "--verify", private_ref + "^{commit}")
    reason = "commit is not an ancestor of freshly fetched origin/main"
    git("merge-base", "--is-ancestor", commit, main_commit)
    allowed = True
    reason = "commit is an ancestor of freshly fetched origin/main"
except (OSError, subprocess.SubprocessError):
    pass
finally:
    try:
        git("update-ref", "-d", private_ref)
    except (OSError, subprocess.SubprocessError):
        allowed = False
        reason = "cannot remove the private main ref; refusing"

record = dict(entry=entry, revision=revision, commit=commit,
              main_commit=main_commit, result="allowed" if allowed else "refused",
              reason=reason, checked_at=datetime.datetime.now(datetime.timezone.utc).isoformat())
try:
    record_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    record_path = record_dir / (run_id + ".json")
    with record_path.open("x", encoding="utf-8") as stream:
        json.dump(record, stream, indent=2)
        stream.write("\n")
except OSError:
    sys.exit(entry + ": cannot record the main-ancestor check; refusing")
print(entry + ": " + reason + "; record: " + str(record_path),
      file=sys.stdout if allowed else sys.stderr)
sys.exit(0 if allowed else 1)
PY
}

if [ "$DRY_RUN" -eq 1 ]; then
    printf 'would verify %s is an ancestor of freshly fetched origin/main (no fetch or record in dry run)\n' "$REF"
else
    SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
    SOURCE_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)
    check_main_ancestor "$SOURCE_ROOT" "refs/tags/$REF^{commit}" install-local
fi

wait_for_sweep

if [ ! -e "$INSTALL_ROOT/.install-local-recovery" ] && link_is_requested; then
    if [ "$DRY_RUN" -eq 1 ]; then
        printf 'would no-op: already at %s -> %s\n' "$VERSION" "$LINK"
    fi
    printf 'installed %s -> %s\n' "$VERSION" "$LINK"
    exit 0
fi

# Skip herdr only when the newest install is VERSION. An older kept copy is not
# enough: herdr itself would keep running the newer install. A failed refresh
# that restored the link also requires reinstalling, regardless of mtime.
need_install=1
newest=$(find_newest || true)
if [ ! -e "$INSTALL_ROOT/.install-local-recovery" ] && [ -n "$newest" ] && is_requested "$newest"; then
    need_install=0
fi

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$need_install" -eq 1 ]; then
        printf 'would run: %s plugin install %s --ref %s --yes\n' "$HERDR" "$REPO" "$REF"
    fi
    printf 'would point %s at the %s/multiverse-*/*/checkout/bin/multiverse that reports %s\n' "$LINK" "$INSTALL_ROOT" "$VERSION"
    printf 'would run: %s timer refresh\n' "$LINK"
    printf 'would remove older install directories, keeping two\n'
    printf 'would install %s -> %s\n' "$VERSION" "$LINK"
    exit 0
fi

installs_before=
if [ "$need_install" -eq 1 ]; then
    installs_before=$(list_installs)
    if [ ! -x "$HERDR" ] && ! command -v "$HERDR" >/dev/null 2>&1; then
        die "herdr not found: $HERDR (set HERDR_BIN_PATH)"
    fi
    run_herdr_install
    if [ -d "$INSTALL_ROOT" ]; then
        INSTALL_ROOT=$(CDPATH='' cd -- "$INSTALL_ROOT" && pwd -P)
    fi
    newest=$(find_newest || true)
fi

if [ -z "$newest" ]; then
    die "no checkout found under $INSTALL_ROOT/multiverse-*/*/checkout/bin/multiverse"
fi
target=$(find_requested "$installs_before" || true)
if [ -z "$target" ]; then
    current=$(reported_version "$newest" || true)
    die "no install reports the requested version; expected 'multiverse $VERSION' (newest is $newest, which reported '$current')"
fi

previous_target=
if [ -L "$LINK" ]; then
    previous_target=$(readlink "$LINK") || die "cannot read symlink $LINK"
fi
point_link "$target"

set +e
"$LINK" timer refresh
refresh_status=$?
set -e
if [ "$refresh_status" -ne 0 ]; then
    roll_back "timer refresh failed (exit $refresh_status)" "$target" "$previous_target"
fi

prune_old "$previous_target"
rm -f "$INSTALL_ROOT/.install-local-recovery"

printf 'installed %s -> %s\n' "$VERSION" "$LINK"
exit 0
