# Public releases

Releases push this repository's own `main` directly to GitHub. The one-time
squash cutover completed on 2026-12-19. Later commits and tags must descend
from the cutover root (`git config multiverse.cutoverRoot`).

## Hook setup

Install the direct-push hook with
`sh scripts/github-direct/install.sh <repo> <root-sha> [gate]`. The root
commit must already exist locally; use the cutover root configured by the
operator. The optional gate is a quoted shell command configured outside
the repository. For example, with placeholders replaced:

```sh
sh scripts/github-direct/install.sh <repo> <root-sha>
sh scripts/github-direct/install.sh <repo> <root-sha> '<gate-command>'
```

The installer sets `multiverse.cutoverRoot` and, when supplied,
`multiverse.prePushGate`. It installs `scripts/github-direct/pre-push` in
the common Git hooks directory, or the configured `core.hooksPath`.
It refuses a `core.hooksPath` outside the repository unless
`--allow-outside-hooks-path` is given, refuses a hooks directory containing
tracked files, and refuses to overwrite a different hook without `--force`
(which saves a backup).
See [the hook README](../github-direct/README.md) before replacing an older
hook installation.

Every later push checks ancestry against the cutover root, runs gitleaks
over the pushed range, and runs the optional `multiverse.prePushGate`.
Missing gitleaks, a finding, or a failed gate refuses the push. The Nexus
uses an external private-names gate over the pushed tree and commit
messages. Keep its command and deny list outside the repository.

## Each release

1. Collect fragments with `sh scripts/release/collect-changelog.sh`. Bump
   the workspace and internal dependency versions in `Cargo.toml`, matching
   `Cargo.lock` entries, and `herdr-plugin.toml`. Update the README version
   and move `[Unreleased]` into a dated changelog section. Commit on `main`
   as `release: vX.Y.Z`.
2. Push the release commit through the installed hook:

   ```sh
   git push origin main
   ```

   After the push succeeds, run the [full suite gate](#full-suite-gate)
   for that commit on the configured build host. The gate requires the
   commit to be on the freshly fetched remote main. The optional pre-push
   gate is a separate check and must not invoke `scripts/gate.sh` for an
   unpublished commit.

3. After the push and full suite gate succeed, create and push the annotated
   release tag:

   ```sh
   git tag -a vX.Y.Z -m vX.Y.Z
   git push origin vX.Y.Z
   ```

   The tag push starts the Release workflow in `.github/workflows/release.yml`.
   It checks versions, waits up to 45 minutes for CI and conformance to pass
   on the tagged commit, builds the platform archives, and publishes the
   GitHub Release with its platform archives and `SHA256SUMS`. It stops
   before building if either run is red, missing, or late, or if the commit
   is not on `main`; see
   [When the release is blocked](../../docs/release/publishing-checklist.md#when-the-release-is-blocked).
   Wait for the Release workflow to succeed before installing from the tag.
   Its job **preview (x86_64-pc-windows-msvc)** only builds a Windows zip for
   testers and is not part of the release. If only that job failed, the run is
   red, but the release is published if **publish release** succeeded. While
   that job is red, a job that never got a runner is not rerun automatically.

4. After Release succeeds, the Nexus installs that tag on the operator Mac
   with one idempotent command (see
   [Post-release local install](#post-release-local-install)):

   ```sh
   sh scripts/release/install-local.sh --link <symlink> vX.Y.Z
   ```

The release commit and tag belong to this repository. The separate public
checkout and `v<version>-source` marker are retired. Preserve the history
rooted at the cutover root on every later push.

## Full suite gate

`scripts/gate.sh` is the committed build-host gate. From the checkout of
the commit being released on that host, use the configured heavy queue:

```sh
multiverse heavy run --pool local -- sh scripts/gate.sh
```

For remote admission, the operator's SSH command uses the configured
`MULTIVERSE_HEAVY_HOST` and invokes `sh scripts/gate.sh` in that commit's
remote checkout. The remote command must stay in the foreground for the
heavy slot's lifetime. Hosts and checkout paths belong in operator
configuration or environment, outside this repository. There is no private
copy of the gate to maintain.

The gate runs the workspace build, fmt, clippy and tests; the dedicated
`heavy_suite` integration target; conformance; rustdoc with warnings denied;
cargo-deny; the plugin boundary checks with a required CLI; and the offline
local-installer regressions. A failed command stops the gate with a nonzero
exit. Run it on a host outside agent ancestry with the pinned toolchain,
cargo-deny, and Python available. Its fixtures use fake Herdr and service
managers; this command does not deploy or operate the real fleet.

`CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` default to 4 and accept 1 through
4. `CARGO_HOME`, `RUSTUP_HOME`, `CARGO_TARGET_DIR`, and
`CARGO_BUILD_BUILD_DIR` come from the host environment and are left intact.
Use the host's shared toolchain and caches; the gate creates no cache
volumes and embeds no host cache paths.

Each invocation creates its own mode-0700 `mv-gate.*` child under
`MV_GATE_FIXTURE_PARENT` (default `$HOME`). The parent must already exist
and meet the [heavy-suite fixture location rules](../../docs/configuration.md#running-the-heavy_suite-integration-tests).
It must be outside system temp and shared-build trees, with ancestors that
are not group- or world-writable. The gate sets
`MV_HEAVY_SUITE_FIXTURE_ROOT` to that child and
`MV_REQUIRE_HEAVY_SUITE_INTEGRATION=1` for both workspace tests and the
dedicated run, so unavailable integration cannot silently pass. It removes
only its own child on success, failure, or HUP/INT/TERM. SIGKILL or a host
crash can leave that child for the operator to remove. It never removes an
inherited fixture root or a sibling run's directory.

This command produces no signed receipt. The separate
`scripts/ci/gate.sh` and `scripts/ci/verify-gate.sh` receipt contract for
host-held signing remains in effect. GitHub CI and Release use hosted
runners; deploying here means the Nexus runs the local installer after
Release succeeds. The platform archives and `SHA256SUMS` are the release
artifacts; there is no image or self-hosted Actions deployment job.

## Main-ancestor guard

Both entry points require Git and Python 3. The POSIX shell scripts use
Python's standard library to bound Git and its transport/helper process
group on both supported host platforms. Before any build, fixture creation,
installed-binary probe, sweep wait, or install step, they check one source
commit: `HEAD^{commit}` for `scripts/gate.sh`, and
`refs/tags/vX.Y.Z^{commit}` for `scripts/release/install-local.sh`.
Run the installer from a Git checkout containing that local release tag;
a missing tag refuses rather than checking the installer's HEAD instead.
Annotated tags are peeled to their source commit. An older release remains
installable when it is an ancestor of current remote main.

Each non-dry invocation fetches `origin`'s `refs/heads/main` into a unique
`refs/multiverse/deploy-guard/<invocation>/main`, with `--quiet`, `--no-tags`,
and `--no-write-fetch-head`. An empty refmap prevents opportunistic updates
to `origin/main`; pruning, recursive submodule fetches and automatic
maintenance are disabled. Existing tracking refs and `FETCH_HEAD` are not
used as evidence. The guard does not fetch tags.

Git terminal and askpass prompts are disabled. SSH uses `BatchMode=yes`,
`ConnectTimeout=10` and one connection attempt. Each Git command has a
30-second wall-clock limit; a timeout kills only that command's process
group, including its transport helpers. Fetch gets two attempts total,
with a five-second wait before the second. Missing or unreachable remote
main, an exhausted deadline, a commit newer than main, or divergent history
refuses. After a successful fetch, `git merge-base --is-ancestor` must
succeed. The private ref is removed before proceeding; cleanup failure also
refuses. There is no fallback to a stale tracking ref or an offline install.

The guard writes one JSON decision under
`git rev-parse --git-path multiverse-deploy-guard` in the entry point's
checkout. Each filename includes the entry point and a unique invocation
id. The record contains `entry`, `revision`, resolved `commit`, fetched
`main_commit`, `result` (`allowed` or `refused`), `reason` and UTC
`checked_at`. Unresolved commits are null. Refusals are recorded too when
the Git record directory is available. An unwritable record directory
refuses before build or install. These are ancestry decisions, not signed
receipts or proof of a successful gate/install. The operator manages their
retention. Interruption can leave a private ref or incomplete record; later
invocations use fresh unique names and never trust those leftovers.

Installer `--dry-run` prints the planned guard, skips Git and writes no
record. A preview therefore does not establish that a real install would
pass. Even an already-installed release must pass and record a new check
on a non-dry invocation; the install, link and timer operations remain a
no-op after that check. The gate has no dry-run mode.

Offline guard regressions are included in
`python3 -B scripts/release/test_install_local.py`, which the full gate
already runs. They use local temporary remotes and fake install/build
commands, including for accepted gate runs. No real installation or build
is performed by those tests.

## Post-release local install

`scripts/release/install-local.sh` is the cold-start-capable local install
after a GitHub Release is published. `--link` (or `MULTIVERSE_LINK`) is
required and must be an absolute symlink path; there is no default machine
path in the repository. `--dry-run` prints the actions and writes nothing.
`--help` prints usage.

```sh
sh scripts/release/install-local.sh --dry-run --link <symlink> vX.Y.Z
sh scripts/release/install-local.sh --link <symlink> vX.Y.Z
# or: MULTIVERSE_LINK=<symlink> sh scripts/release/install-local.sh vX.Y.Z
```

The script first passes and records the [main-ancestor guard](#main-ancestor-guard)
for the requested release tag, then:

1. Waits until no `multiverse sweep --tick` process is running (timeout
   `MULTIVERSE_SWEEP_WAIT_SECONDS`, default 120).
2. Runs `herdr plugin install BamBam4275-ORG/herdr-multiverse --ref vX.Y.Z --yes`,
   retrying up to 3 attempts on transient git fetch errors (for example
   `invalid index-pack output`).
3. Selects a
   `$HOME/.config/herdr/plugins/github-installations/multiverse-*/*/checkout/bin/multiverse`
   whose `--version` reports exactly `multiverse X.Y.Z`, preferring a newly
   installed checkout over a kept copy. Mtime alone cannot select a rollback
   to an older release. `MULTIVERSE_INSTALL_ROOT` overrides that
   github-installations directory.
4. If no binary reports the requested version, fails before changing the
   link or pruning any install.
5. Atomically re-points `--link` at that binary (`ln -s` to a temporary
   name in the same directory, then `mv`).
6. Runs `<link> timer refresh`. On failure, restores the previous symlink
   text when that target still exists, refreshes the old timer best effort,
   exits 1, and prunes nothing. Without a usable previous target, it reports
   that rollback is unavailable and leaves the new link for recovery.
7. Deletes older install directories under the `multiverse-*` tree, keeping
   the one just installed and the previous one (rollback). It never deletes
   the current link target, and it prints each path it removes.
8. Prints `installed X.Y.Z -> <link>` (exit 0) or a clear error (exit 1).

Restoring the symlink does not restore Herdr's plugin registration. The
installer records `.install-local-recovery` under the install root after a
failed refresh with a usable previous target, forcing the next invocation
to reinstall through Herdr even when the restored link already reports the
requested version. A successful run clears that marker.

Re-running the same version without a recovery marker is a no-op after the
fresh main-ancestor and version checks: it does not call `herdr plugin install`
again, and it does not rewrite the symlink or prune. `HERDR_BIN_PATH` overrides `herdr`
(default `herdr`).
POSIX sh only. Offline regressions: `python3 -B scripts/release/test_install_local.py`.

## Host-held release signing

The local packaging path prepares files for an operator-controlled artifact
endpoint. It makes no network calls and does not build, tag, push, or publish.
The direct-push flow above triggers the GitHub Release workflow. Switching
the artifact endpoint is a separate operator step. The installer verifies
these signed files when a release public key is configured (see "Installer
verification").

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
2. Push the release source, then create and push its annotated `v<version>`
   tag as described above. Packaging accepts lightweight or annotated tags,
   requires the tag locally, and verifies the versions from the committed
   files, independent of working-tree edits.
3. On build hosts, use the pinned toolchains and lockfile to build the four
   targets below. Each archive contains the executable named `multiverse`.
   Build the Linux targets in the image `release.yml` pins for `build-linux`;
   a newer one raises the documented minimum of glibc 2.31.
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

`package.sh --windows-zip PROGRAM_DIR OUTPUT.zip` is separate from that. It packs
`multiverse.exe`, `multiverse-quiet.exe` and both licence files into a flat zip and
writes `OUTPUT.zip.sha256`. Order and times are fixed, so the same programs give the
same bytes (with the same version of Python's zlib). It refuses an existing output,
a link, and a program for another system or subsystem. The four-target packager
never collects this zip, and it needs no tag or receipt, because the zip is a
preview and no release asset.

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
   `scripts/bootstrap-plugin.sh` consumes this layout (below). Replacing the
   GitHub artifact workflow requires a separate endpoint cutover.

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
