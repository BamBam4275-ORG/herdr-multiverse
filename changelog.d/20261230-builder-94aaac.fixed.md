- Dispatch: a failed start no longer closes its pane while someone's unsent text
  is in the pane's input line, whatever made the start fail. The input line is
  read right before the close, at the end of the dispatch, on a breaker trip and
  on an interrupt, and later in `sweep`, the reclaim before a dispatch,
  `tasks --reclaimable --yes` and a `-N` retry. Dead launches still close: an
  input line that is not recognised or cannot be read does not keep a pane.
