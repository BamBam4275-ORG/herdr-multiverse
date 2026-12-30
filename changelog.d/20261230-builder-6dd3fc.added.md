- CLI: `multiverse timer install|status|refresh|uninstall` works on Windows. It
  makes one task for each job in Task Scheduler, for the current user, without a
  password or administrator rights. The settings of a job are in a private file
  and not in the task. A console window is open while a job runs, and the status
  job runs once a minute at most (`docs/configuration.md`, "Host timer on
  Windows").
