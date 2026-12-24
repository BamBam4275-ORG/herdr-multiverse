- Release: `scripts/release/install-local.sh` installs a published tag in
  one idempotent command (wait for `sweep --tick`, `herdr plugin install`
  with fetch retries, verify `--version`, atomic `--link` symlink,
  `timer refresh`, keep two install directories). If `timer refresh` fails
  after the re-point, it rolls `--link` back to its previous target, prunes
  nothing, and exits 1.
