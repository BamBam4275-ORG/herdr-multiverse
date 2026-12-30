#!/usr/bin/env python3
"""Offline regressions for scripts/release/install-local.sh.

Uses temporary Git remotes, fake build/install tools and an isolated HOME.
Also covers the identical main-ancestor guard in scripts/gate.sh.
Never calls a real herdr, multiverse timer, launchctl, or systemctl.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scripts/release/install-local.sh"
GATE = REPO / "scripts/gate.sh"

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
        self.build_log = self.root / "build.log"
        self.git_log = self.root / "git.log"
        self.source = self.root / "source"
        self.remote = self.root / "origin.git"
        self.real_git = shutil.which("git")
        self.assertIsNotNone(self.real_git)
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

        (self.tools / "python3").symlink_to(sys.executable)
        (self.tools / "cargo").write_text(
            '#!/bin/sh\nprintf "%s\\n" "$*" >> "$FAKE_BUILD_LOG"\nexit 73\n'
        )
        (self.tools / "cargo").chmod(0o755)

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
            "FAKE_BUILD_LOG": str(self.build_log),
            "FAKE_GIT_LOG": str(self.git_log),
            "REAL_GIT": str(self.real_git),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.root / "config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.root / "state"),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "Fixture",
            "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
            "GIT_COMMITTER_NAME": "Fixture",
            "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
            "LC_ALL": "C",
            "LANG": "C",
        }

        # Every guard, including old installer regressions, sees only these
        # local repositories. Never fetch from the developer checkout's origin.
        self.source.mkdir()
        self.git("init", "--quiet", "--initial-branch=main")
        (self.source / "scripts/release").mkdir(parents=True)
        self.script = self.source / "scripts/release/install-local.sh"
        self.gate = self.source / "scripts/gate.sh"
        shutil.copyfile(SCRIPT, self.script)
        shutil.copyfile(GATE, self.gate)
        self.git("add", "scripts")
        self.git("commit", "--quiet", "-m", "base fixture")
        self.base = self.git("rev-parse", "HEAD")
        self.git("commit", "--quiet", "--allow-empty", "-m", "main fixture")
        self.main = self.git("rev-parse", "HEAD")
        for version in ("0.1.8", "0.1.82", "0.1.84", "1.2.2", "1.2.3", "1.2.4"):
            self.git("tag", "v" + version)
        self.git("init", "--quiet", "--bare", "--initial-branch=main", str(self.remote))
        self.git("remote", "add", "origin", str(self.remote))
        self.git("push", "--quiet", "origin", "main", "--tags")
        record_dir = Path(self.git("rev-parse", "--git-path", "multiverse-deploy-guard"))
        self.record_dir = record_dir if record_dir.is_absolute() else self.source / record_dir

    def git(self, *args):
        return subprocess.check_output(
            [self.real_git, "-C", str(self.source), *args], env=self.env,
            text=True, stderr=subprocess.PIPE, timeout=10,
        ).strip()

    def run_script(self, args, check=True, extra_env=None):
        env = dict(self.env)
        if extra_env:
            env.update(extra_env)
        result = subprocess.run(
            ["sh", str(self.script), *args],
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

    def run_gate(self):
        # Even an admitted gate stops at the first fake cargo command. No
        # workspace build, conformance, or plugin suite can run in this fixture.
        return subprocess.run(
            ["sh", str(self.gate)], env=self.env, cwd=self.root,
            capture_output=True, text=True, timeout=15,
        )

    def records(self):
        return [json.loads(path.read_text()) for path in sorted(self.record_dir.glob("*.json"))]

    def assert_guard(self, entry, allowed, reason):
        before = len(self.records())
        if entry == "install-local":
            result = self.run_script(["--link", str(self.link), "1.2.3"], check=False)
            expected = 0 if allowed else 1
        else:
            result = self.run_gate()
            expected = 73 if allowed else 1
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        records = self.records()
        self.assertEqual(len(records), before + 1)
        record = next(record for record in records if record["entry"] == entry)
        self.assertEqual(record["result"], "allowed" if allowed else "refused")
        self.assertIn(reason, record["reason"])
        self.assertIn(reason, result.stdout + result.stderr)
        self.assertEqual(
            self.git("for-each-ref", "--format=%(refname)", "refs/multiverse/deploy-guard/"), ""
        )
        if not allowed:
            self.assertEqual(self.herdr_calls(), [])
            self.assertFalse(self.build_log.exists())
            self.assertFalse(self.mv_log.exists())
            self.assertFalse(self.link.exists())
            self.assertEqual(self.install_bins(), [])
        return record

    def spy_git(self):
        # This wrapper still delegates to real Git against the temp remote.
        # Only fetch can be failed or stalled; no network service is contacted.
        wrapper = self.tools / "git"
        wrapper.write_text("#!" + sys.executable + "\n" + r'''import json
import os
from pathlib import Path
import subprocess
import sys
import time

args = sys.argv[1:]
if "fetch" in args:
    log = Path(os.environ["FAKE_GIT_LOG"])
    previous = log.read_text().splitlines() if log.exists() else []
    with log.open("a") as stream:
        stream.write(json.dumps(dict(args=args, env={key: os.environ.get(key) for key in (
            "GIT_TERMINAL_PROMPT", "GIT_SSH_COMMAND", "GIT_SSH_VARIANT", "GIT_ASKPASS"
        )})) + "\n")
    mode = os.environ.get("FAKE_GIT_FETCH", "")
    if mode == "fail" or (mode == "fail-once" and not previous):
        sys.exit(1)
    if mode == "stall":
        subprocess.Popen([sys.executable, "-c",
                          "import pathlib, sys, time; time.sleep(2); pathlib.Path(sys.argv[1]).touch()",
                          os.environ["FAKE_GIT_ORPHAN_MARKER"]])
        time.sleep(60)
os.execv(os.environ["REAL_GIT"], [os.environ["REAL_GIT"], *args])
''')
        wrapper.chmod(0o755)

    def fetch_calls(self):
        if not self.git_log.exists():
            return []
        return [json.loads(line) for line in self.git_log.read_text().splitlines()]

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

    def test_prune_refuses_a_checkout_that_resolves_to_a_shared_folder(self):
        # `checkout` links to a sibling, so `checkout/bin/../..` is the folder
        # that holds every install, the new one included.
        shared = self.install_root / "multiverse-plugin" / "shared"
        (shared / "bin").mkdir(parents=True)
        self.plant_install("old-a", "0.1.0", 1_000_000_000)
        old = self.install_root / "multiverse-plugin" / "old-a" / "checkout"
        (old / "bin" / "multiverse").rename(shared / "bin" / "multiverse")
        (old / "bin").rmdir()
        old.rmdir()
        old.symlink_to(shared)
        self.plant_install("old-b", "0.1.1", 1_000_000_100)
        result = self.run_script(["--link", str(self.link), "1.2.3"], check=False)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("not the install directory of", result.stderr)
        self.assertTrue((shared / "bin" / "multiverse").exists())
        self.assertIn("old-b", {path.name for path in self.install_dirs()})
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


    def test_guard_blocks_remote_main_lagging_behind_candidate(self):
        # The tracking ref claims the candidate is main; the actual remote
        # main lags. A private fresh fetch must override that stale claim.
        self.git("--git-dir=" + str(self.remote), "update-ref", "refs/heads/main", self.base)
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                record = self.assert_guard(entry, False, "not an ancestor")
                self.assertEqual(record["commit"], self.main)
                self.assertEqual(record["main_commit"], self.base)
        self.assertEqual(self.git("rev-parse", "refs/remotes/origin/main"), self.main)

    def test_guard_accepts_after_refreshing_lagging_tracking_ref(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                record = self.assert_guard(entry, True, "is an ancestor")
                self.assertEqual(record["main_commit"], self.main)
        # The private fetch must not mutate the normal tracking ref.
        self.assertEqual(self.git("rev-parse", "refs/remotes/origin/main"), self.base)

    def test_guard_accepts_with_missing_tracking_ref(self):
        self.git("update-ref", "-d", "refs/remotes/origin/main")
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                self.assert_guard(entry, True, "is an ancestor")
        result = subprocess.run(
            [self.real_git, "-C", str(self.source), "show-ref", "--verify", "refs/remotes/origin/main"],
            env=self.env, capture_output=True, timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)

    def test_guard_refuses_missing_remote_main_despite_tracking_ref(self):
        self.git("--git-dir=" + str(self.remote), "update-ref", "-d", "refs/heads/main")
        self.spy_git()
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                record = self.assert_guard(entry, False, "unavailable after two fetch attempts")
                self.assertIsNone(record["main_commit"])
        self.assertEqual(len(self.fetch_calls()), 4)

    def test_guard_refuses_commit_newer_than_remote_main(self):
        self.git("commit", "--quiet", "--allow-empty", "-m", "unpublished candidate")
        candidate = self.git("rev-parse", "HEAD")
        self.git("tag", "--force", "v1.2.3")
        # An ahead tracking ref is no substitute for the remote's answer.
        self.git("update-ref", "refs/remotes/origin/main", candidate)
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                record = self.assert_guard(entry, False, "not an ancestor")
                self.assertEqual(record["commit"], candidate)
                self.assertEqual(record["main_commit"], self.main)

    def test_guard_refuses_divergent_candidate(self):
        self.git("checkout", "--quiet", "--detach", self.base)
        self.git("commit", "--quiet", "--allow-empty", "-m", "side branch")
        self.git("tag", "--force", "v1.2.3")
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                self.assert_guard(entry, False, "not an ancestor")

    def test_guard_accepts_older_ancestor(self):
        self.git("tag", "--force", "v1.2.3", self.base)
        self.git("checkout", "--quiet", "--detach", self.base)
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                record = self.assert_guard(entry, True, "is an ancestor")
                self.assertEqual(record["commit"], self.base)
                self.assertEqual(record["main_commit"], self.main)

    def test_guard_missing_local_release_tag_refuses_before_fetch(self):
        self.git("tag", "--delete", "v1.2.3")
        self.spy_git()
        record = self.assert_guard("install-local", False, "cannot resolve the requested commit")
        self.assertIsNone(record["commit"])
        self.assertEqual(self.fetch_calls(), [])

    def test_guard_annotated_release_tag_checks_peeled_commit(self):
        self.git("tag", "--force", "--annotate", "-m", "release fixture", "v1.2.3")
        record = self.assert_guard("install-local", True, "is an ancestor")
        self.assertEqual(record["commit"], self.main)

    def test_guard_fetch_is_private_bounded_and_noninteractive(self):
        fetch_head = self.source / ".git/FETCH_HEAD"
        fetch_head.write_text("leave this alone\n")
        self.spy_git()
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                self.assert_guard(entry, True, "is an ancestor")
        calls = self.fetch_calls()
        self.assertEqual(len(calls), 2)
        for call in calls:
            args = call["args"]
            for flag in ("--quiet", "--no-tags", "--no-write-fetch-head", "--refmap="):
                self.assertIn(flag, args)
            self.assertEqual(args[-2], "origin")
            self.assertTrue(args[-1].startswith("+refs/heads/main:refs/multiverse/deploy-guard/"))
            self.assertTrue(args[-1].endswith("/main"))
            self.assertEqual(call["env"]["GIT_TERMINAL_PROMPT"], "0")
            self.assertEqual(call["env"]["GIT_ASKPASS"], "true")
            self.assertIn("BatchMode=yes", call["env"]["GIT_SSH_COMMAND"])
            self.assertIn("ConnectTimeout=10", call["env"]["GIT_SSH_COMMAND"])
        self.assertNotEqual(calls[0]["args"][-1], calls[1]["args"][-1])
        self.assertEqual(fetch_head.read_text(), "leave this alone\n")

    def test_guard_retries_once_after_fetch_failure(self):
        self.spy_git()
        self.env["FAKE_GIT_FETCH"] = "fail-once"
        record = self.assert_guard("install-local", True, "is an ancestor")
        self.assertEqual(record["main_commit"], self.main)
        self.assertEqual(len(self.fetch_calls()), 2)

    def test_guard_refuses_unreachable_remote_after_retry(self):
        self.git("remote", "set-url", "origin", str(self.root / "missing.git"))
        self.spy_git()
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                self.assert_guard(entry, False, "unavailable after two fetch attempts")
        self.assertEqual(len(self.fetch_calls()), 4)

    def test_guard_timeout_kills_fetch_helpers_and_refuses(self):
        self.spy_git()
        self.env["FAKE_GIT_FETCH"] = "stall"
        marker = self.root / "orphan-helper"
        self.env["FAKE_GIT_ORPHAN_MARKER"] = str(marker)
        # Scale only fetch's 30-second deadline in the isolated script copy;
        # exercise the real process-group timeout and retry without a long test.
        for script in (self.script, self.gate):
            script.write_text(script.read_text().replace(
                "communicate(timeout=30)",
                'communicate(timeout=1 if "fetch" in args else 30)',
            ))
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                self.assert_guard(entry, False, "unavailable after two fetch attempts")
        time.sleep(1.2)
        self.assertFalse(marker.exists(), "fetch helper survived the deadline")
        self.assertEqual(len(self.fetch_calls()), 4)

    def test_guard_cannot_record_refuses_before_install_or_build(self):
        self.record_dir.write_text("not a directory")
        for entry in ("install-local", "gate"):
            with self.subTest(entry=entry):
                result = (self.run_script(["--link", str(self.link), "1.2.3"], check=False)
                          if entry == "install-local" else self.run_gate())
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("cannot record", result.stderr)
        self.assertEqual(self.herdr_calls(), [])
        self.assertFalse(self.build_log.exists())

    def test_guard_dry_run_with_missing_remote_leaves_no_git_writes(self):
        self.git("remote", "remove", "origin")
        self.spy_git()
        git_dir = self.source / ".git"
        before = {path.relative_to(git_dir): path.read_bytes()
                  for path in git_dir.rglob("*") if path.is_file()}
        result = self.run_script(["--dry-run", "--link", str(self.link), "1.2.3"])
        after = {path.relative_to(git_dir): path.read_bytes()
                 for path in git_dir.rglob("*") if path.is_file()}
        self.assertIn("would verify", result.stdout)
        self.assertEqual(before, after)
        self.assertFalse(self.record_dir.exists())
        self.assertEqual(self.fetch_calls(), [])
        self.assertEqual(self.herdr_calls(), [])

    def test_guard_idempotent_install_still_checks_fresh_main(self):
        args = ["--link", str(self.link), "1.2.3"]
        self.run_script(args)
        self.assertEqual(len(self.records()), 1)
        self.git("--git-dir=" + str(self.remote), "update-ref", "refs/heads/main", self.base)
        result = self.run_script(args, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("not an ancestor", result.stderr)
        self.assertEqual(len(self.herdr_calls()), 1)
        self.assertEqual(len(self.records()), 2)
        self.assertEqual(self.refresh_calls(), 1)

    def test_guard_blocks_candidate_tag_even_when_installer_head_is_on_main(self):
        # The installer must check the requested tag, not its own checkout HEAD.
        self.git("commit", "--quiet", "--allow-empty", "-m", "unpublished tag")
        self.git("tag", "--force", "v1.2.3")
        self.git("checkout", "--quiet", "--detach", self.main)
        self.assert_guard("install-local", False, "not an ancestor")

    def test_guard_implementation_matches_between_entry_points(self):
        def guard(path):
            return path.read_text().split("check_main_ancestor() {\n", 1)[1].split("\n}\n", 1)[0]
        self.assertEqual(guard(SCRIPT), guard(GATE))


if __name__ == "__main__":
    program = unittest.main(verbosity=2, exit=False)
    sys.exit(0 if program.result.wasSuccessful() else 1)
