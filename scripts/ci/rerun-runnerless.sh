#!/bin/sh
# Rerun a workflow run's failed jobs only when GitHub cancelled every one of
# them before a hosted runner was assigned: an empty runner_name, no steps,
# and at least MIN_QUEUE_SECONDS in the queue (GitHub gives up on an
# unassigned macos-latest job after about 15 minutes). A job that ever ran on
# a runner, a short cancel (a person or a concurrency group), a superseded
# run, or a run already on attempt MAX_ATTEMPT is never rerun.
#
# Usage:
#   scripts/ci/rerun-runnerless.sh should-request
#       The hook at the end of CI, Release, and conformance. Reads the
#       hook's `needs` context from NEEDS_JSON (`${{ toJSON(needs) }}`,
#       passed through env, never spliced into the script), prints each
#       needed job's result, and exits 0 with "nothing to do" when every
#       result is success or skipped. Otherwise it dispatches
#       rerun-runnerless.yml on main for $GITHUB_RUN_ID in
#       $GITHUB_REPOSITORY, which re-checks every job through the API before
#       rerunning anything. Exits 2 on a missing or unreadable NEEDS_JSON or
#       a bad run id. Needs gh and GH_TOKEN with actions: write.
#   scripts/ci/rerun-runnerless.sh decide <run-attempt> < jobs.json
#       Decide from a GET /repos/{repo}/actions/runs/{id}/jobs response.
#       Prints "rerun: ..." and exits 0, or prints "skip: <reason>" and
#       exits 1. Exits 2 on bad arguments or unreadable JSON.
#   scripts/ci/rerun-runnerless.sh rerun <run-id>
#       Wait for run <run-id> in $GITHUB_REPOSITORY to complete, then POST
#       its rerun-failed-jobs only when it is a CI, Release, or conformance
#       run, the newest run of its workflow for its branch and event, and
#       `decide` says rerun. A skip exits 0; errors exit nonzero. Needs gh
#       and GH_TOKEN with actions: write.
#
# Optional environment for rerun:
#   MV_RERUN_POLL_SECONDS  seconds between completion polls (default 15)
#   MV_RERUN_POLL_LIMIT    polls before giving up (default 40)
#
# Requires jq. POSIX sh only.
set -eu

MAX_ATTEMPT=3
MIN_QUEUE_SECONDS=840

die() {
    printf '%s\n' "$1" >&2
    exit "${2:-2}"
}

is_count() {
    case $1 in
        '' | 0* | *[!0-9]*) return 1 ;;
    esac
}

command -v jq >/dev/null 2>&1 || die "rerun-runnerless: jq is required"

decide() {
    is_count "${1:-}" || die "rerun-runnerless: run attempt must be a positive integer: ${1:-}"
    if [ "$1" -ge "$MAX_ATTEMPT" ]; then
        printf 'skip: run attempt %s reached the limit of %s\n' "$1" "$MAX_ATTEMPT"
        return 1
    fi
    decision=$(jq -r --argjson min "$MIN_QUEUE_SECONDS" '
        def runnerless: ((.runner_name // "") == "") and (((.steps // []) | length) == 0);
        def queued: try ((.completed_at | fromdateiso8601)
            - ((.started_at // .created_at) | fromdateiso8601)) catch -1;
        def why_not:
            if (.conclusion != "failure" and .conclusion != "cancelled") then "concluded \(.conclusion)"
            elif (runnerless | not) then "\(.conclusion) after running on a runner"
            elif queued < $min then "\(.conclusion) after \(queued)s, under \($min)s, in the queue"
            else empty end;
        def eligible: ([why_not] | length) == 0;
        if (.jobs | type) != "array" then error("no jobs array") else .jobs end
        | [.[] | select(.conclusion == null)] as $open
        | [.[] | select(.conclusion != null)
            | select(.conclusion != "success" and .conclusion != "skipped"
                and .conclusion != "neutral")] as $bad
        | [$bad[] | select(eligible | not)] as $real
        | if ($open | length) > 0 then
            "skip: job still running: \($open[0].name)"
          elif ($bad | length) == 0 then
            "skip: no failed or cancelled jobs"
          elif ($real | length) > 0 then
            "skip: \($real[0].name) \($real[0] | why_not)"
          else
            "rerun: \($bad | length) job(s) cancelled without a runner: \([$bad[].name] | join(", "))"
          end
    ') || die "rerun-runnerless: unreadable jobs JSON"
    printf '%s\n' "$decision"
    case $decision in
        rerun:*) return 0 ;;
        *) return 1 ;;
    esac
}

rerun() {
    run_id=${1:-}
    is_count "$run_id" || die "rerun-runnerless: run id must be a positive integer: $run_id"
    [ -n "${GITHUB_REPOSITORY:-}" ] || die "rerun-runnerless: GITHUB_REPOSITORY must be set"
    poll_seconds=${MV_RERUN_POLL_SECONDS:-15}
    poll_limit=${MV_RERUN_POLL_LIMIT:-40}
    api="repos/$GITHUB_REPOSITORY/actions/runs/$run_id"

    polls=0
    while :; do
        run_json=$(gh api "$api")
        status=$(printf '%s\n' "$run_json" | jq -r '.status // ""')
        [ "$status" = completed ] && break
        polls=$((polls + 1))
        [ "$polls" -lt "$poll_limit" ] || die "rerun-runnerless: run $run_id still '$status' after $polls polls" 1
        sleep "$poll_seconds"
    done

    path=$(printf '%s\n' "$run_json" | jq -r '.path // ""')
    case ${path%%@*} in
        .github/workflows/ci.yml | .github/workflows/release.yml | .github/workflows/conformance.yml) ;;
        *)
            printf 'skip: run %s is from %s, not CI, Release, or conformance\n' "$run_id" "$path"
            return 0
            ;;
    esac
    if [ "$(printf '%s\n' "$run_json" | jq -r '.conclusion // ""')" = success ]; then
        printf 'skip: run %s succeeded\n' "$run_id"
        return 0
    fi

    # A rerun joins the run's concurrency group; rerunning a superseded CI
    # run would cancel the newer run that replaced it.
    newest_query=$(printf '%s\n' "$run_json" | jq -r '"actions/workflows/\(.workflow_id)/runs?branch=\(.head_branch // "" | @uri)&event=\(.event // "" | @uri)&per_page=1"')
    newest=$(gh api "repos/$GITHUB_REPOSITORY/$newest_query" | jq -r '.workflow_runs[0].id // ""')
    if [ "$newest" != "$run_id" ]; then
        printf 'skip: run %s was superseded by run %s\n' "$run_id" "${newest:-<none>}"
        return 0
    fi

    attempt=$(printf '%s\n' "$run_json" | jq -r '.run_attempt // ""')
    jobs_json=$(gh api "$api/jobs?filter=latest&per_page=100")
    if decision=$(printf '%s\n' "$jobs_json" | decide "$attempt"); then
        printf '%s\n' "$decision"
        gh api -X POST "$api/rerun-failed-jobs" >/dev/null
        printf 'requested rerun of failed jobs in run %s (attempt %s)\n' "$run_id" "$attempt"
    else
        status=$?
        printf '%s\n' "$decision"
        [ "$status" -eq 1 ] || exit "$status"
    fi
}

# The hook's `if:` keeps only the safety guards. A `needs.*.result` filter
# there evaluated false on a run whose release-tests job GitHub cancelled
# without a runner (CI run 50883045580), so the decision is made here, where
# it is logged and tested.
should_request() {
    [ -n "${NEEDS_JSON:-}" ] || die "rerun-runnerless: NEEDS_JSON must be set"
    [ -n "${GITHUB_REPOSITORY:-}" ] || die "rerun-runnerless: GITHUB_REPOSITORY must be set"
    is_count "${GITHUB_RUN_ID:-}" || die "rerun-runnerless: GITHUB_RUN_ID must be a positive integer: ${GITHUB_RUN_ID:-}"
    results=$(printf '%s\n' "$NEEDS_JSON" | jq -r '
        if type != "object" then error("needs is not an object") else . end
        | to_entries[] | "\(.key): \(.value.result // "unknown")"
    ') || die "rerun-runnerless: unreadable NEEDS_JSON"
    [ -z "$results" ] || printf '%s\n' "$results"
    red=$(printf '%s\n' "$NEEDS_JSON" | jq -r '
        [.[] | .result // "unknown" | select(. != "success" and . != "skipped")] | length
    ') || die "rerun-runnerless: unreadable NEEDS_JSON"
    if [ "$red" -eq 0 ]; then
        printf 'nothing to do: every needed job succeeded or was skipped\n'
        return 0
    fi
    gh workflow run rerun-runnerless.yml --repo "$GITHUB_REPOSITORY" --ref main -f run_id="$GITHUB_RUN_ID"
    printf 'requested rerun-runnerless.yml for run %s: %s needed job(s) not success or skipped\n' "$GITHUB_RUN_ID" "$red"
}

case ${1:-} in
    should-request) shift; should_request ;;
    decide) shift; decide "$@" ;;
    rerun) shift; rerun "$@" ;;
    *) die "usage: $0 should-request | $0 decide <run-attempt> < jobs.json | $0 rerun <run-id>" ;;
esac
