- Dispatch: own queues on their pinned seat can start and drain queued work
  when another project's routing history is unreadable. Fleet queues,
  off-pin seats, and shared seat caps still refuse unknown fleet history.
- Dispatch and council: unreadable foreign history reports the dispatch
  context without labeling the dispatching project as the broken source.
