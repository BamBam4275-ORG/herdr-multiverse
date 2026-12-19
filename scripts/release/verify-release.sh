#!/bin/sh
# Verify both signed metadata files and all four archives before extraction.
set -eu
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
unsigned=false
if [ "${1:-}" = --unsigned ]; then
    # Internal packaging/signing validation; never a consumer trust decision.
    unsigned=true
    shift
fi
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo "usage: $0 RELEASE_DIR [PUBLIC_KEY]" >&2
    exit 2
fi
release=$(CDPATH='' cd -- "$1" && pwd -P)
public_key=${2:-$SCRIPT_DIR/../../docs/release/keys/release-signing.pub}
if [ "$unsigned" = false ]; then
    command -v minisign >/dev/null 2>&1 || { echo 'verify-release: minisign is required' >&2; exit 2; }
    [ -f "$public_key" ] || { echo 'verify-release: supply the operator-approved release public key' >&2; exit 1; }
    minisign -Vm "$release/RELEASE.json" -p "$public_key" -x "$release/RELEASE.json.minisig"
    minisign -Vm "$release/SHA256SUMS" -p "$public_key" -x "$release/SHA256SUMS.minisig"
fi
python3 - "$release" <<'PY'
import hashlib
import json
from pathlib import Path
import re
import sys

TARGETS = (
    'aarch64-apple-darwin',
    'aarch64-unknown-linux-gnu',
    'x86_64-apple-darwin',
    'x86_64-unknown-linux-gnu',
)


def fail(message):
    sys.exit('verify-release: ' + message)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            fail('duplicate manifest field')
        result[key] = value
    return result


try:
    root = Path(sys.argv[1])
    raw = (root / 'RELEASE.json').read_text()
    data = json.loads(raw, object_pairs_hook=unique_object)
    if not isinstance(data, dict) or list(data) != ['schema_version', 'version', 'tag', 'source_commit', 'targets']:
        fail('invalid manifest fields or order')
    if type(data['schema_version']) is not int or data['schema_version'] != 1:
        fail('unsupported schema version')
    version = data['version']
    if not isinstance(version, str) or not re.fullmatch(r'\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?', version):
        fail('invalid version')
    if data['tag'] != 'v' + version:
        fail('version/tag mismatch')
    if not isinstance(data['source_commit'], str) or not re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', data['source_commit']):
        fail('invalid source commit')
    entries = data['targets']
    if not isinstance(entries, list) or len(entries) != len(TARGETS):
        fail('missing or duplicate target')
    sums = []
    for target, entry in zip(TARGETS, entries):
        if not isinstance(entry, dict) or list(entry) != ['target', 'archive', 'sha256']:
            fail('invalid target entry')
        if entry['target'] != target:
            fail('unsupported, missing, duplicate, or unordered target')
        name = 'multiverse-' + target + '.tar.gz'
        if entry['archive'] != name:
            fail('invalid archive name')
        archive = root / name
        if archive.is_symlink() or not archive.is_file():
            fail('missing or nonregular archive')
        with archive.open('rb') as stream:
            digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        if entry['sha256'] != digest:
            fail('archive hash mismatch')
        sums.append(digest + '  ' + name + '\n')
    if sorted(p.name for p in root.glob('multiverse-*.tar.gz')) != sorted(e['archive'] for e in entries):
        fail('unexpected archive or unsupported target')
    if raw != json.dumps(data, indent=2, ensure_ascii=True) + '\n':
        fail('noncanonical manifest')
    if (root / 'SHA256SUMS').read_text() != ''.join(sums):
        fail('SHA256SUMS does not match manifest')
except (OSError, ValueError, TypeError, KeyError):
    fail('unreadable or malformed release metadata')
PY
# Use the same checksum commands consumers can run by hand.
cd -- "$release"
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c SHA256SUMS
elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -c SHA256SUMS
else
    echo 'verify-release: sha256sum or shasum is required' >&2
    exit 2
fi
