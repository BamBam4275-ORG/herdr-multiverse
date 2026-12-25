- Tasks: `tasks`, `sweep`, `board` and `status` no longer ignore a finished
  task's status file when the host clock stepped back by more than two
  seconds during the run, and `sweep` no longer records such a task as
  `failed`. Dispatch now writes a random `launch-id` file into each new task
  directory and records it as `launch_id=` on the `event=dispatch` line. A
  status beside a matching id counts whatever its timestamp. Tasks without an
  id are read as before.
