- `scripts/release/install-local.sh` refuses to prune an old install whose
  `checkout` is a symlink to a folder outside that install. It could remove
  the folder that held every install, the new one included.
- `check` quotes the paths in the cleanup command it prints for stale `tmp.*`
  copies, and the command no longer matches the temp folder itself.
- `conformance/history/collect.sh` refuses a project path ending in `..`, which
  cleared a `multiverse-state` folder beside the corpus.
