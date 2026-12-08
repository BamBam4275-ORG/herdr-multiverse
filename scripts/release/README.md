# Public releases

Use `export-fresh.sh` only to seed the initial public repository. For later
releases, use `sync-public.sh` with an existing public clone so its commits
and tags remain intact. Never replace the public history or force-push.

## Later releases

Commit the release source, including matching `[workspace.package].version`
in `Cargo.toml` and top-level `version` in `herdr-plugin.toml`. Pass the
version without a `v` prefix. Set `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`,
`GIT_COMMITTER_NAME`, and `GIT_COMMITTER_EMAIL` explicitly, then run:

```sh
sh scripts/release/sync-public.sh /path/to/public-clone 0.2.0
```

The public clone must be separate from the source checkout, have a clean
index and working tree (including untracked files), and be on `main`.
The script fetches `origin`'s `main` and requires it to be an ancestor of
local `main`; behind or diverged clones are refused. Local commits ahead of
`origin/main` are preserved. A pre-existing local `v<version>` tag is refused.
The clone needs access to its configured origin; the script does not change
remote URLs. It requires Git, rsync, Python 3.11+ (`tomllib`), and the same
build/check tools as the fresh exporter.

The script runs `export-fresh.sh` in a disposable temporary repository,
exporting committed source `HEAD` and running every check described below.
Its temporary single-commit history never enters the public clone. In the
default local mode, Cargo runs inside that export pin `CARGO_BUILD_BUILD_DIR`
and `CARGO_TARGET_DIR` under
`${XDG_CACHE_HOME:-$HOME/.cache}/multiverse/sync-public/<hash>` keyed by the
canonical public-clone path, so repeated releases reuse one cache instead of
orphaning per-export `shared-build` directories. In remote verification mode
(`MV_EXPORT_VERIFY=remote`, below), `sync-public.sh` does not create or use
this local build cache. Both manifest versions must
match the requested version before the clone's tree is changed. Export/check
failures leave that tree and its commits untouched. The temporary export is
removed on exit or an intercepted termination signal.

After verification, the script removes build/check artifacts from the
temporary tree, repeats the public-clone safety checks, and replaces the
clone's files with `rsync --checksum --delete`, excluding `.git`. Comparing
contents also replaces stale files with identical sizes and timestamps. This deletes
obsolete files and any ignored local files in the public clone: use a
dedicated release clone. It commits as `release: v<version>` with the supplied
identity and creates the annotated tag `v<version>` (the committer identity
also supplies the tagger). Review the commit and tag before publishing.
Failures during copying, committing, or tagging can leave a partially
prepared local clone; inspect its status and history before retrying.

The script prints this command and never executes it. Run it from the public
clone when ready; it publishes `main` and the new tag without force:

```sh
git push origin main v0.2.0
```

## Initial fresh export

Run `sh scripts/release/export-fresh.sh OUTPUT_DIR` with the four Git author
and committer identity variables listed in the script set explicitly. The
output directory must be empty. The script exports committed `HEAD`, creates
one new commit on `main`, and runs the build, Rust tests, conformance checks,
and available name/secret checks. It never adds a remote or pushes.

Archive creation and extraction are checked separately. An archive failure
stops before creating the new repository or running checks, even if Git has
already emitted an otherwise readable archive. The temporary archive is
removed on success, failure, or an intercepted termination signal.

Run `python3 -B scripts/release/test_export.py` for fast regressions covering
that failure, fresh history, source config preservation, and exclusion of
uncommitted, untracked, and ignored files. These tests use a synthetic source
repository and fixture build commands; a real export is still required to
verify the Rust build and tests. Private data must remain untracked: this
script exports every tracked file in `HEAD`.

The same suite covers later releases against a local bare origin, with no
network or real SSH/toolchain execution: history/tag/identity preservation,
tracked-tree replacement, no push, failed-check isolation, matching versions,
and refusal of dirty, off-main, behind, or diverged public clones. Build,
conformance, and scanner commands are fixtures in these tests.

Set `MV_PRIVATE_NAMES` to the operator's external deny-list to enable the
name check. The exporter requires a `gitleaks` binary at or above the
minimum version pinned in `scripts/release/gitleaks-version.sh` (checked
via `gitleaks version`) and never falls back to Docker. In local mode it
uses `gitleaks` on the local `PATH`; in remote verification mode it checks
over `ssh` for an eligible `gitleaks` binary on the remote `PATH` first
(scanning the streamed tree there), falling back to local `gitleaks` only
when that probe ran successfully and proved the remote host has none or an
older version; an `ssh` failure on the probe (including a `255` transport
failure) fails the scan instead. If no eligible `gitleaks` binary
is available, the export fails outright with an install message rather than
silently skipping the scan.

## Remote verification

To keep heavy Rust builds and test suites off a source-only workstation,
`export-fresh.sh` (and `sync-public.sh` via it) supports an opt-in remote
verification mode selected by three required environment variables (plus
two optional Cargo cache overrides):

```sh
MV_EXPORT_VERIFY=remote \
MV_EXPORT_VERIFY_HOST=build-host \
MV_EXPORT_VERIFY_DIR=/srv/verify \
sh scripts/release/sync-public.sh /path/to/public-clone 0.2.0
```

All three `MV_EXPORT_VERIFY`, `MV_EXPORT_VERIFY_HOST`, and
`MV_EXPORT_VERIFY_DIR` variables are required in remote mode; leaving
`MV_EXPORT_VERIFY_HOST` or `MV_EXPORT_VERIFY_DIR` unset (or blank) refuses
with exit status `2`. Optional `MV_EXPORT_VERIFY_CARGO_HOME` (e.g.
`/var/cache/cargo-home`) and `MV_EXPORT_VERIFY_TARGET_DIR` (e.g.
`/var/cache/cargo-target`) export `CARGO_HOME` and `CARGO_TARGET_DIR` to the
remote build/test/conformance steps only when explicitly set; leaving them
unset leaves the remote host's own environment and Cargo config untouched.
When `MV_EXPORT_VERIFY` is unset (or `local`), default local behavior is
unchanged.

In remote mode:

- The exporter acquires an atomic lock directory at
  `<MV_EXPORT_VERIFY_DIR>/mv-export.lock` (`mkdir`, failing if it already
  exists, refusing immediately without waiting or stealing, and printing
  the exact `rmdir` command if a stale lock remains after a crash), then
  stages a `git archive` of the export's single commit and streams it over
  `ssh` into the fixed `<MV_EXPORT_VERIFY_DIR>/mv-export` workspace
  (emptied before unpack so Cargo's shared build-dir reuses one build tree
  across releases).
- Over `ssh`, from that directory, with all `HERDR_*` variables unset,
  `CARGO_BUILD_JOBS=4`, and `RUST_TEST_THREADS=4`, it runs
  `cargo build --locked`, `cargo test --workspace --locked`, and
  `python3 conformance/run_all.py`, reporting the same `PASS:` / `FAIL:`
  check names and `overall:` status as local mode. Remote commands never
  choose their own target or build directory (never creating
  `<MV_EXPORT_VERIFY_DIR>/target` and never unsetting
  `CARGO_BUILD_BUILD_DIR`), using the build host's shared Cargo environment
  and config unless `MV_EXPORT_VERIFY_CARGO_HOME` or
  `MV_EXPORT_VERIFY_TARGET_DIR` is set.
- `gitleaks` runs remotely against the streamed tree if an eligible
  `gitleaks` binary (`>=` pinned minimum version) is on the remote `PATH`;
  if the `ssh` probe proves the remote binary missing or older, it falls
  back to local `gitleaks`, or refuses with an install message (never
  invoking Docker). Any nonzero `ssh` status from the probe (`255` for a
  transport failure) or an unrecognized probe reply is `FAIL: gitleaks dir
  scan`, never a local fallback.
- After those steps finish, `<MV_EXPORT_VERIFY_DIR>/mv-export` is removed
  and `<MV_EXPORT_VERIFY_DIR>/mv-export.lock` is released (always attempted
  even if workspace removal fails) and reported as the `remote cleanup`
  check: if either removal fails, `FAIL: remote cleanup` names what was
  left behind and makes the overall status `FAIL`. On an abnormal exit (a
  failed stream or a signal), workspace removal and lock release are still
  attempted in the `EXIT` trap, best-effort, with only a warning, since
  the run has already failed.
- Lightweight checks (`changelog.d` fragments, `check-private-names.sh`,
  and tracked-tree-unchanged) remain local.
- `sync-public.sh` neither creates nor uses its local Cargo build cache
  under `${XDG_CACHE_HOME:-$HOME/.cache}/multiverse/sync-public/`.
