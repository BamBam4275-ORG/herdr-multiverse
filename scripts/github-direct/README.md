# GitHub-direct pre-push hook

Standalone POSIX `pre-push` hook and installer for repositories that push
their real main to GitHub after a one-time squash cutover:

1. A new root commit `ROOT` is force-pushed once to GitHub `main`.
2. Every later push must be a descendant of `ROOT`.

The hook has no dependency on any other file from this tree. Copy
`pre-push` itself, or run `install.sh`.

## Install

From this repository (or any checkout that contains these two files):

```sh
sh scripts/github-direct/install.sh /path/to/repo <root-sha>
sh scripts/github-direct/install.sh /path/to/repo <root-sha> 'make test'
sh scripts/github-direct/install.sh --force /path/to/repo <root-sha>
sh scripts/github-direct/install.sh --allow-outside-hooks-path /path/to/repo <root-sha>
```

`<root-sha>` must already exist as a commit in that repo. The installer:

- Sets `multiverse.cutoverRoot` to the full sha, and `multiverse.prePushGate`
  when a gate command is given.
- Copies `pre-push` to `$(git rev-parse --git-common-dir)/hooks/pre-push`
  mode `0755`, unless `core.hooksPath` is set, in which case it installs
  into that directory.
- Refuses (exit 2) when `core.hooksPath` is set in the repository's own
  config but, with symlinks resolved, points outside the repository: not in
  this worktree, the main worktree or the common Git directory. Hooks there
  can be shared with, or changed by, something else. To install there on
  purpose, pass `--allow-outside-hooks-path`. The flag lifts only this
  refusal: a `core.hooksPath` from global or system config is still refused,
  because the hook would then run in every repository that uses it.
- Refuses (exit 2) when `core.hooksPath` points at a directory that has
  tracked files, and prints what to do instead of editing tracked files.
- Refuses to overwrite a different existing `pre-push` unless `--force`
  is given; `--force` saves a backup `pre-push.bak-<epoch>`.

## Config keys

| Key | Meaning |
| --- | --- |
| `multiverse.cutoverRoot` | Required. The squash-cutover root commit. Any pushed sha that is not a descendant of this commit is refused. |
| `multiverse.prePushGate` | Optional. Command run with `sh -c` in a temp dir that contains `git archive <pushed-sha>` of the pushed tree (not the worktree). `MV_PUSH_SHA` and `MV_PUSH_REF` are exported. Non-zero exit refuses the push. |

Read with `git config --get`. The hook never writes config.

## What is checked

For each Git pre-push line `<local ref> <local sha> <remote ref> <remote sha>`:

1. **Deletion** (local sha all zeros): allow.
2. **Cutover root.** Unset `multiverse.cutoverRoot` refuses (hook installed
   but not configured). Otherwise `git merge-base --is-ancestor $ROOT $sha`
   must succeed. The refusal names the ref and says it would upload history
   from before the squash cutover.
3. **gitleaks** over the pushed range only, with `--redact`. Missing
   gitleaks refuses; a finding refuses. `.gitleaks.toml` at the work-tree
   root is passed as `--config` when it exists.
4. **Project gate** when `multiverse.prePushGate` is set (see above). The
   temp dir is removed on every exit path (`trap` plus an explicit cleanup).
5. One short `pre-push: ok <ref>` line per allowed ref.

The hook never pushes, fetches, or modifies the repository.

### gitleaks range

- When the remote sha is non-zero **and** present locally:
  `--log-opts=<remote sha>..<local sha>`.
- Otherwise (new ref, or the remote sha is not in this object db):
  `--log-opts='$ROOT^! $ROOT..<local sha>'`.

`A..B` excludes `A`. `$ROOT^!` names ROOT itself, so a first push after
cutover still scans the root commit.

Override the binary with `MV_GITLEAKS_BIN` (the tests inject a fake this
way). This hook does not source another repo's gitleaks version pin: it has
to run copied into any tree.

## How to test

From the repository root that contains these files:

```sh
python3 scripts/github-direct/test_pre_push.py
sh -n scripts/github-direct/pre-push
sh -n scripts/github-direct/install.sh
```

The Python tests build throwaway git repos, inject gitleaks via
`MV_GITLEAKS_BIN`, and do not need a real gitleaks on the host.
