- CLI: every automatic close of a finished pane now checks background work
  and input text together using one styled read. Running Claude shells and
  Antigravity tasks, or unreadable panes of those vendors, stay open with a
  reason and can be closed by a later reclaim after the work ends. Keeping
  the pane does not change its recorded outcome or the command exit code.
