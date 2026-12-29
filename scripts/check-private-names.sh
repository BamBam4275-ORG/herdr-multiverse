#!/bin/sh
# Fails the tracked tree against a deny-list of names that must never appear
# in it (operator project names, hostnames, anything that would de-anonymize
# a real deployment). The deny-list itself lives outside the repo — one name
# or regex fragment per line, blank lines and '#' comments ignored — so this
# script never ships the list it checks against. Point MV_PRIVATE_NAMES at
# it to run the check; leaving it unset skips the check entirely. Once it is
# set, a missing file or one with no entries exits 2, as scripts/ci/gate.sh
# refuses it: a mistyped path must not read as clean. CI has no list and does
# not run this. Run it locally before every push once MV_PRIVATE_NAMES is set
# in your shell.
#
# With object ids as operands (scripts/hooks/pre-push passes every commit
# being pushed, and the tag object of an annotated tag), it checks each
# one's tree and message instead of the checked-out files.
#
# POSIX sh only.
set -eu

if [ -z "${MV_PRIVATE_NAMES:-}" ]; then
    echo "check-private-names: MV_PRIVATE_NAMES is unset, skipping" >&2
    exit 0
fi

if [ ! -f "$MV_PRIVATE_NAMES" ]; then
    echo "check-private-names: MV_PRIVATE_NAMES file $MV_PRIVATE_NAMES not found -- refusing to report clean" >&2
    exit 2
fi

PATTERN=$(grep -vE '^[[:space:]]*(#|$)' "$MV_PRIVATE_NAMES" | paste -sd '|' -)

if [ -z "$PATTERN" ]; then
    echo "check-private-names: MV_PRIVATE_NAMES file $MV_PRIVATE_NAMES has no entries -- refusing to report clean" >&2
    exit 2
fi

REPO_ROOT=$(git rev-parse --show-toplevel)

GREP_ERR=$(mktemp "${TMPDIR:-/tmp}/check-private-names.XXXXXX")
trap 'rm -f "$GREP_ERR"' 0

# Each object's own message: `git grep` reads only trees. Hits are printed
# as "<short sha> message:<line>:<text>".
FOUND_IN_MESSAGE=0
for OBJECT in "$@"; do
    if [ "$(git cat-file -t "$OBJECT")" = tag ]; then
        MESSAGE=$(git cat-file tag "$OBJECT" | sed '1,/^$/d')
    else
        MESSAGE=$(git log -1 --format=%B "$OBJECT")
    fi
    set +e
    HITS=$(printf '%s\n' "$MESSAGE" | grep -niE -e "$PATTERN" 2>"$GREP_ERR")
    STATUS=$?
    set -e
    case "$STATUS" in
        0)
            SHORT=$(git rev-parse --short "$OBJECT")
            echo "check-private-names: a pushed message references names from $MV_PRIVATE_NAMES:" >&2
            printf '%s\n' "$HITS" | sed "s/^/$SHORT message:/" >&2
            FOUND_IN_MESSAGE=1
            ;;
        1) ;;
        *)
            echo "check-private-names: grep failed (exit $STATUS), cannot verify the messages are clean -- refusing to report clean:" >&2
            cat "$GREP_ERR" >&2
            exit 2
            ;;
    esac
done

if [ "$#" -gt 0 ]; then
    WHERE="a pushed tree"
else
    WHERE="tracked tree"
fi

set +e
HITS=$(cd "$REPO_ROOT" && git grep -niE "$PATTERN" "$@" -- . 2>"$GREP_ERR")
STATUS=$?
set -e

# git grep's exit code is inverted from the usual success/failure sense:
# 0 means a match was found (bad, here), 1 means no match (the clean case
# this check wants), anything else is a real failure to even run the search.
case "$STATUS" in
    0)
        echo "check-private-names: $WHERE references names from $MV_PRIVATE_NAMES:" >&2
        echo "$HITS" >&2
        exit 1
        ;;
    1)
        exit "$FOUND_IN_MESSAGE"
        ;;
    *)
        echo "check-private-names: git grep failed (exit $STATUS), cannot verify the tree is clean -- refusing to report clean:" >&2
        cat "$GREP_ERR" >&2
        exit 2
        ;;
esac
