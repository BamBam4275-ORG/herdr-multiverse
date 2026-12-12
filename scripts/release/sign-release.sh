#!/bin/sh
# Run only on the signing host. Secret file paths never enter minisign argv.
set +x
set -eu
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
[ "$#" -eq 1 ] || { echo "usage: $0 RELEASE_DIR" >&2; exit 2; }
release=$(CDPATH='' cd -- "$1" && pwd -P)
command -v minisign >/dev/null 2>&1 || { echo 'sign-release: minisign is required' >&2; exit 2; }
# Read the environment inside Python; even permission-check argv omit secrets.
python3 - <<'PY'
import os
import stat
import sys
for name, required in [('MV_RELEASE_SIGNING_KEY_FILE', True), ('MV_RELEASE_PASSPHRASE_FILE', False)]:
    path = os.environ.get(name, '')
    if not path and not required:
        continue
    try:
        info = os.lstat(path)
        if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_uid != os.geteuid():
            raise ValueError()
        with open(path, 'rb'):
            pass
    except (OSError, ValueError):
        sys.exit('sign-release: secret must be an owner-only regular file (' + name + ')')
PY
[ ! -e "$release/RELEASE.json.minisig" ] && [ ! -e "$release/SHA256SUMS.minisig" ] || {
    echo 'sign-release: immutable signatures already exist' >&2; exit 1;
}
# Recheck hashes, source tag/versions and the exact commit's signed gate receipt.
sh "$SCRIPT_DIR/package.sh" --check "$release"
mkdir "$release/.sign-lock" || { echo 'sign-release: signing lock exists' >&2; exit 1; }
stage=
cleanup() { [ -z "$stage" ] || rm -rf -- "$stage"; rmdir "$release/.sign-lock"; }
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
stage=$(mktemp -d "$release/.sign.XXXXXX")
cp "$release/RELEASE.json" "$stage/RELEASE.json"
cp "$release/SHA256SUMS" "$stage/SHA256SUMS"
# FD 3 carries the key; stdin carries only an optional file-held passphrase.
# Suppress tool diagnostics because they may quote a private key's pathname.
if (
    for metadata in RELEASE.json SHA256SUMS; do
        (
            exec 3< "$MV_RELEASE_SIGNING_KEY_FILE"
            if [ -n "${MV_RELEASE_PASSPHRASE_FILE:-}" ]; then
                exec < "$MV_RELEASE_PASSPHRASE_FILE"
            else
                exec < /dev/null
            fi
            minisign -S -s /dev/fd/3 -m "$stage/$metadata" -x "$stage/$metadata.minisig"
        ) || exit 1
    done
) >/dev/null 2>&1; then
    # Catch archive/metadata changes during signing before exposing signatures.
    sh "$SCRIPT_DIR/package.sh" --check "$release"
    cmp -s "$stage/RELEASE.json" "$release/RELEASE.json" &&
    cmp -s "$stage/SHA256SUMS" "$release/SHA256SUMS" || {
        echo 'sign-release: metadata changed during signing' >&2; exit 1;
    }
    ln "$stage/RELEASE.json.minisig" "$release/RELEASE.json.minisig"
    if ! ln "$stage/SHA256SUMS.minisig" "$release/SHA256SUMS.minisig"; then
        rm -f -- "$release/RELEASE.json.minisig"
        exit 1
    fi
else
    echo 'sign-release: signing failed; no signatures published' >&2
    exit 1
fi
printf '%s\n' 'sign-release: signed release metadata; verify before publication'
