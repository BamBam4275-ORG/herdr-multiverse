- Release: `scripts/release/install-local.sh` installs a published tag in
  one idempotent command (wait for `sweep --tick`, `herdr plugin install`
  with fetch retries, verify `--version`, atomic `--link` symlink,
  `timer refresh`, keep two install directories).
