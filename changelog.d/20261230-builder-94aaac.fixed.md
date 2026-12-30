- Dispatch: a failed start no longer closes its pane while someone's unsent text
  is in the pane's input line, whatever made the start fail. The input line is
  read right before the close, at the end of the dispatch, on a breaker trip and
  on an interrupt, and later in `sweep`, the reclaim before a dispatch,
  `tasks --reclaimable --yes` and a `-N` retry. Dead launches still close: an
  input line that is not recognised or cannot be read does not keep a pane.
- Board, `status --json`, `tasks` and `sweep`: an unfinished task no longer shows
  the state of another agent that Herdr has since put in its old pane. It reads
  as awaiting, or can be recorded when it left a status file, even while that
  agent works. `sweep` and `tasks --reconcile` no longer close the idle pane of
  a later task that got the same pane id and the same agent name.
- Phone alerts: in a fleet without an ntfy topic, queued alerts older than 24
  hours now expire on `sweep --tick` as they do with one: a line each in
  `notify-sent.jsonl` and one mail to the hub, and nothing is pushed. An alert
  dropped because the queue holds more than 200 is no longer dropped silently:
  it gets a line with `"status": "dropped"` in `notify-sent.jsonl`, and stays
  queued while that file cannot be written.
