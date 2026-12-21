- CLI: `board`, `status`, `workers` and queue-drain placement now reject a
  malformed Herdr `agent list`/`pane list` reply instead of reading it as an
  empty roster. A missing or non-array `agents`/`panes`, a record without a
  string `pane_id`, or (where the caller reads it) a record without a string
  `cwd` makes the board show "herdr unavailable" and skip reconciliation,
  `workers` show unknown counts, and a queued ticket stay queued as
  `placement-unknown` with the defect named on stderr, rather than opening a
  new workspace. Only an explicit empty array counts as no agents.
