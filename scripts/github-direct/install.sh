#!/bin/sh
# Install the GitHub-direct pre-push hook into a repository and set
# multiverse.cutoverRoot (and optionally multiverse.prePushGate).
#
# Usage:
#   install.sh [--force] [--allow-outside-hooks-path] <repo-path> <root-sha> [gate-command]
#
# A core.hooksPath set in the repository's own config but pointing outside
# the repository is refused unless --allow-outside-hooks-path is given.
#
# POSIX sh only. Neutral names only.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
SRC="$SCRIPT_DIR/pre-push"

# Print absolute path $1 with symlinks and ".." resolved. Components that do
# not exist yet are kept as written. The root directory prints as "".
canonical_path() {
    rest=$1/
    canonical=
    while [ -n "$rest" ]; do
        part=${rest%%/*}
        rest=${rest#*/}
        case $part in
            ''|.) ;;
            ..) canonical=${canonical%/*} ;;
            *)
                canonical=$canonical/$part
                if [ -d "$canonical" ]; then
                    canonical=$(CDPATH='' cd -P -- "$canonical" && pwd -P) || return 1
                    canonical=${canonical%/}
                fi
                ;;
        esac
    done
    printf '%s\n' "$canonical"
}

usage() {
    echo "usage: install.sh [--force] [--allow-outside-hooks-path] <repo-path> <root-sha> [gate-command]" >&2
}

die() {
    echo "github-direct-install: $1" >&2
    exit "${2:-1}"
}

# True when directory $1 (absolute; it may not exist yet) is, with symlinks
# resolved, outside this repository: its worktree, its main worktree and its
# common Git directory.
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
    main_worktree=$(git -C "$repo" worktree list --porcelain 2>/dev/null | sed -n '1s/^worktree //p')
    common=$(git -C "$repo" rev-parse --git-common-dir)
    case $common in
        /*) ;;
        *) common="$repo/$common" ;;
    esac
    for owned in "$toplevel" "$main_worktree" "$common"; do
        [ -n "$owned" ] || continue
        owned=$(CDPATH='' cd -P -- "$owned" 2>/dev/null && pwd -P) || continue
        case "$resolved/" in
            "$owned"/*) return 1 ;;
        esac
    done
    return 0
}

force=0
allow_outside=0
repo_arg=
root_arg=
gate_arg=
seen_pos=0

while [ $# -gt 0 ]; do
    case $1 in
        --force)
            force=1
            shift
            ;;
        --allow-outside-hooks-path)
            allow_outside=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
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
                1) repo_arg=$1 ;;
                2) root_arg=$1 ;;
                3) gate_arg=$1 ;;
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
        1) repo_arg=$1 ;;
        2) root_arg=$1 ;;
        3) gate_arg=$1 ;;
        *)
            usage
            die "unexpected argument: $1" 2
            ;;
    esac
    shift
done

if [ -z "$repo_arg" ] || [ -z "$root_arg" ]; then
    usage
    exit 2
fi

if [ ! -f "$SRC" ]; then
    die "hook source is missing: $SRC"
fi

if [ ! -d "$repo_arg" ]; then
    die "not a directory: $repo_arg"
fi

repo=$(CDPATH='' cd -- "$repo_arg" && pwd) || die "cannot cd to $repo_arg"

if ! git -C "$repo" rev-parse --git-dir >/dev/null 2>&1; then
    die "not a git repository: $repo"
fi

root_full=$(git -C "$repo" rev-parse --verify "${root_arg}^{commit}" 2>/dev/null) || \
    die "root sha is not a commit in this repository: $root_arg"

git -C "$repo" config -- multiverse.cutoverRoot "$root_full"
if [ -n "${gate_arg:-}" ]; then
    git -C "$repo" config -- multiverse.prePushGate "$gate_arg"
fi

hooks_path=$(git -C "$repo" config --get core.hooksPath) || hooks_path=

if [ -n "$hooks_path" ]; then
    # `git config --get` also reads global and system settings. A hooks
    # directory named there is shared with other repositories, and the hook
    # refuses every push from one with no multiverse.cutoverRoot.
    scope=$(git -C "$repo" config --show-scope --get core.hooksPath 2>/dev/null) || scope=
    case $scope in
        local*|worktree*) ;;
        *)
            echo "github-direct-install: core.hooksPath is $hooks_path, set outside this repository's own config; installing there would add the hook to every repository that uses it." >&2
            echo "github-direct-install: set core.hooksPath in this repository (git config --local core.hooksPath <dir>), then run this again." >&2
            echo "github-direct-install: multiverse.cutoverRoot is set to $root_full." >&2
            if [ -n "${gate_arg:-}" ]; then
                echo "github-direct-install: multiverse.prePushGate is set." >&2
            fi
            exit 2
            ;;
    esac
    dest_dir=$(git -C "$repo" rev-parse --git-path hooks)
    case $dest_dir in
        /*) ;;
        *) dest_dir="$repo/$dest_dir" ;;
    esac

    toplevel=$(git -C "$repo" rev-parse --show-toplevel 2>/dev/null) || toplevel=
    outside=0
    if hooks_dir_is_outside "$dest_dir"; then
        outside=1
    fi
    if [ "$outside" -eq 1 ] && [ "$allow_outside" -ne 1 ]; then
        echo "github-direct-install: core.hooksPath is $hooks_path, which points outside this repository; hooks there can be shared with, or changed by, something else." >&2
        echo "github-direct-install: set core.hooksPath to a directory inside this repository, or unset it, then run this again; pass --allow-outside-hooks-path to install there on purpose." >&2
        echo "github-direct-install: multiverse.cutoverRoot is set to $root_full." >&2
        if [ -n "${gate_arg:-}" ]; then
            echo "github-direct-install: multiverse.prePushGate is set." >&2
        fi
        exit 2
    fi
    rel=$hooks_path
    # git ls-files fails on a path outside the worktree.
    [ "$outside" -eq 0 ] || rel=
    case $rel in
        /*)
            if [ -n "$toplevel" ]; then
                case $hooks_path in
                    "$toplevel"/*) rel=${hooks_path#"$toplevel"/} ;;
                    "$toplevel") rel=. ;;
                    *) rel= ;;
                esac
            fi
            ;;
    esac
    tracked=
    if [ -n "$rel" ]; then
        tracked=$(git -C "$repo" ls-files -- "$rel")
    fi
    if [ -z "$tracked" ]; then
        # The text comparison above misses a path that goes through a symlink
        # or into another worktree of this repository.
        real_dest=$(canonical_path "$dest_dir") || die "cannot resolve $dest_dir"
        # Keep NUL-delimited records out of shell variables and line readers:
        # Git otherwise quotes paths containing newlines and other bytes.
        tracked=$(git -C "$repo" worktree list --porcelain -z |
            xargs -0 sh -eu -c '
                real_dest=$1
                shift
                for entry do
                    case $entry in
                        "worktree "*) top=${entry#worktree } ;;
                        *) continue ;;
                    esac
                    # Removed worktrees and bare repositories have no files.
                    [ "$(git -C "$top" rev-parse --is-inside-work-tree 2>/dev/null)" = true ] || continue
                    # The slash keeps trailing newlines in the physical path.
                    real_top=$(CDPATH="" cd -P -- "$top" && printf "%s/" "$PWD") || exit 1
                    real_top=${real_top%/}
                    case $real_dest/ in
                        "$real_top"/*) ;;
                        *) continue ;;
                    esac
                    rel=${real_dest#"$real_top"}
                    rel=${rel#/}
                    git -C "$top" ls-files -- "${rel:-.}"
                done
            ' sh "$real_dest") || die "cannot check worktree hooks paths"
    fi
    if [ -n "$tracked" ]; then
        echo "github-direct-install: core.hooksPath is $hooks_path, which is tracked in this repository." >&2
        echo "github-direct-install: copy $SRC into that directory yourself, or merge the cutover-root check into the existing tracked hook, rather than overwriting tracked files." >&2
        echo "github-direct-install: multiverse.cutoverRoot is set to $root_full." >&2
        if [ -n "${gate_arg:-}" ]; then
            echo "github-direct-install: multiverse.prePushGate is set." >&2
        fi
        exit 2
    fi
else
    common=$(git -C "$repo" rev-parse --git-common-dir)
    case $common in
        /*) ;;
        *) common="$repo/$common" ;;
    esac
    dest_dir="$common/hooks"
fi

dest="$dest_dir/pre-push"
backup=

mkdir -p "$dest_dir"

if [ -e "$dest" ]; then
    if cmp -s "$SRC" "$dest"; then
        chmod 0755 "$dest"
    else
        if [ "$force" -ne 1 ]; then
            die "existing pre-push hook at $dest differs; pass --force to replace it (a backup will be saved)"
        fi
        epoch=$(date +%s)
        backup="$dest.bak-$epoch"
        cp "$dest" "$backup"
        cp "$SRC" "$dest"
        chmod 0755 "$dest"
    fi
else
    cp "$SRC" "$dest"
    chmod 0755 "$dest"
fi

echo "github-direct-install: repo $repo"
echo "github-direct-install: multiverse.cutoverRoot $root_full"
if [ -n "${gate_arg:-}" ]; then
    echo "github-direct-install: multiverse.prePushGate $gate_arg"
else
    echo "github-direct-install: multiverse.prePushGate (unset)"
fi
echo "github-direct-install: hook $dest"
if [ -n "$backup" ]; then
    echo "github-direct-install: backup $backup"
fi
