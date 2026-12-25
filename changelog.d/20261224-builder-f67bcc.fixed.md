- Herdr calls: an environment variable that is not valid Unicode no longer
  crashes every command that talks to Herdr, a value that starts with a dash
  is no longer read as an option by any Herdr command, and reading a very
  long transcript no longer slows down with its length.
- Notifications: queued alerts recovered from an interrupted flush stay on
  disk until they are delivered, and a corrupt `notify-state.json` is moved
  aside with a warning instead of stopping every later alert.
- Merge and dispatch gates: a renamed file now counts under its old name too,
  a file name with special or non-ASCII characters is matched as written, and
  a lane whose changed files cannot be listed is an error instead of a lane
  that touched nothing.
- Tasks: the landing of a lane whose branch was already pruned is found
  from the recorded merge or the `Merge lane` commit, on a trunk of any name.
- `projects rename` now carries over `[heavy.suites]`, `pairs` written as an
  inline table, and the project's own pool on queued tickets.
- Config: `min_slots` values that add up past the 32-bit limit are refused
  instead of wrapping around, and an unreadable `roster.toml` no longer makes
  merge and prune fall back to the default `regenerable` list.
- Routing log: one damaged line with an impossibly large sequence number no
  longer blocks every later append.
- Grants: revoking a grant works after the system clock has stepped back.
- `worktrees --prune --deep` keeps a finished task folder whose files were
  edited within the last two days.
- A named pipe in place of a small state file no longer hangs the reader.
