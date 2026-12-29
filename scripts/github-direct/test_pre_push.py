#!/usr/bin/env python3
"""GitHub-direct pre-push hook and installer regressions.

Run with: python3 scripts/github-direct/test_pre_push.py
"""

import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[2]
HOOK = REPO / "scripts/github-direct/pre-push"
INSTALL = REPO / "scripts/github-direct/install.sh"
ZERO = "0" * 40


class GithubDirectPrePushTests(unittest.TestCase):
    """scripts/github-direct/pre-push and install.sh, exercised against
    throwaway git repos with gitleaks stubbed via MV_GITLEAKS_BIN."""

    def setUp(self):
        """Isolated HOME, a stub gitleaks that logs argv and fails when
        GITLEAKS_FAIL_MARKER appears in --log-opts, and a fake-herdr that
        fails loudly if ever called."""
        self.temp = tempfile.TemporaryDirectory(prefix="gh-direct-test-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.home = self.work / "home"
        self.home.mkdir()
        self.tools = self.work / "tools"
        self.tools.mkdir()
        fake_herdr = self.home / "fake-herdr"
        fake_herdr.write_text("#!/bin/sh\nexit 99\n")
        fake_herdr.chmod(0o755)
        self.gitleaks_log = self.work / "gitleaks.log"
        self.gitleaks = self.tools / "gitleaks"
        self.gitleaks.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "version" ]; then\n'
            '    printf "%s\\n" "${FAKE_GITLEAKS_VERSION:-8.30.1}"\n'
            "    exit 0\n"
            "fi\n"
            'if [ -n "${GITLEAKS_LOG:-}" ]; then\n'
            '    printf "gitleaks %s\\n" "$*" >> "$GITLEAKS_LOG"\n'
            "fi\n"
            "log_opts=\n"
            "for arg in \"$@\"; do\n"
            '    case $arg in\n'
            '        --log-opts=*) log_opts=${arg#--log-opts=} ;;\n'
            "    esac\n"
            "done\n"
            'if [ -n "${GITLEAKS_FAIL_MARKER:-}" ]; then\n'
            '    case $log_opts in\n'
            '        *"$GITLEAKS_FAIL_MARKER"*) exit 1 ;;\n'
            "    esac\n"
            "fi\n"
            "exit 0\n"
        )
        self.gitleaks.chmod(0o755)
        path_without_gitleaks = os.pathsep.join(
            part
            for part in os.environ.get("PATH", os.defpath).split(os.pathsep)
            if part and not (Path(part) / "gitleaks").exists()
        )
        self.path_without_gitleaks = path_without_gitleaks
        self.env = {
            "PATH": str(self.tools) + os.pathsep + path_without_gitleaks,
            "HOME": str(self.home),
            "TMPDIR": str(self.work),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_AUTHOR_NAME": "Hook Test",
            "GIT_AUTHOR_EMAIL": "hook-test@example.com",
            "GIT_COMMITTER_NAME": "Hook Test",
            "GIT_COMMITTER_EMAIL": "hook-test@example.com",
            "GITLEAKS_LOG": str(self.gitleaks_log),
            "MV_GITLEAKS_BIN": str(self.gitleaks),
            "HERDR_BIN_PATH": str(fake_herdr),
            "HERDR_PLUGIN_CONFIG_DIR": str(self.work / "plugin-config"),
            "HERDR_PLUGIN_STATE_DIR": str(self.work / "plugin-state"),
        }
        (self.work / "plugin-config").mkdir()
        (self.work / "plugin-state").mkdir()

    def git_env(self, extra=None):
        """Build the env for a git/hook invocation: the real environment
        overlaid with this test's isolated fixtures, with any ambient
        Multiverse state vars stripped so a test host's own fleet config
        can't leak in, then `extra` applied last so callers can override."""
        env = os.environ.copy()
        env.update(self.env)
        env.pop("MV_PRIVATE_NAMES", None)
        env.pop("MULTIVERSE_STATE_DIR", None)
        env.pop("MULTIVERSE_CONFIG", None)
        env.pop("MULTIVERSE_INVOCATION", None)
        if extra:
            env.update(extra)
        return env

    def git(self, repo, args, extra=None, check=True):
        """Run a git command against `repo` with the isolated test env."""
        return subprocess.run(
            ["git", "-C", str(repo), *args],
            env=self.git_env(extra),
            text=True,
            capture_output=True,
            check=check,
        )

    def make_repo(self, name="repo", cutover=True, gitleaks_toml=True):
        """Throwaway git repo with one root commit. When `cutover` is true,
        multiverse.cutoverRoot is set to that commit."""
        repo = self.work / name
        if repo.exists():
            shutil.rmtree(repo)
        repo.mkdir()
        (repo / "payload.txt").write_text("PUSHED\n")
        if gitleaks_toml:
            (repo / ".gitleaks.toml").write_text("title = 'fixture'\n")
        env = self.git_env()
        subprocess.run(
            ["git", "init", "-q", "-b", "main"],
            cwd=repo,
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        self.git(repo, ["config", "user.name", "Hook Test"])
        self.git(repo, ["config", "user.email", "hook-test@example.com"])
        self.git(repo, ["config", "commit.gpgsign", "false"])
        self.git(repo, ["add", "payload.txt"] + ([".gitleaks.toml"] if gitleaks_toml else []))
        self.git(repo, ["commit", "-q", "-m", "root"])
        root = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        if cutover:
            self.git(repo, ["config", "multiverse.cutoverRoot", root])
        return repo, root

    def add_commit(self, repo, message="descendant", content="PUSHED-2\n"):
        """Add a descendant commit on the current branch and return its sha."""
        (repo / "payload.txt").write_text(content)
        self.git(repo, ["add", "payload.txt"])
        self.git(repo, ["commit", "-q", "-m", message])
        return self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()

    def orphan_commit(self, repo, branch="old-history"):
        """Create an unrelated root commit on `branch` and return its sha."""
        self.git(repo, ["checkout", "--orphan", branch])
        self.git(repo, ["commit", "-q", "-m", "unrelated root"])
        return self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()

    def run_hook(self, repo, local_ref, local_sha, remote_ref, remote_sha, extra=None):
        """Invoke the standalone hook with one pre-push protocol line."""
        if self.gitleaks_log.exists():
            self.gitleaks_log.unlink()
        return subprocess.run(
            ["sh", str(HOOK), "origin", "https://example.invalid/repo.git"],
            input=f"{local_ref} {local_sha} {remote_ref} {remote_sha}\n",
            cwd=repo,
            env=self.git_env(extra),
            text=True,
            capture_output=True,
            check=False,
        )

    def combined(self, result):
        return result.stdout + result.stderr

    def install(self, repo, root, gate=None, force=False, extra=None, allow_outside=False):
        """Run install.sh against `repo`."""
        cmd = ["sh", str(INSTALL)]
        if force:
            cmd.append("--force")
        if allow_outside:
            cmd.append("--allow-outside-hooks-path")
        cmd.extend([str(repo), root])
        if gate is not None:
            cmd.append(gate)
        return subprocess.run(
            cmd,
            env=self.git_env(extra),
            text=True,
            capture_output=True,
            check=False,
        )

    def test_descendant_push_allowed(self):
        """A sha descended from the cutover root is allowed and prints ok."""
        repo, root = self.make_repo()
        sha = self.add_commit(repo)
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", ZERO)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        self.assertIn("pre-push: ok refs/heads/main", result.stderr)
        self.assertTrue(self.gitleaks_log.exists())
        log = self.gitleaks_log.read_text()
        self.assertIn("gitleaks git", log)
        self.assertIn("--redact", log)
        self.assertIn("--config", log)
        self.assertIn(f"{root}^!", log)
        self.assertIn(f"{root}..{sha}", log)

    def test_old_history_refused(self):
        """A sha that is not a descendant of the cutover root is refused
        with a message naming the ref and the old-history risk."""
        repo, root = self.make_repo()
        sha = self.orphan_commit(repo)
        result = self.run_hook(repo, "refs/heads/old-history", sha, "refs/heads/old-history", ZERO)
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("refs/heads/old-history", result.stderr)
        self.assertIn("cutover root", result.stderr)
        self.assertIn(root, result.stderr)
        self.assertIn("history from before the squash cutover", result.stderr)
        self.assertFalse(self.gitleaks_log.exists())

    def test_unset_root_refused(self):
        """An installed hook with multiverse.cutoverRoot unset refuses."""
        repo, _root = self.make_repo(cutover=False)
        sha = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", ZERO)
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("installed but not configured", result.stderr)
        self.assertIn("multiverse.cutoverRoot", result.stderr)

    def test_deletion_allowed(self):
        """A deletion (local sha all zeros) is allowed even with no root."""
        repo, _root = self.make_repo(cutover=False)
        result = self.run_hook(
            repo, "refs/heads/topic", ZERO, "refs/heads/topic", "1" * 40
        )
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        self.assertIn("pre-push: ok refs/heads/topic (delete)", result.stderr)

    def test_gitleaks_fail_refused(self):
        """A fake gitleaks that sees a marker in --log-opts refuses the push."""
        repo, _root = self.make_repo()
        sha = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        result = self.run_hook(
            repo,
            "refs/heads/main",
            sha,
            "refs/heads/main",
            ZERO,
            extra={"GITLEAKS_FAIL_MARKER": sha},
        )
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("gitleaks found a potential secret", result.stderr)
        self.assertIn("refs/heads/main", result.stderr)

    def test_missing_gitleaks_refused(self):
        """No gitleaks binary (and no MV_GITLEAKS_BIN) refuses the push."""
        repo, _root = self.make_repo()
        sha = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        extra = {
            "PATH": self.path_without_gitleaks,
            "MV_GITLEAKS_BIN": "gitleaks",
        }
        result = self.run_hook(
            repo, "refs/heads/main", sha, "refs/heads/main", ZERO, extra=extra
        )
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("gitleaks is not installed", result.stderr)

    def test_gate_fails_refused(self):
        """A non-zero project gate refuses the push."""
        repo, _root = self.make_repo()
        self.git(repo, ["config", "multiverse.prePushGate", "exit 7"])
        sha = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", ZERO)
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("project gate failed", result.stderr)
        self.assertIn("refs/heads/main", result.stderr)

    def test_gate_passes_sees_pushed_tree_not_worktree(self):
        """A passing gate runs against the pushed sha's tree, not the worktree,
        and sees MV_PUSH_SHA / MV_PUSH_REF."""
        repo, _root = self.make_repo()
        sha = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        (repo / "payload.txt").write_text("WORKTREE\n")
        seen = self.work / "gate-seen.txt"
        gate = (
            f'grep -q PUSHED payload.txt && ! grep -q WORKTREE payload.txt '
            f'&& printf "%s %s\\n" "$MV_PUSH_SHA" "$MV_PUSH_REF" > "{seen}"'
        )
        self.git(repo, ["config", "multiverse.prePushGate", gate])
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", ZERO)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        self.assertIn("pre-push: ok refs/heads/main", result.stderr)
        self.assertTrue(seen.exists(), combined)
        self.assertEqual(seen.read_text(), f"{sha} refs/heads/main\n")

    def test_gate_temp_dir_cleaned_up(self):
        """The git-archive temp dir is gone after both a passing and a
        failing gate."""
        repo, _root = self.make_repo()
        sha = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        pwd_file = self.work / "gate-pwd.txt"
        self.git(
            repo,
            ["config", "multiverse.prePushGate", f'pwd > "{pwd_file}"'],
        )
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", ZERO)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        self.assertTrue(pwd_file.exists(), combined)
        temp_dir = Path(pwd_file.read_text().strip())
        self.assertFalse(temp_dir.exists(), f"gate temp dir still present: {temp_dir}")

        pwd_file.unlink()
        self.git(
            repo,
            ["config", "multiverse.prePushGate", f'pwd > "{pwd_file}"; exit 1'],
        )
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", ZERO)
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertTrue(pwd_file.exists(), combined)
        temp_dir = Path(pwd_file.read_text().strip())
        self.assertFalse(
            temp_dir.exists(), f"gate temp dir still present after fail: {temp_dir}"
        )

    def test_gitleaks_range_incremental_uses_remote_dot_dot_local(self):
        """When the remote sha is present locally, log-opts is remote..local."""
        repo, root = self.make_repo()
        sha = self.add_commit(repo)
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", root)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        log = self.gitleaks_log.read_text()
        self.assertIn(f"--log-opts={root}..{sha}", log)
        self.assertNotIn("^!", log)

    def test_gitleaks_range_missing_remote_sha_includes_root(self):
        """A remote sha that is not in the local object db falls back to
        ROOT^! plus ROOT..sha."""
        repo, root = self.make_repo()
        sha = self.add_commit(repo)
        missing = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        result = self.run_hook(repo, "refs/heads/main", sha, "refs/heads/main", missing)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        log = self.gitleaks_log.read_text()
        self.assertIn(f"{root}^!", log)
        self.assertIn(f"{root}..{sha}", log)

    def test_install_sets_config(self):
        """install.sh records cutoverRoot and an optional gate command."""
        repo, root = self.make_repo(cutover=False)
        result = self.install(repo, root, gate="make test")
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        stored = self.git(repo, ["config", "--get", "multiverse.cutoverRoot"]).stdout.strip()
        self.assertEqual(stored, root)
        gate = self.git(repo, ["config", "--get", "multiverse.prePushGate"]).stdout.strip()
        self.assertEqual(gate, "make test")
        hook = Path(self.git(repo, ["rev-parse", "--git-common-dir"]).stdout.strip())
        if not hook.is_absolute():
            hook = repo / hook
        dest = hook / "hooks" / "pre-push"
        self.assertTrue(dest.is_file(), combined)
        self.assertTrue(dest.stat().st_mode & stat.S_IXUSR)
        self.assertIn(str(dest), result.stdout)
        self.assertIn(root, result.stdout)

    def test_install_refuses_existing_hook_without_force(self):
        """A different existing pre-push is left in place without --force."""
        repo, root = self.make_repo(cutover=False)
        common = self.git(repo, ["rev-parse", "--git-common-dir"]).stdout.strip()
        common_path = Path(common) if Path(common).is_absolute() else repo / common
        dest = common_path / "hooks" / "pre-push"
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text("#!/bin/sh\n# existing\nexit 0\n")
        dest.chmod(0o755)
        result = self.install(repo, root)
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("existing pre-push", result.stderr)
        self.assertEqual(dest.read_text(), "#!/bin/sh\n# existing\nexit 0\n")
        self.assertFalse(list(dest.parent.glob("pre-push.bak-*")))

    def test_install_force_keeps_backup(self):
        """--force replaces a different hook and writes pre-push.bak-<epoch>."""
        repo, root = self.make_repo(cutover=False)
        common = self.git(repo, ["rev-parse", "--git-common-dir"]).stdout.strip()
        common_path = Path(common) if Path(common).is_absolute() else repo / common
        dest = common_path / "hooks" / "pre-push"
        dest.parent.mkdir(parents=True, exist_ok=True)
        old = "#!/bin/sh\n# existing\nexit 0\n"
        dest.write_text(old)
        dest.chmod(0o755)
        result = self.install(repo, root, force=True)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        backups = list(dest.parent.glob("pre-push.bak-*"))
        self.assertEqual(len(backups), 1, combined)
        self.assertEqual(backups[0].read_text(), old)
        self.assertEqual(dest.read_text(), HOOK.read_text())
        self.assertIn("backup", result.stdout)

    def test_install_refuses_unknown_root(self):
        """A root sha that is not a commit in the repo is refused."""
        repo, _root = self.make_repo(cutover=False)
        missing = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        result = self.install(repo, missing)
        combined = self.combined(result)
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("not a commit", result.stderr)
        cfg = self.git(repo, ["config", "--get", "multiverse.cutoverRoot"], check=False)
        self.assertNotEqual(cfg.returncode, 0)

    def test_install_hooks_path_untracked(self):
        """core.hooksPath to an untracked directory receives the hook."""
        repo, root = self.make_repo(cutover=False)
        hooks = repo / "my-hooks"
        hooks.mkdir()
        self.git(repo, ["config", "core.hooksPath", "my-hooks"])
        result = self.install(repo, root)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 0, combined)
        dest = hooks / "pre-push"
        self.assertTrue(dest.is_file(), combined)
        self.assertEqual(dest.read_text(), HOOK.read_text())
        self.assertTrue(dest.stat().st_mode & stat.S_IXUSR)

    def test_install_refuses_global_hooks_path(self):
        """A core.hooksPath from the global config is shared by every
        repository: nothing is written there, and a repository-local
        setting still wins over it."""
        repo, root = self.make_repo(cutover=False)
        shared = self.work / "shared-hooks"
        shared.mkdir()
        global_config = self.work / "global.gitconfig"
        global_config.write_text(f'[core]\n\thooksPath = "{shared}"\n')
        extra = {"GIT_CONFIG_GLOBAL": str(global_config)}
        result = self.install(repo, root, extra=extra)
        combined = self.combined(result)
        self.assertEqual(result.returncode, 2, combined)
        self.assertIn("outside this repository's own config", result.stderr)
        self.assertEqual(list(shared.iterdir()), [])

        (repo / "my-hooks").mkdir()
        self.git(repo, ["config", "core.hooksPath", "my-hooks"])
        result = self.install(repo, root, extra=extra)
        self.assertEqual(result.returncode, 0, self.combined(result))
        self.assertTrue((repo / "my-hooks/pre-push").is_file())
        self.assertEqual(list(shared.iterdir()), [])

    def test_install_refuses_hooks_path_outside_the_repository(self):
        """A repository-local core.hooksPath that resolves outside the
        repository is refused before anything is written there, however it
        is spelled; --allow-outside-hooks-path installs there."""
        repo, root = self.make_repo(cutover=False)
        outside = self.work / "outside"
        # Shares the repository's path as a string prefix, but is not inside.
        sibling = self.work / "repo-hooks"
        (repo / "link").symlink_to(outside)
        (repo / "dangling").symlink_to(self.work / "missing")
        cases = {
            "absolute": (str(outside), outside),
            "relative": ("../outside", outside),
            "home": ("~/hooks", self.home / "hooks"),
            "symlink": ("link", outside),
            "below a symlink": ("link/new/hooks", outside / "new/hooks"),
            "parent of a missing directory": ("new/../../outside", outside),
            "sibling with the same prefix": (str(sibling), sibling),
        }
        for name, (value, target) in cases.items():
            with self.subTest(name):
                outside.mkdir()
                self.git(repo, ["config", "core.hooksPath", value])
                result = self.install(repo, root, gate="true")
                self.assertEqual(result.returncode, 2, self.combined(result))
                self.assertIn("outside this repository", result.stderr)
                self.assertIn("--allow-outside-hooks-path", result.stderr)
                self.assertIn("multiverse.cutoverRoot is set to", result.stderr)
                self.assertFalse((target / "pre-push").exists())
                self.assertEqual(list(outside.iterdir()), [])
                self.assertFalse((repo / "new").exists())

                result = self.install(repo, root, allow_outside=True)
                self.assertEqual(result.returncode, 0, self.combined(result))
                self.assertEqual((target / "pre-push").read_text(), HOOK.read_text())
                shutil.rmtree(outside)
                shutil.rmtree(repo / "new", ignore_errors=True)
        self.git(repo, ["config", "core.hooksPath", "dangling"])
        result = self.install(repo, root)
        self.assertEqual(result.returncode, 2, self.combined(result))
        self.assertFalse((self.work / "missing").exists())

    def test_install_allow_outside_keeps_the_other_refusals(self):
        """--allow-outside-hooks-path covers only a repository-local path: a
        global one is still refused, and a different hook still needs
        --force."""
        repo, root = self.make_repo(cutover=False)
        outside = self.work / "outside"
        outside.mkdir()
        global_config = self.work / "global.gitconfig"
        global_config.write_text(f'[core]\n\thooksPath = "{outside}"\n')
        result = self.install(
            repo, root, extra={"GIT_CONFIG_GLOBAL": str(global_config)}, allow_outside=True,
        )
        self.assertEqual(result.returncode, 2, self.combined(result))
        self.assertIn("outside this repository's own config", result.stderr)
        self.assertEqual(list(outside.iterdir()), [])

        self.git(repo, ["config", "core.hooksPath", str(outside)])
        (outside / "pre-push").write_text("#!/bin/sh\nexit 0\n")
        result = self.install(repo, root, allow_outside=True)
        self.assertEqual(result.returncode, 1, self.combined(result))
        self.assertIn("existing pre-push", result.stderr)
        self.assertEqual((outside / "pre-push").read_text(), "#!/bin/sh\nexit 0\n")

    def test_install_accepts_hooks_paths_of_the_same_repository(self):
        """A linked worktree may use hooks in its own tree, in the main
        worktree or in the common Git directory, and an absolute path may
        reach the repository through a symlink."""
        repo, root = self.make_repo(cutover=False)
        lane = self.work / "lane"
        self.git(repo, ["worktree", "add", "-q", str(lane)])
        alias = self.work / "alias"
        alias.symlink_to(repo)
        for value, target in (
            ("lane-hooks/new", lane / "lane-hooks/new"),
            (str(repo / "main-hooks"), repo / "main-hooks"),
            (str(repo / ".git/own-hooks"), repo / ".git/own-hooks"),
            (str(alias / "alias-hooks"), repo / "alias-hooks"),
        ):
            with self.subTest(value):
                self.git(repo, ["config", "core.hooksPath", value])
                result = self.install(lane, root)
                self.assertEqual(result.returncode, 0, self.combined(result))
                self.assertTrue((target / "pre-push").is_file())

    def test_install_hooks_path_tracked_exits_2(self):
        """core.hooksPath pointing at a tracked directory exits 2 and does
        not write a hook into that directory. Config is still set."""
        repo, root = self.make_repo(cutover=False)
        hooks = repo / "tracked-hooks"
        hooks.mkdir()
        (hooks / "placeholder").write_text("tracked\n")
        self.git(repo, ["add", "tracked-hooks/placeholder"])
        self.git(repo, ["commit", "-q", "-m", "track hooks dir"])
        self.git(repo, ["config", "core.hooksPath", "tracked-hooks"])
        result = self.install(repo, root, gate="true")
        combined = self.combined(result)
        self.assertEqual(result.returncode, 2, combined)
        self.assertIn("tracked", result.stderr)
        self.assertFalse((hooks / "pre-push").exists())
        self.assertEqual(
            (hooks / "placeholder").read_text(),
            "tracked\n",
        )
        stored = self.git(repo, ["config", "--get", "multiverse.cutoverRoot"]).stdout.strip()
        self.assertEqual(stored, root)
        gate = self.git(repo, ["config", "--get", "multiverse.prePushGate"]).stdout.strip()
        self.assertEqual(gate, "true")

    def test_install_hooks_path_tracked_by_another_spelling_exits_2(self):
        """A tracked directory is refused however core.hooksPath reaches it:
        through a symlink, or from another worktree of the repository. An
        untracked directory reached the same way still gets the hook."""
        repo, root = self.make_repo(cutover=False)
        (repo / "tracked-hooks").mkdir()
        (repo / "tracked-hooks/placeholder").write_text("tracked\n")
        self.git(repo, ["add", "tracked-hooks/placeholder"])
        self.git(repo, ["commit", "-q", "-m", "track hooks dir"])
        lane = self.work / "lane"
        self.git(repo, ["worktree", "add", "-q", str(lane)])
        quoted_lane = self.work / "lane\nquoted"
        self.git(repo, ["worktree", "add", "-q", "--detach", str(quoted_lane)])
        alias = self.work / "alias"
        alias.symlink_to(repo)
        lane_alias = self.work / "lane-alias"
        lane_alias.symlink_to(lane)
        (repo / "link").symlink_to("tracked-hooks")
        cases = {
            "symlink to the repository": (repo, alias / "tracked-hooks", repo),
            "symlink inside the repository": (repo, "link", repo),
            "parent of a missing directory": (repo, f"{alias}/new/../tracked-hooks", repo),
            "main worktree from a linked one": (lane, repo / "tracked-hooks", repo),
            "symlink to the main worktree": (lane, alias / "tracked-hooks", repo),
            "linked worktree from the main one": (repo, lane / "tracked-hooks", lane),
            "symlink to a linked worktree": (repo, lane_alias / "tracked-hooks", lane),
            "newline in a linked worktree path": (
                repo,
                quoted_lane / "tracked-hooks",
                quoted_lane,
            ),
        }
        for name, (target, value, owner) in cases.items():
            with self.subTest(name):
                self.git(repo, ["config", "core.hooksPath", str(value)])
                result = self.install(target, root)
                self.assertEqual(result.returncode, 2, self.combined(result))
                self.assertIn("multiverse.cutoverRoot is set to", result.stderr)
                self.assertFalse((owner / "tracked-hooks/pre-push").exists())
                self.assertFalse((repo / "new").exists())

        self.git(repo, ["config", "core.hooksPath", str(alias / "my-hooks")])
        result = self.install(repo, root)
        self.assertEqual(result.returncode, 0, self.combined(result))
        self.assertTrue((repo / "my-hooks/pre-push").is_file())


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    unittest.main()
