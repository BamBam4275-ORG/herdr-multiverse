- CLI: a queued remote `heavy run` now re-reads `[heavy] remote_slots` on
  each admission poll, so slots added by raising the setting are used
  instead of sitting idle until the waiter times out.
