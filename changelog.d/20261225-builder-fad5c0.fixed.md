- Dispatch: a slow Herdr no longer makes other dispatches fail with a fleet
  lock timeout. The reconcile and reclaim pass before admission, which lists
  agents once or more per configured project, now runs before `dispatch.lock`
  is taken. Under the lock, admission makes one listing and counts again, so
  two dispatches still cannot take the same last seat. Each idle pane is
  checked again right before it is closed, because two passes can now overlap.
- Dispatch: `--wait-for-seat-seconds N` now waits at most `N` seconds in
  total. The time spent waiting while planning was forgotten, so a dispatch
  could wait for up to twice the limit.
- Tasks: a `git status` that hangs in a lane is stopped after 30 s instead of
  hanging `dispatch`, `sweep` and `tasks --reconcile`. The lane is treated as
  having uncommitted changes, so its `done` is not recorded.
