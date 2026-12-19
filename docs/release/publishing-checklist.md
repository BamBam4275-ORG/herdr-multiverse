# Publishing checklist

This records, in order, what it actually took to prepare and publish
`herdr-multiverse` as a public, open-source Rust project from a private
development checkout, so the same shape of work can be repeated for other
projects. Every item below names the file, script, workflow, or command
that does it; nothing here is invented. Anything that could not be
confirmed from a file, a commit, or a read-only `gh` query is listed
explicitly at the end under "Verify manually" instead of being stated as
fact.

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
- **Dependabot**: `.github/dependabot.yml` is not present. Version bumps
  are a maintainer task.
- **`rust-toolchain.toml`**: pins the exact channel and components
  (`rustfmt`, `clippy`) every CI job and every contributor build against.
- **`deny.toml`**: `cargo-deny` configuration — `[advisories]`,
  `[licenses]` (an explicit allow-list plus a `confidence-threshold`),
  `[bans]`, and `[sources]` (`unknown-registry`/`unknown-git` both
  `"deny"`). `[graph].targets` is scoped to exactly the four platforms the
  release workflow actually ships (see section 7, commit `0b55cfe`) so the
  dependency graph isn't flagged for platforms nobody builds.
- **`AGENTS.md`** (or the project's equivalent contributor/agent-facing
  conventions file): the authoritative required-checks list and
  commit/scope conventions that every other doc above points back to.

## 2. Scrub: private-names deny list, secrets, and history

- **Private-names deny list** — `scripts/check-private-names.sh`. The
  deny list itself is **not** in the repo: it is an external file (one
  name or regex fragment per line, blank lines and `#` comments ignored)
  that the operator points at via the `MV_PRIVATE_NAMES` environment
  variable. If `MV_PRIVATE_NAMES` is unset, or points at a missing/empty
  file, the script prints a notice to stderr and exits `0` — "skip," not
  "pass." The check itself runs `git grep -niE "$PATTERN"` against the
  tracked tree from the repo root, so it only ever sees committed content.
  CI's `private-names` job in `.github/workflows/ci.yml` runs
  `scripts/check-private-names.sh` with no `MV_PRIVATE_NAMES` set, so that
  job is a structural no-op in CI by design — the check only has teeth
  when an operator exports `MV_PRIVATE_NAMES` locally, or when
  `export-fresh.sh` inherits it (see below). Two local wrappers resolve
  the list for you: the opt-in pre-push hook (`scripts/hooks/pre-push`)
  and the release gate (`scripts/ci/gate.sh`, section 5) both fall back to
  `~/.config/multiverse/private-names.txt` when `MV_PRIVATE_NAMES` is
  unset. The hook prints one skip line when neither exists; the gate
  refuses to run without a non-empty list, so a gated release can never
  skip this check.
- **Secrets** — `export-fresh.sh`'s gitleaks step scans the exported
  tree with `.gitleaks.toml`. It requires a `gitleaks` binary at or above
  the version pinned in `scripts/release/gitleaks-version.sh` (`8.30.1`
  today) and never invokes Docker. In local mode it uses `gitleaks` on the
  local `PATH`; in remote verification mode it first checks over `ssh` for
  an eligible `gitleaks` binary on the remote `PATH` (scanning the
  streamed tree there), falling back to local `gitleaks` only when that
  probe ran successfully and proved the remote host has none or an older
  version; an `ssh` failure on the probe (including a `255` transport
  failure) fails the scan instead. An older or missing `gitleaks` fails
  the export with an install message rather than skipping the scan. CI's
  `secrets` job runs the same pinned version over the full git history
  (`gitleaks git --redact`), and the opt-in pre-push hook scans the
  commits being pushed.
- **History** — `export-fresh.sh` never ships any dev-repo commit history.
  It runs `git archive --output=... HEAD` (tracked files at `HEAD` only;
  untracked and gitignored paths can never leak in, by construction of
  `git archive`) into a scratch directory, extracts it, then `git init -b
  main`, `git add -A`, and a single `chore: initial public release`
  commit. That one-commit tree is what gets checked and, for a first
  publish, pushed.
- **Later releases keep public history** — `sync-public.sh` does not
  repeat the fresh-history step against the public remote. It runs
  `export-fresh.sh` into a disposable temp directory to get a
  fully-checked tree, then replaces the *files* of an existing, durable
  public clone with `rsync -a --checksum --delete --exclude=/.git`, and
  commits+tags on top of that clone's own accumulated history. The public
  repo therefore has its own linear history, separate from and shorter
  than the private dev repo's.

## 3. CI and release workflows

CI runs on standard GitHub-hosted runners (`ubuntu-latest` for Linux jobs,
`macos-latest` for darwin jobs) on push to `main`, on pull requests, and
on `v*` tags (plus `workflow_dispatch`). There is no `pull_request_target`
trigger. Every job has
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
  built binary `python3 -B scripts/test_plugin.py` and `python3 -B
  scripts/release/test_export.py`), `msrv` (`RUSTUP_TOOLCHAIN` pinned to
  the `rust-version` in `Cargo.toml`), `deny` (use PATH `cargo-deny` only
  when `cargo deny --version` prints exactly `cargo-deny 0.20.2`; otherwise
  `cargo install --locked --force --root "$RUNNER_TEMP/deny"
  cargo-deny@0.20.2` and put that root's `bin` on PATH, then
  `cargo deny check` — not the Docker `cargo-deny-action`),
  `private-names` (`scripts/check-private-names.sh`, a no-op gate in CI
  per section 2), and `secrets` (gitleaks release pinned in
  `scripts/release/gitleaks-version.sh`, verified against both the pinned
  SHA-256 and the release's own checksums file, then
  `gitleaks git --redact --config .gitleaks.toml`) all run on
  `ubuntu-latest`. One darwin job on `macos-latest` runs `cargo test
  --locked --all-features --no-fail-fast -p mv-cli -p mv-engine -p
  mv-state` for crates that contain `cfg(target_os = "macos")` code.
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
  `build-linux` cross-compiles `x86_64-unknown-linux-gnu` and
  `aarch64-unknown-linux-gnu` via `scripts/build.sh <target>` on
  `ubuntu-latest`. The aarch64 Linux leg installs
  `gcc-aarch64-linux-gnu` with `sudo apt-get`. `build-darwin`
  cross-compiles `aarch64-apple-darwin` and `x86_64-apple-darwin` on
  `macos-latest` (`rustup target add` via dtolnay/rust-toolchain). Each
  leg packages a `.tar.gz` plus a `.sha256`. `provenance` and `release`
  (`gh release create`) run on `ubuntu-latest`. `actions/upload-artifact`,
  `actions/download-artifact`, `actions/attest-build-provenance`, and
  `gh release create` remain for now (GitHub services pending OWN-INFRA
  3-5). A `concurrency` group keyed on the tag ref, with
  `cancel-in-progress: false`, prevents a re-pushed tag from racing a
  release already in flight.
- **Dependabot** — see section 1. `scripts/ci/test_workflows.py` (wired
  into `scripts/test_plugin.py`) fails if a workflow names a self-hosted
  runner, if a `runs-on:` label is outside `{ubuntu-latest, macos-latest,
  ubuntu-<version>, macos-<version>}`, if any `on:` event is outside
  `{push, pull_request, workflow_dispatch}`, if a line names
  `issue_comment`, `workflow_run`, `pull_request_target`,
  `repository_dispatch`, `discussion*`, or `issues` as a key or list item,
  if any job is missing
  `if: github.repository == 'BamBam4275-ORG/herdr-multiverse'`, if a
  `runs-on:` line contains `${{`, or if Dependabot config is present.

## 4. First publish

1. Run `scripts/release/export-fresh.sh OUTPUT_DIR` with
   `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, and
   `GIT_COMMITTER_EMAIL` all exported explicitly (these become the single
   export commit's identity; the script hardcodes none of its own). The
   output directory must not already exist with content in it.
2. Before trusting a real export, run
   `python3 -B scripts/release/test_export.py` — it exercises export
   and later-sync behavior against synthetic fixtures (failure detection,
   history/tag/identity preservation, exclusion of untracked/ignored
   files) without touching the real toolchain, so it's fast to run
   repeatedly.
3. `export-fresh.sh` itself never adds a remote and never pushes
   (documented in its own header comment); creating the GitHub repository
   and running the first `git push` is a deliberate, separate, manual
   step the operator takes by hand.
4. Immediately re-clone that pushed repository to a durable location with
   `gh repo clone <owner>/<repo>` — not a scratch or temp directory — and
   use that clone as the target for every later `sync-public.sh` run
   (section 5). A scratch-directory clone used as the release target is a
   known gotcha; see section 7.

## 5. Each release (steady state)

1. Run `scripts/release/collect-changelog.sh` first, so every
   `changelog.d/` fragment (see `changelog.d/README.md`) is merged into
   `[Unreleased]` and its fragment file removed before that section gets
   moved below — a fragment left uncollected would otherwise ship into
   the public tree unchanged, since `export-fresh.sh`'s `git archive`
   exports whatever is still tracked. Then land one version-bump commit
   on the dev repo's trunk: the workspace `[workspace.package].version`
   in `Cargo.toml`, every crate's own pinned version under
   `[workspace.dependencies]` in the same file, `Cargo.lock`'s matching
   entries, `herdr-plugin.toml`'s top-level `version`, the `README.md`
   Status line, and `CHANGELOG.md` (move the `[Unreleased]` entries under
   a new `## [X.Y.Z] - YYYY-MM-DD` heading and add its link reference at
   the bottom). Merge it to `main` before releasing. As a backstop,
   `export-fresh.sh`'s "changelog.d fragments collected" check refuses
   the export (and therefore `sync-public.sh`) if any file besides
   `README.md` is still present in `changelog.d/` at `HEAD`, in case this
   step is skipped. No script performs the `[Unreleased]` → dated-version
   move itself; it stays a hand edit.
2. Produce a gate receipt for the merged version-bump commit. On a clean
   checkout of that commit, run `scripts/ci/gate.sh` with
   `MV_GATE_KEY_FILE` (a minisign secret key with no group or other
   permissions), `MV_GATE_RECEIPT_DIR`, `MV_GATE_HOST_ROLE`, and a
   private-names list (section 2) set. It refuses a dirty or untracked
   tree, runs `cargo build --workspace --locked`, the `AGENTS.md` required
   checks, `MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py`,
   `python3 scripts/release/test_export.py`, and
   `scripts/check-private-names.sh` in a fixed order, and only if all pass
   writes `<commit>/receipt.json` and its `.minisig` under the receipt
   directory. `scripts/ci/verify-gate.sh <commit> [public-key]` checks the
   signature, schema, check order, any artifact hashes, the receipt's age
   (`MV_GATE_MAX_AGE_HOURS`, default 72), and how long the run took
   (`MV_GATE_MAX_RUN_HOURS`, default 24). Key resolution order is the
   optional `PUBLIC_KEY` argument, then `MV_GATE_PUBLIC_KEY` (an absolute
   path), then `docs/release/keys/gate.pub`. Committing that default key
   is an operator step; until it is tracked, pass the argument or set
   `MV_GATE_PUBLIC_KEY` when you run verify-gate by hand.
3. From the dev repo, with all four `GIT_AUTHOR_*`/`GIT_COMMITTER_*`
   variables exported (and `MV_GATE_RECEIPT_DIR` still set), run:

   ```sh
   MV_REQUIRE_GATE=1 sh scripts/release/sync-public.sh <public-clone> <version>
   ```

   With `MV_REQUIRE_GATE=1`, `sync-public.sh` refuses to create the
   release tag unless `verify-gate.sh` accepts a receipt for the source
   `HEAD`. Without it, the receipt is not checked. `sync-public.sh` (like
   the pre-push hook) calls `verify-gate.sh` without a key argument and
   inherits `MV_GATE_PUBLIC_KEY` from the environment. Until the operator
   commits `docs/release/keys/gate.pub`, set `MV_GATE_PUBLIC_KEY` to the
   absolute path of the gate public key when running with
   `MV_REQUIRE_GATE=1`.

   (version without a `v` prefix). This refuses if the public clone is
   dirty, not on `main`, behind or diverged from its own `origin/main`, or
   if a `v<version>` tag already exists there; and it refuses (after the
   fresh export's checks pass, before replacing the public clone's tree) if
   both manifest versions in the fresh export don't exactly match
   `<version>`.

   When running from a source-only workstation where heavy Rust builds and
   full test suites must stay off the local machine, opt into remote
   verification instead of building locally:

   ```sh
   MV_EXPORT_VERIFY=remote \
   MV_EXPORT_VERIFY_HOST=build-host \
   MV_EXPORT_VERIFY_DIR=/srv/verify \
   sh scripts/release/sync-public.sh <public-clone> <version>
   ```

   All three `MV_EXPORT_VERIFY`, `MV_EXPORT_VERIFY_HOST`, and
   `MV_EXPORT_VERIFY_DIR` variables are required in remote mode (missing
   `HOST` or `DIR` exits `2` before exporting). Optional
   `MV_EXPORT_VERIFY_CARGO_HOME` (e.g. `/var/cache/cargo-home`) and
   `MV_EXPORT_VERIFY_TARGET_DIR` (e.g. `/var/cache/cargo-target`) export
   `CARGO_HOME` and `CARGO_TARGET_DIR` on the remote host only when set;
   otherwise the remote host's own Cargo environment and config are left
   untouched (remote commands never create `<MV_EXPORT_VERIFY_DIR>/target`
   and never unset `CARGO_BUILD_BUILD_DIR`). `export-fresh.sh` takes an
   atomic remote lock at `<MV_EXPORT_VERIFY_DIR>/mv-export.lock` (refusing
   immediately without waiting or stealing if held, and printing the exact
   `rmdir` command to clear a stale lock after a crash), streams a
   `git archive` of the export's single commit over `ssh` into a fixed
   `<MV_EXPORT_VERIFY_DIR>/mv-export` workspace (reusing one path so the
   build host's shared Cargo build-dir reuses one tree), runs
   `cargo build --locked`, `cargo test --workspace --locked`, and
   `python3 conformance/run_all.py` there with `HERDR_*` unset,
   `CARGO_BUILD_JOBS=4`, and `RUST_TEST_THREADS=4`, runs `gitleaks`
   remotely against the streamed tree if an eligible `gitleaks` binary is
   on the remote `PATH` (falling back to local `gitleaks` only when the
   `ssh` probe proved the remote binary missing or older, or refusing
   without ever invoking Docker; a failed probe is `FAIL: gitleaks dir
   scan`), and removes `mv-export` and releases `mv-export.lock` afterward
   as the `remote cleanup` check — a failed removal is `FAIL: remote
   cleanup` and an overall `FAIL`, naming what to remove by hand. The light checks (`changelog.d`
   fragments, `check-private-names.sh`, and tracked-tree-unchanged) remain
   local, and `sync-public.sh` does not create or use a local Cargo build
   cache. Leaving `MV_EXPORT_VERIFY` unset preserves the default local
   verification flow.
4. Review the commit and tag `sync-public.sh` created in the public clone
   before publishing anything — it only prepares them locally.
5. From the public clone, run the printed command yourself:

   ```sh
   git push origin main v<version>
   ```

   Treat this push as the one deliberate, human-run step in the whole
   flow (see section 7) — nothing in this repo runs it automatically.
6. Tag the dev repo `v<version>-source` so the private history has a
   matching marker for exactly what tree was published.
7. If the project is also distributed as an installable plugin/package,
   reinstall from the new tag (e.g. `herdr plugin install <owner>/<repo>
   --ref v<version> --yes`), then re-link whatever symlink or `PATH` entry
   points at the installed binary — each install can resolve to a
   different install root — atomically (`ln -s NEW <dir>/.multiverse.new &&
   mv -f <dir>/.multiverse.new <link>`; never `cp` over a running binary),
   run `multiverse timer refresh` so launchd refreshes the agent's launch
   constraint (LWCR) after the new signature, and confirm with the tool's
   own `--version` output. See [Upgrade to the latest release](../install.md#upgrade-to-the-latest-release).
8. Pushing the tag triggers `.github/workflows/release.yml` automatically,
   which builds, attests, and publishes the GitHub Release with assets
   and `SHA256SUMS`.

## 6. Manual / GitHub settings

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
- **Repository push**: the one release-flow step GitHub itself requires a
  human (or a credential outside the automation) for — `git push origin
  main v<version>` against the public clone (section 5, step 5).

## 7. Gotchas we hit

- **A POSIX pipeline hides the first command's exit status.** The
  original export piped `git archive HEAD | tar -x`; a failing `git
  archive` could be masked by a successful `tar -x` on a truncated
  stream. Fixed (commit `f8e8a80`) by staging the archive to a file and
  checking its own exit status before ever extracting it — this is why
  `export-fresh.sh` writes to a `mktemp` file first.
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
- **Docker being down blocks the only secrets scan.** When the operator's
  Docker was down for maintenance, the gitleaks step in `export-fresh.sh`
  silently skipped (it only runs `if command -v docker`). The release
  notes for that cycle record running gitleaks through a separate,
  checksum-verified Docker shim instead of skipping outright — a reminder
  that a green export with Docker absent is not evidence gitleaks ran.
  Homebrew's locally-installed gitleaks (a newer version than the
  `v8.21.2` image pinned at the time) was also observed to flag the
  redaction module's own test placeholders as false positives — a
  locally-installed scanner can disagree with the pinned one used by the
  script. Both are fixed now: the pin lives in
  `scripts/release/gitleaks-version.sh` as a minimum version checked
  against `.gitleaks.toml`, the Docker fallback has been removed (avoiding
  broken default-context Docker calls when no local Docker VM is running),
  and `export-fresh.sh` fails with an install message instead of skipping
  when no eligible `gitleaks` binary is available (section 2).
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
  This is done now: `export-fresh.sh` fails when no usable scanner is
  available, and CI's `secrets` job scans the full history on every push
  to `main` (pull requests get no automatic CI).
- Enable branch protection on `main` (and decide whether it should
  require review from `CODEOWNERS`) before or at first publish, rather
  than leaving it as an open gap discovered later — it was still unset as
  of the state recorded in section 6.
- Run the private-names check in CI with a deny list actually populated,
  rather than relying on an operator's local list; as configured today,
  CI's `private-names` job always passes regardless of what the tree
  contains. The local gate (`scripts/ci/gate.sh`) and
  `MV_REQUIRE_GATE=1` close most of this gap for a gated release.
- Treat the final `git push origin main v<version>` as deliberately
  human-only, and say so up front in the docs for anyone adopting this
  flow, rather than having an operator discover it only when an
  automated run refuses to perform it.

## Adapting for a private, proprietary repo

- **License files**: this project ships a dual MIT/Apache-2.0 license
  because it is open source. A private, proprietary repo needs its own
  license terms (or no license file, if the repo is "all rights
  reserved" under its employer/company agreement) instead of copying
  `LICENSE-MIT`/`LICENSE-APACHE` verbatim — update `CONTRIBUTING.md`'s
  license section to match whatever the repo actually grants.
- **No public export step needed.** Sections 2 and 4's export/scrub/sync
  machinery (`export-fresh.sh`, `sync-public.sh`, `test_export.py`,
  history-free fresh export) exists specifically because this project
  keeps a separate, durable public mirror with its own independent
  history. A single private repo with no public mirror does not need any
  of those three files — commit and tag directly on the one repo instead.
- **Parts that still apply regardless of visibility**: the CI workflow
  shape (`fmt`/`clippy`/`test`/`rustdoc`/`deny` on GitHub-hosted runners,
  push to `main`, pull requests, and tags), the conformance-style regression
  workflow if the project has an equivalent oracle, `CHANGELOG.md`
  discipline, the PR template's required-checks and
  security/permission-review checklist, `CODEOWNERS`, and the
  tag-triggered build-then-`gh release create` shape in `release.yml`
  (confirm each pinned third-party Action's own terms cover use on a
  private repo). Do not add Dependabot config that would open unattended
  update PRs.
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
  repository level. This repo has no `dependabot.yml`; those toggles are
  a separate GitHub setting not covered by any file in the tree.
- The **collaborator/team access model** beyond `CODEOWNERS` (org teams,
  outside collaborators, who can push directly to `main` given branch
  protection is currently unset) — not visible in any file or in the
  read-only queries run here.
- Any **required-status-checks or rulesets** a downstream adopter adds to
  `main` — this repo currently has none (branch protection returned
  `404`), so there is nothing here to model; look up GitHub's current
  branch-protection/rulesets UI directly when adding one.
