- GitHub-direct hooks: `scripts/github-direct/install.sh` now resolves
  symlinks and checks every worktree of the repository before it installs
  into `core.hooksPath`. A tracked hooks directory reached through a symlink,
  or from another worktree, is refused with exit 2 instead of receiving the
  hook.
