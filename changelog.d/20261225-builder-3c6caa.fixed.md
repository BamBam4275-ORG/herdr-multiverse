- Dispatch queue: a project at its `max_slots` ceiling no longer gets another
  lane while one of its lanes has written its status file but is still
  working, or is `done` with uncommitted changes. The project count now
  treats such a lane as the fleet count already did. A live dispatch and a
  council convene use the same count. Own queues (`max_lanes`) are unchanged.
