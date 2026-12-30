- `mv-state` builds and is tested on Windows: the routing log, tasks, mail,
  queues, halts, grants, scratch panes, lanes and the heavy queue keep their
  file formats, and files written on one system are read on the other. The
  `multiverse` command itself does not run on Windows yet.
- On Windows, removing or pruning a lane is refused before anything is touched,
  and task ids that Windows cannot keep as a file name, such as `nul` or `t1.`,
  are refused. Nothing changes on Unix.
