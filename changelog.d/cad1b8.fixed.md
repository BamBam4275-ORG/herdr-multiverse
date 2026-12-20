- Dispatch: Grok seats now receive the Grok never list as repeated
  `--deny` rules on both launch routes, covering `git push`, `sudo`,
  `herdr`, `~/.ssh` and the state-changing service-manager calls.
  Grok readers also get `Bash(rm *)` and the project worktrees `Edit` deny.
  Before this fix, only the lane `PATH` guard applied to Grok lanes.
