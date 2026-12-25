#!/usr/bin/env python3
"""Fast bootstrap regressions; also reused with real release artifacts."""

import json
from pathlib import Path
import os
import platform
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import unittest


REPO = Path(__file__).resolve().parents[2]
TARGETS = {
    ("Darwin", "arm64"): "aarch64-apple-darwin",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Linux", "aarch64"): "aarch64-unknown-linux-gnu",
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
}


class BootstrapTests(unittest.TestCase):
    """scripts/bootstrap-plugin.sh regressions: release download + checksum
    + attestation, the cargo-source fallback, and the existing-binary no-op,
    all run against a throwaway checkout with every external tool
    (curl/gh/cargo/gitleaks's peers) stubbed under an isolated PATH."""

    # The macOS end-to-end runner supplies archives built by scripts/build.sh.
    release_source = None

    def setUp(self):
        """Build a throwaway plugin checkout (bootstrap-plugin.sh, build.sh,
        herdr-plugin.toml) with an isolated PATH, HOME, and release fixture
        directory, so each test runs bootstrap against local state only."""
        self.temp = tempfile.TemporaryDirectory(prefix="bootstrap-test-", dir=REPO / "scripts")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.root = self.work / "plugin checkout's files"
        (self.root / "scripts").mkdir(parents=True)
        for name in ("bootstrap-plugin.sh", "build.sh"):
            shutil.copy2(REPO / "scripts" / name, self.root / "scripts" / name)
        shutil.copy2(REPO / "herdr-plugin.toml", self.root)
        self.version = tomllib.loads((self.root / "herdr-plugin.toml").read_text())["version"]
        self.target = TARGETS[(platform.system(), platform.machine())]
        self.archive_name = f"multiverse-{self.target}.tar.gz"
        self.binary = self.root / "bin/multiverse"
        self.tools = self.work / "tools"
        self.tools.mkdir()
        # Explicit allowlist: absence of cargo must not depend on the host PATH.
        for name in (
            "awk", "chmod", "cp", "curl", "dirname", "grep", "gzip", "head", "mkdir",
            "mktemp", "mv", "rm", "sed", "sh", "sha256sum", "shasum", "tar", "uname",
        ):
            tool = shutil.which(name)
            if tool:
                (self.tools / name).symlink_to(tool)
        self.assertTrue((self.tools / "curl").exists(), "release tests require curl")
        fake_herdr = self.work / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\necho 'unexpected Herdr call' >&2\nexit 99\n")
        fake_herdr.chmod(0o755)
        for name in ("home", "config", "state", "tmp", "project"):
            (self.work / name).mkdir()
        (self.work / "config/config.toml").write_text("# isolated config\n")
        self.releases = self.work / "releases"
        self.releases.mkdir()
        self.env = {
            "PATH": str(self.tools),
            "HOME": str(self.work / "home"),
            "TMPDIR": str(self.work / "tmp"),
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.work / "config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.work / "state"),
            "MULTIVERSE_RELEASE_BASE_URL": self.releases.as_uri() + "/",
        }
        if self.release_source is not None:
            shutil.copytree(self.release_source, self.releases, dirs_exist_ok=True)
        else:
            stage = self.work / "stage"
            stage.mkdir()
            payload = stage / "multiverse"
            payload.write_text(f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n")
            payload.chmod(0o755)
            archive = self.releases / self.archive_name
            with tarfile.open(archive, "w:gz") as bundle:
                bundle.add(payload, arcname="multiverse")
            checksum = subprocess.check_output(
                ["shasum", "-a", "256", archive.name], cwd=self.releases, text=True,
            )
            (self.releases / "SHA256SUMS").write_text(checksum)

    def bootstrap(self, caller="install"):
        """Run bootstrap-plugin.sh against the fixture checkout and return
        its completed subprocess.run result (caller: "install" or "action")."""
        return subprocess.run(
            [str(self.root / "scripts/bootstrap-plugin.sh"), caller],
            cwd=self.work / "project", env=self.env,
            text=True, capture_output=True, check=False,
        )

    def assert_version(self):
        """Assert the installed bin/multiverse reports this fixture's version."""
        result = subprocess.run(
            [str(self.binary), "--version"], cwd=self.work / "project", env=self.env,
            text=True, capture_output=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), f"multiverse {self.version}")

    def remove_release(self):
        """Delete the local release fixture, forcing bootstrap past step 1
        (no matching binary) and step 2 (no release archive to download)."""
        shutil.rmtree(self.releases)

    def use_default_github_url(self):
        """Serve local assets when bootstrap hits the default GitHub release URL.

        Attestation runs only when MULTIVERSE_RELEASE_BASE_URL is unset, so
        tests that exercise `gh attestation verify` must take this path.
        """
        del self.env["MULTIVERSE_RELEASE_BASE_URL"]
        curl = self.tools / "curl"
        if curl.exists() or curl.is_symlink():
            curl.unlink()
        archive = self.archive_name
        version = self.version
        archive_src = self.releases / archive
        sums_src = self.releases / "SHA256SUMS"
        base = f"https://github.com/BamBam4275-ORG/herdr-multiverse/releases/download/v{version}"
        curl.write_text(
            "#!/bin/sh\n"
            "dest=\"\"\n"
            "url=\"\"\n"
            "while [ \"$#\" -gt 0 ]; do\n"
            "    case \"$1\" in\n"
            "    --output) dest=\"$2\"; shift 2 ;;\n"
            "    --fail|--location|--silent|--show-error) shift ;;\n"
            "    -*) shift ;;\n"
            "    *) url=\"$1\"; shift ;;\n"
            "    esac\n"
            "done\n"
            f"if [ \"$url\" = '{base}/{archive}' ]; then\n"
            f"    cp '{archive_src}' \"$dest\"\n"
            f"elif [ \"$url\" = '{base}/SHA256SUMS' ]; then\n"
            f"    cp '{sums_src}' \"$dest\"\n"
            "else\n"
            "    echo \"curl stub: unexpected url: $url\" >&2\n"
            "    exit 22\n"
            "fi\n"
        )
        curl.chmod(0o755)

    def install_gh(self, body, *, help_ok=True):
        """Install a fake `gh` into the isolated PATH whose `gh attestation
        verify ...` body is `body`; `help_ok=False` simulates a `gh` too old
        to recognize `attestation verify --help`."""
        gh = self.tools / "gh"
        if help_ok:
            script = (
                "#!/bin/sh\n"
                "for arg in \"$@\"; do\n"
                "    case \"$arg\" in\n"
                "    --help) exit 0 ;;\n"
                "    esac\n"
                "done\n"
                + body
            )
        else:
            script = "#!/bin/sh\n" + body
        gh.write_text(script)
        gh.chmod(0o755)

    def test_verified_release_and_existing_binary(self):
        """A checksum-verified release archive installs bin/multiverse, and a
        second run against the now-matching binary is a no-op (step 1)."""
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assert_version()
        with tarfile.open(self.releases / self.archive_name) as bundle:
            self.assertEqual(bundle.getnames(), ["multiverse"])
            self.assertEqual(self.binary.read_bytes(), bundle.extractfile("multiverse").read())
        self.remove_release()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("nothing to do", result.stdout)

    def test_stale_binary_redownloads_from_release(self):
        """A version-mismatched existing binary is replaced from the release
        archive rather than treated as already up to date."""
        # Tag-upgrade path: an old bin/multiverse is already installed and a
        # newer release archive is available (herdr plugin install --ref vNext).
        stale_version = "0.0.0"
        self.assertNotEqual(stale_version, self.version)
        self.binary.parent.mkdir(parents=True)
        self.binary.write_text(f"#!/bin/sh\nprintf 'multiverse {stale_version}\\n'\n")
        self.binary.chmod(0o755)
        stale = self.binary.read_bytes()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertNotIn("nothing to do", result.stdout)
        self.assert_version()
        with tarfile.open(self.releases / self.archive_name) as bundle:
            self.assertEqual(self.binary.read_bytes(), bundle.extractfile("multiverse").read())
        self.assertNotEqual(self.binary.read_bytes(), stale)

    def test_custom_release_url_skips_gh_attestation(self):
        """With MULTIVERSE_RELEASE_BASE_URL set, bootstrap must not even
        invoke `gh attestation verify` -- a present `gh` that would fail is
        proof attestation was skipped, not bypassed-but-ignored."""
        # Offline mirrors and the local file:// fixture have no GitHub
        # attestation. A present `gh` must not fail the checksum-verified
        # install (bootstrap-plugin.sh skips attestation whenever
        # MULTIVERSE_RELEASE_BASE_URL is set).
        gh = self.tools / "gh"
        gh.write_text("#!/bin/sh\necho 'unexpected attestation' >&2\nexit 1\n")
        gh.chmod(0o755)
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertNotIn("unexpected attestation", result.stderr)
        self.assertNotIn("attestation failed", result.stderr)
        self.assertNotIn("does not match", result.stderr)
        self.assert_version()

    def test_default_url_gh_success_installs_release(self):
        """A successful `gh attestation verify` installs the release binary
        with no warning."""
        self.use_default_github_url()
        self.install_gh(
            "echo '✓ Verification succeeded!' >&2\n"
            "exit 0\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertNotIn("refusing release binary", result.stderr)
        self.assertNotIn("checksum already verified", result.stderr)
        self.assert_version()

    def test_default_url_old_gh_warns_and_installs(self):
        """A `gh` too old to run `attestation verify` warns and still
        installs the checksum-verified release binary."""
        self.use_default_github_url()
        self.install_gh(
            "echo 'unknown command \"attestation\" for \"gh\"' >&2\n"
            "exit 1\n",
            help_ok=False,
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertIn("too old", result.stderr)
        self.assertIn("checksum already verified", result.stderr)
        self.assertNotIn("refusing release binary", result.stderr)
        self.assert_version()

    def test_default_url_unauthenticated_gh_warns_and_installs(self):
        """An unauthenticated `gh` warns and still installs the
        checksum-verified release binary."""
        self.use_default_github_url()
        self.install_gh(
            "echo 'To get started with GitHub CLI, please run:  gh auth login' >&2\n"
            "exit 4\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertIn("not authenticated", result.stderr)
        self.assertIn("checksum already verified", result.stderr)
        self.assertNotIn("refusing release binary", result.stderr)
        self.assert_version()

    def test_default_url_offline_gh_warns_and_installs(self):
        """A `gh` that can't reach GitHub warns and still installs the
        checksum-verified release binary."""
        self.use_default_github_url()
        self.install_gh(
            "echo 'failed to fetch attestations for subject: dial tcp: lookup api.github.com: no such host' >&2\n"
            "exit 1\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertIn("could not reach GitHub", result.stderr)
        self.assertIn("checksum already verified", result.stderr)
        self.assertNotIn("refusing release binary", result.stderr)
        self.assert_version()

    def test_default_url_no_attestation_warns_and_installs(self):
        """A release with no attestation on record warns and still installs
        the checksum-verified release binary."""
        self.use_default_github_url()
        self.install_gh(
            "echo '✗ No attestations found for subject sha256:deadbeef' >&2\n"
            "exit 1\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assertIn("no provenance attestation", result.stderr)
        self.assertIn("checksum already verified", result.stderr)
        self.assertNotIn("refusing release binary", result.stderr)
        self.assert_version()

    def test_default_url_attestation_mismatch_refuses_release(self):
        """A `gh` that reports the artifact does not match its attestation
        refuses the release binary outright, with no cargo on PATH to
        fall back to."""
        self.use_default_github_url()
        self.install_gh(
            "echo 'Loaded 1 attestation from GitHub API' >&2\n"
            "echo '✗ Verification failed' >&2\n"
            "echo 'Error: the artifact does not match its attestation' >&2\n"
            "exit 1\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("does not match", result.stderr)
        self.assertIn("refusing release binary", result.stderr)
        self.assertNotIn("from release", result.stdout)
        self.assertFalse(self.binary.exists())

    def test_default_url_attestation_mismatch_falls_back_to_cargo(self):
        """An attestation mismatch refuses the release binary, then
        bootstrap falls through to the cargo source build (step 3)."""
        self.use_default_github_url()
        self.install_gh(
            "echo '✗ Verification failed' >&2\n"
            "echo 'Error: the artifact does not match its attestation' >&2\n"
            "exit 1\n"
        )
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$*\" >> cargo-args\n"
            "mkdir -p target/release\n"
            "cp fallback-binary target/release/multiverse\n"
        )
        cargo.chmod(0o755)
        (self.root / "fallback-binary").write_text(
            f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("does not match", result.stderr)
        self.assertIn("refusing release binary", result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assert_version()

    def test_corrupt_checksum_refuses_install(self):
        """A SHA256SUMS entry that doesn't match the downloaded archive
        refuses the install and leaves no leftover temp directory."""
        (self.releases / "SHA256SUMS").write_text(f"{'0' * 64}  {self.archive_name}\n")
        result = self.bootstrap()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("checksum mismatch", result.stderr)
        self.assertFalse(self.binary.exists())
        self.assertEqual(list((self.work / "tmp").iterdir()), [])

    def test_missing_checksum_refuses_install(self):
        """No SHA256SUMS entry for the archive refuses the install."""
        (self.releases / "SHA256SUMS").unlink()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertFalse(self.binary.exists())

    def test_missing_release_builds_from_source(self):
        """No matching release archive, but cargo is on PATH: bootstrap
        builds from source (step 3) and installs the result."""
        self.remove_release()
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$*\" >> cargo-args\n"
            "mkdir -p target/release\n"
            "cp fallback-binary target/release/multiverse\n"
        )
        cargo.chmod(0o755)
        (self.root / "fallback-binary").write_text(
            f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n"
        )
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertEqual(
            (self.root / "cargo-args").read_text().splitlines()[0],
            "build --release --locked -p mv-cli",
        )
        self.assert_version()

    def test_source_build_uses_the_executable_cargo_reports(self):
        """With a target directory outside the checkout, the binary cargo
        reports is installed, not a stale one left in target/release."""
        self.remove_release()
        built = self.work / "shared target/release/multiverse"
        built.parent.mkdir(parents=True)
        built.write_text(f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n")
        stale = self.root / "target/release/multiverse"
        stale.parent.mkdir(parents=True)
        stale.write_text("#!/bin/sh\nprintf 'multiverse 0.0.0\\n'\n")
        messages = self.work / "messages.json"
        messages.write_text(
            json.dumps({"reason": "compiler-artifact", "target": {"name": "mv_core"},
                        "executable": None}, separators=(",", ":")) + "\n"
            + json.dumps({"reason": "compiler-artifact", "target": {"name": "multiverse"},
                          "executable": str(built), "fresh": True}, separators=(",", ":")) + "\n"
            + json.dumps({"reason": "build-finished", "success": True}, separators=(",", ":")) + "\n"
        )
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            "case \"$*\" in\n"
            f"*--message-format=json*) while IFS= read -r line; do printf '%s\\n' \"$line\"; done < '{messages}' ;;\n"
            "esac\n"
        )
        cargo.chmod(0o755)
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assert_version()

    def test_download_failure_reports_the_network_error(self):
        """A download that never got an answer is reported as one, with the
        downloader's own error, and every transfer has time limits."""
        for tool, status, limits in (
            ("curl", 28, ("--connect-timeout", "--speed-time", "--max-time")),
            ("wget", 4, ("--timeout=", "--tries=")),
        ):
            with self.subTest(tool=tool):
                (self.tools / "curl").unlink(missing_ok=True)
                log = self.work / f"{tool}.log"
                fake = self.tools / tool
                fake.write_text(
                    "#!/bin/sh\n"
                    f"printf '%s\\n' \"$*\" >> '{log}'\n"
                    "echo 'fixture: connection timed out' >&2\n"
                    "echo 'Giving up.' >&2\n"
                    f"exit {status}\n"
                )
                fake.chmod(0o755)
                result = self.bootstrap()
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("release download failed: ", result.stderr)
                self.assertIn("could not download the release binary", result.stderr)
                self.assertNotIn("no release binary available", result.stderr)
                for limit in limits:
                    self.assertIn(limit, log.read_text())
                self.assertFalse(self.binary.exists())
                self.assertEqual(list((self.work / "tmp").iterdir()), [])
                self.assertIn("fixture: connection timed out", result.stderr)

    def write_release(self, text):
        """Replace the release fixture with a checksummed archive whose
        `multiverse` is the script `text`."""
        payload = self.work / "replacement-payload"
        payload.write_text(text)
        payload.chmod(0o755)
        archive = self.releases / self.archive_name
        with tarfile.open(archive, "w:gz") as bundle:
            bundle.add(payload, arcname="multiverse")
        checksum = subprocess.check_output(
            ["shasum", "-a", "256", archive.name], cwd=self.releases, text=True,
        )
        (self.releases / "SHA256SUMS").write_text(checksum)

    def install_stub_cargo(self):
        """Install a fake cargo whose build output is a working binary."""
        cargo = self.tools / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            "mkdir -p target/release\n"
            "cp fallback-binary target/release/multiverse\n"
        )
        cargo.chmod(0o755)
        (self.root / "fallback-binary").write_text(
            f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n"
        )

    def install_stale_binary(self):
        """Put an older working bin/multiverse in place; return its bytes."""
        self.binary.parent.mkdir(parents=True)
        self.binary.write_text("#!/bin/sh\nprintf 'multiverse 0.0.0\\n'\n")
        self.binary.chmod(0o755)
        return self.binary.read_bytes()

    def assert_only_binary_in_bin(self):
        """No staged file is left beside bin/multiverse."""
        self.assertEqual([p.name for p in self.binary.parent.iterdir()], ["multiverse"])

    def test_release_binary_that_cannot_run_builds_from_source(self):
        """A checksum-verified binary that fails `--version` here (a newer
        glibc, say) is not installed; the source build is used instead."""
        self.write_release("#!/bin/sh\necho 'GLIBC_2.39 not found' >&2\nexit 1\n")
        self.install_stub_cargo()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("does not run on this host", result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertNotIn("from release", result.stdout)
        self.assert_version()
        self.assert_only_binary_in_bin()

    def test_release_binary_that_cannot_run_without_cargo_keeps_old_binary(self):
        """With no cargo either, bootstrap fails and says why, and the
        binary already installed is untouched."""
        self.write_release("#!/bin/sh\nexit 1\n")
        stale = self.install_stale_binary()
        result = self.bootstrap()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("does not run on this host and no cargo found on PATH", result.stderr)
        self.assertNotIn("no release binary available", result.stderr)
        self.assertEqual(self.binary.read_bytes(), stale)
        self.assert_only_binary_in_bin()

    def test_release_binary_is_renamed_from_inside_bin(self):
        """The last move onto bin/multiverse starts in bin/ itself, so it is
        a rename even when TMPDIR is on another filesystem."""
        log = self.work / "mv.log"
        mv = self.tools / "mv"
        real = mv.resolve()
        mv.unlink()
        mv.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$@\" >> {shlex.quote(str(log))}\n"
            f"exec {shlex.quote(str(real))} \"$@\"\n"
        )
        mv.chmod(0o755)
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        source, destination = map(Path, log.read_text().splitlines()[-2:])
        self.assertEqual(destination.resolve(), self.binary.resolve())
        self.assertEqual(source.parent.resolve(), self.binary.parent.resolve())
        self.assert_version()
        self.assert_only_binary_in_bin()

    def test_source_build_never_writes_into_the_old_binary(self):
        """The source build replaces bin/multiverse by rename: a process
        still running the old file keeps the old bytes."""
        self.remove_release()
        self.install_stub_cargo()
        stale = self.install_stale_binary()
        running = self.work / "running-binary"
        os.link(self.binary, running)
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertEqual(running.read_bytes(), stale)
        self.assert_version()
        self.assert_only_binary_in_bin()

    def test_archive_member_with_group_other_write_is_clamped(self):
        """A packed `multiverse` entry carrying group/other write (an
        accidental build-machine umask, or a tampered/mirrored archive) is
        clamped to 0o755 on install, not left writable by anyone but the
        owner. umask 0 removes the host's own umask as a confound -- `tar`
        extraction otherwise masks the packed mode down to a safe value on
        its own, independent of bootstrap-plugin.sh's chmod."""
        payload = self.work / "writable-payload"
        payload.write_text(f"#!/bin/sh\nprintf 'multiverse {self.version}\\n'\n")
        payload.chmod(0o666)
        archive = self.releases / self.archive_name
        with tarfile.open(archive, "w:gz") as bundle:
            bundle.add(payload, arcname="multiverse")
        checksum = subprocess.check_output(
            ["shasum", "-a", "256", archive.name], cwd=self.releases, text=True,
        )
        (self.releases / "SHA256SUMS").write_text(checksum)
        old_umask = os.umask(0)
        try:
            result = self.bootstrap()
        finally:
            os.umask(old_umask)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("from release", result.stdout)
        self.assert_version()
        mode = self.binary.stat().st_mode & 0o777
        self.assertEqual(mode, 0o755, oct(mode))

    def test_missing_release_and_cargo_explains_recovery(self):
        """With neither a matching release archive nor cargo on PATH,
        bootstrap fails (step 4) with a message naming both recovery paths
        and the caller-appropriate retry hint."""
        self.remove_release()
        for caller, hint in (("install", "re-run 'herdr plugin install'"), ("action", "retry the action")):
            with self.subTest(caller=caller):
                result = self.bootstrap(caller)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("no release binary available", result.stderr)
                self.assertIn("no cargo found on PATH", result.stderr)
                self.assertIn("install rustc", result.stderr)
                self.assertIn(hint, result.stderr)
                self.assertFalse(self.binary.exists())


if __name__ == "__main__":
    unittest.main()
