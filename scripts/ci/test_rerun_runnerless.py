#!/usr/bin/env python3
"""Runnerless-job rerun regressions.

Feeds scripts/ci/rerun-runnerless.sh sample GitHub jobs JSON and checks the
rerun/skip decision, then drives `rerun` mode against a fake `gh` on PATH
that serves canned API responses and records every call. No network access
and no real gh is used. Also drives `should-request` (the hook) from
NEEDS_JSON against a fake gh, and checks that each hooked workflow's
`runnerless-rerun` job needs every other job in that workflow.

Requires jq, as the script does. Run with:
    python3 -B scripts/ci/test_rerun_runnerless.py
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

from test_workflows import collect_jobs, collect_on_events, strip_yaml_comments


REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scripts/ci/rerun-runnerless.sh"
WORKFLOWS = REPO / ".github/workflows"
HOOKED = ("ci.yml", "release.yml", "conformance.yml")
SLUG = "owner/repo"

# The complete `if:` of each runnerless-rerun hook: always() plus the safety
# guards only. Fork and Dependabot pull requests get a read-only
# GITHUB_TOKEN, so the PR-triggered hooks must skip them rather than fail
# their dispatch; Release has no pull_request trigger. Whether any needed job
# failed is decided by `should-request` from NEEDS_JSON, not here: a
# `needs.*.result` filter in this expression evaluated false on CI run
# 50883045580, whose release-tests job was cancelled without a runner.
_PR_HOOK_IF = (
    "always() && github.repository == 'BamBam4275-ORG/herdr-multiverse'"
    " && github.actor != 'dependabot[bot]'"
    " && (github.event_name != 'pull_request'"
    " || (github.event.pull_request.head.repo.full_name == github.repository"
    " && github.event.pull_request.user.login != 'dependabot[bot]'))"
)
HOOK_IF = {
    "ci.yml": _PR_HOOK_IF,
    "conformance.yml": _PR_HOOK_IF,
    "release.yml": "always() && github.repository == 'BamBam4275-ORG/herdr-multiverse'",
}
# The hook's dispatch step, verbatim: needs reaches the script only as
# NEEDS_JSON in env, never spliced into the run: line.
HOOK_STEP = """      - name: Dispatch rerun-runnerless.yml if a needed job failed or was cancelled
        env:
          GH_TOKEN: ${{ github.token }}
          NEEDS_JSON: ${{ toJSON(needs) }}
        run: scripts/ci/rerun-runnerless.sh should-request
"""
# Comments are stripped before comparing, so the version note is absent.
HOOK_CHECKOUT = """      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
"""
DISPATCH = "workflow run rerun-runnerless.yml --repo {slug} --ref main -f run_id={run_id}"
# rerun-runnerless.yml holds actions: write, so it must run only on main.
RERUNNER_IF = (
    "github.repository == 'BamBam4275-ORG/herdr-multiverse'"
    " && github.ref == 'refs/heads/main'"
)
RUN_ID = 50850992946

FAKE_GH = r"""#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_DIR/calls.log"
[ "$1" = api ] || { echo "fake gh: unexpected $*" >&2; exit 9; }
shift
method=GET
if [ "$1" = -X ]; then method=$2; shift 2; fi
key=$(printf '%s %s' "$method" "$1" | tr -c 'A-Za-z0-9' '_')
count_file="$FAKE_GH_DIR/$key.count"
n=$(cat "$count_file" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$count_file"
if [ -f "$FAKE_GH_DIR/$key.$n" ]; then
    cat "$FAKE_GH_DIR/$key.$n"
elif [ -f "$FAKE_GH_DIR/$key" ]; then
    cat "$FAKE_GH_DIR/$key"
else
    echo "fake gh: no response for $method $1" >&2
    exit 1
fi
"""


FAKE_GH_DISPATCH = r"""#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_DIR/calls.log"
[ "$1" = workflow ] || { echo "fake gh: unexpected $*" >&2; exit 9; }
"""


def job(name, conclusion, runner="", steps=0, queued_minutes=15):
    """A GitHub jobs-API entry; runner="" and steps=0 is runnerless."""
    end = f"2026-12-21T10:{queued_minutes:02d}:00Z"
    return {
        "name": name,
        "status": "completed" if conclusion else "in_progress",
        "conclusion": conclusion,
        "runner_name": runner,
        "steps": [{"name": f"step {i}"} for i in range(steps)],
        "created_at": "2026-12-21T10:00:00Z",
        "started_at": "2026-12-21T10:00:00Z",
        "completed_at": end if conclusion else None,
    }


def real(name, conclusion="success"):
    return job(name, conclusion, runner="GitHub Actions 7", steps=5, queued_minutes=4)


RUNNERLESS = [
    real("fmt"),
    real("test"),
    job("real macOS releases", "cancelled"),
    job("darwin macos crates", "cancelled"),
    job("request runnerless rerun", "success", runner="GitHub Actions 2", steps=2, queued_minutes=1),
]


def decide(jobs, attempt="1", raw=None):
    stdin = raw if raw is not None else json.dumps({"total_count": len(jobs), "jobs": jobs})
    return subprocess.run(
        ["sh", str(SCRIPT), "decide", str(attempt)],
        input=stdin, capture_output=True, text=True, check=False, timeout=30,
    )


def api_key(method, path):
    return re.sub(r"[^A-Za-z0-9]", "_", f"{method} {path}")


class DecideTests(unittest.TestCase):
    def assert_rerun(self, proc):
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertTrue(proc.stdout.startswith("rerun: "), proc.stdout)

    def assert_skip(self, proc, needle):
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertTrue(proc.stdout.startswith("skip: "), proc.stdout)
        self.assertIn(needle, proc.stdout)

    def test_all_runnerless_reruns(self):
        proc = decide(RUNNERLESS)
        self.assert_rerun(proc)
        self.assertIn("2 job(s)", proc.stdout)
        self.assertIn("real macOS releases, darwin macos crates", proc.stdout)

    def test_runnerless_failure_conclusion_and_null_fields_rerun(self):
        entry = job("build (aarch64-apple-darwin)", "failure")
        entry["runner_name"] = None
        entry["steps"] = None
        self.assert_rerun(decide([real("verify"), entry]))

    def test_mixed_real_failure_never_reruns(self):
        proc = decide(RUNNERLESS + [real("clippy", "failure")])
        self.assert_skip(proc, "clippy failure after running on a runner")

    def test_cancelled_after_running_never_reruns(self):
        proc = decide([real("darwin macos crates", "cancelled")])
        self.assert_skip(proc, "after running on a runner")

    def test_steps_without_runner_name_never_reruns(self):
        proc = decide([job("darwin", "cancelled", steps=1)])
        self.assert_skip(proc, "after running on a runner")

    def test_timed_out_never_reruns(self):
        proc = decide([job("darwin", "timed_out")])
        self.assert_skip(proc, "concluded timed_out")

    def test_short_cancel_is_a_person_or_concurrency_not_github(self):
        proc = decide([job("darwin", "cancelled", queued_minutes=3)])
        self.assert_skip(proc, "after 180s, under 840s")

    def test_attempt_limit(self):
        self.assert_rerun(decide(RUNNERLESS, attempt=2))
        self.assert_skip(decide(RUNNERLESS, attempt=3), "attempt 3 reached the limit of 3")
        self.assert_skip(decide(RUNNERLESS, attempt=4), "attempt 4")

    def test_nothing_failed(self):
        self.assert_skip(decide([real("fmt"), real("skipped", "skipped")]), "no failed or cancelled jobs")

    def test_open_job(self):
        self.assert_skip(decide(RUNNERLESS + [job("slow", None)]), "job still running: slow")

    def test_bad_input_exits_2(self):
        for attempt, raw in (("1", "not json"), ("1", '{"jobs": 3}'), ("x", None), ("0", None), ("", None)):
            with self.subTest(attempt=attempt, raw=raw):
                proc = decide(RUNNERLESS, attempt=attempt, raw=raw)
                self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
                self.assertEqual(proc.stdout, "")


class RerunModeTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="rerun-runnerless-test-"))
        self.addCleanup(shutil.rmtree, self.tmp)
        bindir = self.tmp / "bin"
        bindir.mkdir()
        gh = bindir / "gh"
        gh.write_text(FAKE_GH)
        gh.chmod(0o755)
        self.fake = self.tmp / "fake"
        self.fake.mkdir()
        self.env = dict(
            os.environ,
            PATH=f"{bindir}{os.pathsep}{os.environ['PATH']}",
            FAKE_GH_DIR=str(self.fake),
            GITHUB_REPOSITORY=SLUG,
            MV_RERUN_POLL_SECONDS="0",
            MV_RERUN_POLL_LIMIT="3",
        )
        self.run_api = f"repos/{SLUG}/actions/runs/{RUN_ID}"

    def serve(self, method, path, body, seq=None):
        name = api_key(method, path) + (f".{seq}" if seq else "")
        (self.fake / name).write_text(json.dumps(body))

    def serve_run(self, status="completed", conclusion="failure", attempt=1,
                  path=".github/workflows/ci.yml", seq=None, newest=RUN_ID, jobs=RUNNERLESS):
        run = {
            "id": RUN_ID, "status": status, "conclusion": conclusion,
            "run_attempt": attempt, "path": path, "workflow_id": 42,
            "head_branch": "feature/a&b", "event": "push",
        }
        self.serve("GET", self.run_api, run, seq)
        self.serve("GET", f"repos/{SLUG}/actions/workflows/42/runs?branch=feature%2Fa%26b&event=push&per_page=1",
                   {"workflow_runs": [{"id": newest}]})
        self.serve("GET", f"{self.run_api}/jobs?filter=latest&per_page=100", {"jobs": jobs})
        self.serve("POST", f"{self.run_api}/rerun-failed-jobs", {})

    def rerun(self, run_id=RUN_ID):
        return subprocess.run(["sh", str(SCRIPT), "rerun", str(run_id)], env=self.env,
                              capture_output=True, text=True, check=False, stdin=subprocess.DEVNULL, timeout=30)

    def calls(self):
        log = self.fake / "calls.log"
        return log.read_text().splitlines() if log.exists() else []

    def posted(self):
        return [c for c in self.calls() if c.startswith("api -X POST")]

    def test_waits_for_completion_then_reruns(self):
        self.serve_run()
        self.serve_run(status="in_progress", conclusion=None, seq=1)
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("rerun: 2 job(s)", proc.stdout)
        self.assertEqual(self.posted(), [f"api -X POST {self.run_api}/rerun-failed-jobs"])
        self.assertEqual(self.calls().count(f"api {self.run_api}"), 2)

    def test_release_path_with_ref_suffix_reruns(self):
        self.serve_run(path=".github/workflows/release.yml@refs/tags/v0.1.67", attempt=2)
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(len(self.posted()), 1)

    def test_real_failure_is_not_rerun(self):
        self.serve_run(jobs=RUNNERLESS + [real("test (linux)", "failure")])
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("skip: test (linux) failure after running on a runner", proc.stdout)
        self.assertEqual(self.posted(), [])

    def test_attempt_three_is_not_rerun(self):
        self.serve_run(attempt=3)
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("skip: run attempt 3", proc.stdout)
        self.assertEqual(self.posted(), [])

    def test_superseded_run_is_not_rerun(self):
        self.serve_run(newest=RUN_ID + 1)
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn(f"superseded by run {RUN_ID + 1}", proc.stdout)
        self.assertEqual(self.posted(), [])

    def test_other_workflow_is_not_rerun(self):
        self.serve_run(path=".github/workflows/rerun-runnerless.yml")
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("not CI, Release, or conformance", proc.stdout)
        self.assertEqual(self.posted(), [])

    def test_successful_run_is_not_rerun(self):
        self.serve_run(conclusion="success")
        proc = self.rerun()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("succeeded", proc.stdout)
        self.assertEqual(self.posted(), [])

    def test_never_completing_run_fails_without_rerun(self):
        self.serve_run(status="queued", conclusion=None)
        proc = self.rerun()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("still 'queued' after 3 polls", proc.stderr)
        self.assertEqual(self.posted(), [])

    def test_invalid_run_id_never_calls_gh(self):
        for bad in ("", "12x", "0", "1;rm -rf /"):
            with self.subTest(run_id=bad):
                proc = self.rerun(bad)
                self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertEqual(self.calls(), [])

    def test_api_error_fails_without_rerun(self):
        proc = self.rerun()
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(self.posted(), [])


def needs(**results):
    """A `${{ toJSON(needs) }}` value, as GitHub renders it (indented)."""
    return json.dumps({k.replace("_", "-"): {"result": r, "outputs": {}} for k, r in results.items()},
                      indent=2)


class ShouldRequestTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="rerun-runnerless-hook-test-"))
        self.addCleanup(shutil.rmtree, self.tmp)
        bindir = self.tmp / "bin"
        bindir.mkdir()
        gh = bindir / "gh"
        gh.write_text(FAKE_GH_DISPATCH)
        gh.chmod(0o755)
        self.fake = self.tmp / "fake"
        self.fake.mkdir()
        self.env = dict(
            os.environ,
            PATH=f"{bindir}{os.pathsep}{os.environ['PATH']}",
            FAKE_GH_DIR=str(self.fake),
            GITHUB_REPOSITORY=SLUG,
            GITHUB_RUN_ID=str(RUN_ID),
        )
        self.env.pop("NEEDS_JSON", None)

    def hook(self, needs_json=None, **env):
        run_env = dict(self.env, **env)
        if needs_json is not None:
            run_env["NEEDS_JSON"] = needs_json
        return subprocess.run(["sh", str(SCRIPT), "should-request"], env=run_env,
                              capture_output=True, text=True, check=False, stdin=subprocess.DEVNULL, timeout=30)

    def calls(self):
        log = self.fake / "calls.log"
        return log.read_text().splitlines() if log.exists() else []

    def assert_nothing_to_do(self, proc):
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("nothing to do", proc.stdout)
        self.assertEqual(self.calls(), [])

    def assert_dispatched(self, proc):
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertNotIn("nothing to do", proc.stdout)
        self.assertEqual(self.calls(), [DISPATCH.format(slug=SLUG, run_id=RUN_ID)])
        self.assertIn(f"requested rerun-runnerless.yml for run {RUN_ID}", proc.stdout)

    def test_all_success_does_nothing(self):
        proc = self.hook(needs(fmt="success", test="success", release_tests="success"))
        self.assert_nothing_to_do(proc)
        self.assertEqual(proc.stdout.splitlines()[:3],
                         ["fmt: success", "test: success", "release-tests: success"])

    def test_one_cancelled_dispatches(self):
        # The shape of CI run 50883045580: release-tests cancelled without
        # a runner, every other job green.
        proc = self.hook(needs(fmt="success", darwin="success", release_tests="cancelled"))
        self.assert_dispatched(proc)
        self.assertIn("release-tests: cancelled", proc.stdout.splitlines())
        self.assertIn("1 needed job(s)", proc.stdout)

    def test_one_failure_dispatches(self):
        proc = self.hook(needs(fmt="success", clippy="failure"))
        self.assert_dispatched(proc)
        self.assertIn("clippy: failure", proc.stdout.splitlines())

    def test_mixed_skipped(self):
        with self.subTest("success and skipped"):
            self.assert_nothing_to_do(self.hook(needs(fmt="success", darwin="skipped", deny="skipped")))
        with self.subTest("skipped and cancelled"):
            proc = self.hook(needs(fmt="skipped", darwin="cancelled", deny="success"))
            self.assert_dispatched(proc)
            self.assertIn("darwin: cancelled", proc.stdout.splitlines())

    def test_missing_result_dispatches(self):
        # Anything not plainly green is the rerunner's call, not the hook's.
        proc = self.hook(json.dumps({"fmt": {"result": "success"}, "odd": {}}))
        self.assert_dispatched(proc)
        self.assertIn("odd: unknown", proc.stdout.splitlines())

    def test_bad_input_exits_2_without_dispatch(self):
        for label, needs_json, env in (
            ("unset", None, {}),
            ("empty", "", {}),
            ("not json", "not json", {}),
            ("array", "[]", {}),
            ("bad run id", needs(fmt="failure"), {"GITHUB_RUN_ID": "1;rm -rf /"}),
            ("no repo", needs(fmt="failure"), {"GITHUB_REPOSITORY": ""}),
        ):
            with self.subTest(label):
                proc = self.hook(needs_json, **env)
                self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
                self.assertNotIn("nothing to do", proc.stdout)
        self.assertEqual(self.calls(), [])

    def test_dispatch_failure_fails_the_hook(self):
        (self.tmp / "bin/gh").write_text("#!/bin/sh\nexit 1\n")
        proc = self.hook(needs(fmt="cancelled"))
        self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertNotIn("requested", proc.stdout)


class WorkflowHookTests(unittest.TestCase):
    def test_hook_needs_every_other_job(self):
        for name in HOOKED:
            with self.subTest(workflow=name):
                text = strip_yaml_comments((WORKFLOWS / name).read_text())
                jobs = {job_id: body for job_id, _, body in collect_jobs(text)}
                self.assertIn("runnerless-rerun", jobs)
                body = jobs.pop("runnerless-rerun")
                needs = re.search(r"(?m)^    needs: \[([^\]]*)\]$", body)
                self.assertIsNotNone(needs, body)
                self.assertCountEqual([n.strip() for n in needs.group(1).split(",")], jobs)
                self.assertRegex(body, r"(?m)^      actions: write$")
                # The job-level permissions replace the workflow's, so the
                # checkout needs contents: read restated.
                self.assertRegex(body, r"(?m)^      contents: read$")

    def test_hook_passes_needs_through_env_only(self):
        for name in HOOKED:
            with self.subTest(workflow=name):
                text = strip_yaml_comments((WORKFLOWS / name).read_text())
                body = dict((j, b) for j, _, b in collect_jobs(text))["runnerless-rerun"]
                self.assertIn(HOOK_CHECKOUT + HOOK_STEP, body)
                # needs reaches the hook nowhere else: not in if:, not in a
                # run: line, not in another env var.
                self.assertEqual(body.count("needs"), 2, body)
                self.assertEqual(body.count("toJSON("), 1, body)
                for line in body.splitlines():
                    if line.strip().startswith("run:"):
                        self.assertNotIn("${{", line, f"{name}: {line.strip()}")

    def test_should_request_dispatches_on_main(self):
        script = SCRIPT.read_text()
        self.assertIn(
            'gh workflow run rerun-runnerless.yml --repo "$GITHUB_REPOSITORY"'
            ' --ref main -f run_id="$GITHUB_RUN_ID"\n',
            script,
        )

    def test_hook_if_guard_is_exact(self):
        for name in HOOKED:
            with self.subTest(workflow=name):
                text = strip_yaml_comments((WORKFLOWS / name).read_text())
                body = dict((j, b) for j, _, b in collect_jobs(text))["runnerless-rerun"]
                guards = re.findall(r"(?m)^    if: (.*)$", body)
                self.assertEqual(guards, [HOOK_IF[name]])
                self.assertNotIn("needs.", guards[0])

    def test_hooks_on_pull_requests_skip_dependabot(self):
        for name in ("ci.yml", "conformance.yml"):
            with self.subTest(workflow=name):
                self.assertIn("pull_request", collect_on_events((WORKFLOWS / name).read_text()))
                self.assertIn("github.actor != 'dependabot[bot]'", HOOK_IF[name])
                self.assertIn("github.event.pull_request.user.login != 'dependabot[bot]'", HOOK_IF[name])

    def test_rerunner_runs_only_on_main_at_the_dispatched_sha(self):
        text = strip_yaml_comments((WORKFLOWS / "rerun-runnerless.yml").read_text())
        jobs = collect_jobs(text)
        self.assertEqual([j for j, _, _ in jobs], ["rerun"])
        body = jobs[0][2]
        self.assertEqual(re.findall(r"(?m)^    if: (.*)$", body), [RERUNNER_IF])
        # Every checkout pins the verified main commit, not a moving ref.
        checkouts = re.findall(
            r"(?m)^      - uses: actions/checkout@\S+.*\n((?:        .*\n)*)", body,
        )
        self.assertEqual(len(checkouts), 1, body)
        self.assertIn("          ref: ${{ github.sha }}\n", checkouts[0])
        self.assertIn("          persist-credentials: false\n", checkouts[0])

    def test_rerunner_is_dispatch_only_and_runs_the_script(self):
        text = (WORKFLOWS / "rerun-runnerless.yml").read_text()
        self.assertIn("  workflow_dispatch:\n", text)
        self.assertIn('scripts/ci/rerun-runnerless.sh rerun "$RUN_ID"', text)
        # The dispatch input reaches the shell only through env, never as
        # an expression spliced into a run: line.
        for name in HOOKED + ("rerun-runnerless.yml",):
            for line in (WORKFLOWS / name).read_text().splitlines():
                if "rerun-runnerless" in line and line.strip().startswith("run:"):
                    self.assertNotIn("${{", line, f"{name}: {line.strip()}")


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    if shutil.which("jq") is None:
        sys.exit("test_rerun_runnerless: jq is required")
    unittest.main()
