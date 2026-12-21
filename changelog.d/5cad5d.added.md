- Heavy: holder records now name their admission (`project`, `task_id`,
  `role`, `label`, wrapper `pid`, the wrapped command's `pgid`, and `cwd`),
  so an orphaned slot can be traced to its owner. `heavy status` text and
  JSON list each orphan under `orphans[]` with that attribution and a
  read-only `kill(-pgid, 0)` liveness probe; `status --json`'s
  `fleet.heavy_slots` adds the same `orphans[]` without pid, cwd or path.
  Older records with only `request_id` and `admitted_at` still read. The
  plugin still never signals an orphan; `docs/configuration.md` ("Slot
  lifetime") says how an operator finds and stops one.
