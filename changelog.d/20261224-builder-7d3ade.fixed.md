- CLI: `dispatch --wait` no longer ignores a status file the agent wrote
  just after the run started. Status freshness checks now allow two seconds
  for coarse filesystem timestamps and small clock skew. When a status file
  exists but cannot be used, the report says why (older than the run,
  unrecognized, or `done` without a `result.md`) instead of claiming that
  there is no status file.
