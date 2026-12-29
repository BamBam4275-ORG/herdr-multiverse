- `worktrees --prune` now also removes the Codex, Grok and Antigravity
  folder-trust entries that Multiverse added for a lane whose worktree is
  gone, including one left by a dispatch or queue drain that was killed
  before its lane was admitted. Each entry is recorded in fleet state before
  it is added. A project root's entry, one that was there before, one changed
  since, and one added by an earlier version are kept. An entry that cannot be
  removed is a warning, and the next prune tries again. `--dry-run` lists the
  entries and writes nothing. Adding and removing entries rechecks the store
  just before publication and retries changed snapshots up to three times;
  a store that keeps changing is left alone, with removal records kept for
  retry. A vendor write in the final check/rename window can still be lost.
