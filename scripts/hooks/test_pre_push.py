#!/usr/bin/env python3
"""pre-push private-names and gitleaks regressions.

Run with: python3 scripts/hooks/test_pre_push.py
"""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[2]
SECRET = "ExampleSecretName"
LIST_ONLY = "ListOnlyTokenNeverInRepo_9f3c"
SKIP_LINE = "pre-push: private-names check skipped"
REQUIRED_EMAIL = "ci@example.invalid"
OTHER_EMAIL = "other@example.invalid"
GITLEAKS_VERSION_SCRIPT = REPO / "scripts/release/gitleaks-version.sh"
PINNED_GITLEAKS_VERSION = re.search(
    r"^GITLEAKS_VERSION=(\S+)$", GITLEAKS_VERSION_SCRIPT.read_text(), re.MULTILINE
).group(1)


class PrePushPrivateNamesTests(unittest.TestCase):
    """scripts/hooks/pre-push regressions: the gitleaks version/availability
    gate and the private-names check it runs before a push, exercised
    against a throwaway git repo and remote with gitleaks/Herdr stubbed out."""

    def setUp(self):
        """Build an isolated HOME with a stub `gitleaks` (reports
        FAKE_GITLEAKS_VERSION and logs its own invocations) and a stub
        fake-herdr that fails loudly if ever called, plus the env each
        test pushes with."""
        self.temp = tempfile.TemporaryDirectory(prefix="pre-push-test-")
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
        gitleaks = self.tools / "gitleaks"
        gitleaks.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "version" ]; then\n'
            '    printf "%s\\n" "$FAKE_GITLEAKS_VERSION"\n'
            "    exit 0\n"
            "fi\n"
            'if [ -n "${GITLEAKS_LOG:-}" ]; then\n'
            '    printf "gitleaks %s\\n" "$*" >> "$GITLEAKS_LOG"\n'
            "fi\n"
            "exit 0\n"
        )
        gitleaks.chmod(0o755)
        path_without_gitleaks = os.pathsep.join(
            part for part in os.environ.get("PATH", os.defpath).split(os.pathsep)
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
            "FAKE_GITLEAKS_VERSION": PINNED_GITLEAKS_VERSION,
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

    def make_repo(self, extra=None):
        """Build a throwaway git repo with the real pre-push, install.sh and
        check-private-names.sh copied in, a committed SECRET, the hook
        installed via install.sh, and a bare remote wired up as origin.
        `extra` is overlaid on the env of the initial commit so tests can
        set GIT_AUTHOR_EMAIL / GIT_COMMITTER_EMAIL independently."""
        repo = self.work / "hook checkout's files"
        if repo.exists():
            shutil.rmtree(repo)
        (repo / "scripts/hooks").mkdir(parents=True)
        (repo / "scripts/release").mkdir(parents=True)
        shutil.copy2(REPO / "scripts/hooks/pre-push", repo / "scripts/hooks/pre-push")
        shutil.copy2(REPO / "scripts/hooks/install.sh", repo / "scripts/hooks/install.sh")
        shutil.copy2(REPO / "scripts/check-private-names.sh", repo / "scripts/check-private-names.sh")
        shutil.copy2(GITLEAKS_VERSION_SCRIPT, repo / "scripts/release/gitleaks-version.sh")
        (repo / ".gitleaks.toml").write_text("title = 'fixture'\n")
        (repo / "note.txt").write_text(f"{SECRET} appears in this commit\n")
        env = self.git_env()
        subprocess.run(
            ["git", "init", "-q", "-b", "main"],
            cwd=repo, env=env, check=True, capture_output=True, text=True,
        )
        self.git(repo, ["config", "user.name", "Hook Test"])
        self.git(repo, ["config", "user.email", "hook-test@example.com"])
        self.git(repo, ["config", "commit.gpgsign", "false"])
        self.git(repo, ["add", "note.txt", "scripts", ".gitleaks.toml"])
        self.git(repo, ["commit", "-q", "-m", "add secret word"], extra=extra)
        install = subprocess.run(
            ["sh", str(repo / "scripts/hooks/install.sh")],
            cwd=repo, env=env, text=True, capture_output=True, check=True,
        )
        self.assertIn("scripts/hooks", install.stdout)
        remote = self.work / "remote.git"
        if remote.exists():
            shutil.rmtree(remote)
        subprocess.run(
            ["git", "init", "-q", "--bare", "-b", "main", str(remote)],
            env=env, check=True, capture_output=True, text=True,
        )
        self.git(repo, ["remote", "add", "origin", str(remote)])
        return repo

    def push(self, repo, extra=None):
        """Push `repo`'s HEAD to its origin, resetting the gitleaks
        invocation log first so each call's assertions see only its own
        push."""
        if self.gitleaks_log.exists():
            self.gitleaks_log.unlink()
        return subprocess.run(
            ["git", "-C", str(repo), "push", "origin", "HEAD:main"],
            env=self.git_env(extra),
            text=True,
            capture_output=True,
            check=False,
        )

    def test_push_refused_when_list_contains_committed_name(self):
        """A pushed commit containing a deny-listed name is refused, the
        refusal names the matched name but never an unrelated list-only
        entry, and gitleaks still ran."""
        repo = self.make_repo()
        names = self.work / "private-names.txt"
        names.write_text(f"{SECRET}\n{LIST_ONLY}\n")
        result = self.push(repo, extra={"MV_PRIVATE_NAMES": str(names)})
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("check-private-names", result.stderr)
        self.assertIn(SECRET, result.stderr)
        self.assertNotIn(LIST_ONLY, combined)
        self.assertTrue(self.gitleaks_log.exists())
        self.assertIn("gitleaks", self.gitleaks_log.read_text())

    def test_push_allowed_when_list_absent_prints_skip(self):
        """With MV_PRIVATE_NAMES unset and no default list file, the push
        succeeds, prints exactly one skip line, and gitleaks still ran."""
        repo = self.make_repo()
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, combined)
        self.assertIn(SKIP_LINE, result.stderr)
        self.assertEqual(result.stderr.count(SKIP_LINE), 1)
        self.assertNotIn(LIST_ONLY, combined)
        self.assertTrue(self.gitleaks_log.exists())
        self.assertIn("gitleaks", self.gitleaks_log.read_text())

    def test_default_home_list_refuses_push(self):
        """With MV_PRIVATE_NAMES unset but $HOME/.config/multiverse/
        private-names.txt present, the hook falls back to that file and
        still refuses the push."""
        repo = self.make_repo()
        config_dir = self.home / ".config" / "multiverse"
        config_dir.mkdir(parents=True)
        (config_dir / "private-names.txt").write_text(f"{SECRET}\n{LIST_ONLY}\n")
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("check-private-names", result.stderr)
        self.assertNotIn(LIST_ONLY, combined)
        self.assertNotIn(SKIP_LINE, result.stderr)

    def push_refs(self, repo, *refspecs):
        """Push `refspecs` to origin with a list holding SECRET and
        LIST_ONLY configured."""
        names = self.work / "private-names.txt"
        names.write_text(f"{SECRET}\n{LIST_ONLY}\n")
        return self.git(
            repo, ["push", "origin", *refspecs],
            extra={"MV_PRIVATE_NAMES": str(names)}, check=False,
        )

    def make_clean_pushed_repo(self):
        """make_repo with SECRET amended away, already pushed to main."""
        repo = self.make_repo()
        (repo / "note.txt").write_text("nothing private\n")
        self.git(repo, ["commit", "-q", "-a", "--amend", "-m", "clean start"])
        first = self.push_refs(repo, "main:main")
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        return repo

    def assert_names_refused(self, result):
        """The push failed on SECRET without printing the rest of the list."""
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("private-names check refused", result.stderr)
        self.assertIn(SECRET, result.stderr)
        self.assertNotIn(LIST_ONLY, combined)

    def test_name_on_another_pushed_branch_refused(self):
        """Pushing a branch that is not checked out scans that branch."""
        repo = self.make_clean_pushed_repo()
        self.git(repo, ["checkout", "-q", "-b", "topic"])
        (repo / "note.txt").write_text(f"{SECRET}\n")
        self.git(repo, ["commit", "-q", "-a", "-m", "topic work"])
        self.git(repo, ["checkout", "-q", "main"])
        self.assert_names_refused(self.push_refs(repo, "topic:topic"))

    def test_name_removed_by_a_later_pushed_commit_refused(self):
        """A name one pushed commit adds and the next removes still ships."""
        repo = self.make_clean_pushed_repo()
        (repo / "note.txt").write_text(f"{SECRET}\n")
        self.git(repo, ["commit", "-q", "-a", "-m", "add it"])
        (repo / "note.txt").write_text("gone again\n")
        self.git(repo, ["commit", "-q", "-a", "-m", "remove it"])
        self.assert_names_refused(self.push_refs(repo, "main:main"))

    def test_name_in_a_pushed_message_refused(self):
        """Commit messages and annotated tag messages are pushed text too."""
        repo = self.make_clean_pushed_repo()
        self.git(repo, ["tag", "-a", "v1", "-m", f"release for {SECRET}"])
        self.assert_names_refused(self.push_refs(repo, "v1"))
        self.git(repo, ["commit", "-q", "--allow-empty", "-m", f"ask {SECRET}"])
        result = self.push_refs(repo, "main:main")
        self.assert_names_refused(result)
        short = self.git(repo, ["rev-parse", "--short", "HEAD"]).stdout.strip()
        self.assertIn(f"{short} message:1:", result.stderr)

    def test_name_only_in_the_checkout_does_not_refuse(self):
        """An uncommitted edit of a tracked file is not part of the push."""
        repo = self.make_clean_pushed_repo()
        self.git(repo, ["commit", "-q", "--allow-empty", "-m", "clean work"])
        self.git(repo, ["tag", "-a", "v1", "-m", "clean tag"])
        (repo / "note.txt").write_text(f"{SECRET} not committed\n")
        result = self.push_refs(repo, "main:main", "v1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_commits_another_remote_already_has_are_still_scanned(self):
        """A private remote holding a commit says nothing about this one."""
        repo = self.make_repo()
        private = self.work / "private.git"
        self.git(repo, ["init", "-q", "--bare", "-b", "main", str(private)])
        self.git(repo, ["remote", "add", "private", str(private)])
        self.git(repo, ["push", "-q", "--no-verify", "private", "main:main"])
        self.assert_names_refused(self.push_refs(repo, "main:main"))

    def test_missing_gitleaks_still_refuses(self):
        """No `gitleaks` on PATH refuses the push -- never a silent skip of
        the secret scan."""
        repo = self.make_repo()
        (self.tools / "gitleaks").unlink()
        result = self.push(repo, extra={"PATH": self.path_without_gitleaks})
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("gitleaks is not installed", result.stderr)
        self.assertNotIn(SKIP_LINE, result.stderr)

    def test_outdated_gitleaks_version_refuses_push(self):
        """A `gitleaks` older than the repo's pinned minimum version refuses
        the push with a message naming both versions."""
        repo = self.make_repo()
        result = self.push(repo, extra={"FAKE_GITLEAKS_VERSION": "0.0.0"})
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn(
            f"gitleaks is v0.0.0, this repo requires >= v{PINNED_GITLEAKS_VERSION}",
            result.stderr,
        )
        self.assertNotIn(SKIP_LINE, result.stderr)

    def test_missing_gitleaks_version_pin_refuses_push(self):
        """A missing scripts/release/gitleaks-version.sh (the version pin
        the hook sources) refuses the push rather than skipping the version
        check."""
        repo = self.make_repo()
        (repo / "scripts/release/gitleaks-version.sh").unlink()
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("scripts/release/gitleaks-version.sh", result.stderr)
        self.assertIn("is missing", result.stderr)
        self.assertNotIn(SKIP_LINE, result.stderr)

    def test_cutover_root_descendant_allowed(self):
        """When multiverse.cutoverRoot is set, a descendant of that commit
        is still allowed through and gitleaks still ran."""
        repo = self.make_repo()
        root = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        self.git(repo, ["config", "multiverse.cutoverRoot", root])
        (repo / "note.txt").write_text("descendant of the cutover root\n")
        self.git(repo, ["add", "note.txt"])
        self.git(repo, ["commit", "-q", "-m", "descendant"])
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, combined)
        self.assertIn(SKIP_LINE, result.stderr)
        self.assertTrue(self.gitleaks_log.exists())
        self.assertIn("gitleaks", self.gitleaks_log.read_text())

    def test_cutover_root_old_history_refused(self):
        """When multiverse.cutoverRoot is set, a sha that is not a
        descendant of that commit is refused and named."""
        repo = self.make_repo()
        root = self.git(repo, ["rev-parse", "HEAD"]).stdout.strip()
        self.git(repo, ["config", "multiverse.cutoverRoot", root])
        self.git(repo, ["checkout", "--orphan", "old-history"])
        self.git(repo, ["commit", "-q", "-m", "unrelated root"])
        if self.gitleaks_log.exists():
            self.gitleaks_log.unlink()
        result = subprocess.run(
            ["git", "-C", str(repo), "push", "origin", "old-history:old-history"],
            env=self.git_env(),
            text=True,
            capture_output=True,
            check=False,
        )
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn("cutover root", result.stderr)
        self.assertIn(root, result.stderr)
        self.assertIn("refs/heads/old-history", result.stderr)
        self.assertIn("squash cutover", result.stderr)

    def test_require_email_unset_allows_push(self):
        """When multiverse.requireEmail is unset, a push is allowed
        regardless of author/committer email -- today's no-op."""
        repo = self.make_repo(extra={
            "GIT_AUTHOR_EMAIL": OTHER_EMAIL,
            "GIT_COMMITTER_EMAIL": OTHER_EMAIL,
        })
        cfg = self.git(
            repo, ["config", "--get", "multiverse.requireEmail"], check=False,
        )
        self.assertNotEqual(cfg.returncode, 0, cfg.stdout + cfg.stderr)
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, combined)
        self.assertNotIn("required identity", result.stderr)

    def test_require_email_matching_commits_allowed(self):
        """When every author and committer email matches
        multiverse.requireEmail (case-insensitively), the push is
        allowed and gitleaks still ran."""
        repo = self.make_repo(extra={
            "GIT_AUTHOR_EMAIL": REQUIRED_EMAIL,
            "GIT_COMMITTER_EMAIL": REQUIRED_EMAIL,
        })
        self.git(repo, ["config", "multiverse.requireEmail", "CI@EXAMPLE.INVALID"])
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, combined)
        self.assertNotIn("required identity", result.stderr)
        self.assertTrue(self.gitleaks_log.exists())
        self.assertIn("gitleaks", self.gitleaks_log.read_text())

    def test_require_email_author_mismatch_refused(self):
        """An author email that differs from multiverse.requireEmail
        refuses the push, names the short sha and the author field, and
        never prints the offending email."""
        repo = self.make_repo(extra={
            "GIT_AUTHOR_EMAIL": OTHER_EMAIL,
            "GIT_COMMITTER_EMAIL": REQUIRED_EMAIL,
        })
        self.git(repo, ["config", "multiverse.requireEmail", REQUIRED_EMAIL])
        short = self.git(repo, ["rev-parse", "--short", "HEAD"]).stdout.strip()
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn(short, result.stderr)
        self.assertIn("author email does not match the required identity", result.stderr)
        self.assertNotIn("committer email does not match the required identity", result.stderr)
        self.assertNotIn(OTHER_EMAIL, combined)
        self.assertNotIn(REQUIRED_EMAIL, combined)

    def test_require_email_committer_only_mismatch_refused(self):
        """A committer-only mismatch (author matches) refuses the push,
        names the short sha and the committer field, and never prints
        the offending email."""
        repo = self.make_repo(extra={
            "GIT_AUTHOR_EMAIL": REQUIRED_EMAIL,
            "GIT_COMMITTER_EMAIL": OTHER_EMAIL,
        })
        self.git(repo, ["config", "multiverse.requireEmail", REQUIRED_EMAIL])
        short = self.git(repo, ["rev-parse", "--short", "HEAD"]).stdout.strip()
        result = self.push(repo)
        combined = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, combined)
        self.assertIn(short, result.stderr)
        self.assertIn("committer email does not match the required identity", result.stderr)
        self.assertNotIn("author email does not match the required identity", result.stderr)
        self.assertNotIn(OTHER_EMAIL, combined)
        self.assertNotIn(REQUIRED_EMAIL, combined)

    def test_require_email_deletion_allowed(self):
        """Deleting a remote ref is allowed even when
        multiverse.requireEmail is set and the deleted history would
        not match it."""
        repo = self.make_repo(extra={
            "GIT_AUTHOR_EMAIL": OTHER_EMAIL,
            "GIT_COMMITTER_EMAIL": OTHER_EMAIL,
        })
        first = subprocess.run(
            ["git", "-C", str(repo), "push", "origin", "HEAD:topic"],
            env=self.git_env(),
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        self.git(repo, ["config", "multiverse.requireEmail", REQUIRED_EMAIL])
        if self.gitleaks_log.exists():
            self.gitleaks_log.unlink()
        result = subprocess.run(
            ["git", "-C", str(repo), "push", "origin", ":topic"],
            env=self.git_env(),
            text=True,
            capture_output=True,
            check=False,
        )
        combined = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, combined)
        self.assertNotIn("required identity", result.stderr)

    def test_require_email_new_ref_ignores_old_remote_commits(self):
        """A new ref uses `git rev-list <local> --not --remotes`, so an
        already-pushed commit with a different email does not block a
        new branch whose new commits match."""
        repo = self.make_repo(extra={
            "GIT_AUTHOR_EMAIL": OTHER_EMAIL,
            "GIT_COMMITTER_EMAIL": OTHER_EMAIL,
        })
        first = self.push(repo)
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        self.git(repo, ["config", "multiverse.requireEmail", REQUIRED_EMAIL])
        (repo / "note.txt").write_text("new work on a new ref\n")
        self.git(repo, ["add", "note.txt"])
        self.git(repo, ["commit", "-q", "-m", "matching identity"], extra={
            "GIT_AUTHOR_EMAIL": REQUIRED_EMAIL,
            "GIT_COMMITTER_EMAIL": REQUIRED_EMAIL,
        })
        if self.gitleaks_log.exists():
            self.gitleaks_log.unlink()
        result = subprocess.run(
            ["git", "-C", str(repo), "push", "origin", "HEAD:new-branch"],
            env=self.git_env(),
            text=True,
            capture_output=True,
            check=False,
        )
        combined = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, combined)
        self.assertNotIn("required identity", result.stderr)
        self.assertNotIn(OTHER_EMAIL, combined)

    def test_install_refuses_worktree_hooks_path_outside_the_repository(self):
        """A worktree-scoped core.hooksPath wins over the one install.sh
        sets, so one outside the repository is refused with nothing changed,
        unless --allow-outside-hooks-path is given."""
        repo = self.make_repo()
        outside = self.work / "outside"
        outside.mkdir()
        self.git(repo, ["config", "--unset", "core.hooksPath"])
        self.git(repo, ["config", "extensions.worktreeConfig", "true"])
        install = ["sh", str(repo / "scripts/hooks/install.sh")]

        def run(*args):
            return subprocess.run(
                [*install, *args], cwd=repo, env=self.git_env(),
                text=True, capture_output=True, check=False,
            )

        self.git(repo, ["config", "--worktree", "core.hooksPath", str(outside)])
        result = run()
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("outside this repository", result.stderr)
        self.assertIn("--allow-outside-hooks-path", result.stderr)
        local = ["config", "--local", "--get", "core.hooksPath"]
        self.assertEqual(self.git(repo, local, check=False).stdout, "")

        result = run("--allow-outside-hooks-path")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"keeps running the hooks in {outside}", result.stdout)
        self.assertEqual(self.git(repo, local).stdout, "scripts/hooks\n")

        self.git(repo, ["config", "--worktree", "core.hooksPath", "own-hooks"])
        self.assertEqual(run().returncode, 0)
        self.assertEqual(run("--unknown").returncode, 2)


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    unittest.main()
