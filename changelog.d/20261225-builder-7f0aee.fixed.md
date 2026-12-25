- CI: a push to `main` no longer cancels the previous commit's `conformance`
  run. As in `ci.yml`, only a pull request's superseded runs are cancelled.
- CLI: `sweep --dry-run`, a halted sweep and a `MULTIVERSE_READ_ONLY=1` sweep
  no longer write `.multiverse/stuck-signal-memory.json` or count as one of
  the two passes that confirm a stuck lane. A preview could make the next real
  sweep send its resume prompt one pass early.
