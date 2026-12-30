#!/usr/bin/env python3
"""Replay every recorded scenario against Rust (default), Python, or both.

Also runs the diff_fuzz normalizer unit tests, which need no frozen Python
reference, and verifies that the lockfiles of the two crates outside the
workspace (conformance/history/runner and scripts/rehearsal/seed-check) pin
its crates at the workspace version. Rust is built from this checkout unless
--rust-bin explicitly overrides it; that build also runs the history runner's
own tests.
Exit status: 0 all non-skipped selected implementations, unit tests, and lock
checks pass, 1 parity, unit test, or lock check failure, 2 setup error.
MV_REQUIRE_CAPABILITIES turns a capability SKIP into a FAIL (see
process_inspection.py); an unknown name in it is a setup error.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import process_inspection  # noqa: E402
import run_scenario  # noqa: E402
import test_diff_fuzz  # noqa: E402
from rust_binary import build_rust_binary  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parent.parent
SCENARIOS_DIR = Path(__file__).resolve().parent / "scenarios"
HISTORY_RUNNER = "conformance/history/runner"
SEED_CHECK = "scripts/rehearsal/seed-check"


def check_history_runner_lock(repo_root: Path = REPO_ROOT) -> bool:
    """Verify conformance/history/runner/Cargo.lock matches workspace crate versions."""
    return _check_nested_lock("history runner lock", HISTORY_RUNNER, repo_root)


def check_seed_check_lock(repo_root: Path = REPO_ROOT) -> bool:
    """Verify scripts/rehearsal/seed-check/Cargo.lock matches workspace crate versions."""
    return _check_nested_lock("seed-check lock", SEED_CHECK, repo_root)


def _check_nested_lock(label: str, crate: str, repo_root: Path) -> bool:
    """Verify `<crate>/Cargo.lock`, a workspace of its own that path-depends on
    this one's crates, matches workspace crate versions."""
    workspace_manifest = repo_root / "Cargo.toml"
    nested_manifest = repo_root / crate / "Cargo.toml"
    nested_lock = repo_root / crate / "Cargo.lock"
    try:
        workspace = tomllib.loads(workspace_manifest.read_text(encoding="utf-8"))
        workspace_version = workspace["workspace"]["package"]["version"]
        workspace_versions: dict[str, str] = {}
        for member in workspace["workspace"]["members"]:
            pkg = tomllib.loads((repo_root / member / "Cargo.toml").read_text(encoding="utf-8"))["package"]
            ver = pkg["version"]
            if isinstance(ver, dict) and ver.get("workspace") is True:
                workspace_versions[pkg["name"]] = workspace_version
            elif isinstance(ver, str):
                workspace_versions[pkg["name"]] = ver
            else:
                raise ValueError(f"unsupported version spec for {pkg['name']}: {ver!r}")
        nested_deps = tomllib.loads(nested_manifest.read_text(encoding="utf-8")).get("dependencies", {})
        expected_direct = sorted(name for name in nested_deps if name in workspace_versions)
        lock = tomllib.loads(nested_lock.read_text(encoding="utf-8"))
    except (OSError, KeyError, TypeError, ValueError) as exc:
        print(f"{label}: FAIL ({exc})")
        return False

    matched: dict[str, list[str]] = {}
    mismatches: list[tuple[str, str | None, str]] = []
    for pkg in lock.get("package", []):
        name = pkg.get("name")
        if name in workspace_versions:
            lock_version = pkg.get("version")
            matched.setdefault(name, []).append(str(lock_version))
            expected = workspace_versions[name]
            if lock_version != expected:
                mismatches.append((name, lock_version, expected))

    missing_direct = [name for name in expected_direct if name not in matched]
    if not matched or missing_direct:
        detail = (
            f"missing direct workspace dependencies: {', '.join(missing_direct)}"
            if missing_direct
            else "no workspace crates found in lockfile"
        )
        print(f"{label}: FAIL ({detail})")
        return False

    if mismatches:
        details = ", ".join(
            f"{name} ({lock_ver} != {expected})"
            for name, lock_ver, expected in sorted(mismatches)
        )
        update_flags = " ".join(f"-p {name}" for name in sorted({name for name, _, _ in mismatches}))
        print(
            f"{label}: FAIL ({details}); refresh with: "
            f"cargo update --manifest-path {crate}/Cargo.toml {update_flags}"
        )
        return False

    print(f"{label}: PASS ({len(matched)} workspace crates match {workspace_version})")
    return True


def run_history_runner_tests(repo_root: Path = REPO_ROOT) -> bool:
    """Run the history runner's own tests: old on-disk history still reads.

    The crate is its own workspace, so `cargo test --workspace` never reaches
    it. It builds under the ignored root `target/`, keeping the checkout clean
    for `scripts/ci/gate.sh`.
    """
    result = subprocess.run(
        [
            "cargo", "test", "--locked",
            "--manifest-path", f"{HISTORY_RUNNER}/Cargo.toml",
            "--target-dir", "target/history-runner",
        ],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False, stdin=subprocess.DEVNULL, timeout=600,
    )
    if result.returncode != 0:
        print(result.stdout)
        print(result.stderr)
        print(f"history runner tests: FAIL (exit {result.returncode})")
        return False
    print("history runner tests: PASS")
    return True


def run_diff_fuzz_unit_tests() -> bool:
    """Run the diff_fuzz normalizer unit tests; no frozen Python reference needed."""
    suite = unittest.TestLoader().loadTestsFromModule(test_diff_fuzz)
    result = unittest.TextTestRunner(verbosity=0, stream=sys.stdout).run(suite)
    passed = result.testsRun - len(result.failures) - len(result.errors)
    print(f"diff_fuzz unit tests: {passed}/{result.testsRun} passed")
    return result.wasSuccessful()


def main(argv: list[str] | None = None) -> int:
    """Parse CLI args, build Rust if needed, replay every scenario against
    each selected implementation, and print a pass/fail/skip summary."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--impl", choices=["rust", "python", "both"], default="rust")
    parser.add_argument(
        "--python-repo", default=os.environ.get("MV_CONFORMANCE_PYTHON_REPO"),
        help="frozen oracle checkout; required only for python/both",
    )
    parser.add_argument("--rust-bin", help="explicit binary override (skips cargo build)")
    args = parser.parse_args(argv)
    try:
        process_inspection.required()
    except ValueError as exc:
        print(exc)
        return 2
    unit_tests_ok = run_diff_fuzz_unit_tests()
    locks_ok = all([check_history_runner_lock(), check_seed_check_lock()])
    runner_tests_ok = True
    implementations = ["python", "rust"] if args.impl == "both" else [args.impl]
    if "python" in implementations and not args.python_repo:
        print("Python replay requires --python-repo or MV_CONFORMANCE_PYTHON_REPO")
        return 2

    if "rust" in implementations:
        try:
            if args.rust_bin:
                args.rust_bin = str(Path(args.rust_bin).resolve())
            else:
                args.rust_bin = build_rust_binary()
                runner_tests_ok = run_history_runner_tests()
        except (OSError, subprocess.CalledProcessError, RuntimeError) as exc:
            print(f"Rust build failed: {exc}", file=sys.stderr)
            if isinstance(exc, subprocess.CalledProcessError):
                print(exc.stdout, file=sys.stderr)
                print(exc.stderr, file=sys.stderr)
            return 2

    scenarios = sorted(SCENARIOS_DIR.glob("*.json"))
    if not scenarios:
        print(f"no scenarios found under {SCENARIOS_DIR}")
        return 2

    failed = {impl: 0 for impl in implementations}
    skipped = {impl: 0 for impl in implementations}
    print("scenario | implementation | step | command | result")
    print("--- | --- | --- | --- | ---")
    for path in scenarios:
        scenario = json.loads(path.read_text())
        for impl in implementations:
            result = run_scenario.run_scenario(
                scenario, impl=impl, python_repo=args.python_repo, rust_bin=args.rust_bin
            )
            if result.skipped:
                skipped[impl] += 1
                print(f"{scenario['id']} [{impl}]: {process_inspection.SKIP_STATUS}")
                continue
            for step in result.steps:
                print(f"{scenario['id']} | {impl} | {step.index} | "
                      f"{json.dumps(step.argv)} | {step.status}")
            status = "PASS" if result.ok else "FAIL"
            print(f"{scenario['id']} [{impl}]: {status}")
            if not result.ok:
                failed[impl] += 1
                for failure in result.failures:
                    print(f"  - {failure}")

    print("; ".join(
        format_impl_summary(impl, len(scenarios), failed[impl], skipped[impl])
        for impl in implementations
    ))
    checks_ok = unit_tests_ok and locks_ok and runner_tests_ok
    return 1 if any(failed.values()) or not checks_ok else 0


def format_impl_summary(impl: str, total: int, failed: int, skipped: int) -> str:
    """Implementation total line. With no skips this stays `{impl}: P/T passed`."""
    passed = total - failed - skipped
    if skipped:
        return f"{impl}: {passed}/{total} passed, {skipped} skipped"
    return f"{impl}: {passed}/{total} passed"


if __name__ == "__main__":
    raise SystemExit(main())
