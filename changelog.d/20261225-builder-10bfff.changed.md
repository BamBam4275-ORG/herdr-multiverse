- Dispatch: a `-N` retry never runs beside the run it retries. If the original
  is alive, or Herdr cannot say, no retry starts; an original wrongly recorded
  failed-to-start is adopted instead. Previously the retry started alongside a
  working original. This also holds for queued `-N` tickets.
- Dispatch: when a retry is needed, the original's pane is closed and confirmed
  gone before the retry starts, including a failed start's kept pane.
- Dispatch: every retry records why it runs (`retry_of=` and `retry_reason=` on
  its `event=dispatch` line) and prints it on stderr.
