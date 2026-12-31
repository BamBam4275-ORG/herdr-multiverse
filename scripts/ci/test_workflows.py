#!/usr/bin/env python3
"""GitHub Actions hygiene regressions for public hosted CI.

Parses workflow YAML as text (stdlib only; no YAML library) and fails if a
workflow names a self-hosted runner, uses a runner label outside the
standard free set, uses pull_request_target, names a classic escape
event, has a job without the repository guard, uses a runs-on
expression, or if Dependabot's weekly grouped updates drift from policy.
Also checks that release.yml gates every build on
scripts/ci/verify-release-commit.sh and builds Linux binaries in the pinned
image whose glibc docs/install.md documents as the minimum, that the Windows
preview can neither stop nor enter a release, and drives that script with a fake `gh`
and a throwaway git repository (needs git and jq; no network).
Dependabot checks use the checked-in block layout and flow lists, also
without a YAML library; validate YAML syntax separately when editing it.

Run with: python3 -B scripts/ci/test_workflows.py

This cannot catch labels or events constructed only at runtime (${{ }}
expressions, composite actions, reusable workflows outside
.github/workflows), YAML merge-key aliases that hide a key on another
line, or a pull_request_target trigger encoded in a JSON workflow_call
input.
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


REPO = Path(__file__).resolve().parents[2]
WORKFLOWS = REPO / ".github/workflows"
DEPENDABOT = REPO / ".github/dependabot.yml"
CHECKLIST = REPO / "docs/release/publishing-checklist.md"
INSTALL_DOC = REPO / "docs/install.md"
# Ubuntu 20.04 ships glibc 2.31; the release binaries need at least that.
LINUX_IMAGE_RE = r"(?m)^    container: ubuntu:20\.04@sha256:[0-9a-f]{64}$"
LINUX_MIN_GLIBC = "2.31"
RELEASE_GATE = REPO / "scripts/ci/verify-release-commit.sh"

ALLOWED_EVENTS = frozenset({"push", "workflow_dispatch", "pull_request"})
REPO_GUARD = "github.repository == 'BamBam4275-ORG/herdr-multiverse'"

# Standard free GitHub-hosted labels. ubuntu-latest / macos-latest, plus
# explicit versioned images such as ubuntu-24.04 and macos-14. Suffixes
# (-large, -xlarge, -intel, -arm) are outside this set. windows-2025
# is the explicit standard Windows image: the Windows tests of ci.yml and the
# preview of release.yml use it.
STANDARD_LABEL_RE = re.compile(
    r"^(ubuntu-latest|macos-latest|ubuntu-\d+(?:\.\d+)?|macos-\d+|windows-2025)$",
    re.I,
)
SELF_HOSTED_RE = re.compile(r"self-hosted", re.I)
RUNS_ON_RE = re.compile(r"^\s*runs-on\s*:", re.I)
ON_KEY_RE = re.compile(r"""^(["']?)on\1\s*:(.*)$""", re.I)
JOBS_KEY_RE = re.compile(r"""^(["']?)jobs\1\s*:(.*)$""", re.I)
YAML_KEY_RE = re.compile(r"""^(\s*)(["']?)([A-Za-z_][\w-]*)\2\s*:(.*)$""")
FORBIDDEN_EVENT_LINE_RE = re.compile(
    r"^\s*-?\s*(issue_comment|workflow_run|pull_request_target|repository_dispatch|discussion\w*|issues)\s*:?",
    re.I,
)


def strip_yaml_comments(text):
    """Drop unquoted `#` comments so trigger detection ignores notes."""
    out = []
    for line in text.splitlines():
        in_single = False
        in_double = False
        buf = []
        for char in line:
            if char == "'" and not in_double:
                in_single = not in_single
            elif char == '"' and not in_single:
                in_double = not in_double
            elif char == "#" and not in_single and not in_double:
                break
            buf.append(char)
        out.append("".join(buf).rstrip())
    return "\n".join(out)


def _unquote(token):
    token = token.strip()
    if len(token) >= 2 and token[0] == token[-1] and token[0] in "'\"":
        return token[1:-1]
    return token


def _indent(line):
    if not line.strip():
        return None
    return len(line) - len(line.lstrip(" "))


def _split_flow_sequence(rest):
    inner = rest.strip()
    if inner.startswith("["):
        inner = inner[1:]
    if inner.endswith("]"):
        inner = inner[:-1]
    items = []
    for part in inner.split(","):
        item = _unquote(part)
        if item:
            items.append(item)
    return items


def _flow_mapping_keys(rest):
    """Keys of a single-line `{key: value, key2: value2}` mapping."""
    keys = []
    depth = 0
    buf = []
    in_single = False
    in_double = False
    for char in rest:
        if char == "'" and not in_double:
            in_single = not in_single
            buf.append(char)
            continue
        if char == '"' and not in_single:
            in_double = not in_double
            buf.append(char)
            continue
        if in_single or in_double:
            buf.append(char)
            continue
        if char in "{[":
            depth += 1
            if depth == 1:
                buf = []
            else:
                buf.append(char)
            continue
        if char in "}]":
            if depth == 1 and char == "}":
                break
            depth -= 1
            buf.append(char)
            continue
        if char == ":" and depth == 1:
            key = _unquote("".join(buf))
            if key:
                keys.append(key)
            buf = []
            continue
        if char == "," and depth == 1:
            buf = []
            continue
        if depth == 1:
            buf.append(char)
    return keys


def _block_keys(lines, start_idx, parent_indent):
    """First-indent mapping keys under a block, with body slice indexes."""
    i = start_idx
    child_indent = None
    found = []
    while i < len(lines):
        ind = _indent(lines[i])
        if ind is None:
            i += 1
            continue
        if ind <= parent_indent:
            break
        if child_indent is None:
            child_indent = ind
        if ind == child_indent:
            match = YAML_KEY_RE.match(lines[i])
            if match:
                found.append((match.group(3), ind, i))
        i += 1
    stop = i
    result = []
    for n, (key, key_ind, key_idx) in enumerate(found):
        body_start = key_idx + 1
        body_end = found[n + 1][2] if n + 1 < len(found) else stop
        result.append((key, key_ind, body_start, body_end))
    return result


def collect_on_events(text):
    """Event names under the top-level on: / \"on\": key."""
    lines = text.splitlines()
    for i, line in enumerate(lines):
        match = ON_KEY_RE.match(line)
        if not match:
            continue
        rest = match.group(2).strip()
        if rest.startswith("["):
            return _split_flow_sequence(rest)
        if rest.startswith("{"):
            return _flow_mapping_keys(rest)
        if rest:
            return [_unquote(rest)]
        return [key for key, _, _, _ in _block_keys(lines, i + 1, 0)]
    return []


def collect_jobs(text):
    """Yield (job_id, job_indent, body_text) for each jobs: mapping key."""
    lines = text.splitlines()
    for i, line in enumerate(lines):
        match = JOBS_KEY_RE.match(line)
        if not match:
            continue
        rest = match.group(2).strip()
        if rest.startswith("{"):
            return [(key, 0, "") for key in _flow_mapping_keys(rest)]
        jobs = []
        for job_id, job_ind, body_start, body_end in _block_keys(lines, i + 1, 0):
            body = "\n".join(lines[body_start:body_end])
            jobs.append((job_id, job_ind, body))
        return jobs
    return []


def job_has_repo_guard(job_indent, body):
    """True when a job-level if: contains the repository equality guard."""
    prop_indent = None
    for line in body.splitlines():
        ind = _indent(line)
        if ind is None:
            continue
        if ind <= job_indent:
            continue
        if prop_indent is None:
            prop_indent = ind
        if ind != prop_indent:
            continue
        if re.match(r"^\s*if\s*:", line, re.I) and REPO_GUARD in line:
            return True
    return False


def collect_runs_on_labels(line):
    """Labels on a single runs-on: line (scalar or flow sequence)."""
    _, _, rest = line.partition(":")
    rest = rest.strip()
    if rest.startswith("["):
        return _split_flow_sequence(rest)
    if rest:
        return [_unquote(rest)]
    return []


def scan_workflow_text(text, rel="snippet.yml"):
    """Return hygiene failure strings for one workflow document."""
    failures = []
    for lineno, line in enumerate(text.splitlines(), 1):
        if SELF_HOSTED_RE.search(line):
            failures.append(f"{rel}:{lineno}: self-hosted runner: {line.strip()}")
    uncommented = strip_yaml_comments(text)
    for lineno, line in enumerate(uncommented.splitlines(), 1):
        if RUNS_ON_RE.search(line) and "${{" in line:
            failures.append(f"{rel}:{lineno}: runs-on uses an expression: {line.strip()}")
        elif RUNS_ON_RE.search(line):
            labels = collect_runs_on_labels(line)
            if not labels:
                failures.append(
                    f"{rel}:{lineno}: runs-on has no standard label: {line.strip()}"
                )
            for label in labels:
                if not STANDARD_LABEL_RE.match(label):
                    failures.append(
                        f"{rel}:{lineno}: nonstandard runner label {label!r}: {line.strip()}"
                    )
        if FORBIDDEN_EVENT_LINE_RE.search(line):
            failures.append(f"{rel}:{lineno}: forbidden event name: {line.strip()}")
    events = collect_on_events(uncommented)
    if not events:
        failures.append(f"{rel}: no top-level on: events found")
    for event in events:
        if event not in ALLOWED_EVENTS:
            failures.append(
                f"{rel}: disallowed on: event {event!r} "
                "(allowed: push, pull_request, workflow_dispatch)"
            )
    jobs = collect_jobs(uncommented)
    if not jobs:
        failures.append(f"{rel}: no jobs: keys found")
    for job_id, job_ind, body in jobs:
        if not job_has_repo_guard(job_ind, body):
            failures.append(
                f"{rel}: job {job_id!r} missing if: {REPO_GUARD}"
            )
    return failures


def workflow_files():
    files = sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml"))
    return files


_GUARDED_JOB = f"""jobs:
  x:
    if: {REPO_GUARD}
    runs-on: ubuntu-latest
"""


class WorkflowHygieneTests(unittest.TestCase):
    def test_standard_label_regex_examples(self):
        self.assertIsNotNone(STANDARD_LABEL_RE.search("ubuntu-latest"))
        self.assertIsNotNone(STANDARD_LABEL_RE.search("macos-latest"))
        self.assertIsNotNone(STANDARD_LABEL_RE.search("ubuntu-24.04"))
        self.assertIsNotNone(STANDARD_LABEL_RE.search("macos-14"))
        self.assertIsNone(STANDARD_LABEL_RE.search("ubuntu-latest-large"))
        self.assertIsNone(STANDARD_LABEL_RE.search("macos-15-intel"))
        self.assertIsNotNone(STANDARD_LABEL_RE.search("windows-2025"))
        self.assertIsNone(STANDARD_LABEL_RE.search("windows-2025-large"))
        self.assertIsNone(STANDARD_LABEL_RE.search("windows-latest"))
        self.assertIsNone(STANDARD_LABEL_RE.search("self-hosted"))
        self.assertIsNone(STANDARD_LABEL_RE.search("Linux"))

    def test_on_event_allowlist_positive(self):
        self.assertEqual(collect_on_events("on: push\n"), ["push"])
        self.assertEqual(
            collect_on_events("on: [push, workflow_dispatch]\n"),
            ["push", "workflow_dispatch"],
        )
        self.assertEqual(
            collect_on_events(
                "on:\n  push:\n    branches: [main]\n  pull_request:\n  workflow_dispatch:\n"
            ),
            ["push", "pull_request", "workflow_dispatch"],
        )
        self.assertEqual(
            collect_on_events('"on": [push, workflow_dispatch]\n'),
            ["push", "workflow_dispatch"],
        )
        self.assertEqual(
            scan_workflow_text("on: push\n" + _GUARDED_JOB),
            [],
        )
        self.assertEqual(
            scan_workflow_text('"on": [push, pull_request, workflow_dispatch]\n' + _GUARDED_JOB),
            [],
        )
        self.assertEqual(
            scan_workflow_text("on: [push, pull_request]\n" + _GUARDED_JOB),
            [],
        )

    def test_on_event_allowlist_negative(self):
        self.assertEqual(collect_on_events("on: pull_request_target\n"), ["pull_request_target"])
        failures = scan_workflow_text("on: pull_request_target\n" + _GUARDED_JOB)
        self.assertTrue(
            any("pull_request_target" in item for item in failures),
            failures,
        )
        failures = scan_workflow_text("on: [push, pull_request_target]\n" + _GUARDED_JOB)
        self.assertTrue(any("pull_request_target" in item for item in failures), failures)
        failures = scan_workflow_text('"on": [push, pull_request_target]\n' + _GUARDED_JOB)
        self.assertTrue(any("pull_request_target" in item for item in failures), failures)

    def test_forbidden_event_line_positive(self):
        self.assertIsNone(FORBIDDEN_EVENT_LINE_RE.search("on: push"))
        self.assertIsNone(FORBIDDEN_EVENT_LINE_RE.search("    name: cargo-deny"))
        self.assertIsNone(FORBIDDEN_EVENT_LINE_RE.search("  pull_request:"))
        self.assertEqual(
            [item for item in scan_workflow_text("on: push\n" + _GUARDED_JOB) if "forbidden event" in item],
            [],
        )

    def test_forbidden_event_line_negative(self):
        for snippet in (
            "  issue_comment:",
            "  workflow_run:",
            "  - pull_request_target",
            "  repository_dispatch:",
            "  discussion:",
            "  issues:",
        ):
            self.assertIsNotNone(
                FORBIDDEN_EVENT_LINE_RE.search(snippet),
                snippet,
            )
        failures = scan_workflow_text(
            "on:\n  issue_comment:\n" + _GUARDED_JOB
        )
        self.assertTrue(any("forbidden event" in item for item in failures), failures)

    def test_job_repo_guard_positive(self):
        text = "on: push\n" + _GUARDED_JOB
        self.assertEqual(scan_workflow_text(text), [])
        jobs = collect_jobs(_GUARDED_JOB)
        self.assertEqual(len(jobs), 1)
        self.assertTrue(job_has_repo_guard(jobs[0][1], jobs[0][2]))

    def test_job_repo_guard_negative(self):
        text = """on: push
jobs:
  x:
    runs-on: ubuntu-latest
"""
        failures = scan_workflow_text(text)
        self.assertTrue(
            any("job 'x' missing if:" in item for item in failures),
            failures,
        )
        wrong_owner = """on: push
jobs:
  x:
    if: github.repository == 'BamBam4275/herdr-multiverse'
    runs-on: ubuntu-latest
"""
        failures = scan_workflow_text(wrong_owner)
        self.assertTrue(
            any("job 'x' missing if:" in item for item in failures),
            failures,
        )

    def test_runs_on_expression_positive(self):
        line = "    runs-on: ubuntu-latest"
        self.assertTrue(RUNS_ON_RE.search(line))
        self.assertNotIn("${{", line)
        self.assertEqual(
            scan_workflow_text("on: push\n" + _GUARDED_JOB),
            [],
        )

    def test_runs_on_expression_negative(self):
        for line in (
            "    runs-on: ${{ matrix.os }}",
            "    runs-on: ${{ x || 'ubuntu-latest' }}",
        ):
            failures = scan_workflow_text(
                "on: push\njobs:\n  x:\n"
                f"    if: {REPO_GUARD}\n"
                f"{line}\n"
            )
            self.assertTrue(
                any("runs-on uses an expression" in item for item in failures),
                (line, failures),
            )

    def test_self_hosted_and_paid_labels_are_rejected(self):
        for line in (
            "    runs-on: [self-hosted, Linux, X64]",
            "    runs-on: [self-hosted, macOS, ARM64, mac]",
            "    runs-on: ubuntu-latest-large",
            "    runs-on: macos-15-intel",
            "    runs-on: windows-latest",
        ):
            failures = scan_workflow_text(
                "on: push\njobs:\n  x:\n"
                f"    if: {REPO_GUARD}\n"
                f"{line}\n"
            )
            self.assertTrue(failures, (line, failures))

    def test_versioned_free_labels_are_accepted(self):
        for label in ("ubuntu-24.04", "macos-14", "windows-2025"):
            text = (
                "on: push\njobs:\n  x:\n"
                f"    if: {REPO_GUARD}\n"
                f"    runs-on: {label}\n"
            )
            self.assertEqual(scan_workflow_text(text), [], label)

    def test_dependabot_weekly_grouped_updates(self):
        self.assertTrue(DEPENDABOT.is_file(), f"missing {DEPENDABOT}")
        self.assertFalse(DEPENDABOT.with_suffix(".yaml").exists(), "duplicate Dependabot config")
        text = strip_yaml_comments(DEPENDABOT.read_text())
        header, *updates = re.split(r"(?m)^  - package-ecosystem: ", text)
        self.assertEqual(header.strip(), "version: 2\nupdates:")
        self.assertEqual(len(updates), 3)
        locations = []
        for update in updates:
            ecosystem = _unquote(update.splitlines()[0])
            with self.subTest(ecosystem=ecosystem, update=update):
                directory = re.search(r"(?m)^    directory: (.+)$", update)
                self.assertIsNotNone(directory, "missing update directory")
                directory = _unquote(directory.group(1))
                locations.append((ecosystem, directory))
                schedule = re.search(r"(?m)^    schedule:\n      interval: (.+)$", update)
                self.assertIsNotNone(schedule, "missing schedule interval")
                self.assertEqual(_unquote(schedule.group(1)), "weekly")
                self.assertRegex(update, r"(?m)^    open-pull-requests-limit: 5$")
                group = re.search(
                    r"(?m)^    groups:\n      [A-Za-z][\w-]*:\n"
                    r"        patterns: (\[[^\n]+\])\n"
                    r"        update-types: (\[[^\n]+\])$",
                    update,
                )
                self.assertIsNotNone(group, "missing minor/patch group")
                self.assertEqual(_split_flow_sequence(group.group(1)), ["*"])
                self.assertCountEqual(_split_flow_sequence(group.group(2)), ["minor", "patch"])
                if ecosystem == "cargo":
                    manifest_dir = REPO / directory.lstrip("/")
                    self.assertTrue((manifest_dir / "Cargo.toml").is_file())
                    self.assertTrue((manifest_dir / "Cargo.lock").is_file())
        self.assertCountEqual(locations, [
            ("cargo", "/"),
            ("cargo", "/conformance/history/runner"),
            ("github-actions", "/"),
        ])

    def test_ci_cancels_only_superseded_pull_request_runs(self):
        for name in ("ci.yml", "conformance.yml"):
            with self.subTest(workflow=name):
                text = strip_yaml_comments((WORKFLOWS / name).read_text())
                self.assertRegex(
                    text,
                    r"(?m)^concurrency:\n"
                    r"  group: .+-\$\{\{ github\.event_name == 'pull_request' "
                    r"&& github\.ref \|\| github\.run_id \}\}\n"
                    r"  cancel-in-progress: true$",
                )

    def test_deny_job_downloads_a_pinned_binary_and_covers_every_lockfile(self):
        text = strip_yaml_comments((WORKFLOWS / "ci.yml").read_text())
        job = re.search(r"(?ms)^  deny:\n(.*?)(?=^  \S)", text).group(1)
        self.assertNotIn("cargo install", job)
        self.assertRegex(job, r"(?m)^ +DENY_LINUX_X64_SHA256: [0-9a-f]{64}$")
        self.assertIn("sha256sum -c -", job)
        self.assertRegex(job, r"(?m)^      - run: cargo deny check$")
        nested = sorted(
            str(path.parent.relative_to(REPO))
            for top in ("conformance", "crates", "scripts")
            for path in (REPO / top).rglob("Cargo.lock")
            if "target" not in path.relative_to(REPO).parts
        )
        loop = re.search(r"(?m)^ +for crate in (.+); do$", job)
        self.assertIsNotNone(loop, "missing nested lockfile loop")
        self.assertEqual(sorted(loop.group(1).split()), nested)
        # --config is a global option: cargo-deny rejects it after `check`.
        self.assertIn(
            'cargo deny --manifest-path "$crate/Cargo.toml" --config deny.toml '
            "check advisories licenses",
            job,
        )
        for crate in nested:
            self.assertRegex((REPO / crate / "Cargo.toml").read_text(), r"(?m)^license = ")

    def test_ci_has_no_private_names_job(self):
        """CI has no deny list, so a private-names job there can only pass.
        The checklist must not list one either."""
        for path in workflow_files():
            with self.subTest(workflow=path.name):
                text = strip_yaml_comments(path.read_text())
                self.assertNotIn("private-names", [job_id for job_id, _, _ in collect_jobs(text)])
                self.assertNotIn("check-private-names.sh", text)
        section = CHECKLIST.read_text().split("## 3. CI and release workflows", 1)[1]
        self.assertNotIn("private-names", section.split("\n## 4.", 1)[0])

    def test_workflows_directory_has_yaml(self):
        self.assertTrue(WORKFLOWS.is_dir(), f"missing {WORKFLOWS}")
        self.assertGreater(len(workflow_files()), 0, "no workflow files found")

    def test_checklist_describes_pinned_deny_download(self):
        text = strip_yaml_comments((WORKFLOWS / "ci.yml").read_text())
        job = re.search(r"(?ms)^  deny:\n(.*?)(?=^  \S)", text).group(1)
        version = re.search(r'(?m)^ +DENY_VERSION: "([^"]+)"$', job).group(1)
        section = CHECKLIST.read_text().split("## 3. CI and release workflows", 1)[1]
        deny = " ".join(section.split("`deny` (", 1)[1].split("`secrets`", 1)[0].split())
        self.assertIn(f"exactly `cargo-deny {version}`; otherwise", deny)
        self.assertNotIn("cargo install", deny)
        for detail in (
            "`x86_64-unknown-linux-musl` prebuilt release tarball",
            "SHA-256",
            "`sha256sum -c -`",
            "`$RUNNER_TEMP`",
            "`$GITHUB_PATH`",
            "`cargo deny check`",
            "Update `DENY_VERSION` and `DENY_LINUX_X64_SHA256` together",
        ):
            with self.subTest(detail=detail):
                self.assertIn(detail, deny)

    def test_checklist_names_ci_push_triggers(self):
        """The checklist must not promise CI on tags that ci.yml and
        conformance.yml do not run on: a releaser would trust it."""
        for name in ("ci.yml", "conformance.yml"):
            text = strip_yaml_comments((WORKFLOWS / name).read_text())
            push = re.search(r"(?m)^  push:\n((?:    .*\n)+)", text)
            self.assertIsNotNone(push, name)
            self.assertEqual(push.group(1), "    branches: [main]\n", name)
        section = CHECKLIST.read_text().split("## 3. CI and release workflows", 1)[1]
        triggers = " ".join(section.split("There is no", 1)[0].split())
        self.assertIn("on push to `main` and on pull requests (plus `workflow_dispatch`)", triggers)
        self.assertIn("A `v*` tag starts only `release.yml`", triggers)

    def test_no_self_hosted_disallowed_triggers_or_nonstandard_runners(self):
        failures = []
        for path in workflow_files():
            rel = path.relative_to(REPO)
            failures.extend(scan_workflow_text(path.read_text(), rel=str(rel)))
        self.assertEqual(failures, [], "\n".join(failures))

    def test_every_runs_on_is_standard_hosted_label(self):
        failures = []
        for path in workflow_files():
            rel = path.relative_to(REPO)
            for lineno, line in enumerate(path.read_text().splitlines(), 1):
                if not RUNS_ON_RE.search(line):
                    continue
                if "${{" in line:
                    failures.append(
                        f"{rel}:{lineno}: runs-on uses an expression: {line.strip()}"
                    )
                    continue
                labels = collect_runs_on_labels(line)
                if not labels or any(not STANDARD_LABEL_RE.match(label) for label in labels):
                    failures.append(
                        f"{rel}:{lineno}: runs-on is not a standard hosted label: {line.strip()}"
                    )
        self.assertEqual(failures, [], "\n".join(failures))

    def test_no_self_hosted_anywhere_in_workflows(self):
        failures = []
        for path in workflow_files():
            rel = path.relative_to(REPO)
            for lineno, line in enumerate(path.read_text().splitlines(), 1):
                if SELF_HOSTED_RE.search(line):
                    failures.append(f"{rel}:{lineno}: {line.strip()}")
        self.assertEqual(failures, [], "\n".join(failures))

    def test_release_is_gated_on_main_ci_and_conformance(self):
        text = strip_yaml_comments((WORKFLOWS / "release.yml").read_text())
        jobs = {job_id: body for job_id, _, body in collect_jobs(text)}
        gate = jobs["verify-version"]
        self.assertRegex(gate, r"(?m)^    permissions:\n      actions: read\n      contents: read$")
        # A shallow clone has no origin/main to compare the tag with.
        self.assertRegex(gate, r"(?m)^          fetch-depth: 0$")
        self.assertIn(
            "        env:\n"
            "          GH_TOKEN: ${{ github.token }}\n"
            "        run: scripts/ci/verify-release-commit.sh "
            "\"$(git rev-parse 'HEAD^{commit}')\"\n",
            gate,
        )
        self.assertNotIn("continue-on-error", text)
        # Nothing may start, directly or through its needs, without the gate.
        # Only the rerun hook runs after a failure (always()).
        for job_id, body in jobs.items():
            if job_id in ("verify-version", "runnerless-rerun"):
                continue
            with self.subTest(job=job_id):
                needs = re.search(r"(?m)^    needs: (.+)$", body)
                self.assertIsNotNone(needs, "job does not wait for the gate")
                upstream = _split_flow_sequence(needs.group(1))
                self.assertTrue({"verify-version", "build-linux"} & set(upstream), upstream)
                self.assertNotRegex(body, r"(?m)^    if: .*(always|failure|cancelled)\(\)")

    def test_release_gate_reports_its_own_timeout(self):
        """The job must outlive the script's polling, or GitHub cancels it
        without the message naming what was missing."""
        script = RELEASE_GATE.read_text()
        seconds, limit = (
            int(re.search(rf"\$\{{{name}:-(\d+)\}}", script).group(1))
            for name in ("MV_RELEASE_POLL_SECONDS", "MV_RELEASE_POLL_LIMIT")
        )
        text = strip_yaml_comments((WORKFLOWS / "release.yml").read_text())
        gate = {job_id: body for job_id, _, body in collect_jobs(text)}["verify-version"]
        timeout = int(re.search(r"(?m)^    timeout-minutes: (\d+)$", gate).group(1))
        self.assertGreaterEqual(timeout, seconds * limit / 60 + 10)

    def test_linux_release_builds_in_the_pinned_older_image(self):
        text = strip_yaml_comments((WORKFLOWS / "release.yml").read_text())
        jobs = {job_id: body for job_id, _, body in collect_jobs(text)}
        build = jobs["build-linux"]
        self.assertRegex(build, LINUX_IMAGE_RE)
        self.assertRegex(build, r"(?m)^    runs-on: ubuntu-latest$")
        for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"):
            self.assertRegex(build, rf"(?m)^          - {target}$")
        # The bare image has no sudo, and checkout needs the tools first.
        self.assertNotIn("sudo", build)
        self.assertLess(build.index("apt-get update"), build.index("actions/checkout@"))
        # Any other job that built a Linux target would escape the image.
        for job_id, body in jobs.items():
            if job_id != "build-linux":
                self.assertNotIn("unknown-linux-gnu", body, job_id)

    def test_the_windows_preview_stays_out_of_the_release(self):
        """Nobody has tried it on a real PC yet, so a release must neither wait
        for it nor publish or attest it."""
        target = "x86_64-pc-windows-msvc"
        text = strip_yaml_comments((WORKFLOWS / "release.yml").read_text())
        jobs = {job_id: body for job_id, _, body in collect_jobs(text)}
        needs = {
            job_id: _split_flow_sequence(match.group(1))
            for job_id, body in jobs.items()
            if (match := re.search(r"(?m)^    needs: (.+)$", body))
        }
        # Only the rerun hook waits for it, and that one waits for every job.
        waiting = [job_id for job_id, upstream in needs.items() if "build-windows" in upstream]
        self.assertEqual(waiting, ["runnerless-rerun"])
        self.assertCountEqual(needs["runnerless-rerun"], set(jobs) - {"runnerless-rerun"})

        preview = jobs["build-windows"]
        self.assertEqual(needs["build-windows"], ["verify-version"])
        self.assertRegex(preview, r"(?m)^    runs-on: windows-2025$")
        self.assertRegex(preview, rf"(?m)^          name: preview-{target}$")
        self.assertRegex(preview, r"(?m)^          retention-days: 14$")
        self.assertNotIn("permissions:", preview)
        self.assertNotIn("GH_TOKEN", preview)
        for job_id in ("provenance", "release"):
            self.assertRegex(jobs[job_id], r"(?m)^          pattern: release-\*$")
        for job_id, body in jobs.items():
            if job_id != "build-windows":
                self.assertNotIn("windows", body.replace("build-windows", ""), job_id)
        # Every other job that builds uses the same toolchain.
        toolchains = re.findall(r'(?m)^          toolchain: "(.+)"$', text)
        self.assertEqual((len(toolchains), len(set(toolchains))), (3, 1), toolchains)

    def test_actions_are_pinned_by_commit(self):
        for path in workflow_files():
            for line in path.read_text().splitlines():
                if re.match(r"\s*(- )?uses:", line):
                    with self.subTest(workflow=path.name, line=line.strip()):
                        self.assertRegex(line, r"uses: [\w./-]+@[0-9a-f]{40} # \S")

    def test_minimum_glibc_is_documented(self):
        for path in (INSTALL_DOC, CHECKLIST):
            with self.subTest(path=path.name):
                self.assertIn(f"glibc {LINUX_MIN_GLIBC}", " ".join(path.read_text().split()))


FAKE_GH = r"""#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_DIR/calls.log"
[ "$1" = api ] || { echo "fake gh: unexpected $*" >&2; exit 9; }
name=${2#*/actions/workflows/}
name=${name%%/*}
n=$(($(cat "$FAKE_GH_DIR/$name.count" 2>/dev/null || echo 0) + 1))
echo "$n" > "$FAKE_GH_DIR/$name.count"
[ -f "$FAKE_GH_DIR/$name.$n" ] || n=last
cat "$FAKE_GH_DIR/$name.$n"
"""


@unittest.skipUnless(shutil.which("jq") and shutil.which("git"), "needs jq and git")
class ReleaseGateTests(unittest.TestCase):
    """verify-release-commit.sh against canned run lists."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="release-gate-test-"))
        self.addCleanup(shutil.rmtree, self.tmp)
        bindir = self.tmp / "bin"
        bindir.mkdir()
        gh = bindir / "gh"
        gh.write_text(FAKE_GH)
        gh.chmod(0o755)
        self.fake = self.tmp / "fake"
        self.fake.mkdir()
        self.clone = self.tmp / "clone"
        self.clone.mkdir()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(
            PATH=f"{bindir}{os.pathsep}{os.environ['PATH']}",
            FAKE_GH_DIR=str(self.fake),
            GITHUB_REPOSITORY="owner/repo",
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_NOSYSTEM="1",
            GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
            GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid",
            MV_RELEASE_POLL_SECONDS="0",
            MV_RELEASE_POLL_LIMIT="4",
            MV_RELEASE_MISSING_POLLS="2",
        )
        self.git("init", "-q")
        tree = self.git("mktree")
        self.sha = self.git("commit-tree", tree, "-m", "release")
        tip = self.git("commit-tree", tree, "-p", self.sha, "-m", "later")
        self.stray = self.git("commit-tree", tree, "-p", self.sha, "-m", "stray")
        self.git("update-ref", "refs/remotes/origin/main", tip)
        self.serve("ci.yml", self.run_entry())
        self.serve("conformance.yml", self.run_entry())

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.clone, env=self.env, input="",
                              capture_output=True, text=True, check=True, timeout=30).stdout.strip()

    def run_entry(self, conclusion="success", status="completed", event="push", run_id=7, sha=None):
        return {"id": run_id, "head_sha": sha or self.sha, "event": event, "status": status,
                "conclusion": conclusion, "html_url": f"https://example.invalid/runs/{run_id}"}

    def serve(self, workflow, *runs, poll="last"):
        (self.fake / f"{workflow}.{poll}").write_text(json.dumps({"workflow_runs": runs}))

    def gate(self, commit=None):
        return subprocess.run(["sh", str(RELEASE_GATE), self.sha if commit is None else commit],
                              cwd=self.clone, env=self.env, capture_output=True, text=True, check=False, stdin=subprocess.DEVNULL, timeout=30)

    def calls(self):
        log = self.fake / "calls.log"
        return log.read_text().splitlines() if log.exists() else []

    def assert_blocked(self, proc, *needles):
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        for needle in ("::error::release blocked: ", *needles):
            self.assertIn(needle, proc.stdout)

    def assert_passed(self, proc):
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn(f"CI and conformance passed for {self.sha}", proc.stdout)

    def test_green_commit_on_main_passes(self):
        self.assert_passed(self.gate())
        self.assertEqual(self.calls(), [
            f"api repos/owner/repo/actions/workflows/{name}/runs?head_sha={self.sha}&per_page=100"
            for name in ("ci.yml", "conformance.yml")
        ])

    def test_commit_off_main_blocks_without_polling(self):
        self.assert_blocked(self.gate(self.stray), f"{self.stray} is not on main")
        self.assertEqual(self.calls(), [])

    def test_unfinished_run_is_polled_until_green(self):
        self.serve("ci.yml", self.run_entry(None, "queued"), poll=1)
        self.serve("ci.yml", self.run_entry(None, "in_progress"), poll=2)
        proc = self.gate()
        self.assert_passed(proc)
        self.assertIn("poll 3/4: ci.yml: success", proc.stdout)

    def test_red_run_of_either_workflow_blocks_at_once(self):
        for workflow in ("ci.yml", "conformance.yml"):
            for conclusion in ("failure", "cancelled", "timed_out", "skipped"):
                with self.subTest(workflow=workflow, conclusion=conclusion):
                    self.serve(workflow, self.run_entry(conclusion))
                    proc = self.gate()
                    self.assert_blocked(proc, f"{workflow} did not pass for {self.sha}: {conclusion} https://")
                    self.assertNotIn("poll 2/", proc.stdout)
            self.serve(workflow, self.run_entry())

    def test_missing_run_blocks_after_the_grace_polls(self):
        self.serve("conformance.yml")
        proc = self.gate()
        self.assert_blocked(proc, f"conformance.yml has no push or workflow_dispatch run for {self.sha}")
        self.assertIn("poll 2/4", proc.stdout)
        self.assertNotIn("poll 3/4", proc.stdout)

    def test_run_that_appears_late_passes(self):
        self.serve("ci.yml", poll=1)
        self.assert_passed(self.gate())

    def test_pull_request_and_other_commit_runs_do_not_count(self):
        for entry in (self.run_entry(event="pull_request"), self.run_entry(sha=self.stray)):
            with self.subTest(entry=entry):
                self.serve("ci.yml", entry)
                self.assert_blocked(self.gate(), "ci.yml has no push or workflow_dispatch run")

    def test_newest_run_decides(self):
        old_red = self.run_entry("failure", run_id=7)
        new_green = self.run_entry(event="workflow_dispatch", run_id=8)
        self.serve("ci.yml", old_red, new_green)
        self.assert_passed(self.gate())
        self.serve("ci.yml", self.run_entry(run_id=7), self.run_entry("failure", run_id=8))
        self.assert_blocked(self.gate(), "ci.yml did not pass", "/runs/8")

    def test_time_limit_blocks_and_names_what_is_unfinished(self):
        self.serve("ci.yml", self.run_entry(None, "in_progress"))
        proc = self.gate()
        self.assert_blocked(proc, "timed out after 4 polls", "ci.yml (pending in_progress https://")
        self.assertNotIn("poll 5/", proc.stdout)

    def test_api_errors_are_retried_then_block(self):
        (self.fake / "ci.yml.1").write_text("not json")
        self.assert_passed(self.gate())
        (self.fake / "ci.yml.last").unlink()
        self.assert_blocked(self.gate(), "timed out after 4 polls", "ci.yml (error)")

    def test_bad_arguments_and_missing_main_exit_2(self):
        for commit in ("", "v1.2.3", self.sha[:12], self.sha.upper() + "G"):
            with self.subTest(commit=commit):
                self.assertEqual(self.gate(commit).returncode, 2)
        self.git("update-ref", "-d", "refs/remotes/origin/main")
        proc = self.gate()
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertIn("cannot compare", proc.stderr)
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    unittest.main()
