- `tasks --reconcile` and `sweep`: the queued-dispatch drain no longer holds
  `dispatch.lock` while it lists agents and probes every queued ticket. With a
  slow Herdr it held the lock for 48 seconds, and waiting dispatches failed
  with a fleet lock timeout. The drain now takes the lock only to re-check the
  queue, record what it found, and admit and reserve one ticket, and releases
  it between tickets. If another drain changed the queue in the meantime, it
  lists and probes again, so no ticket is started or recorded twice.
