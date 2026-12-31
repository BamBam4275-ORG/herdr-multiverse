# Release bootstrap checks

Run `python3 scripts/test_plugin.py` for the fast plugin, bootstrap, and
private-names tests: `test_bootstrap.py` and `test_private_names.py` are
both loaded by that script's `load_tests`, alongside the plugin boundary
tests in `scripts/test_plugin.py` itself. `load_tests` also loads
`RealReleaseTests` from `test_release.py` there, skipping its two
build-dependent tests (`test_missing_release_builds_from_source`,
`test_each_packaged_target_installs_exact_binary`) with a clear reason —
they need a real macOS cargo/rustup toolchain and network access that only
running `test_release.py` directly (below) sets up. Everything else
`RealReleaseTests` inherits from `BootstrapTests` runs against the same
fake-release fixture, so it is covered by the fast, required check too.

The boundary fixtures execute the literal manifest argv through
`plugin_standin.py`, installed as their temporary `bin/multiverse`. It routes
plugin words to the retained scripts and ordinary CLI words to each test's
`fixture-cli`. These checks cover wiring and retained script behavior; they
do not claim to execute Rust. The real-binary suite below provides that proof.
Missing `bin/multiverse` now fails before launch for every runtime entrypoint;
the old script's bootstrap test stays until the scripts are removed.
The install rehearsal test uses a local git fixture with previous/current
manifests and a fake build hook, then checks install, update, retained files,
and old event calls without network or compilation.

`test_plugin_parity.py` (also loaded by `scripts/test_plugin.py`) runs
`plugin-action.sh`, `inspect-task.sh`, `reclaim-preview.sh`,
`open-dashboard.sh`, `open-pickers.sh`, `dashboard-pane.sh`,
`pickers-pane.sh` and `reconcile-event.sh` and the matching `multiverse plugin` commands of the built
binary, each in a fresh copy of the same folder on a fake Herdr, and requires
equal exit codes, output, Herdr calls and files. It also runs every literal
runtime manifest command from the installed fixture, requiring an installed
executable and a recognized plugin verb, pane, action word, and flags (usage
exit 2 fails). For an event the lock file of
the command and the modes of the stamps may differ. The pane cases type at a
pseudo-terminal and compare the environment of the shell that is left. It
finds the binary as the other real-CLI tests do, and without one it fails in
CI or under `MV_TEST_PLUGIN_REQUIRE_CLI=1` and skips elsewhere.

The bootstrap tests use local `file://` assets, a fixed tool allowlist without
cargo, and temporary plugin roots containing spaces and apostrophes. They
cover verified installation, repeat installation, bad/missing checksums,
source fallback, a verified binary that cannot run on the host, replacement
by rename, recovery instructions when neither release nor cargo is available, and stub-`gh` provenance cases on the default GitHub URL (too
old, unauthenticated, offline, missing attestation, mismatch, success).
Cargo is a fixture in this fast check.

`test_bootstrap_signed.py` (also loaded by `scripts/test_plugin.py`)
covers the signed-release path against a `file://` mirror or a local
`http.server` on `127.0.0.1`, with `gh` and cargo absent: valid install,
invalid or missing signatures, checksum mismatch, a signed manifest naming
another version, tag or target, a redirect to another artifact, an
unreachable mirror, missing `minisign` or key, the cargo fallback, the
no-cargo message, existing and stale binaries, all four target triples, and
the unchanged no-key path. Policy tests use an argv-recording fake
`minisign`; real-key tests skip only when `minisign` is absent and
`MV_TEST_REQUIRE_MINISIGN` is unset.

`test_private_names.py` covers `check-private-names.sh`'s `git grep` ERE
validation, including that an invalid ERE exits 2 with a message rather
than silently passing. A deny-list that is set but missing or empty also
exits 2; only an unset `MV_PRIVATE_NAMES` skips.

On macOS, run the real release path from the repository root:

```sh
PATH="$HOME/.cargo/bin:$PATH" python3 scripts/tests/test_release.py
shellcheck scripts/*.sh
```

This is also the command on a macOS host with Python 3.11+, Xcode command
line tools, curl, and the pinned Rust toolchain. It installs missing Rust
targets with rustup, builds both Apple architectures using `scripts/build.sh`,
and reproduces the darwin packaging of `.github/workflows/release.yml`: an
archive containing just `multiverse`, one SHA-256 sidecar per archive, and
an aggregate `SHA256SUMS`. GitHub Actions CI itself runs that packaging on
the self-hosted ARM Mac runner; this script is the local equivalent.
Packaging sets `COPYFILE_DISABLE=1` to omit macOS AppleDouble metadata files.
Linux targets are included only when their GNU cross compiler already exists
on PATH. Builds use two cargo jobs by default (`CARGO_BUILD_JOBS` can override).

The test installs each archive through the real bootstrap hook using a local
`file://` release directory and compares the installed binary byte for byte.
The native binary must run `--version`. The hook installs only a binary that
runs on the host, so for another architecture the test expects an install
where the host can execute it (Rosetta) and a refusal naming that archive
where it cannot; Rosetta is unnecessary. It corrupts checksums and
requires refusal with no installed binary. It removes the release directory
and performs a real cargo fallback from a fresh source copy without build
artifacts, then checks the clear error when cargo is unavailable as well.
Temporary sources, archives, HOME, project, config, state, and fake Herdr are
removed automatically. Only ignored `target/` build output remains. Nothing
is published or installed into Herdr.

`MULTIVERSE_RELEASE_BASE_URL` overrides the bootstrap hook's **versioned asset
directory**. It must contain `multiverse-<target-triple>.tar.gz` and
`SHA256SUMS`; a trailing slash is accepted. The default remains the manifest
version's GitHub release URL. Use `file:///absolute/path/to/dist` for a local
test or an HTTPS mirror for a private distribution. An override selects the
trust source for both archive and checksum. Checksum mismatches print a
diagnostic and refuse that archive; the existing cargo fallback still runs
when available. Neither download nor extraction executes the payload before
verification.
