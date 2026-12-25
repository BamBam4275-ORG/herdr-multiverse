#!/usr/bin/env python3
"""Signed-release bootstrap regressions against an isolated local mirror.

scripts/bootstrap-plugin.sh verifies RELEASE.json and SHA256SUMS minisign
signatures, the archive hash and the manifest's version/target before it
extracts anything. Every test runs with gh and cargo absent from an explicit
tool allowlist, against a file:// mirror or a local http.server bound to
127.0.0.1 on an ephemeral port; nothing touches the network.

Policy tests always run, using an argv-recording fake minisign whose
"signatures" bind a public key file to a message. Real cryptographic tests
use throwaway keys in temporary directories and skip only when minisign is
absent and MV_TEST_REQUIRE_MINISIGN is unset (the scripts/ci/test_gate.py
policy).
"""

from functools import partial
import hashlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import tomllib
import unittest


REPO = Path(__file__).resolve().parents[2]
TARGETS = (
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
)
UNAME = {
    "aarch64-apple-darwin": ("Darwin", "arm64"),
    "x86_64-apple-darwin": ("Darwin", "x86_64"),
    "aarch64-unknown-linux-gnu": ("Linux", "aarch64"),
    "x86_64-unknown-linux-gnu": ("Linux", "x86_64"),
}
HOST_TARGET = {value: key for key, value in UNAME.items()}.get(
    (platform.system(), platform.machine())
)
HAVE_MINISIGN = shutil.which("minisign") is not None
_MINISIGN_SKIPS = 0


def setUpModule():
    global _MINISIGN_SKIPS
    _MINISIGN_SKIPS = 0


def tearDownModule():
    if _MINISIGN_SKIPS:
        sys.stderr.write(
            f"SKIP: {_MINISIGN_SKIPS} minisign test(s) skipped in "
            "scripts/tests/test_bootstrap_signed.py (minisign not installed; "
            "set MV_TEST_REQUIRE_MINISIGN=1 to fail instead)\n"
        )


def _minisign_required(env=None):
    env = os.environ if env is None else env
    raw = env.get("MV_TEST_REQUIRE_MINISIGN", "").strip().lower()
    return bool(raw) and raw not in ("0", "false")


def _fake_signature(public_key, message):
    """The fake minisign's signature: a hash binding key and message."""
    digest = hashlib.sha256(public_key.read_bytes() + b"\0" + message.read_bytes())
    return "fake-minisig " + digest.hexdigest() + "\n"


FAKE_MINISIGN = """#!{python}
import hashlib, json, sys
from pathlib import Path
args = sys.argv[1:]
with open({log!r}, "a") as log:
    log.write(json.dumps(args) + "\\n")
if len(args) != 6 or args[0] != "-Vm" or args[2] != "-p" or args[4] != "-x":
    sys.stderr.write("fake minisign: unexpected args %r\\n" % (args,))
    sys.exit(2)
message, public_key, signature = Path(args[1]), Path(args[3]), Path(args[5])
digest = hashlib.sha256(public_key.read_bytes() + b"\\0" + message.read_bytes())
if signature.read_text() != "fake-minisig " + digest.hexdigest() + "\\n":
    sys.stderr.write("Signature verification failed\\n")
    sys.exit(1)
print("Signature and comment signature verified")
"""


class _SignedMirrorBase(unittest.TestCase):
    """Throwaway plugin checkout plus a complete four-target release in a
    local mirror's v<version>/ directory, laid out as package.sh writes it.
    Subclasses provide the key pair and `sign`."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="bootstrap-signed-test-", dir=REPO / "scripts")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.root = self.work / "plugin checkout's files"
        (self.root / "scripts").mkdir(parents=True)
        for name in ("bootstrap-plugin.sh", "build.sh"):
            shutil.copy2(REPO / "scripts" / name, self.root / "scripts" / name)
        shutil.copy2(REPO / "herdr-plugin.toml", self.root)
        self.version = tomllib.loads((self.root / "herdr-plugin.toml").read_text())["version"]
        self.binary = self.root / "bin/multiverse"
        self.tools = self.work / "tools"
        self.tools.mkdir()
        # Explicit allowlist: gh, cargo and minisign are absent unless a test
        # installs one. tar is wrapped to record whether extraction ran.
        for name in (
            "awk", "chmod", "cp", "curl", "dirname", "grep", "gzip", "head", "mkdir",
            "mktemp", "mv", "rm", "sed", "sh", "sha256sum", "shasum", "uname",
        ):
            tool = shutil.which(name)
            if tool:
                (self.tools / name).symlink_to(tool)
        self.assertTrue((self.tools / "curl").exists(), "release tests require curl")
        self.tar_log = self.work / "tar.log"
        tar = self.tools / "tar"
        tar.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(self.tar_log))}\n"
            f"exec {shlex.quote(shutil.which('tar'))} \"$@\"\n"
        )
        tar.chmod(0o755)
        fake_herdr = self.work / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\necho 'unexpected Herdr call' >&2\nexit 99\n")
        fake_herdr.chmod(0o755)
        for name in ("home", "config", "state", "tmp", "project", "keys"):
            (self.work / name).mkdir()
        self.keys = self.work / "keys"
        self.mirror = self.work / "mirror"
        self.release = self.mirror / f"v{self.version}"
        self.env = {
            "PATH": str(self.tools),
            "HOME": str(self.work / "home"),
            "TMPDIR": str(self.work / "tmp"),
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.work / "config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.work / "state"),
            "MULTIVERSE_RELEASE_BASE_URL": self.release.as_uri() + "/",
        }
        self.assertIsNone(shutil.which("gh", path=self.env["PATH"]), "tests run with gh absent")
        self.assertIsNone(shutil.which("cargo", path=self.env["PATH"]))
        self.setup_keys()
        self.env["MULTIVERSE_RELEASE_PUBLIC_KEY"] = str(self.public_key)
        self.build_release(self.release)

    # Fixture construction ------------------------------------------------

    def payload(self, target, version=None):
        return (
            "#!/bin/sh\n"
            f"# fixture for {target}\n"
            f"printf 'multiverse {version or self.version}\\n'\n"
        )

    def write_archive(self, path, text):
        stage = self.work / "payload"
        stage.write_text(text)
        stage.chmod(0o755)
        with tarfile.open(path, "w:gz") as bundle:
            bundle.add(stage, arcname="multiverse")
        stage.unlink()

    def write_metadata(self, directory, version=None, targets=TARGETS, sign=True):
        """Write canonical RELEASE.json and SHA256SUMS (package.sh's exact
        format) for the archives in `directory`, then sign both."""
        version = version or self.version
        entries, sums = [], []
        for target in targets:
            name = f"multiverse-{target}.tar.gz"
            digest = hashlib.sha256((directory / name).read_bytes()).hexdigest()
            entries.append({"target": target, "archive": name, "sha256": digest})
            sums.append(f"{digest}  {name}\n")
        manifest = {"schema_version": 1, "version": version, "tag": "v" + version,
                    "source_commit": "0" * 40, "targets": entries}
        (directory / "RELEASE.json").write_text(json.dumps(manifest, indent=2) + "\n")
        (directory / "SHA256SUMS").write_text("".join(sums))
        if sign:
            self.sign(directory / "RELEASE.json")
            self.sign(directory / "SHA256SUMS")

    def build_release(self, directory):
        directory.mkdir(parents=True, exist_ok=True)
        for target in TARGETS:
            self.write_archive(directory / f"multiverse-{target}.tar.gz", self.payload(target))
        self.write_metadata(directory)

    def archive(self, target):
        return self.release / f"multiverse-{target}.tar.gz"

    def member(self, target):
        with tarfile.open(self.archive(target)) as bundle:
            return bundle.extractfile("multiverse").read()

    # Running -------------------------------------------------------------

    def bootstrap(self, caller="install"):
        return subprocess.run(
            [str(self.root / "scripts/bootstrap-plugin.sh"), caller],
            cwd=self.work / "project", env=self.env,
            text=True, capture_output=True, check=False,
        )

    def install_cargo(self):
        """A fake cargo for the source fallback (scripts/build.sh)."""
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$*\" >> cargo-args\n"
            "mkdir -p target/release\n"
            "cp fallback-binary target/release/multiverse\n"
        )
        cargo.chmod(0o755)
        (self.root / "fallback-binary").write_text(
            f"#!/bin/sh\n# source build\nprintf 'multiverse {self.version}\\n'\n"
        )

    def fake_uname(self, target):
        system, machine = UNAME[target]
        uname = self.tools / "uname"
        uname.unlink(missing_ok=True)
        uname.write_text(
            f'#!/bin/sh\ncase "$1" in -s) echo {system};; -m) echo {machine};; *) exit 1;; esac\n'
        )
        uname.chmod(0o755)

    def serve(self, redirects=None):
        """Serve self.mirror over HTTP on 127.0.0.1:<ephemeral>; return its
        base URL and the list of requested paths. `redirects` maps a request
        path to a Location for a 302."""
        requests = []
        redirects = redirects or {}

        class Handler(SimpleHTTPRequestHandler):
            def do_GET(self):
                requests.append(self.path)
                if self.path in redirects:
                    self.send_response(302)
                    self.send_header("Location", redirects[self.path])
                    self.end_headers()
                    return
                super().do_GET()

            def log_message(self, *_args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), partial(Handler, directory=str(self.mirror)))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_address[1]}", requests

    # Assertions ----------------------------------------------------------

    def assert_installed(self, result, target):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"({target}) from release", result.stdout)
        self.assertNotIn("not configured", result.stderr)
        self.assertEqual(self.binary.read_bytes(), self.member(target))
        if target == HOST_TARGET:
            version = subprocess.run(
                [str(self.binary), "--version"], env=self.env,
                text=True, capture_output=True, check=False,
            )
            self.assertEqual(version.stdout.strip(), f"multiverse {self.version}")

    def assert_refused(self, result, reason):
        """No archive installed, nothing extracted, no temp left, and the
        no-cargo recovery message names the refusal."""
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("signed release verification failed", result.stderr)
        self.assertIn(reason, result.stderr)
        self.assertIn("refusing release binary", result.stderr)
        self.assertIn("refused the release archive", result.stderr)
        self.assertIn("no cargo found on PATH", result.stderr)
        self.assertNotIn("from release", result.stdout)
        self.assertFalse(self.binary.exists())
        self.assertFalse(self.tar_log.exists(), "archive was extracted before verification")
        self.assertEqual(list((self.work / "tmp").iterdir()), [])


class SignedBootstrapPolicyTests(_SignedMirrorBase):
    """Policy tests with an argv-recording fake minisign; always run."""

    def setup_keys(self):
        self.public_key = self.keys / "release.pub"
        self.public_key.write_text("fake release public key\n")
        self.other_key = self.keys / "other.pub"
        self.other_key.write_text("fake unrelated public key\n")
        self.minisign_log = self.work / "minisign.log"
        minisign = self.tools / "minisign"
        minisign.write_text(FAKE_MINISIGN.format(python=sys.executable, log=str(self.minisign_log)))
        minisign.chmod(0o755)

    def sign(self, path, key=None):
        Path(str(path) + ".minisig").write_text(_fake_signature(key or self.public_key, path))

    def minisign_calls(self):
        if not self.minisign_log.exists():
            return []
        return [json.loads(line) for line in self.minisign_log.read_text().splitlines()]

    def test_valid_signed_release_installs(self):
        """Both signatures are checked with the configured key (RELEASE.json
        first), then the archive is extracted and installed byte for byte."""
        result = self.bootstrap()
        self.assert_installed(result, HOST_TARGET)
        calls = self.minisign_calls()
        self.assertEqual([call[0::2] for call in calls], [["-Vm", "-p", "-x"]] * 2)
        self.assertEqual([Path(call[1]).name for call in calls], ["RELEASE.json", "SHA256SUMS"])
        self.assertEqual([call[3] for call in calls], [str(self.public_key)] * 2)
        self.assertEqual([call[5] for call in calls], [call[1] + ".minisig" for call in calls])
        self.assertEqual(len(self.tar_log.read_text().splitlines()), 1)

    def test_invalid_signature_refuses_valid_checksums(self):
        """A checksum-consistent release whose RELEASE.json or SHA256SUMS
        signature was made with another key is never extracted."""
        for metadata in ("RELEASE.json", "SHA256SUMS"):
            with self.subTest(metadata=metadata):
                self.write_metadata(self.release)
                self.sign(self.release / metadata, key=self.other_key)
                self.assert_refused(self.bootstrap(), f"invalid signature on {metadata}")

    def test_missing_signature_refuses(self):
        """With a key configured, an unsigned release (no .minisig) fails."""
        for metadata in ("RELEASE.json.minisig", "SHA256SUMS.minisig"):
            with self.subTest(metadata=metadata):
                self.write_metadata(self.release)
                (self.release / metadata).unlink()
                self.assert_refused(self.bootstrap(), "could not download the signed release files")

    def test_missing_minisign_refuses(self):
        """A configured key makes minisign mandatory, not optional."""
        (self.tools / "minisign").unlink()
        self.assert_refused(self.bootstrap(), "minisign is required")

    def test_configured_missing_key_fails_closed(self):
        """An explicitly configured key path that does not exist does not
        downgrade to checksum-only verification."""
        self.env["MULTIVERSE_RELEASE_PUBLIC_KEY"] = str(self.keys / "absent.pub")
        self.assert_refused(self.bootstrap(), "is not a file")
        self.assertEqual(self.minisign_calls(), [])

    def test_checksum_mismatch_refuses(self):
        """Archive bytes that differ from the signed SHA256SUMS are refused."""
        self.write_archive(self.archive(HOST_TARGET), "#!/bin/sh\necho tampered\n")
        self.assert_refused(self.bootstrap(), f"checksum mismatch for multiverse-{HOST_TARGET}.tar.gz")

    def test_signed_manifest_for_other_version_or_target_refuses(self):
        """A validly signed RELEASE.json that names another version, another
        tag, or omits this target is never installed (replay/mix-up)."""
        others = [t for t in TARGETS if t != HOST_TARGET]
        cases = {
            "version": (lambda: self.write_metadata(self.release, version="0.0.1"),
                        f"does not name version {self.version}"),
            "target": (lambda: self.write_metadata(self.release, targets=others),
                       None),
        }
        for name, (mutate, reason) in cases.items():
            with self.subTest(case=name):
                mutate()
                if name == "target":
                    # Keep SHA256SUMS listing this archive so only the
                    # manifest check can reject it.
                    digest = hashlib.sha256(self.archive(HOST_TARGET).read_bytes()).hexdigest()
                    with (self.release / "SHA256SUMS").open("a") as sums:
                        sums.write(f"{digest}  multiverse-{HOST_TARGET}.tar.gz\n")
                    self.sign(self.release / "SHA256SUMS")
                    reason = f"does not name target {HOST_TARGET}"
                self.assert_refused(self.bootstrap(), reason)
        with self.subTest(case="tag"):
            self.write_metadata(self.release)
            manifest = self.release / "RELEASE.json"
            manifest.write_text(manifest.read_text().replace(f'"v{self.version}"', '"v0.0.1"'))
            self.sign(manifest)
            self.assert_refused(self.bootstrap(), f"(tag v{self.version})")

    def test_redirect_to_different_artifact_refuses(self):
        """A mirror that redirects this platform's archive to another
        artifact (another target's archive) is caught by the signed hash."""
        other = next(t for t in TARGETS if t != HOST_TARGET)
        path = f"/v{self.version}/multiverse-{HOST_TARGET}.tar.gz"
        base, requests = self.serve({path: f"/v{self.version}/multiverse-{other}.tar.gz"})
        self.env["MULTIVERSE_RELEASE_BASE_URL"] = f"{base}/v{self.version}/"
        self.assert_refused(self.bootstrap(), f"checksum mismatch for multiverse-{HOST_TARGET}.tar.gz")
        self.assertIn(path, requests)

    def test_mirror_unavailable_falls_back_or_explains(self):
        """An unreachable mirror is a refusal: the source build runs when
        cargo is present, otherwise a clear recovery message."""
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        self.env["MULTIVERSE_RELEASE_BASE_URL"] = f"http://127.0.0.1:{port}/v{self.version}/"
        self.assert_refused(self.bootstrap(), "could not download the signed release files")
        self.install_cargo()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("could not download the signed release files", result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertEqual((self.root / "cargo-args").read_text().splitlines()[0], "build --release --locked -p mv-cli")
        self.assertEqual(self.binary.read_bytes(), (self.root / "fallback-binary").read_bytes())
        self.assertFalse(self.tar_log.exists())

    def test_verification_failure_uses_cargo_fallback(self):
        """An invalid signature never installs the archive; with cargo
        present the locked source build installs instead."""
        self.sign(self.release / "SHA256SUMS", key=self.other_key)
        self.install_cargo()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("invalid signature on SHA256SUMS", result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertEqual(self.binary.read_bytes(), (self.root / "fallback-binary").read_bytes())
        self.assertFalse(self.tar_log.exists())

    def test_verified_binary_that_cannot_run_is_not_a_signature_failure(self):
        """A correctly signed binary that fails `--version` here is not
        installed, and the message does not blame the signature."""
        self.write_archive(self.archive(HOST_TARGET), "#!/bin/sh\nexit 1\n")
        self.write_metadata(self.release)
        result = self.bootstrap()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("does not run on this host and no cargo found on PATH", result.stderr)
        self.assertNotIn("signed release verification failed", result.stderr)
        self.assertFalse(self.binary.exists())
        self.install_cargo()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertEqual(self.binary.read_bytes(), (self.root / "fallback-binary").read_bytes())

    def test_no_cargo_message_names_recovery(self):
        """Without cargo, a refusal fails with the reason and the
        caller-appropriate retry hint."""
        self.sign(self.release / "RELEASE.json", key=self.other_key)
        for caller, hint in (("install", "re-run 'herdr plugin install'"), ("action", "retry the action")):
            with self.subTest(caller=caller):
                result = self.bootstrap(caller)
                self.assert_refused(result, "invalid signature on RELEASE.json")
                self.assertIn("MULTIVERSE_RELEASE_PUBLIC_KEY", result.stderr)
                self.assertIn("install rustc", result.stderr)
                self.assertIn(hint, result.stderr)

    def test_existing_matching_binary_is_noop(self):
        """A matching bin/multiverse is reused before any download or
        signature check, even with the mirror gone."""
        self.binary.parent.mkdir(parents=True)
        self.binary.write_text(f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n")
        self.binary.chmod(0o755)
        shutil.rmtree(self.mirror)
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("nothing to do", result.stdout)
        self.assertEqual(self.minisign_calls(), [])

    def test_stale_binary_replaced_from_signed_release(self):
        """A version-mismatched binary is replaced from the verified archive."""
        self.binary.parent.mkdir(parents=True)
        self.binary.write_text("#!/bin/sh\nprintf 'multiverse 0.0.0\\n'\n")
        self.binary.chmod(0o755)
        result = self.bootstrap()
        self.assertNotIn("nothing to do", result.stdout)
        self.assert_installed(result, HOST_TARGET)
        self.assertEqual(len(self.minisign_calls()), 2)

    def test_each_supported_target_triple(self):
        """Every published triple selects and installs its own archive."""
        for target in TARGETS:
            with self.subTest(target=target):
                self.binary.unlink(missing_ok=True)
                self.fake_uname(target)
                self.assert_installed(self.bootstrap(), target)

    def test_key_from_checkout_docs_is_mandatory(self):
        """Without MULTIVERSE_RELEASE_PUBLIC_KEY, the checkout's
        docs/release/keys/release-signing.pub enables mandatory verification."""
        del self.env["MULTIVERSE_RELEASE_PUBLIC_KEY"]
        docs_key = self.root / "docs/release/keys/release-signing.pub"
        docs_key.parent.mkdir(parents=True)
        shutil.copy2(self.public_key, docs_key)
        self.assert_installed(self.bootstrap(), HOST_TARGET)
        self.assertEqual({call[3] for call in self.minisign_calls()}, {str(docs_key)})
        self.binary.unlink()
        self.tar_log.unlink()
        self.sign(self.release / "RELEASE.json", key=self.other_key)
        self.assert_refused(self.bootstrap(), "invalid signature on RELEASE.json")

    def test_endpoint_serves_versioned_directory(self):
        """MULTIVERSE_RELEASE_ENDPOINT selects <endpoint>/v<version>/ and the
        signed path needs no gh or GitHub URL."""
        base, requests = self.serve()
        del self.env["MULTIVERSE_RELEASE_BASE_URL"]
        self.env["MULTIVERSE_RELEASE_ENDPOINT"] = base + "/"
        self.assert_installed(self.bootstrap(), HOST_TARGET)
        prefix = f"/v{self.version}/"
        self.assertEqual(
            sorted(requests),
            sorted(prefix + name for name in (
                f"multiverse-{HOST_TARGET}.tar.gz", "SHA256SUMS", "RELEASE.json",
                "RELEASE.json.minisig", "SHA256SUMS.minisig",
            )),
        )

    def test_endpoint_without_key_refuses_unsigned_archives(self):
        """An endpoint requires a key; only the locked source fallback may
        install when no release key is available."""
        base, requests = self.serve()
        del self.env["MULTIVERSE_RELEASE_BASE_URL"]
        del self.env["MULTIVERSE_RELEASE_PUBLIC_KEY"]
        self.env["MULTIVERSE_RELEASE_ENDPOINT"] = base
        reason = "a release endpoint is configured but no release public key is available; refusing unsigned archives"
        for caller, hint in (("install", "re-run 'herdr plugin install'"), ("action", "retry the action")):
            with self.subTest(caller=caller):
                result = self.bootstrap(caller)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(reason, result.stderr)
                self.assertIn("refused the release archive", result.stderr)
                self.assertIn("no cargo found on PATH", result.stderr)
                self.assertIn("MULTIVERSE_RELEASE_PUBLIC_KEY", result.stderr)
                self.assertIn(hint, result.stderr)
                self.assertFalse(self.binary.exists())
                self.assertFalse(self.tar_log.exists())
        self.install_cargo()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(reason, result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertNotIn("from release", result.stdout)
        self.assertEqual((self.root / "cargo-args").read_text().splitlines()[0], "build --release --locked -p mv-cli")
        self.assertEqual(self.binary.read_bytes(), (self.root / "fallback-binary").read_bytes())
        self.assertFalse(self.tar_log.exists())
        self.assertEqual(requests, [])
        self.assertEqual(self.minisign_calls(), [])
        self.assertEqual(list((self.work / "tmp").iterdir()), [])

    def test_github_default_unavailable_never_installs(self):
        """With a key configured and the default GitHub URL unreachable, the
        archive is refused; no gh or GitHub API is consulted."""
        del self.env["MULTIVERSE_RELEASE_BASE_URL"]
        curl_log = self.work / "curl.log"
        curl = self.tools / "curl"
        curl.unlink()
        curl.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(curl_log))}\n"
            "echo 'curl: (6) Could not resolve host' >&2\n"
            "exit 6\n"
        )
        curl.chmod(0o755)
        self.assert_refused(self.bootstrap(), "could not download the signed release files")
        self.assertIn("https://github.com/", curl_log.read_text())
        self.assertNotIn("api.github.com", curl_log.read_text())

    def test_no_key_configured_keeps_checksum_path(self):
        """With no key (today), the checksum-only install is unchanged: one
        notice line, no minisign call, even though signatures are served."""
        del self.env["MULTIVERSE_RELEASE_PUBLIC_KEY"]
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"({HOST_TARGET}) from release", result.stdout)
        self.assertEqual(result.stderr.count("signed release verification is not configured"), 1)
        self.assertEqual(self.minisign_calls(), [])
        self.assertEqual(self.binary.read_bytes(), self.member(HOST_TARGET))
        # The unsigned path keeps its checksum refusal too.
        self.binary.unlink()
        self.write_archive(self.archive(HOST_TARGET), "#!/bin/sh\necho tampered\n")
        result = self.bootstrap()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("checksum mismatch", result.stderr)
        self.assertNotIn("signed release verification failed", result.stderr)
        self.assertFalse(self.binary.exists())


class SignedBootstrapMinisignTests(_SignedMirrorBase):
    """Real minisign with throwaway keys in a temporary directory."""

    def setup_keys(self):
        global _MINISIGN_SKIPS
        if not HAVE_MINISIGN:
            message = "minisign is not installed; install minisign to run real signed-release bootstrap tests"
            if _minisign_required():
                self.fail(message + " (MV_TEST_REQUIRE_MINISIGN is set)")
            _MINISIGN_SKIPS += 1
            self.skipTest(message)
        (self.tools / "minisign").symlink_to(shutil.which("minisign"))
        self.public_key, self.secret_key = self.generate("release")
        self.other_public, self.other_secret = self.generate("other")

    def generate(self, name):
        public, secret = self.keys / f"{name}.pub", self.keys / f"{name}.key"
        result = subprocess.run(
            ["minisign", "-G", "-p", str(public), "-s", str(secret), "-W"],
            env=self.env, capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return public, secret

    def sign(self, path, secret=None):
        signature = Path(str(path) + ".minisig")
        signature.unlink(missing_ok=True)
        result = subprocess.run(
            ["minisign", "-S", "-s", str(secret or self.secret_key), "-m", str(path), "-x", str(signature)],
            env=self.env, capture_output=True, text=True, check=False, stdin=subprocess.DEVNULL,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_valid_signed_release_installs(self):
        self.assert_installed(self.bootstrap(), HOST_TARGET)

    def test_signature_from_other_key_refuses(self):
        self.sign(self.release / "SHA256SUMS", secret=self.other_secret)
        self.assert_refused(self.bootstrap(), "invalid signature on SHA256SUMS")

    def test_metadata_changed_after_signing_refuses(self):
        sums = self.release / "SHA256SUMS"
        sums.write_text(sums.read_text() + "\n")
        self.assert_refused(self.bootstrap(), "invalid signature on SHA256SUMS")

    def test_validly_signed_other_version_refuses(self):
        self.write_metadata(self.release, version="0.0.1")
        self.assert_refused(self.bootstrap(), f"does not name version {self.version}")


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    unittest.main()
