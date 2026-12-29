#!/bin/sh
# Opts this checkout in to the repo's git hooks (pre-push: gitleaks scan
# and private-names check). Run once per clone or worktree; see
# CONTRIBUTING.md's dev setup. Opt-in only: nothing runs this automatically.
#
# Usage: install.sh [--allow-outside-hooks-path]
#
# This sets core.hooksPath in the repository's config, but a value in the
# worktree's own config (extensions.worktreeConfig) wins over it. One that
# points outside the repository is refused, unless
# --allow-outside-hooks-path is given.
#
# POSIX sh only.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)

allow_outside=0
for arg in "$@"; do
    case $arg in
        --allow-outside-hooks-path) allow_outside=1 ;;
        *)
            echo "usage: install.sh [--allow-outside-hooks-path]" >&2
            exit 2
            ;;
    esac
done

# True when directory $1 (absolute; it may not exist yet) is, with symlinks
# resolved, outside this repository: its worktree, its main worktree and its
# common Git directory. The same check as scripts/github-direct/install.sh,
# which has to work without this file.
hooks_dir_is_outside() {
    existing=${1%/}
    existing=${existing:-/}
    missing=
    while [ ! -d "$existing" ]; do
        # A dangling symlink can lead anywhere.
        [ ! -L "$existing" ] || return 0
        missing="/$(basename -- "$existing")$missing"
        existing=$(dirname -- "$existing")
    done
    case "$missing/" in
        */../*) return 0 ;;
    esac
    resolved=$(CDPATH='' cd -P -- "$existing" 2>/dev/null && pwd -P) || return 0
    resolved=$resolved$missing
    main_worktree=$(git -C "$REPO_ROOT" worktree list --porcelain 2>/dev/null | sed -n '1s/^worktree //p')
    common=$(git -C "$REPO_ROOT" rev-parse --git-common-dir)
    case $common in
        /*) ;;
        *) common="$REPO_ROOT/$common" ;;
    esac
    for owned in "$REPO_ROOT" "$main_worktree" "$common"; do
        [ -n "$owned" ] || continue
        owned=$(CDPATH='' cd -P -- "$owned" 2>/dev/null && pwd -P) || continue
        case "$resolved/" in
            "$owned"/*) return 1 ;;
        esac
    done
    return 0
}

scope=$(git -C "$REPO_ROOT" config --show-scope --get core.hooksPath 2>/dev/null) || scope=
outside=0
case $scope in
    worktree*)
        hooks_dir=$(git -C "$REPO_ROOT" rev-parse --git-path hooks)
        case $hooks_dir in
            /*) ;;
            *) hooks_dir="$REPO_ROOT/$hooks_dir" ;;
        esac
        if hooks_dir_is_outside "$hooks_dir"; then
            outside=1
        fi
        ;;
esac
if [ "$outside" -eq 1 ] && [ "$allow_outside" -ne 1 ]; then
    echo "install-hooks: this worktree's own config sets core.hooksPath to $hooks_dir, outside this repository; git would keep running the hooks there. Nothing was changed." >&2
    echo "install-hooks: remove it (git config --worktree --unset core.hooksPath), then run this again; pass --allow-outside-hooks-path to keep it on purpose." >&2
    exit 2
fi

git -C "$REPO_ROOT" config core.hooksPath scripts/hooks
if [ "$outside" -eq 1 ]; then
    echo "install-hooks: core.hooksPath set to scripts/hooks, but this worktree keeps running the hooks in $hooks_dir."
else
    echo "install-hooks: core.hooksPath set to scripts/hooks (pre-push now runs gitleaks and private-names)."
fi
