- Worktrees: `--prune` can now remove a lane whose task directory holds a
  virtualenv. The dry run already called it removable, but the real run
  refused it with "unsafe artifact during state snapshot".
- Worktrees: `--prune` no longer reads a lane's whole `.multiverse/`
  directory into memory, and skips regenerable caches when it checks for
  late writes.
- Worktrees: a crash or full disk during a rescue no longer leaves a
  truncated `result.md` or `status` in the project, which readers took as
  real and later prunes refused as a "rescue conflict".
- Worktrees: a branch left at `refs/multiverse/archive-pending/<task>` by a
  crash while archiving is now archived or put back by the next `--prune`,
  and `--restore` finds it.
