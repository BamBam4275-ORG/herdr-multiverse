- CLI: `workers` prints a `dispatch health (last 24 h)` line: lanes recorded
  failed to start and lanes dispatched as `-N` retries, across every project,
  by seat. `workers --json` always carries the same counts as
  `dispatch_health`. The line is left out when nothing was dispatched in the
  last 24 hours.
