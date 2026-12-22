- Preserve newer fleet-down passdown state when a sweep quota decision becomes
  stale, and report the skipped write. Nexus wrap and bring-up prompts now request
  an atomic temporary-file replacement of `passdown.state`.
