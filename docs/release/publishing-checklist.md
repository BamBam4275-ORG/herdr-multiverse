# Publishing checklist

Releases push this repository's own `main` directly to GitHub. The one-time
squash cutover completed on 2026-12-19; all later pushes must descend from
the cutover root (`git config multiverse.cutoverRoot`). The separate public
checkout and export flow are retired. Sections 4 and 5 describe hook setup
and the current release steps. Historical gotchas and GitHub settings
observations below are retained as context; recheck settings before relying
on them.

## 1. Repo hygiene and required files

- **Dual license**: `LICENSE-MIT` and `LICENSE-APACHE` at the repo root;
  `CONTRIBUTING.md`'s "License" section states contributions are dual
  licensed under both, matching Rust-ecosystem convention.
- **`README.md`**: badges (CI, release, license, MSRV), a "Status" line
  stating the currently released version, and a "Features"/architecture
  summary. The Status line is hand-edited on every release (see section 5).
- **`CONTRIBUTING.md`**: dev setup, the exact required-checks command list
  (kept identical to `AGENTS.md`'s own list), MSRV policy, commit/PR
  conventions (Conventional Commits), and a pointer to the PR template and
  `SECURITY.md`.
- **`SECURITY.md`**: a supported-versions table (pre-1.0 here: only the
  latest tagged release), GitHub private vulnerability reporting
  instructions, response-time targets, and an explicit in/out of scope
  list (what the binary covers vs. upstream tools it launches).
- **`CODE_OF_CONDUCT.md`**: Contributor Covenant, unmodified boilerplate.
- **`SUPPORT.md`**: where to ask questions, how to file a bug, and a
  pointer back to `SECURITY.md` for vulnerabilities instead of a public
  issue.
- **`CHANGELOG.md`**: Keep a Changelog format with an `[Unreleased]`
  section at the top, one `## [X.Y.Z] - date` section per release, and a
  link-reference block at the bottom (`[Unreleased]: .../compare/main...HEAD`,
  `[0.1.N]: .../releases/tag/v0.1.N`, one per released version).
- **`.github/CODEOWNERS`**: a single default-owner rule (`* @<owner>`) —
  the only reviewer-routing mechanism checked into the repo itself (branch
  protection is what gives it teeth; see section 6).
- **`.github/pull_request_template.md`**: a required-checks checklist
  matching the command list in `CONTRIBUTING.md`, a CHANGELOG-entry
  checkbox, a docs-update checkbox, and a "Security / permission review"
  checklist specific to this project (plugin manifest, role read/write/exec
  scope, release build hooks).
- **`.github/ISSUE_TEMPLATE/{bug_report.yml,feature_request.yml,config.yml}`**.
- **Dependabot**: `.github/dependabot.yml` enables weekly Cargo updates
  for `/` and `/conformance/history/runner`, plus GitHub Actions updates
  for `/`. Each entry groups minor and patch updates and allows at most
  five open update PRs.
- **`rust-toolchain.toml`**: pins the exact channel and components
  (`rustfmt`, `clippy`) every CI job and every contributor build against.
  Dependabot does not update this toolchain pin; maintainers update it.
- **`deny.toml`**: `cargo-deny` configuration — `[advisories]`,
  `[licenses]` (an explicit allow-list plus a `confidence-threshold`),
  `[bans]`, and `[sources]` (`unknown-registry`/`unknown-git` both
  `"deny"`). `[graph].targets` is scoped to exactly the four platforms the
  release workflow actually ships (see section 7, commit `0b55cfe`) so the
  dependency graph isn't flagged for platforms nobody builds.
- **`AGENTS.md`** (or the project's equivalent contributor/agent-facing
  conventions file): the authoritative required-checks list and
  commit/scope conventions that every other doc above points back to.

## 2. Private names, secrets, and history

- **History**: `scripts/github-direct/pre-push` refuses any pushed commit
  that is not a descendant of the cutover root. GitHub `main` and this
  repository's `main` now share that history. Preserve it on every later
  push; no fresh export or source-only tag is part of a release.
- **Secrets**: the hook requires gitleaks and runs it with `--redact` over
  the pushed range, using `.gitleaks.toml` when present. For a new ref or
  a remote tip unavailable locally, it scans the cutover root and its
  descendants through the pushed commit. Missing gitleaks or findings
  refuse the push. CI's `secrets` job also scans Git history using the
  version pinned in `scripts/release/gitleaks-version.sh`.
- **Project gate**: the hook runs `multiverse.prePushGate` when configured,
  with `MV_PUSH_SHA` and `MV_PUSH_REF` set, from a temporary archive of the
  pushed tree. A failing command refuses the push. The Nexus uses a local
  private-names gate over the tree and commit messages, configured outside
  the repository. Keep the gate command and private deny list external.
  The direct-push hook does not infer a private-names list or run the old
  hook's `MV_REQUIRE_GATE` receipt checks automatically.
- **Existing name checks**: `scripts/check-private-names.sh` accepts an
  external `MV_PRIVATE_NAMES` list. When the variable is set but the file is
  missing or has no entries, it exits 2, and `scripts/hooks/pre-push`
  refuses the push. It skips with a notice only when the variable is unset.
  CI has no private-names job, because it has no copy of the list. The
  signed local gate (`scripts/ci/gate.sh`) refuses in all three cases,
  after falling back to the operator's configured default. It is separate
  from the optional direct-push gate command.

## 3. CI and release workflows

CI runs on standard GitHub-hosted runners (`ubuntu-latest` for Linux jobs,
`macos-latest` for darwin jobs) on push to `main` and on pull requests
(plus `workflow_dispatch`). A `v*` tag starts only `release.yml`, which
builds nothing until CI and conformance have passed for the tagged commit
and that commit is on `main`. There is no `pull_request_target` trigger. Every job has
`if: github.repository == 'BamBam4275-ORG/herdr-multiverse'` so scheduled and
release jobs do not run on forks. Linux jobs use `runs-on: ubuntu-latest`;
darwin jobs use `runs-on: macos-latest`. Jobs set `CARGO_BUILD_JOBS: 4`,
check out with `persist-credentials: false` when they do not push, and
finish with an `if: always()` clean of workspace `multiverse-*.tar.gz`
archives. `ci.yml` and `conformance.yml` use `Swatinem/rust-cache` (free
Actions cache on a public repository). Release jobs use the runner's
default `CARGO_HOME`. GitHub Actions are pinned to full commit SHAs with a
version comment (e.g. `actions/checkout@<sha> # v7.0.1`), not floating
tags.

- **`.github/workflows/ci.yml`** (push to `main`, pull requests,
  `workflow_dispatch`): `fmt`, `clippy`, `rustdoc` (`RUSTDOCFLAGS="-D
  warnings" cargo doc --workspace --all-features --no-deps --locked`),
  `test` (`cargo test --workspace --all-features --locked --no-fail-fast`),
  `release-build` (`scripts/build.sh`, then with
  `MV_TEST_PLUGIN_REQUIRE_CLI=1` and `MULTIVERSE_TEST_BIN` pointing at the
  built binary `python3 -B scripts/test_plugin.py`),
  `msrv` (`RUSTUP_TOOLCHAIN` pinned to the `rust-version` in `Cargo.toml`),
  `deny` (use PATH `cargo-deny` only when `cargo deny --version` prints
  exactly `cargo-deny 0.20.2`; otherwise download the
  `x86_64-unknown-linux-musl` prebuilt release tarball from GitHub,
  verify its SHA-256 against `DENY_LINUX_X64_SHA256` with
  `sha256sum -c -`, extract under `$RUNNER_TEMP`, and add the extracted
  directory to PATH through `$GITHUB_PATH`, then `cargo deny check`.
  Update `DENY_VERSION` and `DENY_LINUX_X64_SHA256` together when bumping
  the version in `ci.yml`),
  and `secrets` (gitleaks release pinned in
  `scripts/release/gitleaks-version.sh`, verified against both the pinned
  SHA-256 and the release's own checksums file, then
  `gitleaks git --redact --config .gitleaks.toml`) all run on
  `ubuntu-latest`. One darwin job on `macos-latest` runs `cargo test
  --workspace --locked --all-features --no-fail-fast` for the eight-crate
  workspace, including the private-file and lock tests in `mv-core`.
  `mv-win` sits at the base below `mv-core`; its implementation compiles only
  on Windows, and it is empty elsewhere. It is the only crate allowed to
  contain `unsafe` code.
  The `test` job runs `scripts/ci/source_refs.py` to reject numbered source
  references in docs. Use file paths and symbol names instead.
  The `test` and `darwin` jobs also check `tests/platform-gated.txt` with
  `python3 -B scripts/ci/platform_gated_tests.py --check --platform linux`
  and `--platform macos`, respectively, and summarize tests excluded on
  each OS. After deliberately adding, removing, renaming, moving, or
  changing the platform gate of a test, run
  `python3 -B scripts/ci/platform_gated_tests.py --update` and review the
  inventory diff. CI fails on inventory drift; these source exclusions
  do not count runtime skips. See the [conformance testing notes](../architecture.md#conformance-testing)
  for the inventory's limits.
  The separate `release-scale-budgets` job on `ubuntu-latest` runs
  `MV_STATE_SCALE=1 MV_REQUIRE_SCALE_BUDGETS=1 cargo test --release --locked -p mv-state --test scale_history release_scale_budgets -- --nocapture`.
  Required mode fails if the scale flag is missing; ordinary tests skip
  the large workloads by default. See [State history scale budgets](../architecture.md#state-history-scale-budgets)
  for local execution through the heavy-job queue and timing limits.
  A separate **real macOS releases** job (`release-tests`) runs
  `python3 -B scripts/tests/test_release.py` with Rust 1.99.1 and both
  Apple targets installed. It builds real archives, checks installation
  bytes for each target, and exercises the source-build fallback. Its
  summary lists target coverage, optional Linux omissions, and all test
  skips; skipped tests fail the job. The Nexus may run it locally on a Mac
  before a release using the [isolated verification instructions](../install.md#verification-and-troubleshooting).
- **`.github/workflows/conformance.yml`**: `ubuntu-latest`.
  `python3 -B -m unittest discover -s conformance -p 'test_*.py'`
  verifies the conformance harness can itself detect a failure, then
  `python3 -B conformance/run_all.py --impl rust` builds the CLI and
  replays every recorded scenario against it.
- **`.github/workflows/release.yml`** (push of `v*` tags,
  `workflow_dispatch`): `verify-version` runs only when the ref is a `v*`
  tag (`startsWith(github.ref, 'refs/tags/v')` combined with the
  repository guard), so a `workflow_dispatch` from a branch cannot
  publish. It cross-checks `${GITHUB_REF_NAME#v}` against both
  `Cargo.toml`'s workspace version and `herdr-plugin.toml`'s version
  field and fails the run if any of the three disagree (`ubuntu-latest`).
  It then runs `scripts/ci/verify-release-commit.sh <commit>` (`actions:
  read`, full-history checkout), which blocks the release unless the tagged
  commit is on `main` and the newest `ci.yml` run and the newest
  `conformance.yml` run for that exact commit both succeeded. Only `push`
  and `workflow_dispatch` runs count; a pull request run tests a merge
  commit. Unfinished runs are polled every 30 seconds for up to 45 minutes.
  A red run blocks at once, a run that has not appeared after about 5
  minutes blocks, and so does the time limit. Each case ends with a
  `release blocked:` error naming the workflow. See
  [when the release is blocked](#when-the-release-is-blocked).
  `build-linux` cross-compiles `x86_64-unknown-linux-gnu` and
  `aarch64-unknown-linux-gnu` via `scripts/build.sh <target>` on
  `ubuntu-latest`, inside a `container:` of `ubuntu:20.04` pinned by
  digest, so the binaries need only glibc 2.31. The job installs its build
  tools with `apt-get`, and the aarch64 leg adds `gcc-aarch64-linux-gnu`.
  Dependabot does not update this image pin. A newer image raises the
  minimum glibc, so change it together with
  [Supported platforms](../install.md#supported-platforms) and
  `scripts/ci/test_workflows.py`. `build-darwin`
  cross-compiles `aarch64-apple-darwin` and `x86_64-apple-darwin` on
  `macos-latest` (`rustup target add` via dtolnay/rust-toolchain). Each
  leg packages a `.tar.gz` plus a `.sha256`. `build-windows` builds
  `x86_64-pc-windows-msvc`, packs both programs with
  `scripts/release/package.sh --windows-zip`, tries them from the zip in an
  empty home, and keeps the zip for 14 days as the artifact
  `preview-x86_64-pc-windows-msvc`. It is not a release asset and has no
  attestation; `provenance` and `release` do not wait for it, so the run can be
  red although the release is published: look at **publish release**. It becomes
  an asset only after a trial on a real PC. `provenance` and `release`
  (`gh release create`) run on `ubuntu-latest`. `actions/upload-artifact`,
  `actions/download-artifact`, `actions/attest-build-provenance`, and
  `gh release create` remain part of the release flow. CI, conformance,
  and release run on GitHub-hosted runners. A `concurrency` group keyed
  on the tag ref, with `cancel-in-progress: false`, prevents a re-pushed
  tag from racing a release already in flight.
- **Runnerless-job reruns** (`.github/workflows/rerun-runnerless.yml`,
  `workflow_dispatch` only): GitHub cancels a hosted job that waits about
  15 minutes without a runner. This has been seen on `macos-latest`, and
  `timeout-minutes` does not apply because the job never started. CI,
  Release, and conformance each end with a `runnerless-rerun` job (`ubuntu-latest`,
  `actions: write`, `contents: read`) that `needs` every other job in its
  workflow. Its `if:` is `always()` plus the safety guards below and nothing
  else, so it runs after every run of those workflows, costing about 10 s of
  `ubuntu-latest` time each. It checks out the run's commit and runs
  `scripts/ci/rerun-runnerless.sh should-request`, which reads the needed
  jobs' results from `NEEDS_JSON` (`${{ toJSON(needs) }}`, passed through
  env, never interpolated into the script) and prints each one. When every
  result is `success` or `skipped` it logs "nothing to do"; otherwise it runs
  `gh workflow run rerun-runnerless.yml --ref main -f run_id=<run>`. The
  decision lives in the script because the earlier expression form
  (`contains(needs.*.result, 'failure') || contains(needs.*.result,
  'cancelled')` in `if:`) did not fire: on CI run 50883045580 (push to
  `main` at `cafafff`), `release-tests` was cancelled after 15 minutes with
  no runner and no steps, every other job succeeded, and the hook was
  skipped with no `rerun-runnerless.yml` run created. It is skipped, not
  failed, for fork pull requests and for Dependabot (`github.actor` or the
  pull request's author is `dependabot[bot]`), because GitHub gives both a
  read-only token. Those runs get no automatic rerun; a human reruns a
  runnerless cancel on them. The dispatched job runs only when dispatched on
  `main` (`github.ref == 'refs/heads/main'`); a manual dispatch at any other
  ref skips it. It checks out that main commit (`github.sha`) and runs
  `scripts/ci/rerun-runnerless.sh rerun <run>` from it. GitHub reads the
  workflow file itself from the dispatched ref, so this guard stops branches
  that carry it; it is not a boundary against someone with write access
  who edits the workflow on their own branch. The script waits for the
  run to complete and acts only on CI, Release, and conformance runs.
  It leaves a run alone if a newer run of the same workflow exists for its
  branch and event, because rerunning it would cancel that newer run through
  the concurrency group. It calls the rerun-failed-jobs API only when the run
  is on attempt 1 or 2 and every failed or cancelled job has an empty
  `runner_name`, no steps, and at least 14 minutes between start and
  completion. A job that ran on a runner, timed out, or was cancelled
  sooner (by a person or a concurrency group) is never rerun. After two
  automatic reruns a human decides. Keep each hook's `needs` list complete
  when adding a job; `python3 -B scripts/ci/test_rerun_runnerless.py`
  (run by CI's `test` job) checks it, each hook's full `if:` guard and its
  env-only `NEEDS_JSON` step, the rerunner's main-only guard and pinned
  checkout, and the `should-request` and rerun decision rules offline with
  a fake `gh`. This uses `workflow_dispatch` rather than `workflow_run`, which
  the hygiene check below forbids.
- **Dependabot** — see section 1. `scripts/ci/test_workflows.py` (wired
  into `scripts/test_plugin.py`) fails if a workflow names a self-hosted
  runner, if a `runs-on:` label is outside `{ubuntu-latest, macos-latest,
  ubuntu-<version>, macos-<version>}`, if any `on:` event is outside
  `{push, pull_request, workflow_dispatch}`, if a line names
  `issue_comment`, `workflow_run`, `pull_request_target`,
  `repository_dispatch`, `discussion*`, or `issues` as a key or list item,
  if any job is missing
  `if: github.repository == 'BamBam4275-ORG/herdr-multiverse'`, if a
  `runs-on:` line contains `${{`, or if Dependabot's version-2 config
  lacks the three weekly update entries, minor/patch groups, or limit
  of five open PRs per entry.

## 4. Install the direct-push hook

Use `sh scripts/github-direct/install.sh <repo> <root-sha> [gate]`, with
the cutover root already present as a local commit. Obtain the root from
the operator's configuration; read it with `git config multiverse.cutoverRoot`
on a configured checkout. Replace the placeholders below:

```sh
sh scripts/github-direct/install.sh <repo> <root-sha>
sh scripts/github-direct/install.sh <repo> <root-sha> '<gate-command>'
```

The final argument is optional. It sets `multiverse.prePushGate`; the root
sets `multiverse.cutoverRoot`. The installer copies the hook into the common
Git hooks directory, or the configured `core.hooksPath`. It refuses a
`core.hooksPath` outside the repository unless `--allow-outside-hooks-path`
is given, refuses a hooks directory containing tracked files, and refuses to
overwrite a different hook unless `--force` is given, which saves a backup.
Review an existing hook configuration before replacing it. See
[`scripts/github-direct/README.md`](../../scripts/github-direct/README.md)
for installer behavior, configuration, and scan ranges.

## 5. Each release

1. Run `sh scripts/release/collect-changelog.sh` so every fragment is
   collected into `[Unreleased]`. Update `Cargo.toml`'s workspace version
   and internal dependency pins, matching `Cargo.lock` entries,
   `herdr-plugin.toml`'s top-level version, the README Status version, and
   `CHANGELOG.md`'s dated version section and link reference. Commit on
   `main` as `release: vX.Y.Z`.
2. Push the release commit through the installed hook:

   ```sh
   git push origin main
   ```

3. On the configured build host, run that release commit's full gate through
   `multiverse heavy run --pool local -- sh scripts/gate.sh`. Its
   [main-ancestor guard](../../scripts/release/README.md#main-ancestor-guard)
   requires the commit to be an ancestor of freshly fetched origin/main,
   so the push must succeed first. Do not use this command as the optional
   pre-push gate for unpublished commits. See
   [Full suite gate](../../scripts/release/README.md#full-suite-gate) for
   cache environment and private fixture-root requirements. If preparing
   host-held signed packages, also produce and verify its signed gate receipt as
   described in [the release scripts guide](../../scripts/release/README.md#host-held-release-signing).
   Receipt signing and artifact endpoint publication remain separate from
   the direct-push hook's optional project gate.
4. After the push and full suite gate succeed, create and push the annotated
   release tag:

   ```sh
   git tag -a vX.Y.Z -m vX.Y.Z
   git push origin vX.Y.Z
   ```

   The tag push starts `.github/workflows/release.yml`, which checks
   versions, waits up to 45 minutes for CI and conformance to pass on the
   tagged commit, builds the platform archives, attests them, and publishes
   the GitHub Release with assets and `SHA256SUMS`. Tag the commit that was
   the tip of the push to `main`: GitHub starts CI only for that one. Wait
   for the release to finish before installing from the tag. Both pushes use the same ancestry,
   gitleaks, and optional project gate checks.
5. After the Release workflow succeeds, the Nexus runs
   `sh scripts/release/install-local.sh --link <absolute-symlink> vX.Y.Z`
   on the operator Mac from a checkout containing that release tag. Before
   any install step, the script checks the tag's commit against freshly
   fetched origin/main and records its ancestry decision. A dry run writes
   no guard record. It then verifies the version, atomically updates
   the link, refreshes the timer, and restores a usable previous link if
   refresh fails. It supports cold starts and idempotent reruns. See
   [Post-release local install](../../scripts/release/README.md#post-release-local-install)
   for rollback limits and recovery. GitHub Actions uses hosted runners;
   no self-hosted deployment job is needed for this local install.

The release tag marks the source commit in this repository. A separate
public clone and a `v<version>-source` marker are no longer used.

### When the release is blocked

`verify-version` prints `release blocked:` and the reason. Nothing has been
built or published at that point.

- **A run is red**: if the failure was not the code (a job cancelled
  without a runner, for example), get that CI or conformance run green by
  rerunning its failed jobs, then rerun the failed jobs of the Release run.
  If the code is at fault, fix it on `main` and release a new version.
- **A run is missing**: start it on the tag with
  `gh workflow run ci.yml --ref vX.Y.Z` (or `conformance.yml`), then rerun
  the failed jobs of the Release run.
- **Timed out**: wait for the named run to finish, then rerun the failed
  jobs of the Release run.
- **Not on `main`**: push the commit to `main` and wait for its runs, then
  rerun the failed jobs of the Release run. If it does not belong on
  `main`, delete the tag.

## 6. Manual / GitHub settings

These observations predate this checklist update and have not been rechecked.
Nothing in this repository's scripts or workflows touches these; they are
GitHub repository settings, set by hand, outside of version control.

- **Visibility**: confirmed `PUBLIC` via
  `gh repo view <owner>/<repo> --json visibility`.
- **Default branch**: confirmed `main` via the same query
  (`defaultBranchRef.name`).
- **Issues**: confirmed enabled (`hasIssuesEnabled: true`).
- **Security policy page**: confirmed present
  (`securityPolicyUrl` resolves to `.../security/policy`, backed by
  `SECURITY.md`) — this only confirms the file is recognized as a security
  policy, not that private vulnerability reporting itself is toggled on
  (see "Verify manually").
- **Secret scanning**: confirmed enabled, with push protection also
  enabled, via `gh api repos/<owner>/<repo>` →
  `security_and_analysis.secret_scanning.status: "enabled"` and
  `secret_scanning_push_protection.status: "enabled"`.
  `dependabot_security_updates` and `secret_scanning_validity_checks` were
  both confirmed `"disabled"` in that same query.
- **Branch protection on `main`**: confirmed **not configured** —
  `gh api repos/<owner>/<repo>/branches/main/protection` returns `404
  Branch not protected`. `CODEOWNERS` therefore has no enforcement behind
  it today; a repo that wants required-reviewer enforcement needs branch
  protection (or a ruleset) added by hand.
- **Merge button options**: confirmed via `gh api` — squash, merge-commit,
  and rebase merges are all allowed; "delete branch on merge" is off.
- **Repository push**: use `git push origin main`, then push the annotated
  release tag from this repository (section 5). The installed direct-push
  hook checks each push before it reaches GitHub.

## 7. Gotchas we hit

- **Linux-only CI failures that don't reproduce on macOS** (commit
  `7939faf`, discovered on the first public CI run): enumerating `/proc`
  on a shared Linux runner hits other users' (and root's) processes and
  fails closed with a permission error that looks like a flake but isn't
  — the fix skips PIDs owned by a different UID before reading their
  `cwd`. Separately, a conformance test queried `git log main ...` by a
  literal branch name; Git's own default initial branch is `master`
  unless something overrides it, and the two CI hosts' ambient git
  configs disagreed — fixed by querying `HEAD` instead of a branch name.
  Reproducing Linux-only failures required running the suite inside
  Docker **as a non-root user**; a root-run container did not reproduce
  the same permission-shaped bugs as the real CI runner user.
- **A macOS runner label can stop existing mid-project.** The
  GitHub-hosted `macos-14` label used for `aarch64-apple-darwin` in
  `.github/workflows/release.yml` stopped being backed by a live runner;
  the job just hung cancelled with nothing assigned. Fixed at the time by
  moving to the then-current hosted `macos-15` label (commit `7939faf`).
  Release darwin builds now run on `macos-latest`.
- **`cargo-deny`'s dependency graph defaults to every target it knows
  about.** Scoping `deny.toml`'s `[graph].targets` to exactly the four
  shipped release targets (commit `0b55cfe`) avoids false positives on
  platform-specific dependencies nobody actually ships, without changing
  any license allowance or advisory exception.
- **In-repo test fixtures can collide with the deny list.** A Nexus-only
  interactive test fixture used an account name that happened to be on
  the operator's `MV_PRIVATE_NAMES` list; the fix (commit `5935b4c`) was
  simply renaming the fixture. The general shape: a private-names
  false-positive can come from your own fixtures, not just from leaked
  real data.
- **A missing scanner must block the push.** The direct-push hook refuses
  when gitleaks is missing (section 2). The version pin lives in
  `scripts/release/gitleaks-version.sh`; keep it aligned with the scanner
  configuration in `.gitleaks.toml` when updating the CI secrets job.
- **Every plugin reinstall changes the install root.** Reinstalling from
  a new release tag resolves to a new install directory each time, so
  anything that hardcoded the previous install's path (a symlink, a
  shell alias) silently keeps pointing at the old binary until re-linked.
  Relink with an atomic rename in the same directory, then
  `multiverse timer refresh`: `ln -sf` or `cp` onto a running signed
  Mach-O, or a launchd agent whose LWCR is still pinned to the old
  binary, can fail with `OS_REASON_CODESIGNING` until the agent is
  re-bootstrapped.
- **The version bump is five hand-edited files, checked only after the
  tag is pushed.** `Cargo.toml` (workspace version plus every crate's own
  pin), `Cargo.lock`, `herdr-plugin.toml`, `README.md`, and
  `CHANGELOG.md` all have to agree; `release.yml`'s `verify-version` job
  only catches a mismatch once the tag is already on GitHub, not before.

## 8. What we'd do differently

- Automate the version bump (`Cargo.toml` + `Cargo.lock` +
  `herdr-plugin.toml` + `README.md` Status line + `CHANGELOG.md` section
  move) instead of hand-editing five files from a commit template every
  release; `verify-version` currently only catches a mismatch after the
  tag has already been pushed.
- Don't let the only secrets scan silently no-op when Docker is absent.
  The direct-push hook refuses when gitleaks is missing, and CI's
  `secrets` job scans Git history on pushes and pull requests.
- Enable branch protection on `main` (and decide whether it should
  require review from `CODEOWNERS`) before or at first publish, rather
  than leaving it as an open gap discovered later — it was still unset as
  of the state recorded in section 6.
- Don't add a CI job for a check whose input CI cannot have. The former
  private-names job had no deny list, so it passed whatever the tree
  contained. Configure the external private-names command through
  `multiverse.prePushGate` for direct pushes (section 2).
- Document the two publication steps up front: push `main`, then create
  and push the annotated release tag. The hook checks both pushes.

## Adapting for a private, proprietary repo

- **License files**: this project ships a dual MIT/Apache-2.0 license
  because it is open source. A private, proprietary repo needs its own
  license terms (or no license file, if the repo is "all rights
  reserved" under its employer/company agreement) instead of copying
  `LICENSE-MIT`/`LICENSE-APACHE` verbatim — update `CONTRIBUTING.md`'s
  license section to match whatever the repo actually grants.
- **Direct pushes**: this project also uses a single history after its
  one-time squash cutover. A private repo can follow the same commit,
  push, and tag sequence. Install the hook with that repo's own cutover
  root and optional project gate; the retired export scripts are not
  needed for release preparation.
- **Parts that still apply regardless of visibility**: the CI workflow
  shape (`fmt`/`clippy`/`test`/`rustdoc`/`deny` on GitHub-hosted runners,
  push to `main` and pull requests), the conformance-style regression
  workflow if the project has an equivalent oracle, `CHANGELOG.md`
  discipline, the PR template's required-checks and
  security/permission-review checklist, `CODEOWNERS`, and the
  tag-triggered build-then-`gh release create` shape in `release.yml`
  (confirm each pinned third-party Action's own terms cover use on a
  private repo). Keep the weekly grouped Dependabot update configuration
  and review its update PRs.
- **`check-private-names.sh` can still be worth keeping** on a private
  repo if it has its own names that must never reach a further-downstream
  artifact or a different, less-trusted audience (a client name, an
  internal codename) — point `MV_PRIVATE_NAMES` at whatever list applies
  there.
- **Private visibility**: confirm it the same way this repo's public
  visibility was confirmed — `gh repo view <owner>/<repo> --json
  visibility` should read `PRIVATE`. Re-check secret scanning, push
  protection, and Dependabot settings the same way (section 6); GitHub's
  plan-level availability of those features on private repos can differ
  by account/org type — verify per org rather than assuming parity with
  this public repo.
- **`CODEOWNERS`** is equally useful on a private repo, but — as noted in
  section 6 — it only enforces anything once branch protection (or a
  ruleset) on that repo actually requires code-owner review; the file
  alone does not gate a merge.
- **`SECURITY.md`/`SUPPORT.md` wording**: the "do not open a public
  issue" framing assumes outside, anonymous reporters; keep the private
  reporting mechanism (it works identically on a private repo with
  outside collaborators) but adjust language that assumes a fully public
  audience.

## Verify manually

Not confirmed from any file, commit, or the read-only `gh` queries run
for this checklist — look these up directly rather than assuming the
value below (or the value for this repo) carries over:

- Whether GitHub's **private vulnerability reporting** feature itself
  (distinct from secret scanning) is toggled on for the repo —
  `securityPolicyUrl` only confirms `SECURITY.md` is recognized as a
  security policy document, not that the reporting feature is enabled.
- Whether **GitHub Discussions** is enabled — `SUPPORT.md` references it
  conditionally ("If this repository has Discussions enabled"); the
  queried repo fields did not cover this.
- **Repository topics** — the read-only query returned `null`.
- Whether **Dependabot alerts / security updates** are turned on at the
  repository level. Weekly version updates are configured in
  `.github/dependabot.yml`; alerts and security-update toggles are separate
  GitHub settings not covered by that file.
- The **collaborator/team access model** beyond `CODEOWNERS` (org teams,
  outside collaborators, who can push directly to `main` given branch
  protection is currently unset) — not visible in any file or in the
  read-only queries run here.
- Any **required-status-checks or rulesets** a downstream adopter adds to
  `main` — this repo currently has none (branch protection returned
  `404`), so there is nothing here to model; look up GitHub's current
  branch-protection/rulesets UI directly when adding one.
