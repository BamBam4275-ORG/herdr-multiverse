# Contributing to Herdr Multiverse

Thanks for your interest in contributing. This project is a pre-1.0 Rust
rewrite of a Python reference implementation, built in disjoint, parallel
lanes — read this guide before opening a pull request so your change lands
in the right place.

## Before you start

- Check [open issues](https://github.com/BamBam4275-ORG/herdr-multiverse/issues)
  and pull requests for related work.
- For anything larger than a small fix, open an issue first using the
  [feature request template](.github/ISSUE_TEMPLATE/feature_request.yml) so
  the approach can be discussed before you invest time.
- Changes to `herdr-plugin.toml`, release scripts, permissions, or role
  semantics require accompanying documentation and test updates in the same
  pull request.

## Development setup

1. Install a stable Rust toolchain (see `rust-toolchain.toml` at the repo
   root for the exact pinned version).
2. Clone the repository and build it:

   ```sh
   git clone https://github.com/BamBam4275-ORG/herdr-multiverse.git
   cd herdr-multiverse
   cargo build
   ```

3. To exercise it as a Herdr plugin without a release install, point Herdr
   at your local checkout:

   ```sh
   herdr plugin link /absolute/path/to/herdr-multiverse
   ```

   `herdr plugin link` skips the `[[build]]` hook, so run `cargo build
   --release` yourself first.

4. Install the GitHub-direct pre-push hook with
   `sh scripts/github-direct/install.sh <repo> <root-sha> [gate]`, using
   the cutover root (`git config multiverse.cutoverRoot`) supplied by the
   operator. The root commit must already exist locally. For example,
   replace the placeholders and run:

   ```sh
   sh scripts/github-direct/install.sh <repo> <root-sha> '<gate-command>'
   ```

   The final argument is optional; omitting it preserves any existing gate
   setting. The installer sets `multiverse.cutoverRoot` and the optional
   `multiverse.prePushGate`, then copies the hook into the common Git hooks
   directory or the configured `core.hooksPath`. It refuses a
   `core.hooksPath` outside the repository unless
   `--allow-outside-hooks-path` is supplied, refuses a directory with
   tracked files, and refuses to overwrite a different hook unless
   `--force` is supplied (saving a backup). See [hook installation](scripts/github-direct/README.md) when
   replacing an older hook setup.

   The hook requires gitleaks on `PATH`, checks that every pushed commit
   descends from the cutover root, scans the pushed range for secrets, and
   runs `multiverse.prePushGate` when configured. The Nexus uses a local
   private-names gate over the pushed tree and commit messages, configured
   outside the repository.

## Required checks

Run these before opening a pull request; CI enforces all of them:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked --no-fail-fast
python3 conformance/run_all.py
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
cargo deny check
```

Changes to packaging, plugin actions, or lifecycle behavior also need
`python3 scripts/test_plugin.py`. To keep one heavy build from overlapping
another on a shared host, wrap it in the binary's FIFO slot queue (see
[`[heavy]`](docs/configuration.md#heavy-heavy-job-slots)):

```sh
multiverse heavy run -- cargo test --workspace --all-features --locked --no-fail-fast
```

The darwin job runs tests for the eight-crate workspace on macOS, including
the private-file and lock tests in `mv-core`. The base crate below `mv-core`,
`mv-win`, has an implementation compiled only on Windows and is empty
elsewhere; it is the only crate allowed to contain `unsafe` code. The platform
inventory scans every crate; it reports `target_os` exclusions rather than
selecting packages.

CI also runs `release-scale-budgets`, checks `tests/platform-gated.txt`
with `python3 -B scripts/ci/platform_gated_tests.py --check`, and runs
`python3 -B scripts/tests/test_release.py` in the **real macOS releases**
job. See the [CI verification inventory](docs/release/publishing-checklist.md#3-ci-and-release-workflows)
for the scale-budget command, deliberate inventory updates, and macOS
release-test requirements.

See the [Python/Rust parity reference](docs/parity.md) when changing CLI
behavior, and the install guide's
[verification reference](docs/install.md#verification-and-troubleshooting)
for how to run the workspace, plugin, and conformance verification
commands.

### Gate receipts

`scripts/ci/gate.sh` runs `cargo build --workspace --locked` and the
required checks above in a fixed order, together with
`MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py` and
`scripts/check-private-names.sh`. If every one passes on a clean tree, it
writes a minisign-signed receipt for `HEAD` under
`$MV_GATE_RECEIPT_DIR/<commit>/`. It writes no receipt on a dirty or
untracked tree or a failing check. It needs `MV_GATE_KEY_FILE` (a secret
key with no group or other permissions), `MV_GATE_RECEIPT_DIR`,
`MV_GATE_HOST_ROLE`, and a non-empty private-names list; the script's
header documents every variable. `scripts/ci/verify-gate.sh <commit>
[public-key]` checks a receipt's signature, schema, check order, artifacts,
and age. Host-held release packaging uses these receipts. The installed
direct-push hook runs the optional `multiverse.prePushGate` command in addition
to ancestry and secrets checks.
Without a key argument, the verifier uses `MV_GATE_PUBLIC_KEY` (an absolute
path), falling back to `docs/release/keys/gate.pub` when unset. Committing
that default key is an operator step.

## Releases

Since the one-time squash cutover on 2026-12-19, GitHub `main` is this
repository's own `main`. Collect the changelog fragments, bump the versions,
and commit `release: vX.Y.Z`. Run the required checks, then push `main`
through the installed hook. After that succeeds, create and push the
annotated release tag:

```sh
git push origin main
git tag -a vX.Y.Z -m vX.Y.Z
git push origin vX.Y.Z
```

The tag starts the Release workflow, which publishes only when the tagged
commit is on `main` and its CI and conformance runs passed. The separate
public-checkout export flow is retired. See the [publishing checklist](docs/release/publishing-checklist.md)
and [release scripts guide](scripts/release/README.md) for the full process.

## Commit and PR conventions

- Use [Conventional Commits](https://www.conventionalcommits.org/) style
  commit subjects (`feat:`, `fix:`, `docs:`, `chore:`, …) so changelog and
  release tooling can rely on them.
- Keep pull requests scoped to one logical change.
- Fill out the [pull request template](.github/pull_request_template.md)
  completely, including the security/permission review checklist for any
  change that touches actions, panes, worktrees, or subprocess execution.
- Add a changelog fragment under `changelog.d/<task-or-slug>.<section>.md`
  (see `changelog.d/README.md`) for any user-visible change, instead of
  hand-editing `CHANGELOG.md`'s `[Unreleased]` section directly;
  `scripts/release/collect-changelog.sh` merges fragments into it.
- Update `docs/roles.md` or `docs/configuration.md` alongside any change in
  role behavior, write scope, or configuration shape.

## MSRV policy

This project tracks the stable Rust toolchain pinned in
`rust-toolchain.toml`. The `rust-version` field in `Cargo.toml` is the
minimum supported Rust version (MSRV); raising it is a deliberate,
documented decision, not an incidental side effect of a dependency bump.

## Code style

Match the style of the code around your change — naming, module layout, and
error handling already established in the crate you're editing. `rustfmt`
and `clippy` catch mechanical issues; use your judgment for everything else.

## Reporting bugs

Use the [bug report template](.github/ISSUE_TEMPLATE/bug_report.yml). For
security-sensitive issues, follow [`SECURITY.md`](SECURITY.md) instead of
opening a public issue.

## Code of Conduct

This project follows the [Contributor Covenant](CODE_OF_CONDUCT.md). By
participating, you agree to abide by its terms.

## License

This project is licensed under either MIT or Apache-2.0, at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions. See [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE).
