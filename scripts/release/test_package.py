#!/usr/bin/env python3
"""Offline release policy tests and optional real minisign cryptographic tests.

Only throwaway keys and synthetic source repositories are used. No builds or
network calls. MV_TEST_REQUIRE_MINISIGN=1 makes missing minisign a failure.
"""
from datetime import datetime, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

REPO = Path(__file__).resolve().parents[2]
HAVE_MINISIGN = shutil.which('minisign') is not None
TARGETS = ('aarch64-apple-darwin', 'aarch64-unknown-linux-gnu',
           'x86_64-apple-darwin', 'x86_64-unknown-linux-gnu')
COMMANDS = (
    ('cargo-build', 'cargo build --workspace --locked'),
    ('cargo-fmt', 'cargo fmt --all -- --check'),
    ('cargo-clippy', 'cargo clippy --workspace --all-targets --all-features --locked -- -D warnings'),
    ('cargo-test', 'cargo test --workspace --all-features --locked --no-fail-fast'),
    ('conformance', 'python3 conformance/run_all.py'),
    ('cargo-doc', 'RUSTDOCFLAGS=-D warnings cargo doc --workspace --all-features --no-deps --locked'),
    ('cargo-deny', 'cargo deny check'),
    ('test-plugin', 'MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py'),
    ('private-names', 'sh scripts/check-private-names.sh'),
)

# The shim exercises policy and exact exec argv on every host. It is not used
# as evidence for cryptographic verification; RealMinisignTests use the tool.
MINISIGN_SHIM = r'''#!/usr/bin/env python3
import hashlib
import json
import os
from pathlib import Path
import sys
args = sys.argv[1:]
with open(os.environ['ARGV_LOG'], 'a') as log:
    log.write(json.dumps(args) + '\n')
def value(flag):
    return args[args.index(flag) + 1]
m = Path(value('-m') if '-m' in args else value('-Vm'))
x = Path(value('-x'))
if '-S' in args:
    key = Path(value('-s')).read_bytes()
    password = sys.stdin.read()
    if os.environ.get('EXPECT_PASSWORD') and password != os.environ['EXPECT_PASSWORD']:
        sys.exit(1)
    if os.environ.get('FAIL_SIGN') and m.name == 'SHA256SUMS':
        sys.exit(1)
    x.write_text(hashlib.sha256(key + m.read_bytes()).hexdigest())
    if os.environ.get('MUTATE_ARCHIVE'):
        with open(os.environ['MUTATE_ARCHIVE'], 'ab') as stream:
            stream.write(b'changed during signing')
    if os.environ.get('MUTATE_METADATA'):
        Path(os.environ['MUTATE_METADATA']).write_text('{}\n')
    sys.exit(0)
if '-Vm' in args:
    key = Path(value('-p')).read_bytes()
    sys.exit(0 if x.read_text() == hashlib.sha256(key + m.read_bytes()).hexdigest() else 1)
sys.exit(2)
'''


class _Fixture(unittest.TestCase):
    REAL = False

    def setUp(self):
        if self.REAL and not HAVE_MINISIGN:
            required = os.environ.get('MV_TEST_REQUIRE_MINISIGN', '').strip().lower()
            if required and required not in ('0', 'false'):
                self.fail('minisign is required by MV_TEST_REQUIRE_MINISIGN')
            self.skipTest('minisign is absent; set MV_TEST_REQUIRE_MINISIGN=1 to fail instead')
        self.temp = tempfile.TemporaryDirectory(prefix='mv-release-test-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / 'repo'
        self.scripts = self.repo / 'scripts/release'
        self.scripts.mkdir(parents=True)
        (self.repo / 'scripts/ci').mkdir()
        for name in ('package.sh', 'sign-release.sh', 'verify-release.sh'):
            shutil.copy2(REPO / 'scripts/release' / name, self.scripts / name)
        shutil.copy2(REPO / 'scripts/ci/verify-gate.sh', self.repo / 'scripts/ci/verify-gate.sh')
        (self.repo / 'Cargo.toml').write_text('[workspace.package]\nversion = "1.2.3"\n')
        (self.repo / 'herdr-plugin.toml').write_text('version = "1.2.3"\n')
        self.tools = self.root / 'tools'
        self.tools.mkdir()
        self.home = self.root / 'home'
        self.home.mkdir()
        self.log = self.root / 'argv.jsonl'
        self.env = {
            'PATH': str(self.tools) + os.pathsep + os.environ.get('PATH', os.defpath),
            'HOME': str(self.home), 'TMPDIR': str(self.root),
            'GIT_CONFIG_NOSYSTEM': '1', 'GIT_CONFIG_GLOBAL': os.devnull,
            'GIT_AUTHOR_NAME': 'Release Fixture', 'GIT_AUTHOR_EMAIL': 'fixture@example.invalid',
            'GIT_COMMITTER_NAME': 'Release Fixture', 'GIT_COMMITTER_EMAIL': 'fixture@example.invalid',
            'ARGV_LOG': str(self.log),
        }
        # Fail closed if a regression tries to run Cargo or Herdr.
        for tool in ('cargo', 'herdr'):
            path = self.tools / tool
            path.write_text('#!/bin/sh\nexit 99\n')
            path.chmod(0o755)
        self.env.update(HERDR_BIN_PATH=str(self.tools / 'herdr'),
                        HERDR_PLUGIN_CONFIG_DIR=str(self.root / 'config'),
                        HERDR_PLUGIN_STATE_DIR=str(self.root / 'state'))
        if not self.REAL:
            shim = self.tools / 'minisign'
            shim.write_text(MINISIGN_SHIM)
            shim.chmod(0o755)
        self.key = self.root / 'private fixture key'
        self.pub = self.root / 'public.pub'
        self.gate_key = self.root / 'gate.key'
        self.gate_pub = self.root / 'gate.pub'
        self.make_key(self.key, self.pub)
        self.make_key(self.gate_key, self.gate_pub)
        self.env['MV_RELEASE_SIGNING_KEY_FILE'] = str(self.key)
        self.env['MV_GATE_PUBLIC_KEY'] = str(self.gate_pub)
        self.env['MV_GATE_RECEIPT_DIR'] = str(self.root / 'receipts')
        self.git('init', '-q')
        self.git('config', 'commit.gpgsign', 'false')
        self.git('add', '.')
        self.git('commit', '-qm', 'fixture source')
        self.commit = self.git('rev-parse', 'HEAD').stdout.strip()
        self.git('tag', 'v1.2.3')
        self.receipt = self.root / 'receipts' / self.commit / 'receipt.json'
        self.receipt.parent.mkdir(parents=True)
        now = datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
        self.receipt_data = dict(schema_version=1, commit=self.commit,
                                 host_role='fixture-runner', target=TARGETS[0],
                                 created_at=now, started_at=now, finished_at=now,
                                 toolchain={'rustc': 'fixture', 'cargo': 'fixture', 'python3': 'fixture'},
                                 commands=[dict(name=n, command=c, exit_code=0) for n, c in COMMANDS])
        self.write_receipt()
        self.archives = self.root / 'archives'
        self.archives.mkdir()
        for target in TARGETS:
            path = self.archives / ('multiverse-' + target + '.tar.gz')
            with tarfile.open(path, 'w:gz') as archive:
                data = b'#!/bin/sh\nprintf fixture\\n\n'
                entry = tarfile.TarInfo('multiverse')
                entry.mode = 0o755
                entry.size = len(data)
                archive.addfile(entry, io.BytesIO(data))
        self.output = self.root / 'release v1.2.3'

    def run_command(self, args, check=True):
        result = subprocess.run(args, env=self.env, cwd=self.repo,
                                capture_output=True, text=True, timeout=30)
        if check:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def git(self, *args):
        return self.run_command(['git', *args])

    def make_key(self, key, pub):
        if self.REAL:
            self.run_command(['minisign', '-G', '-s', str(key), '-p', str(pub), '-W'])
        else:
            key.write_bytes(os.urandom(32))
            pub.write_bytes(key.read_bytes())
        key.chmod(0o600)

    def write_receipt(self):
        self.receipt.write_text(json.dumps(self.receipt_data) + '\n')
        if self.REAL:
            self.run_command(['minisign', '-S', '-s', str(self.gate_key), '-m', str(self.receipt),
                              '-x', str(self.receipt) + '.minisig'])
        else:
            Path(str(self.receipt) + '.minisig').write_text(
                hashlib.sha256(self.gate_key.read_bytes() + self.receipt.read_bytes()).hexdigest())

    def package(self, check=True, version='1.2.3', commit=None):
        return self.run_command(['sh', str(self.scripts / 'package.sh'), version,
                                 commit or self.commit, str(self.archives), str(self.output)], check)

    def sign(self, check=True):
        return self.run_command(['sh', str(self.scripts / 'sign-release.sh'), str(self.output)], check)

    def verify(self, check=True, pub=None):
        return self.run_command(['sh', str(self.scripts / 'verify-release.sh'), str(self.output),
                                 str(pub or self.pub)], check)

    def signed(self):
        self.package()
        self.sign()
        self.verify()

    def manifest(self, **changes):
        path = self.output / 'RELEASE.json'
        data = json.loads(path.read_text())
        data.update(changes)
        path.write_text(json.dumps(data, indent=2) + '\n')

    def refused(self, result, text=None):
        self.assertNotEqual(result.returncode, 0)
        if text:
            self.assertIn(text, result.stdout + result.stderr)

    def no_signatures(self):
        self.assertFalse(list(self.output.glob('*.minisig')))


class PackageTests(_Fixture):
    def test_round_trip_canonical_manifest_and_checksums(self):
        self.signed()
        data = json.loads((self.output / 'RELEASE.json').read_text())
        self.assertEqual(data['source_commit'], self.commit)
        self.assertEqual(data['tag'], 'v1.2.3')
        self.assertEqual([e['target'] for e in data['targets']], list(TARGETS))
        for entry in data['targets']:
            self.assertEqual(entry['sha256'], hashlib.sha256((self.output / entry['archive']).read_bytes()).hexdigest())
        second = self.root / 'second'
        self.run_command(['sh', str(self.scripts / 'package.sh'), '1.2.3', self.commit,
                          str(self.archives), str(second)])
        for name in ('RELEASE.json', 'SHA256SUMS'):
            self.assertEqual((self.output / name).read_bytes(), (second / name).read_bytes())

    def test_unverified_receipt(self):
        Path(str(self.receipt) + '.minisig').write_text('bad signature')
        self.refused(self.package(False), 'verification failed')
        self.assertFalse(self.output.exists())

    def test_receipt_wrong_commit(self):
        self.receipt_data['commit'] = '0' * 40
        self.write_receipt()
        self.refused(self.package(False), 'commit mismatch')

    def test_failed_gate_command(self):
        self.receipt_data['commands'][0]['exit_code'] = 1
        self.write_receipt()
        self.refused(self.package(False), 'did not exit 0')

    def test_missing_receipt(self):
        self.receipt.unlink()
        self.refused(self.package(False), 'receipt is missing')

    def test_version_tag_mismatch(self):
        self.refused(self.package(False, version='v1.2.3'), 'omit the v prefix')

    def test_missing_tag(self):
        self.git('tag', '-d', 'v1.2.3')
        self.refused(self.package(False), 'cannot resolve release tag')

    def test_tag_points_to_different_commit(self):
        (self.repo / 'note').write_text('next commit')
        self.git('add', 'note')
        self.git('commit', '-qm', 'next')
        self.git('tag', '-f', 'v1.2.3')
        self.refused(self.package(False), 'source commit mismatch')

    def test_committed_manifest_version_mismatch(self):
        (self.repo / 'herdr-plugin.toml').write_text('version = "1.2.4"\n')
        self.git('add', 'herdr-plugin.toml')
        self.git('commit', '-qm', 'different version')
        self.commit = self.git('rev-parse', 'HEAD').stdout.strip()
        self.git('tag', '-f', 'v1.2.3')
        self.refused(self.package(False), 'manifest mismatch')

    def test_missing_target(self):
        next(self.archives.iterdir()).unlink()
        self.refused(self.package(False), 'missing target')

    def test_unsupported_target(self):
        (self.archives / 'multiverse-unsupported.tar.gz').write_bytes(b'archive')
        self.refused(self.package(False), 'unsupported')

    def test_duplicate_target(self):
        nested = self.archives / 'duplicate'
        nested.mkdir()
        archive = next(self.archives.glob('*.tar.gz'))
        shutil.copy2(archive, nested / archive.name)
        self.refused(self.package(False), 'duplicate target')

    def test_duplicate_immutable_version(self):
        self.package()
        before = (self.output / 'RELEASE.json').read_bytes()
        next(self.archives.iterdir()).write_bytes(b'different release')
        self.refused(self.package(False), 'immutable output')
        self.assertEqual((self.output / 'RELEASE.json').read_bytes(), before)

    def test_same_immutable_version_refuses(self):
        self.package()
        self.refused(self.package(False), 'immutable output')

    def test_changed_archive_refuses_signing(self):
        self.package()
        next(self.output.glob('*.tar.gz')).write_bytes(b'changed')
        self.refused(self.sign(False), 'hash mismatch')
        self.no_signatures()

    def test_unverified_receipt_refuses_signing(self):
        self.package()
        Path(str(self.receipt) + '.minisig').write_text('bad')
        self.refused(self.sign(False), 'verification failed')
        self.no_signatures()

    def test_altered_manifest_commit_refuses_signing(self):
        self.package()
        self.manifest(source_commit='0' * 40)
        self.refused(self.sign(False), 'source commit mismatch')
        self.no_signatures()

    def test_removed_target_refuses_signing(self):
        self.package()
        next(self.output.glob('*.tar.gz')).unlink()
        self.refused(self.sign(False), 'missing')
        self.no_signatures()

    def test_metadata_version_tag_mismatch(self):
        self.package()
        self.manifest(tag='v9.9.9')
        self.refused(self.sign(False), 'version/tag mismatch')
        self.no_signatures()

    def test_duplicate_manifest_target(self):
        self.package()
        data = json.loads((self.output / 'RELEASE.json').read_text())
        data['targets'][1] = data['targets'][0]
        self.manifest(targets=data['targets'])
        self.refused(self.sign(False), 'duplicate')

    def test_unsupported_manifest_target_refuses_signing(self):
        self.package()
        data = json.loads((self.output / 'RELEASE.json').read_text())
        data['targets'][0]['target'] = 'unsupported-target'
        self.manifest(targets=data['targets'])
        self.refused(self.sign(False), 'unsupported')
        self.no_signatures()

    def test_missing_manifest_target_refuses_signing(self):
        self.package()
        data = json.loads((self.output / 'RELEASE.json').read_text())
        self.manifest(targets=data['targets'][:-1])
        self.refused(self.sign(False), 'missing or duplicate target')
        self.no_signatures()

    def test_passphrase_permissions_refuse_without_path_in_logs(self):
        self.package()
        password = self.root / 'private passphrase'
        password.write_text('fixture password')
        password.chmod(0o644)
        self.env['MV_RELEASE_PASSPHRASE_FILE'] = str(password)
        result = self.sign(False)
        self.refused(result, 'owner-only')
        self.assertNotIn(str(password), result.stdout + result.stderr)
        self.no_signatures()

    def test_group_or_world_accessible_key(self):
        self.package()
        for mode in (0o640, 0o604, 0o620, 0o601):
            with self.subTest(mode=oct(mode)):
                self.key.chmod(mode)
                self.refused(self.sign(False), 'owner-only')
                self.no_signatures()

    def test_missing_or_symlink_key(self):
        self.package()
        self.env.pop('MV_RELEASE_SIGNING_KEY_FILE')
        self.refused(self.sign(False), 'owner-only')
        link = self.root / 'key-link'
        link.symlink_to(self.key)
        self.env['MV_RELEASE_SIGNING_KEY_FILE'] = str(link)
        self.refused(self.sign(False), 'owner-only')

    def test_key_and_passphrase_paths_absent_from_logs_and_exec_argv(self):
        self.package()
        password = self.root / 'private passphrase'
        password.write_text('fixture password\n')
        password.chmod(0o600)
        self.env['MV_RELEASE_PASSPHRASE_FILE'] = str(password)
        self.env['EXPECT_PASSWORD'] = password.read_text()
        self.log.write_text('')
        result = self.sign()
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        signs = [args for args in calls if '-S' in args]
        self.assertEqual(len(signs), 2)
        for args in signs:
            message = Path(args[4])
            self.assertEqual(message.parent.parent, self.output.resolve())
            self.assertIn(message.name, ('RELEASE.json', 'SHA256SUMS'))
            self.assertEqual(args, ['-S', '-s', '/dev/fd/3', '-m', str(message),
                                    '-x', str(message) + '.minisig'])
        for secret in (str(self.key), str(password), 'fixture password'):
            self.assertNotIn(secret, result.stdout + result.stderr + self.log.read_text())

    def test_secret_permission_failure_does_not_log_key_path(self):
        self.package()
        self.key.chmod(0o644)
        result = self.sign(False)
        self.refused(result)
        self.assertNotIn(str(self.key), result.stdout + result.stderr)

    def test_failed_second_signature_leaves_none(self):
        self.package()
        self.env['FAIL_SIGN'] = '1'
        self.refused(self.sign(False), 'no signatures published')
        self.no_signatures()
        self.assertFalse(list(self.output.glob('.sign*')))

    def test_archive_changed_during_signing(self):
        self.package()
        self.env['MUTATE_ARCHIVE'] = str(next(self.output.glob('*.tar.gz')))
        self.refused(self.sign(False), 'hash mismatch')
        self.no_signatures()

    def test_metadata_changed_during_signing(self):
        self.package()
        self.env['MUTATE_METADATA'] = str(self.output / 'RELEASE.json')
        self.refused(self.sign(False))
        self.no_signatures()

    def test_resigning_refuses(self):
        self.signed()
        before = (self.output / 'RELEASE.json.minisig').read_bytes()
        self.refused(self.sign(False), 'immutable signatures')
        self.assertEqual((self.output / 'RELEASE.json.minisig').read_bytes(), before)

    def test_checksum_metadata_mismatch(self):
        self.package()
        (self.output / 'SHA256SUMS').write_text('')
        self.refused(self.sign(False), 'does not match manifest')
        self.no_signatures()

    def test_mutated_byte_after_signing(self):
        self.signed()
        path = next(self.output.glob('*.tar.gz'))
        data = bytearray(path.read_bytes())
        data[-1] ^= 1
        path.write_bytes(data)
        self.refused(self.verify(False), 'hash mismatch')

    def test_substituted_public_key(self):
        self.signed()
        other = self.root / 'other.pub'
        other.write_bytes(b'wrong public key')
        self.refused(self.verify(False, pub=other))

    def test_altered_manifest_commit_after_signing(self):
        self.signed()
        self.manifest(source_commit='0' * 40)
        self.refused(self.verify(False))

    def test_removed_target_after_signing(self):
        self.signed()
        next(self.output.glob('*.tar.gz')).unlink()
        self.refused(self.verify(False), 'missing')

    def test_missing_metadata_signature(self):
        self.signed()
        (self.output / 'SHA256SUMS.minisig').unlink()
        self.refused(self.verify(False))

    def test_default_public_key(self):
        self.signed()
        dest = self.repo / 'docs/release/keys/release-signing.pub'
        dest.parent.mkdir(parents=True)
        shutil.copy2(self.pub, dest)
        self.run_command(['sh', str(self.scripts / 'verify-release.sh'), str(self.output)])


def windows_program(subsystem, machine=0x8664):
    """The start of a Windows program: just the fields that package.sh reads."""
    data = bytearray(512)
    data[:2] = b'MZ'
    data[0x3c:0x40] = (0x80).to_bytes(4, 'little')
    data[0x80:0x84] = b'PE\0\0'
    data[0x84:0x86] = machine.to_bytes(2, 'little')
    data[0x98:0x9a] = (0x20b).to_bytes(2, 'little')
    data[0x98 + 68:0x98 + 70] = subsystem.to_bytes(2, 'little')
    return bytes(data)


class WindowsZipTests(unittest.TestCase):
    NAMES = ['multiverse.exe', 'multiverse-quiet.exe', 'LICENSE-APACHE', 'LICENSE-MIT']

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='mv-windows-zip-test-')
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / 'repo'
        (self.repo / 'scripts/release').mkdir(parents=True)
        self.script = self.repo / 'scripts/release/package.sh'
        shutil.copy2(REPO / 'scripts/release/package.sh', self.script)
        self.programs = self.root / 'programs'
        self.programs.mkdir()
        self.data = {
            'multiverse.exe': windows_program(3), 'multiverse-quiet.exe': windows_program(2),
            'LICENSE-APACHE': b'apache fixture\n' * 50, 'LICENSE-MIT': b'mit fixture\n',
        }
        for name, data in self.data.items():
            self.path(name).write_bytes(data)
        # What a build leaves beside the programs stays out.
        (self.programs / 'multiverse.pdb').write_bytes(b'debug data')
        self.output = self.root / 'multiverse-preview.zip'

    def path(self, name):
        return (self.programs if name.endswith('.exe') else self.repo) / name

    def pack(self, output=None):
        return subprocess.run(['sh', str(self.script), '--windows-zip', str(self.programs),
                               str(output or self.output)], capture_output=True, text=True, timeout=30)

    def packed(self, output=None):
        result = self.pack(output)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return (output or self.output).read_bytes()

    def refused(self, text):
        result = self.pack()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr, 'package: ' + text + '\n')

    def test_contents_and_checksum(self):
        data = self.packed()
        with zipfile.ZipFile(self.output) as archive:
            self.assertIsNone(archive.testzip())
            self.assertEqual(archive.namelist(), self.NAMES)
            for entry in archive.infolist():
                self.assertEqual(archive.read(entry), self.data[entry.filename])
                self.assertEqual(entry.date_time, (1980, 1, 1, 0, 0, 0))
        self.assertEqual(Path(str(self.output) + '.sha256').read_bytes(),
                         f'{hashlib.sha256(data).hexdigest()}  multiverse-preview.zip\n'.encode())

    def test_the_same_programs_give_the_same_bytes(self):
        first = self.packed()
        for number, name in enumerate(self.NAMES):
            os.utime(self.path(name), (10 ** 9 + number * 1000,) * 2)
            self.path(name).chmod(0o700)
        self.assertEqual(self.packed(self.root / 'second.zip'), first)

    def test_missing_or_linked_file_is_refused(self):
        for name in self.NAMES:
            with self.subTest(name=name):
                path = self.path(name)
                path.unlink()
                self.refused('not a regular file: ' + name)
                elsewhere = self.root / 'elsewhere'
                elsewhere.write_bytes(self.data[name])
                path.symlink_to(elsewhere)
                self.refused('not a regular file: ' + name)
                path.unlink()
                path.write_bytes(self.data[name])
        self.assertFalse(self.output.exists())

    def test_wrong_program_is_refused(self):
        # A helper with a console opens the window that it is there to avoid.
        for name, wrong in (('multiverse.exe', 2), ('multiverse-quiet.exe', 3)):
            with self.subTest(name=name):
                self.path(name).write_bytes(windows_program(wrong))
                self.refused('wrong subsystem: ' + name)
                for data in (b'', b'MZ', b'#!/bin/sh\n' * 60, windows_program(3, machine=0xaa64)):
                    self.path(name).write_bytes(data)
                    self.refused('not a Windows program for x86_64: ' + name)
                self.path(name).write_bytes(self.data[name])
        self.assertFalse(self.output.exists())

    def test_existing_output_is_refused(self):
        first = self.packed()
        self.refused('immutable output already exists')
        self.assertEqual(self.output.read_bytes(), first)
        self.output.unlink()
        self.refused('immutable output already exists')
        self.assertFalse(self.output.exists())

    def test_a_release_does_not_accept_the_zip(self):
        text = self.script.read_text()
        targets = text.split('TARGETS = (', 1)[1].split(')', 1)[0]
        self.assertNotIn('windows', targets)


class RealMinisignTests(_Fixture):
    REAL = True

    def test_real_signed_archives_verify(self):
        self.signed()

    def test_real_mutated_byte_after_signing(self):
        self.signed()
        path = next(self.output.glob('*.tar.gz'))
        data = bytearray(path.read_bytes())
        data[-1] ^= 1
        path.write_bytes(data)
        self.refused(self.verify(False))

    def test_real_substituted_public_key(self):
        self.signed()
        key, pub = self.root / 'other.key', self.root / 'other.pub'
        self.make_key(key, pub)
        self.refused(self.verify(False, pub=pub))

    def test_real_altered_manifest_commit(self):
        self.signed()
        self.manifest(source_commit='0' * 40)
        self.refused(self.verify(False))

    def test_real_removed_target(self):
        self.signed()
        next(self.output.glob('*.tar.gz')).unlink()
        self.refused(self.verify(False))

    def test_real_encrypted_key_uses_file_stdin(self):
        self.package()
        self.key.unlink()
        self.pub.unlink()
        password = 'fixture release passphrase\n'
        result = subprocess.run(['minisign', '-G', '-s', str(self.key), '-p', str(self.pub)],
                                input=password * 2, env=self.env, cwd=self.repo,
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.key.chmod(0o600)
        password_file = self.root / 'passphrase'
        password_file.write_text(password)
        password_file.chmod(0o600)
        self.env['MV_RELEASE_PASSPHRASE_FILE'] = str(password_file)
        self.sign()
        self.verify()

    def test_real_changed_checksums(self):
        self.signed()
        with (self.output / 'SHA256SUMS').open('a') as stream:
            stream.write('tampered\n')
        self.refused(self.verify(False))


if __name__ == '__main__':
    program = unittest.main(verbosity=2, exit=False)
    skipped = len(program.result.skipped)
    if skipped:
        sys.stderr.write(f'SKIP: {skipped} minisign test(s) skipped in scripts/release/test_package.py\n')
    sys.exit(0 if program.result.wasSuccessful() else 1)
