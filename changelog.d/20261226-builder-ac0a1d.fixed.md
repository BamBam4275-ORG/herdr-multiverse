- Release tooling: `scripts/release/install-local.sh` links the install whose
  binary reports the requested version instead of the one with the newest
  mtime, so rolling back to an older release works. Re-running after a rollback
  is a no-op, and no matching install fails without touching the link.
