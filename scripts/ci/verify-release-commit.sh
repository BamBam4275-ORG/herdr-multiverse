#!/bin/sh
# Block a release unless the tagged commit is on main and both CI and
# conformance passed for exactly that commit. release.yml's verify-version
# job runs this before anything is built.
#
# Usage: scripts/ci/verify-release-commit.sh <commit>
#   <commit> is the full commit id the tag points at. Run it inside a clone
#   with full history and a current refs/remotes/origin/main (checkout with
#   fetch-depth: 0): a shallow clone cannot answer the ancestry question.
#
# Only push and workflow_dispatch runs with that head commit count. A pull
# request run tests a merge commit, not the tagged one. The newest such run
# of each workflow decides:
#   success                 passes
#   queued or in progress   polled again, up to the time limit
#   any other conclusion    blocks at once
#   no run at all           blocks after MV_RELEASE_MISSING_POLLS polls (a run
#                           can take a moment to appear after the push)
# A failed API request is retried like an unfinished run. Reaching the time
# limit blocks.
#
# Exits 0 when the release may go on, 1 when it is blocked, and 2 on bad
# arguments or a clone without origin/main. Needs git, jq, gh, and GH_TOKEN
# with actions: read.
#
# Optional environment:
#   MV_RELEASE_POLL_SECONDS   seconds between polls (default 30)
#   MV_RELEASE_POLL_LIMIT     polls before giving up (default 90)
#   MV_RELEASE_MISSING_POLLS  polls to wait for a run to appear (default 10)
#
# POSIX sh only.
set -eu

die() {
    printf 'verify-release-commit: %s\n' "$1" >&2
    exit 2
}

blocked() {
    printf '::error::release blocked: %s\n' "$1"
    exit 1
}

# Prints "success <url>", "pending <status> <url>", "red <conclusion> <url>",
# "missing", or "error" for the newest run of workflow $1.
run_state() {
    json=$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs?head_sha=$commit&per_page=100") || {
        echo error
        return 0
    }
    printf '%s\n' "$json" | jq -r --arg sha "$commit" '
        [.workflow_runs[] | select(.head_sha == $sha
            and (.event == "push" or .event == "workflow_dispatch"))]
        | max_by(.id)
        | if . == null then "missing"
          elif .status != "completed" then "pending \(.status) \(.html_url)"
          elif .conclusion == "success" then "success \(.html_url)"
          else "red \(.conclusion) \(.html_url)" end
    ' || echo error
}

[ "$#" -eq 1 ] || die "usage: $0 <commit>"
commit=$1
case $commit in
    '' | *[!0-9a-f]*) die "commit must be a full lowercase commit id: $commit" ;;
esac
[ "${#commit}" -ge 40 ] || die "commit must be a full lowercase commit id: $commit"
[ -n "${GITHUB_REPOSITORY:-}" ] || die "GITHUB_REPOSITORY must be set"
command -v jq >/dev/null 2>&1 || die "jq is required"
poll_seconds=${MV_RELEASE_POLL_SECONDS:-30}
poll_limit=${MV_RELEASE_POLL_LIMIT:-90}
missing_polls=${MV_RELEASE_MISSING_POLLS:-10}

status=0
git merge-base --is-ancestor "$commit" refs/remotes/origin/main || status=$?
case $status in
    0) printf 'commit %s is on main\n' "$commit" ;;
    1) blocked "commit $commit is not on main; push it to main, then tag it" ;;
    *) die "cannot compare $commit with origin/main (git exit $status)" ;;
esac

polls=0
while :; do
    polls=$((polls + 1))
    waiting=
    for workflow in ci.yml conformance.yml; do
        state=$(run_state "$workflow")
        printf 'poll %s/%s: %s: %s\n' "$polls" "$poll_limit" "$workflow" "$state"
        case $state in
            success\ *) ;;
            red\ *) blocked "$workflow did not pass for $commit: ${state#red }" ;;
            missing)
                [ "$polls" -lt "$missing_polls" ] ||
                    blocked "$workflow has no push or workflow_dispatch run for $commit"
                waiting="$waiting $workflow ($state)"
                ;;
            *) waiting="$waiting $workflow ($state)" ;;
        esac
    done
    if [ -z "$waiting" ]; then
        printf 'CI and conformance passed for %s\n' "$commit"
        exit 0
    fi
    [ "$polls" -lt "$poll_limit" ] ||
        blocked "timed out after $polls polls, $poll_seconds seconds apart, waiting for$waiting"
    sleep "$poll_seconds"
done
