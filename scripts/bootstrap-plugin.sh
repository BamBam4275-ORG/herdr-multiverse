#!/bin/sh
# The plugin's [[build]] entry (herdr-plugin.toml). Runs once, on
# `herdr plugin install`, after the clone and before registration; a nonzero
# exit here aborts the install. `herdr plugin link` never runs [[build]]:
# plugin-action.sh calls this script itself, with "action", as a last-mile
# fallback on a linked checkout's first action.
#
# Order of attempts:
#   1. bin/multiverse already present and its --version matches this
#      manifest's version (a previous download, or a dev `cargo build`) ->
#      no-op, success.
#   2. Download the checksum-verified release archive for this platform from
#      the tagged GitHub Release, verify it against SHA256SUMS, extract,
#      check that the binary runs here (--version), and install it to
#      bin/multiverse.
#   3. Else, if cargo is on PATH, build from source (scripts/build.sh) and
#      install the result to bin/multiverse.
#   4. Else, fail with a clear message: install rustc, or use a tagged
#      release.
#
# Steps 2 and 3 stage the new binary inside bin/ and rename it into place, so
# a concurrent action never runs a partial file and a running binary is never
# overwritten.
#
# POSIX sh only. Never executes anything from a downloaded archive before its
# checksum is verified.
# MULTIVERSE_RELEASE_BASE_URL overrides the versioned asset directory for
# offline mirrors and local release tests (see scripts/tests/README.md).
# MULTIVERSE_RELEASE_ENDPOINT names the operator release endpoint root, which
# serves immutable v<version>/ directories; it is unset by default.
#
# Signed releases (scripts/release/README.md): when a release public key is
# available -- MULTIVERSE_RELEASE_PUBLIC_KEY (a file path), else the
# checkout's docs/release/keys/release-signing.pub -- verification is
# mandatory. Step 2 then also downloads RELEASE.json, SHA256SUMS and both
# .minisig files; checks both signatures with minisign, then the archive
# against SHA256SUMS, then that RELEASE.json names this version, tag, target
# triple, archive and hash; and only then extracts. Any missing file,
# missing minisign, or failed check refuses the archive and goes to step 3.
# The signed path never runs gh. An operator endpoint without a key refuses
# archives and goes to step 3. Without a key, an explicit BASE_URL mirror or
# the default GitHub download keeps checksum-only verification and a notice.
#
# Provenance: GitHub Releases attach a SLSA build provenance attestation
# (see .github/workflows/release.yml). SHA256SUMS is same-origin as the
# tarball, so a compromised GitHub release pair would still checksum-verify.
# When `gh` is on PATH and MULTIVERSE_RELEASE_BASE_URL is unset (the default
# GitHub download), this script runs `gh attestation verify` on the archive
# after the checksum check. Checksums already passed, so a missing or
# unusable `gh` (too old, unauthenticated, offline, or a release with no
# attestation) prints a warning and keeps the archive. The release binary
# is refused only when `gh` positively reports that the artifact does not
# match its attestation; the cargo source fallback still runs. Missing
# `gh` is not a failure. A custom MULTIVERSE_RELEASE_BASE_URL (offline
# mirror / tests) skips attestation because those assets have no GitHub
# attestation.
set -eu

CALLER=${1:-install}
if [ "$CALLER" = "action" ]; then
    RETRY_HINT="retry the action"
else
    RETRY_HINT="re-run 'herdr plugin install'"
fi

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PLUGIN_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
MANIFEST="$PLUGIN_ROOT/herdr-plugin.toml"
BIN_DIR="$PLUGIN_ROOT/bin"
BIN="$BIN_DIR/multiverse"
STAGED="$BIN_DIR/.multiverse.new.$$"
REPO="BamBam4275-ORG/herdr-multiverse"

if [ ! -f "$MANIFEST" ]; then
    echo "bootstrap-plugin: $MANIFEST not found — run this script from inside the plugin checkout" >&2
    exit 1
fi

VERSION=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)"[[:space:]]*$/\1/p' "$MANIFEST" | head -n1)
if [ -z "$VERSION" ]; then
    echo "bootstrap-plugin: could not read 'version' from $MANIFEST" >&2
    exit 1
fi

# Step 1: an existing binary of the right version is already enough.
if [ -x "$BIN" ]; then
    CURRENT=$("$BIN" --version 2>/dev/null || true)
    if [ "$CURRENT" = "multiverse $VERSION" ]; then
        echo "bootstrap-plugin: bin/multiverse already at $VERSION, nothing to do"
        exit 0
    fi
fi

# Map uname -s/-m to the four published release triples. Reject anything
# else rather than guessing.
OS=$(uname -s)
ARCH=$(uname -m)
case "$OS" in
Darwin)
    case "$ARCH" in
    arm64) TRIPLE="aarch64-apple-darwin" ;;
    x86_64) TRIPLE="x86_64-apple-darwin" ;;
    *) TRIPLE="" ;;
    esac
    ;;
Linux)
    case "$ARCH" in
    aarch64) TRIPLE="aarch64-unknown-linux-gnu" ;;
    x86_64) TRIPLE="x86_64-unknown-linux-gnu" ;;
    *) TRIPLE="" ;;
    esac
    ;;
*)
    TRIPLE=""
    ;;
esac

RELEASE_PUBLIC_KEY=""
if [ -n "${MULTIVERSE_RELEASE_PUBLIC_KEY:-}" ]; then
    # An explicitly configured key that is missing still makes verification
    # mandatory: it fails closed rather than downgrading to checksums only.
    RELEASE_PUBLIC_KEY=$MULTIVERSE_RELEASE_PUBLIC_KEY
elif [ -f "$PLUGIN_ROOT/docs/release/keys/release-signing.pub" ]; then
    RELEASE_PUBLIC_KEY="$PLUGIN_ROOT/docs/release/keys/release-signing.pub"
fi
# To make the operator endpoint the default, put its URL after ":-" here.
RELEASE_ENDPOINT=${MULTIVERSE_RELEASE_ENDPOINT:-}

DOWNLOAD_OK=0
DOWNLOAD_ERROR=""
DOWNLOAD_UNREACHABLE=0
RUN_FAILURE=""
SIGNED_FAILURE=""
if [ -n "$RELEASE_ENDPOINT" ] && [ -z "${MULTIVERSE_RELEASE_BASE_URL:-}" ] && [ -z "$RELEASE_PUBLIC_KEY" ]; then
    SIGNED_FAILURE="a release endpoint is configured but no release public key is available; refusing unsigned archives"
    echo "bootstrap-plugin: $SIGNED_FAILURE" >&2
elif [ -n "$TRIPLE" ]; then
    DOWNLOADER=""
    if command -v curl >/dev/null 2>&1; then
        DOWNLOADER="curl"
    elif command -v wget >/dev/null 2>&1; then
        DOWNLOADER="wget"
    fi

    if [ -z "$DOWNLOADER" ] && [ -n "$RELEASE_PUBLIC_KEY" ]; then
        SIGNED_FAILURE="curl or wget is required to download the signed release"
    fi

    if [ -n "$DOWNLOADER" ]; then
        TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/multiverse-bootstrap.XXXXXX")
        trap 'rm -rf "$TMP_DIR"; rm -f "$STAGED"' EXIT

        ARCHIVE="multiverse-$TRIPLE.tar.gz"
        GITHUB_DEFAULT=0
        if [ -n "${MULTIVERSE_RELEASE_BASE_URL:-}" ]; then
            BASE_URL=$MULTIVERSE_RELEASE_BASE_URL
        elif [ -n "$RELEASE_ENDPOINT" ]; then
            BASE_URL="${RELEASE_ENDPOINT%/}/v$VERSION"
        else
            BASE_URL="https://github.com/$REPO/releases/download/v$VERSION"
            GITHUB_DEFAULT=1
        fi
        BASE_URL="${BASE_URL%/}"
        ARCHIVE_URL="$BASE_URL/$ARCHIVE"
        SUMS_URL="$BASE_URL/SHA256SUMS"

        fetch() {
            # fetch <url> <dest>: on failure, DOWNLOAD_ERROR says why. The
            # limits stop a dead connection from hanging the install; a slow
            # one that still makes progress has 15 minutes per file.
            FETCH_STATUS=0
            if [ "$DOWNLOADER" = "curl" ]; then
                curl --fail --location --silent --show-error \
                    --connect-timeout 20 --speed-limit 1 --speed-time 60 --max-time 900 \
                    --output "$2" "$1" 2>"$TMP_DIR/fetch.log" || FETCH_STATUS=$?
            else
                # No --quiet: it would hide the reason. wget has no total
                # limit, so bound each stall and the number of attempts.
                wget --timeout=60 --tries=2 --output-document="$2" "$1" 2>"$TMP_DIR/fetch.log" || FETCH_STATUS=$?
            fi
            if [ "$FETCH_STATUS" -ne 0 ]; then
                DOWNLOAD_ERROR=$(awk 'NF && !/^(Giving up|Retrying)/ { line = $0 } END { print line }' "$TMP_DIR/fetch.log")
                DOWNLOAD_ERROR="$1: ${DOWNLOAD_ERROR:-$DOWNLOADER exited $FETCH_STATUS}"
                # Only an answer that the file is not there (an HTTP error,
                # or a missing file:// path) means there is no such release.
                case "$DOWNLOADER:$FETCH_STATUS" in
                curl:22|curl:37|wget:8) ;;
                *) DOWNLOAD_UNREACHABLE=1 ;;
                esac
                return 1
            fi
        }

        sha256_of() {
            # sha256_of <file>: prints the hex digest, or nothing without a tool.
            if command -v sha256sum >/dev/null 2>&1; then
                sha256sum "$1" | awk '{print $1}'
            elif command -v shasum >/dev/null 2>&1; then
                shasum -a 256 "$1" | awk '{print $1}'
            fi
        }

        install_archive() {
            # Extract only after every check on the archive has passed.
            EXTRACT_DIR="$TMP_DIR/extracted"
            mkdir -p "$EXTRACT_DIR"
            if tar -xzf "$TMP_DIR/$ARCHIVE" -C "$EXTRACT_DIR" && [ -f "$EXTRACT_DIR/multiverse" ]; then
                mkdir -p "$BIN_DIR"
                chmod 0755 "$EXTRACT_DIR/multiverse"
                mv -f "$EXTRACT_DIR/multiverse" "$STAGED"
                # Run it from bin/, not the temp directory, which may be noexec.
                if "$STAGED" --version >/dev/null 2>&1; then
                    mv -f "$STAGED" "$BIN"
                    DOWNLOAD_OK=1
                else
                    rm -f "$STAGED"
                    RUN_FAILURE="the release binary from $ARCHIVE does not run on this host"
                    echo "bootstrap-plugin: $RUN_FAILURE — not installing it" >&2
                fi
            fi
        }

        verify_signed() {
            # Same minisign checks as scripts/release/verify-release.sh, for the
            # one archive this platform needs. Sets SIGNED_FAILURE on refusal.
            if [ ! -f "$RELEASE_PUBLIC_KEY" ]; then
                SIGNED_FAILURE="release public key $RELEASE_PUBLIC_KEY is not a file"
                return 1
            fi
            if ! command -v minisign >/dev/null 2>&1; then
                SIGNED_FAILURE="minisign is required to verify signed releases but is not on PATH"
                return 1
            fi
            for METADATA in RELEASE.json SHA256SUMS; do
                if ! minisign -Vm "$TMP_DIR/$METADATA" -p "$RELEASE_PUBLIC_KEY" -x "$TMP_DIR/$METADATA.minisig" >"$TMP_DIR/minisign.log" 2>&1; then
                    SIGNED_FAILURE="invalid signature on $METADATA"
                    return 1
                fi
            done
            EXPECTED=$(awk -v f="$ARCHIVE" '{ name = $2; sub(/^\*/, "", name); if (name == f) print $1 }' "$TMP_DIR/SHA256SUMS" 2>/dev/null | head -n1)
            ACTUAL=$(sha256_of "$TMP_DIR/$ARCHIVE")
            if [ -z "$ACTUAL" ]; then
                SIGNED_FAILURE="sha256sum or shasum is required"
                return 1
            elif [ -z "$EXPECTED" ]; then
                SIGNED_FAILURE="SHA256SUMS has no entry for $ARCHIVE"
                return 1
            elif [ "$ACTUAL" != "$EXPECTED" ]; then
                SIGNED_FAILURE="checksum mismatch for $ARCHIVE"
                return 1
            fi
            # RELEASE.json is canonical (two-space JSON in a fixed key order;
            # see scripts/release/README.md), so exact lines identify it.
            MANIFEST_PROBLEM=$(awk -v version="$VERSION" -v triple="$TRIPLE" -v archive="$ARCHIVE" -v sha="$ACTUAL" '
                $0 == "  \"schema_version\": 1," { schema++ }
                $0 == "  \"version\": \"" version "\"," { ver++ }
                $0 == "  \"tag\": \"v" version "\"," { tag++ }
                /^      "target": / { entry = ($0 == "      \"target\": \"" triple "\","); tgt += entry; next }
                entry && $0 == "      \"archive\": \"" archive "\"," { arc++; next }
                entry && $0 == "      \"sha256\": \"" sha "\"" { sum++; entry = 0 }
                END {
                    if (schema != 1) print "RELEASE.json has an unsupported schema"
                    else if (ver != 1 || tag != 1) print "RELEASE.json does not name version " version " (tag v" version ")"
                    else if (tgt != 1) print "RELEASE.json does not name target " triple
                    else if (arc != 1 || sum != 1) print "RELEASE.json does not name " archive " with its hash"
                }' "$TMP_DIR/RELEASE.json" 2>/dev/null) || MANIFEST_PROBLEM="RELEASE.json is unreadable"
            if [ -n "$MANIFEST_PROBLEM" ]; then
                SIGNED_FAILURE=$MANIFEST_PROBLEM
                return 1
            fi
            return 0
        }

        if [ -n "$RELEASE_PUBLIC_KEY" ]; then
            if fetch "$ARCHIVE_URL" "$TMP_DIR/$ARCHIVE" \
                && fetch "$SUMS_URL" "$TMP_DIR/SHA256SUMS" \
                && fetch "$BASE_URL/RELEASE.json" "$TMP_DIR/RELEASE.json" \
                && fetch "$BASE_URL/RELEASE.json.minisig" "$TMP_DIR/RELEASE.json.minisig" \
                && fetch "$SUMS_URL.minisig" "$TMP_DIR/SHA256SUMS.minisig"; then
                if verify_signed; then
                    install_archive
                    if [ "$DOWNLOAD_OK" != "1" ] && [ -z "$RUN_FAILURE" ]; then
                        SIGNED_FAILURE="$ARCHIVE has no multiverse executable"
                    fi
                fi
            else
                SIGNED_FAILURE="could not download the signed release files from $BASE_URL"
            fi
            if [ -n "$SIGNED_FAILURE" ]; then
                echo "bootstrap-plugin: signed release verification failed: $SIGNED_FAILURE — refusing release binary" >&2
            fi
        else
            echo "bootstrap-plugin: signed release verification is not configured (no release public key); using checksum verification only" >&2
            if fetch "$ARCHIVE_URL" "$TMP_DIR/$ARCHIVE" \
                && fetch "$SUMS_URL" "$TMP_DIR/SHA256SUMS"; then
                EXPECTED=$(awk -v f="$ARCHIVE" '{ name = $2; sub(/^\*/, "", name); if (name == f) print $1 }' "$TMP_DIR/SHA256SUMS" 2>/dev/null | head -n1)
                if [ -n "$EXPECTED" ]; then
                    ACTUAL=$(sha256_of "$TMP_DIR/$ARCHIVE")
                    if [ -n "$ACTUAL" ] && [ "$ACTUAL" = "$EXPECTED" ]; then
                        ATTEST_OK=1
                        if [ "$GITHUB_DEFAULT" = "1" ] && command -v gh >/dev/null 2>&1; then
                            ATTEST_LOG="$TMP_DIR/attestation.log"
                            if ! gh attestation verify --help >/dev/null 2>&1; then
                                echo "bootstrap-plugin: gh is too old for provenance attestation; checksum already verified — continuing with $ARCHIVE" >&2
                            else
                                ATTEST_STATUS=0
                                gh attestation verify "$TMP_DIR/$ARCHIVE" --repo "$REPO" >"$ATTEST_LOG" 2>&1 || ATTEST_STATUS=$?
                                if [ "$ATTEST_STATUS" -eq 0 ]; then
                                    :
                                elif grep -q -e 'Verification failed' -e 'does not match' "$ATTEST_LOG"; then
                                    echo "bootstrap-plugin: GitHub provenance attestation does not match for $ARCHIVE — refusing release binary" >&2
                                    ATTEST_OK=0
                                elif [ "$ATTEST_STATUS" -eq 4 ] || grep -qi -e 'authentication required' -e 'gh auth login' -e 'not logged in' "$ATTEST_LOG"; then
                                    echo "bootstrap-plugin: gh is not authenticated; checksum already verified — continuing with $ARCHIVE" >&2
                                elif grep -qi -e 'unknown command' -e 'not a gh command' "$ATTEST_LOG"; then
                                    echo "bootstrap-plugin: gh is too old for provenance attestation; checksum already verified — continuing with $ARCHIVE" >&2
                                elif grep -qi -e 'no attestations found' -e 'HTTP 404' "$ATTEST_LOG"; then
                                    echo "bootstrap-plugin: release has no provenance attestation; checksum already verified — continuing with $ARCHIVE" >&2
                                elif grep -qi -e 'failed to fetch' -e 'connection refused' -e 'network' -e 'timeout' -e 'Could not resolve' -e 'Temporary failure in name resolution' -e 'offline' "$ATTEST_LOG"; then
                                    echo "bootstrap-plugin: could not reach GitHub to verify provenance; checksum already verified — continuing with $ARCHIVE" >&2
                                else
                                    echo "bootstrap-plugin: provenance attestation unusable; checksum already verified — continuing with $ARCHIVE" >&2
                                fi
                            fi
                        fi
                        if [ "$ATTEST_OK" = "1" ]; then
                            install_archive
                        fi
                    elif [ -n "$ACTUAL" ]; then
                        echo "bootstrap-plugin: checksum mismatch for $ARCHIVE — refusing release binary" >&2
                    fi
                fi
            fi
        fi

        if [ -n "$DOWNLOAD_ERROR" ]; then
            echo "bootstrap-plugin: release download failed: $DOWNLOAD_ERROR" >&2
        fi

        rm -rf "$TMP_DIR"
        trap - EXIT
    fi
fi

if [ "$DOWNLOAD_OK" = "1" ]; then
    echo "bootstrap-plugin: installed bin/multiverse $VERSION ($TRIPLE) from release"
    exit 0
fi

# Step 3: build from source.
if command -v cargo >/dev/null 2>&1; then
    if "$SCRIPT_DIR/build.sh"; then
        # Cargo names the executable it built, wherever CARGO_TARGET_DIR or a
        # configured target directory put it. Everything is already compiled,
        # so this second call only reports.
        BUILT=$(cd "$PLUGIN_ROOT" && cargo build --release --locked -p mv-cli --message-format=json 2>/dev/null \
            | sed -n 's/.*"executable":"\([^"]*\/multiverse\)".*/\1/p' | awk '{ line = $0 } END { print line }') || BUILT=""
        [ -n "$BUILT" ] || BUILT="$PLUGIN_ROOT/target/release/multiverse"
        if [ -f "$BUILT" ]; then
            mkdir -p "$BIN_DIR"
            trap 'rm -f "$STAGED"' EXIT
            cp -f "$BUILT" "$STAGED"
            chmod +x "$STAGED"
            mv -f "$STAGED" "$BIN"
            echo "bootstrap-plugin: built bin/multiverse $VERSION from source with cargo"
            exit 0
        fi
        echo "bootstrap-plugin: cargo build succeeded but $BUILT is missing — ${RETRY_HINT}" >&2
        exit 1
    fi
    echo "bootstrap-plugin: 'cargo build' failed — ${RETRY_HINT}" >&2
    exit 1
fi

if [ -n "$SIGNED_FAILURE" ]; then
    echo "bootstrap-plugin: refused the release archive ($SIGNED_FAILURE) and no cargo found on PATH; nothing was installed — check minisign, MULTIVERSE_RELEASE_PUBLIC_KEY and the release endpoint (docs/install.md), or install rustc (https://rustup.rs), then ${RETRY_HINT}" >&2
    exit 1
fi
if [ -n "$RUN_FAILURE" ]; then
    echo "bootstrap-plugin: $RUN_FAILURE and no cargo found on PATH; nothing was installed — install rustc (https://rustup.rs), then ${RETRY_HINT}" >&2
    exit 1
fi
if [ "$DOWNLOAD_UNREACHABLE" = "1" ]; then
    echo "bootstrap-plugin: could not download the release binary for $TRIPLE and no cargo found on PATH — check the network and the release URL, install rustc (https://rustup.rs) or use a tagged release, then ${RETRY_HINT}" >&2
    exit 1
fi
echo "bootstrap-plugin: no release binary available for this platform and no cargo found on PATH — install rustc (https://rustup.rs) or use a tagged release, then ${RETRY_HINT}" >&2
exit 1
