- Every worker brief and both Nexus seeds now carry a short rule on deleting
  files: prefer a fresh folder over a delete, never delete through a variable
  that can be empty or with a wildcard behind one, name each file, and keep a
  delete out of commands that do other work. `check` reports project seeds
  written before this as stale.
