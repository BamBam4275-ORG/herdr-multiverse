#!/usr/bin/env python3
"""Offline regressions for scripts/release/install-local.sh.

Uses a fake herdr script, a fake pgrep, and a temporary HOME/install root.
Never calls a real herdr, multiverse timer, launchctl, or systemctl.
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scripts/release/install-local.sh"

FAKE_HERDR = r'''#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_HERDR_LOG"
[ "$1" = plugin ] && [ "$2" = install ] || {
    echo "fake-herdr: unexpected $*" >&2
    exit 9
}
shift 2
repo=$1
shift
ref=
yes=0
while [ $# -gt 0 ]; do
    case $1 in
        --ref) ref=$2; shift 2 ;;
        --ref=*) ref=${1#--ref=}; shift ;;
        --yes) yes=1; shift ;;
        *) echo "fake-herdr: unexpected $*" >&2; exit 9 ;;
    esac
done
[ "$repo" = "BamBam4275-ORG/herdr-multiverse" ] || {
    echo "fake-herdr: unexpected repo $repo" >&2
    exit 9
}
[ "$yes" = 1 ] || { echo "fake-herdr: missing --yes" >&2; exit 9; }
[ -n "$ref" ] || { echo "fake-herdr: missing --ref" >&2; exit 9; }

n=0
if [ -f "$FAKE_HERDR_DIR/calls" ]; then
    n=$(cat "$FAKE_HERDR_DIR/calls")
fi
n=$((n + 1))
printf '%s\n' "$n" > "$FAKE_HERDR_DIR/calls"

fail_times=${FAKE_HERDR_FAIL_TIMES:-0}
if [ "$n" -le "$fail_times" ]; then
    echo "fatal: git fetch-pack: invalid index-pack output" >&2
    exit 1
fi
if [ -n "${FAKE_HERDR_FAIL_OTHER:-}" ]; then
    echo "fatal: some other install error" >&2
    exit 1
fi

version=${FAKE_HERDR_VERSION:-${ref#v}}
refresh_exit=${FAKE_MV_REFRESH_EXIT:-0}
hash=install-$n
dest="$MULTIVERSE_INSTALL_ROOT/multiverse-plugin/$hash/checkout/bin"
mkdir -p "$dest"
cat > "$dest/multiverse" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$FAKE_MV_LOG"
case "\$1" in
  --version) printf '%s\n' "multiverse $version" ;;
  timer)
    if [ "\$2" = refresh ]; then
      exit $refresh_exit
    fi
    echo "fake-multiverse: unexpected timer \$*" >&2
    exit 99
    ;;
  *)
    echo "fake-multiverse: unexpected \$*" >&2
    exit 99
    ;;
esac
EOF
chmod 0755 "$dest/multiverse"
# Distinct mtimes so prune can rank this checkout newest, unless the test
# pins one (a release binary keeps its build time, so a rollback is older).
stamp=${FAKE_HERDR_STAMP:-$((1000000000 + n * 10))}
TZ=UTC0 touch -t "$(date -u -r "$stamp" '+%Y%m%d%H%M.%S' 2>/dev/null || date -u -d "@$stamp" '+%Y%m%d%H%M.%S')" "$dest/multiverse" 2>/dev/null || true
printf '%s\n' "$version" > "$FAKE_HERDR_DIR/installed-version"
printf 'fake-herdr: installed %s at %s\n' "$version" "$dest/multiverse"
'''

FAKE_PGREP_NONE = '''#!/bin/sh
exit 1
'''

FAKE_PGREP_MATCH = '''#!/bin/sh
exit 0
'''

FAKE_SLEEP = '''#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_SLEEP_LOG"
exit 0
'''

PATH_HERDR = '''#!/bin/sh
printf '%s\n' "$*" >> "$PATH_HERDR_LOG"
echo "path-herdr: must not be called" >&2
exit 99
'''


class InstallLocalTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mv-install-local-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.home = self.root / "home"
        self.tools = self.root / "tools"
        self.install_root = self.root / "github-installations"
        self.link_dir = self.root / "bin"
        self.link = self.link_dir / "multiverse"
        self.home.mkdir()
        self.tools.mkdir()
        self.install_root.mkdir()
        self.link_dir.mkdir()
        self.herdr_log = self.root / "herdr.log"
        self.mv_log = self.root / "multiverse.log"
        self.sleep_log = self.root / "sleep.log"
        self.path_herdr_log = self.root / "path-herdr.log"
        self.herdr_dir = self.root / "fake-herdr-state"
        self.herdr_dir.mkdir()

        fake_herdr = self.tools / "fake-herdr"
        fake_herdr.write_text(FAKE_HERDR)
        fake_herdr.chmod(0o755)
        (self.tools / "pgrep").write_text(FAKE_PGREP_NONE)
        (self.tools / "pgrep").chmod(0o755)
        (self.tools / "sleep").write_text(FAKE_SLEEP)
        (self.tools / "sleep").chmod(0o755)
        path_herdr = self.tools / "herdr"
        path_herdr.write_text(PATH_HERDR)
        path_herdr.chmod(0o755)

        self.env = {
            "PATH": str(self.tools) + os.pathsep + "/usr/bin" + os.pathsep + "/bin",
            "HOME": str(self.home),
            "TMPDIR": str(self.root),
            "HERDR_BIN_PATH": str(fake_herdr),
            "MULTIVERSE_INSTALL_ROOT": str(self.install_root),
            "MULTIVERSE_SWEEP_WAIT_SECONDS": "0",
            "MULTIVERSE_SWEEP_POLL_SECONDS": "0",
            "FAKE_HERDR_LOG": str(self.herdr_log),
            "FAKE_HERDR_DIR": str(self.herdr_dir),
            "FAKE_MV_LOG": str(self.mv_log),
            "FAKE_SLEEP_LOG": str(self.sleep_log),
            "PATH_HERDR_LOG": str(self.path_herdr_log),
            "LC_ALL": "C",
            "LANG": "C",
        }

    def run_script(self, args, check=True, extra_env=None):
        env = dict(self.env)
        if extra_env:
            env.update(extra_env)
        result = subprocess.run(
            ["sh", str(SCRIPT), *args],
            env=env,
            cwd=str(self.root),
            capture_output=True,
            text=True,
            timeout=15,
        )
        if check:
            self.assertEqual(
                result.returncode, 0, result.stdout + result.stderr
            )
        return result

    def herdr_calls(self):
        if not self.herdr_log.exists():
            return []
        return [line for line in self.herdr_log.read_text().splitlines() if line]

    def path_herdr_calls(self):
        if not self.path_herdr_log.exists():
            return []
        return [line for line in self.path_herdr_log.read_text().splitlines() if line]

    def install_bins(self):
        return sorted(self.install_root.glob("multiverse-*/*/checkout/bin/multiverse"))

    def install_dirs(self):
        dirs = []
        for bin_path in self.install_bins():
            dirs.append(bin_path.parent.parent.parent)
        return dirs

    def refresh_calls(self):
        if not self.mv_log.exists():
            return 0
        return self.mv_log.read_text().splitlines().count("timer refresh")

    def plant_install(self, name, version, mtime, refresh_exit=0):
        dest = self.install_root / "multiverse-plugin" / name / "checkout" / "bin"
        dest.mkdir(parents=True)
        bin_path = dest / "multiverse"
        bin_path.write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >> "{self.mv_log}"\n'
            'case "$1" in\n'
            f'  --version) printf "%s\\n" "multiverse {version}" ;;\n'
            f'  timer) [ "$2" = refresh ] && exit {refresh_exit}; exit 99 ;;\n'
            "  *) exit 99 ;;\n"
            "esac\n"
        )
        bin_path.chmod(0o755)
        os.utime(bin_path, (mtime, mtime))
        return bin_path

    def test_help(self):
        result = self.run_script(["--help"])
        self.assertIn("Usage:", result.stdout)
        self.assertIn("--dry-run", result.stdout)
        self.assertIn("--link", result.stdout)
        self.assertEqual(self.herdr_calls(), [])

    def test_missing_link_is_usage(self):
        result = self.run_script(["1.2.3"], check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("MULTIVERSE_LINK", result.stderr)
        self.assertEqual(self.herdr_calls(), [])

    def test_relative_link_refused(self):
        result = self.run_script(["--link", "relative/multiverse", "1.2.3"], check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("absolute", result.stderr)

    def test_success_cold_start(self):
        result = self.run_script(["--link", str(self.link), "v1.2.3"])
        self.assertIn("installed 1.2.3 -> " + str(self.link), result.stdout.splitlines())
        self.assertTrue(self.link.is_symlink())
        target = Path(os.path.realpath(self.link))
        self.assertTrue(target.exists())
        self.assertEqual(
            subprocess.check_output([str(self.link), "--version"], text=True).strip(),
            "multiverse 1.2.3",
        )
        calls = self.herdr_calls()
        self.assertEqual(len(calls), 1)
        self.assertIn("plugin install BamBam4275-ORG/herdr-multiverse --ref v1.2.3 --yes", calls[0])
        self.assertEqual(self.path_herdr_calls(), [])
        mv_calls = self.mv_log.read_text().splitlines()
        self.assertIn("timer refresh", mv_calls)

    def test_version_without_v_prefix(self):
        result = self.run_script(["--link", str(self.link), "1.2.3"])
        self.assertTrue(any(line.startswith("installed 1.2.3 ->") for line in result.stdout.splitlines()))
        self.assertIn("--ref v1.2.3", self.herdr_calls()[0])

    def test_version_mismatch(self):
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_HERDR_VERSION": "9.9.9"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("expected 'multiverse 1.2.3'", result.stderr)
        self.assertFalse(self.link.exists())
        self.assertEqual(self.path_herdr_calls(), [])

    def test_version_mismatch_keeps_old_link_and_prunes_nothing(self):
        old = self.plant_install("old-a", "0.1.0", 1_000_000_000)
        self.plant_install("old-b", "0.1.1", 1_000_000_001)
        self.plant_install("old-c", "0.1.2", 1_000_000_002)
        self.link.symlink_to(old)
        inode_before = self.link.lstat().st_ino
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_HERDR_VERSION": "9.9.9"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("expected 'multiverse 1.2.3'", result.stderr)
        self.assertEqual(os.readlink(self.link), str(old))
        self.assertEqual(self.link.lstat().st_ino, inode_before)
        self.assertEqual(len(self.install_dirs()), 4)
        self.assertNotIn("removed ", result.stdout)
        self.assertNotIn("rolled back", result.stdout)
        self.assertEqual(self.refresh_calls(), 0)

    def test_failed_refresh_rolls_back(self):
        old = self.plant_install("old-a", "0.1.0", 1_000_000_000)
        self.plant_install("old-b", "0.1.1", 1_000_000_001)
        self.plant_install("old-c", "0.1.2", 1_000_000_002)
        self.link.symlink_to(old)
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_MV_REFRESH_EXIT": "7"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("timer refresh failed (exit 7)", result.stderr)
        self.assertIn(f"rolled back to {old}", result.stdout.splitlines())
        self.assertNotIn("installed 1.2.3 ->", result.stdout)
        self.assertEqual(os.readlink(self.link), str(old))
        # Once on the new bin, once on the restored link.
        self.assertEqual(self.refresh_calls(), 2)
        self.assertEqual(len(self.install_dirs()), 4)
        self.assertNotIn("removed ", result.stdout)
        self.assertEqual([p.name for p in self.link_dir.iterdir()], ["multiverse"])

    def test_failed_upgrade_then_retry_old_version_repairs_herdr(self):
        args = ["--link", str(self.link), "1.2.2"]
        self.run_script(args)
        old = self.link.resolve()
        installed_version = self.herdr_dir / "installed-version"
        self.assertEqual(installed_version.read_text().strip(), "1.2.2")

        failed = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_MV_REFRESH_EXIT": "7"},
        )
        self.assertEqual(failed.returncode, 1)
        self.assertIn("timer refresh failed (exit 7)", failed.stderr)
        self.assert_linked(old, "1.2.2")
        self.assertEqual(installed_version.read_text().strip(), "1.2.3")

        # The restored link alone does not mean Herdr was rolled back. Keep
        # the old binary's mtime older than the failed upgrade, as in a release.
        self.run_script(args, extra_env={"FAKE_HERDR_STAMP": "1000000010"})
        self.assertEqual(installed_version.read_text().strip(), "1.2.2")
        self.assertEqual(len(self.herdr_calls()), 3)
        self.assertIn("--ref v1.2.2 --yes", self.herdr_calls()[-1])
        fresh = self.install_root / "multiverse-plugin/install-3/checkout/bin/multiverse"
        self.assert_linked(fresh, "1.2.2")
        self.assertEqual(self.refresh_calls(), 4)

        self.run_script(args)
        self.assertEqual(len(self.herdr_calls()), 3)
        self.assertEqual(self.refresh_calls(), 4)
        self.assert_linked(fresh, "1.2.2")

    def test_rollback_restores_relative_link_when_its_refresh_fails_too(self):
        old = self.plant_install("old-a", "0.1.0", 1_000_000_000, refresh_exit=5)
        relative = os.path.relpath(old, self.link_dir)
        self.link.symlink_to(relative)
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_MV_REFRESH_EXIT": "7"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("also failed on the restored link", result.stderr)
        self.assertIn(f"rolled back to {relative}", result.stdout.splitlines())
        self.assertEqual(os.readlink(self.link), relative)
        self.assertEqual(self.refresh_calls(), 2)

    def test_rollback_without_previous_link(self):
        for index in range(3):
            self.plant_install(f"old-{index}", f"0.1.{index}", 1_000_000_000 + index)
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_MV_REFRESH_EXIT": "7"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("timer refresh failed (exit 7)", result.stderr)
        self.assertIn("had no previous target", result.stderr)
        self.assertNotIn("rolled back to", result.stdout)
        self.assertEqual(self.refresh_calls(), 1)
        self.assertEqual(len(self.install_dirs()), 4)

    def test_rollback_with_missing_previous_target(self):
        gone = self.install_root / "gone/multiverse"
        self.link.symlink_to(gone)
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_MV_REFRESH_EXIT": "7"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"previous target {gone} no longer exists", result.stderr)
        self.assertNotIn("rolled back to", result.stdout)
        self.assertEqual(self.refresh_calls(), 1)

    def test_retry_on_fetch_error(self):
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            extra_env={"FAKE_HERDR_FAIL_TIMES": "2"},
        )
        self.assertTrue(any(line.startswith("installed 1.2.3 ->") for line in result.stdout.splitlines()))
        self.assertEqual(len(self.herdr_calls()), 3)
        self.assertIn("retrying (1/3)", result.stderr)
        self.assertIn("retrying (2/3)", result.stderr)
        self.assertIn("invalid index-pack output", result.stderr)

    def test_retry_exhausted(self):
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_HERDR_FAIL_TIMES": "5"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.herdr_calls()), 3)
        self.assertIn("failed after 3 attempts", result.stderr)
        self.assertFalse(self.link.exists())

    def test_non_transient_error_does_not_retry(self):
        result = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_HERDR_FAIL_OTHER": "1"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.herdr_calls()), 1)
        self.assertNotIn("retrying", result.stderr)

    def test_prune_keeps_two(self):
        self.plant_install("old-a", "0.1.0", 1_000_000_000)
        self.plant_install("old-b", "0.1.1", 1_000_000_100)
        self.plant_install("old-c", "0.1.2", 1_000_000_200)
        result = self.run_script(["--link", str(self.link), "1.2.3"])
        remaining = {path.name for path in self.install_dirs()}
        self.assertEqual(len(remaining), 2)
        self.assertIn("old-c", remaining)
        self.assertTrue(any(name.startswith("install-") for name in remaining))
        self.assertNotIn("old-a", remaining)
        self.assertNotIn("old-b", remaining)
        self.assertIn("removed ", result.stdout)
        self.assertTrue(self.link.exists())
        self.assertEqual(
            subprocess.check_output([str(self.link), "--version"], text=True).strip(),
            "multiverse 1.2.3",
        )

    def test_prune_after_rollback_keeps_last_good(self):
        self.run_script(["--link", str(self.link), "1.2.2"])
        good = os.readlink(self.link)
        failed = self.run_script(
            ["--link", str(self.link), "1.2.3"],
            check=False,
            extra_env={"FAKE_MV_REFRESH_EXIT": "7"},
        )
        self.assertEqual(failed.returncode, 1)
        self.assertIn(f"rolled back to {good}", failed.stdout.splitlines())
        self.assertEqual(len(self.install_dirs()), 2)
        result = self.run_script(["--link", str(self.link), "1.2.4"])
        # install-1 is 1.2.2 (last good), install-2 is 1.2.3 (rolled back).
        self.assertEqual(
            [path.name for path in self.install_dirs()], ["install-1", "install-3"]
        )
        self.assertEqual(result.stdout.count("removed "), 1)
        self.assertEqual(
            subprocess.check_output([good, "--version"], text=True).strip(),
            "multiverse 1.2.2",
        )
        self.assertEqual(
            subprocess.check_output([str(self.link), "--version"], text=True).strip(),
            "multiverse 1.2.4",
        )

    def test_prune_without_rollback_keeps_new_and_previous(self):
        for version in ("1.2.2", "1.2.3", "1.2.4"):
            result = self.run_script(["--link", str(self.link), version])
        self.assertEqual(
            [path.name for path in self.install_dirs()], ["install-2", "install-3"]
        )
        self.assertEqual(result.stdout.count("removed "), 1)
        self.assertEqual(
            subprocess.check_output([str(self.link), "--version"], text=True).strip(),
            "multiverse 1.2.4",
        )

    def assert_linked(self, bin_path, version):
        self.assertEqual(os.path.realpath(self.link), os.path.realpath(bin_path))
        self.assertEqual(
            subprocess.check_output([str(self.link), "--version"], text=True).strip(),
            f"multiverse {version}",
        )

    def test_rollback_to_older_version_with_older_mtime(self):
        self.plant_install("old-a", "0.1.81", 1_000_000_100)
        current = self.plant_install("current", "0.1.83", 1_000_000_300)
        self.link.symlink_to(current)
        args = ["--link", str(self.link), "0.1.82"]
        result = self.run_script(args, extra_env={"FAKE_HERDR_STAMP": "1000000200"})
        self.assertIn("installed 0.1.82 -> " + str(self.link), result.stdout.splitlines())
        self.assertEqual(len(self.herdr_calls()), 1)
        fresh = self.install_root / "multiverse-plugin/install-1/checkout/bin/multiverse"
        self.assertLess(fresh.stat().st_mtime, current.stat().st_mtime)
        self.assert_linked(fresh, "0.1.82")
        # Both the version just installed and the one linked before survive.
        self.assertEqual(
            [path.name for path in self.install_dirs()], ["current", "install-1"]
        )
        # The newer 0.1.83 on disk must not undo the no-op on a re-run.
        again = self.run_script(args)
        self.assertIn("installed 0.1.82 -> " + str(self.link), again.stdout.splitlines())
        self.assertEqual(len(self.herdr_calls()), 1)
        self.assertEqual(self.refresh_calls(), 1)
        self.assert_linked(fresh, "0.1.82")

    def test_rollback_prefers_the_new_install_over_a_kept_copy(self):
        # Both 0.1.82 copies carry the same mtime, and "a-kept" sorts first.
        self.plant_install("a-kept", "0.1.82", 1_000_000_200)
        current = self.plant_install("current", "0.1.83", 1_000_000_300)
        self.link.symlink_to(current)
        self.run_script(
            ["--link", str(self.link), "0.1.82"],
            extra_env={"FAKE_HERDR_STAMP": "1000000200"},
        )
        self.assertEqual(len(self.herdr_calls()), 1)
        fresh = self.install_root / "multiverse-plugin/install-1/checkout/bin/multiverse"
        self.assert_linked(fresh, "0.1.82")
        self.assertEqual(
            [path.name for path in self.install_dirs()], ["current", "install-1"]
        )

    def test_upgrade_links_new_version_and_keeps_previous(self):
        self.plant_install("old-a", "0.1.82", 1_000_000_100)
        current = self.plant_install("current", "0.1.83", 1_000_000_200)
        self.link.symlink_to(current)
        self.run_script(
            ["--link", str(self.link), "0.1.84"],
            extra_env={"FAKE_HERDR_STAMP": "1000000300"},
        )
        fresh = self.install_root / "multiverse-plugin/install-1/checkout/bin/multiverse"
        self.assert_linked(fresh, "0.1.84")
        self.assertEqual(
            [path.name for path in self.install_dirs()], ["current", "install-1"]
        )

    def test_rollback_with_no_matching_install_fails_without_relinking(self):
        self.plant_install("old-a", "0.1.81", 1_000_000_100)
        current = self.plant_install("current", "0.1.83", 1_000_000_300)
        self.link.symlink_to(current)
        inode_before = self.link.lstat().st_ino
        # 0.1.8 is a prefix of every version here: only an exact match counts.
        result = self.run_script(
            ["--link", str(self.link), "0.1.8"],
            check=False,
            extra_env={"FAKE_HERDR_STAMP": "1000000200", "FAKE_HERDR_VERSION": "0.1.80"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("expected 'multiverse 0.1.8'", result.stderr)
        self.assertEqual(os.readlink(self.link), str(current))
        self.assertEqual(self.link.lstat().st_ino, inode_before)
        self.assertEqual(self.refresh_calls(), 0)
        self.assertEqual(len(self.install_dirs()), 3)

    def test_replaces_existing_symlink(self):
        pinned = self.plant_install("pinned", "0.0.1", 1_000_000_000)
        self.plant_install("old-b", "0.1.1", 1_000_000_100)
        self.plant_install("old-c", "0.1.2", 1_000_000_200)
        self.link.symlink_to(pinned)
        result = self.run_script(["--link", str(self.link), "1.2.3"])
        remaining = {path.name for path in self.install_dirs()}
        self.assertTrue(any(name.startswith("install-") for name in remaining))
        self.assertTrue(self.link.is_symlink())
        self.assertEqual(
            subprocess.check_output([str(self.link), "--version"], text=True).strip(),
            "multiverse 1.2.3",
        )
        self.assertIn("removed ", result.stdout)
        self.assertEqual(len(remaining), 2)

    def test_idempotent_rerun(self):
        first = self.run_script(["--link", str(self.link), "1.2.3"])
        self.assertTrue(any(line.startswith("installed 1.2.3 ->") for line in first.stdout.splitlines()))
        target_before = os.path.realpath(self.link)
        dirs_before = sorted(p.as_posix() for p in self.install_dirs())
        herdr_before = list(self.herdr_calls())
        mtime_before = self.link.lstat().st_mtime
        time.sleep(0.05)
        second = self.run_script(["--link", str(self.link), "1.2.3"])
        self.assertTrue(any(line.startswith("installed 1.2.3 ->") for line in second.stdout.splitlines()))
        self.assertEqual(self.herdr_calls(), herdr_before)
        self.assertEqual(os.path.realpath(self.link), target_before)
        self.assertEqual(sorted(p.as_posix() for p in self.install_dirs()), dirs_before)
        self.assertEqual(self.link.lstat().st_mtime, mtime_before)
        self.assertEqual(self.path_herdr_calls(), [])

    def test_dry_run_writes_nothing(self):
        result = self.run_script(["--dry-run", "--link", str(self.link), "1.2.3"])
        self.assertIn("would run:", result.stdout)
        self.assertIn("plugin install", result.stdout)
        self.assertIn("would point", result.stdout)
        self.assertIn("timer refresh", result.stdout)
        self.assertIn("would install 1.2.3 ->", result.stdout)
        self.assertFalse(self.link.exists())
        self.assertEqual(self.install_bins(), [])
        self.assertEqual(self.herdr_calls(), [])
        self.assertFalse(self.mv_log.exists())
        self.assertEqual(self.path_herdr_calls(), [])

    def test_dry_run_idempotent_already_installed(self):
        self.run_script(["--link", str(self.link), "1.2.3"])
        self.herdr_log.write_text("")
        target_before = os.path.realpath(self.link)
        result = self.run_script(["--dry-run", "--link", str(self.link), "1.2.3"])
        self.assertIn("would no-op", result.stdout)
        self.assertTrue(any(line.startswith("installed 1.2.3 ->") for line in result.stdout.splitlines()))
        self.assertEqual(self.herdr_calls(), [])
        self.assertEqual(os.path.realpath(self.link), target_before)

    def test_link_env_without_flag(self):
        result = self.run_script(
            ["1.2.3"], extra_env={"MULTIVERSE_LINK": str(self.link)}
        )
        self.assertTrue(any(line.startswith("installed 1.2.3 ->") for line in result.stdout.splitlines()))
        self.assertTrue(self.link.is_symlink())

    def test_sweep_timeout(self):
        (self.tools / "pgrep").write_text(FAKE_PGREP_MATCH)
        (self.tools / "pgrep").chmod(0o755)
        result = self.run_script(["--link", str(self.link), "1.2.3"], check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("sweep --tick is still running", result.stderr)
        self.assertEqual(self.herdr_calls(), [])
        self.assertFalse(self.link.exists())

    def test_regular_file_link_refused(self):
        self.link.write_text("not a symlink")
        result = self.run_script(["--link", str(self.link), "1.2.3"], check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("not a symlink", result.stderr)
        self.assertEqual(self.link.read_text(), "not a symlink")

    def test_invalid_version(self):
        result = self.run_script(["--link", str(self.link), "not-a-version"], check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("invalid version", result.stderr)
        self.assertEqual(self.herdr_calls(), [])


if __name__ == "__main__":
    program = unittest.main(verbosity=2, exit=False)
    sys.exit(0 if program.result.wasSuccessful() else 1)
