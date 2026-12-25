- Release: `collect-changelog.sh` no longer moves `[Unreleased]` headings that
  are already there. A `### Fixed` placed above `### Added` used to be moved
  below it, which made an unexpected diff at release time. Only a new heading
  is now placed in Keep a Changelog order.
