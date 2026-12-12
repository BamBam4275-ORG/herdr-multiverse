#!/bin/sh
# Package already-built archives. No builds, network, signing, or publication.
set -eu
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
exec python3 - "$SCRIPT_DIR" "$@" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

scripts = Path(sys.argv[1])
repo = scripts.parent.parent
TARGETS = (
    'aarch64-apple-darwin',
    'aarch64-unknown-linux-gnu',
    'x86_64-apple-darwin',
    'x86_64-unknown-linux-gnu',
)


def fail(message):
    sys.exit('package: ' + message)


def git(*args):
    return subprocess.check_output(['git', '-C', str(repo), *args], stderr=subprocess.DEVNULL).decode().strip()


def source_and_gate(version, commit):
    if not re.fullmatch(r'\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?', version):
        fail('version must omit the v prefix')
    if not re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', commit):
        fail('source commit must be a full lowercase object ID')
    try:
        if git('rev-parse', '--verify', 'refs/tags/v' + version + '^{commit}') != commit:
            fail('version/tag source commit mismatch')
        cargo = tomllib.loads(git('show', commit + ':Cargo.toml'))
        plugin = tomllib.loads(git('show', commit + ':herdr-plugin.toml'))
        if cargo['workspace']['package']['version'] != version or plugin['version'] != version:
            fail('version/tag manifest mismatch')
    except (subprocess.CalledProcessError, ValueError, KeyError):
        fail('cannot resolve release tag or committed versions')
    # PUBLIC_KEY and receipt location follow verify-gate.sh's existing env contract.
    subprocess.run(['sh', str(scripts.parent / 'ci/verify-gate.sh'), commit], check=True)


try:
    args = sys.argv[2:]
    if len(args) == 2 and args[0] == '--check':
        root = Path(args[1]).resolve()
        subprocess.run(['sh', str(scripts / 'verify-release.sh'), '--unsigned', str(root)], check=True)
        data = json.loads((root / 'RELEASE.json').read_text())
        source_and_gate(data['version'], data['source_commit'])
        sys.exit(0)
    if len(args) != 4:
        fail('usage: package.sh VERSION COMMIT ARCHIVE_DIR OUTPUT_DIR')
    version, commit, archive_dir, output_dir = args
    source_and_gate(version, commit)
    source = Path(archive_dir).resolve()
    output = Path(output_dir).absolute()
    if output.exists() or output.is_symlink():
        fail('immutable output already exists')
    expected = ['multiverse-' + target + '.tar.gz' for target in TARGETS]
    # Recursing also catches duplicate targets in build-host subdirectories.
    archives = list(source.rglob('*.tar.gz'))
    names = [path.name for path in archives]
    if len(names) != len(set(names)):
        fail('duplicate target archive')
    if sorted(names) != sorted(expected):
        fail('unsupported or missing target archive')
    if any(path.is_symlink() or not path.is_file() for path in archives):
        fail('archives must be regular files')
    by_name = {path.name: path for path in archives}
    output.parent.mkdir(parents=True, exist_ok=True)
    # A sibling lock serializes cooperative packagers without reserving a partial
    # release directory. Existing outputs, including identical releases, refuse.
    lock = output.with_name('.' + output.name + '.lock')
    lock.mkdir()
    try:
        if output.exists() or output.is_symlink():
            fail('immutable output already exists')
        with tempfile.TemporaryDirectory(prefix='.release-', dir=output.parent) as temp:
            stage = Path(temp) / 'release'
            stage.mkdir()
            entries = []
            sums = []
            for target, name in zip(TARGETS, expected):
                dest = stage / name
                shutil.copyfile(by_name[name], dest)
                with dest.open('rb') as stream:
                    digest = hashlib.file_digest(stream, 'sha256').hexdigest()
                entries.append({'target': target, 'archive': name, 'sha256': digest})
                sums.append(digest + '  ' + name + '\n')
            manifest = {'schema_version': 1, 'version': version, 'tag': 'v' + version,
                        'source_commit': commit, 'targets': entries}
            (stage / 'RELEASE.json').write_text(json.dumps(manifest, indent=2) + '\n')
            (stage / 'SHA256SUMS').write_text(''.join(sums))
            subprocess.run(['sh', str(scripts / 'verify-release.sh'), '--unsigned', str(stage)], check=True)
            os.rename(stage, output)
    finally:
        lock.rmdir()
    print('package: prepared release v' + version)
except subprocess.CalledProcessError:
    fail('release or gate verification failed')
except (OSError, ValueError, TypeError, KeyError):
    fail('cannot read inputs or create immutable release output')
PY
