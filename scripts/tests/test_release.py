#!/usr/bin/env python3
"""Build/package real macOS releases and exercise the isolated install hook."""

import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True
from test_bootstrap import BootstrapTests, REPO


class RealReleaseTests(BootstrapTests):
    """Reruns select BootstrapTests cases against real packaged release
    archives and a real source build, instead of the fast fixtures the
    parent class stubs; `main()` below builds `built_binaries` and
    `release_source` before this suite runs."""

    build_env = None
    built_binaries = None

    def test_missing_release_builds_from_source(self):
        """Override: build bin/multiverse from this repo's real source tree
        with a real cargo invocation, rather than BootstrapTests' stubbed
        cargo fixture."""
        self.remove_release()
        # Copy only build inputs, never the frozen Python reference or user data.
        for name in ("crates", "fixtures/herdr", "prompts", "templates"):
            shutil.copytree(REPO / name, self.root / name)
        for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "config.example.toml"):
            shutil.copy2(REPO / name, self.root / name)
        self.assertFalse((self.root / "target").exists())
        self.env.update({
            "PATH": self.build_env["PATH"],
            "CARGO_HOME": self.build_env["CARGO_HOME"],
            "RUSTUP_HOME": self.build_env["RUSTUP_HOME"],
            "CARGO_BUILD_JOBS": self.build_env["CARGO_BUILD_JOBS"],
        })
        result = self.bootstrap()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("from source with cargo", result.stdout)
        self.assertTrue((self.root / "target/release/multiverse").is_file())
        self.assert_version()

    def test_each_packaged_target_installs_exact_binary(self):
        """For every real packaged archive, spoof `uname` to that target's
        platform and verify bootstrap selects it and installs its exact
        bytes, or refuses it by name when this host cannot execute it."""
        # Bootstrap runs each binary before installing it. The native one must
        # run; Intel translation is not required on ARM CI.
        for target, built in self.built_binaries.items():
            with self.subTest(target=target):
                self.binary.unlink(missing_ok=True)
                system, machine = {
                    "aarch64-apple-darwin": ("Darwin", "arm64"),
                    "x86_64-apple-darwin": ("Darwin", "x86_64"),
                    "aarch64-unknown-linux-gnu": ("Linux", "aarch64"),
                    "x86_64-unknown-linux-gnu": ("Linux", "x86_64"),
                }[target]
                uname = self.tools / "uname"
                uname.unlink(missing_ok=True)
                uname.write_text(
                    f'#!/bin/sh\ncase "$1" in -s) echo {system};; -m) echo {machine};; *) exit 1;; esac\n'
                )
                uname.chmod(0o755)
                result = self.bootstrap()
                if target != self.target and not can_run(built):
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    self.assertIn(
                        f"multiverse-{target}.tar.gz does not run on this host", result.stderr
                    )
                    self.assertFalse(self.binary.exists())
                    continue
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"({target}) from release", result.stdout)
                self.assertEqual(self.binary.read_bytes(), built.read_bytes())
                if target == self.target:
                    self.assert_version()


def can_run(binary):
    """True when this host can execute `binary --version`."""
    try:
        return subprocess.run([str(binary), "--version"], capture_output=True, check=False).returncode == 0
    except OSError:
        return False


def run(command, env, cwd=REPO):
    """Echo `command` and run it with `check=True`, failing fast on error."""
    print("+ " + " ".join(map(str, command)), flush=True)
    subprocess.run(command, cwd=cwd, env=env, check=True)


def run_tests(summary):
    """Require every selected real-release test to run without skips."""
    names = (
        "test_verified_release_and_existing_binary",
        "test_each_packaged_target_installs_exact_binary",
        "test_corrupt_checksum_refuses_install",
        "test_missing_checksum_refuses_install",
        "test_missing_release_builds_from_source",
        "test_missing_release_and_cargo_explains_recovery",
    )
    suite = unittest.TestSuite(RealReleaseTests(name) for name in names)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    summary.append(
        f"Tests: {result.testsRun}/{len(names)} run, {len(result.failures)} failures, "
        f"{len(result.errors)} errors, {len(result.skipped)} skipped."
    )
    for test, reason in result.skipped:
        summary.append(f"- Skipped test `{test.id()}`: {reason}")
    return 0 if (
        result.wasSuccessful() and not result.skipped and result.testsRun == len(names)
    ) else 1


def build_and_test(summary):
    """Build real release archives for every available target (both Apple
    targets, plus Linux targets with a cross compiler on PATH), checksum
    them the same way release.yml does, then run RealReleaseTests against
    the result. macOS-only: this is what actually builds the Apple
    binaries."""
    if platform.system() != "Darwin":
        raise SystemExit("test_release.py requires macOS to build both Apple release targets")
    with tempfile.TemporaryDirectory(prefix="release-test-", dir=REPO / "scripts") as temp:
        work = Path(temp)
        dist = work / "dist"
        dist.mkdir()
        home = work / "home"
        home.mkdir()
        env = os.environ.copy()
        env.pop("RUSTUP_TOOLCHAIN", None)
        env.update({
            "HOME": str(home),
            "CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
            "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
            "CARGO_TARGET_DIR": str(REPO / "target"),
            "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"),
        })
        targets = ["aarch64-apple-darwin", "x86_64-apple-darwin"]
        for arch in ("aarch64", "x86_64"):
            compiler = shutil.which(f"{arch}-linux-gnu-gcc")
            if compiler:
                target = f"{arch}-unknown-linux-gnu"
                targets.append(target)
                env[f"CARGO_TARGET_{target.upper().replace('-', '_')}_LINKER"] = compiler
            else:
                skipped = f"Skipped target `{arch}-unknown-linux-gnu`: no existing cross compiler"
                print(skipped, flush=True)
                summary.append(f"- {skipped}")
        summary.append("Requested targets: " + ", ".join(f"`{target}`" for target in targets))
        built_binaries = {}
        for target in targets:
            run(["rustup", "target", "add", target], env)
            run([str(REPO / "scripts/build.sh"), target], env)
            binary = REPO / "target" / target / "release/multiverse"
            built_binaries[target] = binary
            # Keep these operations identical to release.yml's packaging step.
            with tempfile.TemporaryDirectory(dir=work) as stage:
                staged = Path(stage) / "multiverse"
                shutil.copy2(binary, staged)
                staged.chmod(staged.stat().st_mode | 0o111)
                archive = f"multiverse-{target}.tar.gz"
                run(
                    ["tar", "-C", stage, "-czf", archive, "multiverse"],
                    {**env, "COPYFILE_DISABLE": "1"}, dist,
                )
                with (dist / f"{archive}.sha256").open("wb") as checksum:
                    subprocess.run(
                        ["shasum", "-a", "256", archive], cwd=dist, env=env,
                        stdout=checksum, check=True,
                    )
            summary.append(f"- Built and packaged `{target}`")
        with (dist / "SHA256SUMS").open("wb") as checksums:
            for checksum in sorted(dist.glob("*.sha256")):
                checksums.write(checksum.read_bytes())
                checksum.unlink()
        run(["shasum", "-a", "256", "-c", "SHA256SUMS"], env, dist)
        RealReleaseTests.release_source = dist
        RealReleaseTests.build_env = env
        RealReleaseTests.built_binaries = built_binaries
        return run_tests(summary)


def main():
    summary = ["## Real release tests"]
    started = time.monotonic()
    exit_code = None
    try:
        exit_code = build_and_test(summary)
        return exit_code
    finally:
        status = {0: "passed", 1: "failed", None: "build/test setup did not complete"}[exit_code]
        summary.append(f"Result: {status}. Skipped tests are failures.")
        summary.append(f"Wall time: {time.monotonic() - started:.2f} seconds.")
        report = "\n\n".join(summary) + "\n"
        print(report, flush=True)
        if os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as output:
                output.write(report)


if __name__ == "__main__":
    sys.exit(main())
