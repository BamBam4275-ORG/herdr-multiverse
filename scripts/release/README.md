# Public releases

Use `export-fresh.sh` only to seed the initial public repository. For later
releases, use `sync-public.sh` with an existing public clone so its commits
and tags remain intact. Never replace the public history or force-push.

## Host-held release signing

The local packaging path prepares files for an operator-controlled artifact
endpoint. It makes no network calls and does not build, tag, push, or publish.
The existing `sync-public.sh` and GitHub release workflow remain in place
until the later cutover slice. The installer verifies these signed files
when a release public key is configured (see "Installer verification").

The operator provisions build and signing hosts, the receipt store and gate
public key, and an HTTPS/object-store endpoint with immutable `v<version>/`
directories. The operator creates, rotates and revokes the real minisign key,
protects its file, and approves the release public-key fingerprint over a
trusted channel. Agents must never create or handle the real private key.
Commit only the approved public key as
`docs/release/keys/release-signing.pub`; until it exists, pass its approved
file explicitly to the verifier. Gate and release signing keys have separate
roles. A checksum from the artifact endpoint alone establishes no trust.

Prerequisites are POSIX sh, Git, Python 3.11+, minisign, and either
`sha256sum` or `shasum`. The host-held secret key and optional passphrase
files must be regular files owned by the runner user, with no group or other
permissions (for example, mode 0600). Symlinks are refused.

1. Collect changelog fragments before committing the release source. Match
   `[workspace.package].version` and the plugin manifest version. Run the
   local gate (`scripts/ci/gate.sh`) for that exact source commit and keep its
   signed receipt in `MV_GATE_RECEIPT_DIR/<commit>/`. Configure
   `MV_GATE_PUBLIC_KEY` for `scripts/ci/verify-gate.sh`; its normal freshness,
   command-set, signature and artifact checks all apply.
2. Create the plain Git tag `v<version>` for that commit. Both lightweight
   and annotated tags are accepted. Review before pushing the source and tag
   to the Git remote. Packaging requires the tag locally and verifies the
   versions from the committed files, independent of working-tree edits.
3. On build hosts, use the pinned toolchains and lockfile to build the four
   targets below. Each archive contains the executable named `multiverse`.
   Gather the archives into a separate input directory. The packager hashes
   the copied bytes itself; existing per-archive `.sha256` files are ignored.
4. Package locally, then revalidate and sign on the signing host, which has
   the same committed source, tag, and signed gate receipt available:

```sh
version=0.2.0
commit=$(git rev-parse "v$version^{commit}")
export MV_GATE_RECEIPT_DIR=/srv/receipts
export MV_GATE_PUBLIC_KEY=/srv/public/gate.pub
sh scripts/release/package.sh "$version" "$commit" /srv/archives /srv/staging/v0.2.0

# Set these only on the signing host. Do not enable shell tracing.
export MV_RELEASE_SIGNING_KEY_FILE=/srv/secrets/release.key
# Optional for an encrypted key; the file contains the passphrase and newline.
export MV_RELEASE_PASSPHRASE_FILE=/srv/secrets/release.passphrase
sh scripts/release/sign-release.sh /srv/staging/v0.2.0
sh scripts/release/verify-release.sh /srv/staging/v0.2.0 /srv/public/release-signing.pub
```

The four required archive names are:

- `multiverse-aarch64-apple-darwin.tar.gz`
- `multiverse-aarch64-unknown-linux-gnu.tar.gz`
- `multiverse-x86_64-apple-darwin.tar.gz`
- `multiverse-x86_64-unknown-linux-gnu.tar.gz`

`package.sh VERSION COMMIT ARCHIVE_DIR OUTPUT_DIR` requires a full lowercase
commit object ID and a version without `v`. It discovers `.tar.gz` files
recursively so duplicate host uploads, missing targets and unsupported
archives fail. Use separate input/output directories. An existing output
of any kind is refused, including an identical release. A sibling
`.<output-name>.lock` serializes packaging. Files are staged and validated
before the new output directory appears. After an interrupted run, inspect
any staging directory or lock and remove it only when no packager is running.

`RELEASE.json` schema 1 uses UTF-8 JSON with two-space indentation and a
trailing newline. Its keys are ordered `schema_version`, `version`, `tag`,
`source_commit`, `targets`; each target entry has `target`, `archive`,
`sha256`, in that order. Targets use the alphabetical order above.
`SHA256SUMS` contains the same archive hashes, one lowercase SHA-256 hash,
two spaces and a basename per line, in that order. Neither file contains
host paths or timestamps, so identical inputs produce identical metadata.

`sign-release.sh RELEASE_DIR` checks hashes, metadata, source versions, the
tag and gate receipt again. It passes the secret key as `/dev/fd/3` and
reads any passphrase through stdin. Secret paths and passphrases never enter
minisign arguments or its captured diagnostics. It signs staged snapshots,
rechecks the release after signing and exposes signatures only after those
checks pass. Existing signatures refuse; a failed second signature leaves
neither signature. A `.sign-lock` directory prevents concurrent signing;
inspect a stale lock before removing it. Keep staging writable only by the
trusted runner user throughout packaging, signing and publication.

5. Verify from a clean machine using the approved public key before
   extraction. The wrapper checks both signatures, canonical manifest
   structure, all four targets, and agreement between the manifest,
   checksums and archive bytes. The underlying commands are:

```sh
cd /srv/staging/v0.2.0
minisign -Vm RELEASE.json -p /srv/public/release-signing.pub -x RELEASE.json.minisig
minisign -Vm SHA256SUMS -p /srv/public/release-signing.pub -x SHA256SUMS.minisig
sha256sum -c SHA256SUMS
# macOS alternative: shasum -a 256 -c SHA256SUMS
```

`verify-release.sh RELEASE_DIR [PUBLIC_KEY]` defaults to the approved key in
`docs/release/keys/release-signing.pub`. Its internal `--unsigned` mode is
used only to check structure and hashes before signing; it establishes no
signature trust. `package.sh --check RELEASE_DIR` is the signing host's
internal source/receipt revalidation entry point.

6. Only after verification, the operator publishes the four archives,
   `RELEASE.json`, `SHA256SUMS`, `RELEASE.json.minisig` and
   `SHA256SUMS.minisig` together into a new immutable endpoint version
   directory. Never replace an existing version. Endpoint access controls
   and an atomic publication mechanism are operator responsibilities.
   `scripts/bootstrap-plugin.sh` consumes this layout (below); workflow
   removal follows successful cutover.

Run `python3 scripts/release/test_package.py` and
`python3 scripts/ci/test_gate.py` for offline regressions. Tests use synthetic
source commits, fixture archives and throwaway keys in temporary directories.
Policy tests always run with an argv-recording minisign shim. Real minisign
checks run when installed; when absent they visibly skip unless
`MV_TEST_REQUIRE_MINISIGN=1` requires failure. No test uses a production key
or performs a build or publication.

## Installer verification

`scripts/bootstrap-plugin.sh` (the plugin's `[[build]]` hook) verifies a
signed release before extracting it whenever a release public key is
available: `MULTIVERSE_RELEASE_PUBLIC_KEY` (a file path) when set, else the
checkout's `docs/release/keys/release-signing.pub`. Verification is then
mandatory. For this platform's archive the hook downloads the archive,
`SHA256SUMS`, `RELEASE.json` and both `.minisig` files; runs
`minisign -Vm <file> -p <key> -x <file>.minisig` for `RELEASE.json` then
`SHA256SUMS`; checks the archive hash against `SHA256SUMS`; and checks that
`RELEASE.json` names the plugin manifest's version, tag `v<version>`, the
target triple, the archive and its hash. Any missing file, missing
`minisign`, unreadable configured key, or failed check refuses the archive,
and the hook falls back to the locked Cargo source build or fails with a
recovery message. The signed path never calls `gh` or a GitHub API.

When `MULTIVERSE_RELEASE_ENDPOINT` selects the download source, a release
public key is required. Without one, the hook prints "a release endpoint is
configured but no release public key is available; refusing unsigned archives"
and skips downloads, using the locked Cargo source build or failing with the
recovery message when Cargo is absent. Same-origin checksums do not establish
publisher trust. An explicit `MULTIVERSE_RELEASE_BASE_URL` mirror override
still permits checksum-only verification without a key, including when an
endpoint is configured. The default GitHub Release retains its checksum-only
path and optional `gh` attestation without a key.

The hook does not call `verify-release.sh`: that wrapper needs Python and
all four archives, while an install needs one. It runs the same minisign
commands and reads the canonical `RELEASE.json` lines this packager
writes, so a noncanonical manifest is refused rather than parsed loosely.

To configure, the operator:

1. Commits the approved public key as `docs/release/keys/release-signing.pub`
   (every later install of that checkout then requires signatures), or has
   users set `MULTIVERSE_RELEASE_PUBLIC_KEY` to its approved file.
2. Publishes each release to `<endpoint>/v<version>/` and sets
   `MULTIVERSE_RELEASE_ENDPOINT=<endpoint>`. To make the endpoint the
   default, set the fallback on the `RELEASE_ENDPOINT=` line of
   `scripts/bootstrap-plugin.sh`. Until then the default remains the tag's
   GitHub Release, which serves no signatures, so committing the key before
   the endpoint is the default would send key-holding installs to the Cargo
   fallback. `MULTIVERSE_RELEASE_BASE_URL` still overrides both with a
   specific versioned directory.

Clean-machine check, after publication and before announcing a release: on
a host with no Cargo, no `gh`, and `minisign` installed, fetch the approved
public key over a trusted channel, then

```sh
export MULTIVERSE_RELEASE_PUBLIC_KEY=/path/to/release-signing.pub
export MULTIVERSE_RELEASE_ENDPOINT=https://<endpoint>
herdr plugin install BamBam4275-ORG/herdr-multiverse --ref v0.2.0 --yes
```

The install must print `installed bin/multiverse 0.2.0 (<triple>) from
release` and no `signed release verification` line. Also run
`verify-release.sh` against a downloaded copy of the whole
`v<version>/` directory. Offline regressions for every refusal are in
`scripts/tests/test_bootstrap_signed.py`, loaded by
`python3 scripts/test_plugin.py`.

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

Every exporter run streams stdout and stderr to the caller and saves both in
one persistent log outside the export directory. The final summary prints
`log: <absolute path>` after `overall: PASS` or `overall: FAIL`; failed runs
also repeat each `FAIL:` check line in order. Early fatal exits print the log
path too. `sync-public.sh` inherits this behavior, so diagnostics survive the
removal of its disposable export even when a check fails.

Set `MV_EXPORT_LOG_DIR` to an absolute directory to choose the log location.
Otherwise it defaults to
`${XDG_STATE_HOME:-$HOME/.local/state}/multiverse/export-logs`. The directory
has mode `0700`, and each run creates a unique log with mode `0600`. A
relative directory refuses with exit `2`; an unusable log location refuses
with exit `1` before checks run. The log directory must be outside the
export directory. Logs are never deleted automatically; retain or remove
them as needed. Temporary capture pipes and archives are removed on exit,
including HUP, INT, and TERM, while the log remains.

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
