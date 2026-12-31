- Windows: alerts through ntfy start the `curl` that `doctor` reports, the first
  one on `PATH`, instead of the one in the system folder of Windows, and a
  missing one is named. Nothing changes on macOS and Linux.
- Windows: `worktrees --prune --deep` names a quarantine copy with `\` between all
  parts of its path.
