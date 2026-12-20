- CLI: suite-service definitions override dyld injection inputs on macOS and
  unset Linux loader controls before exec. Manager mutations reject arguments
  outside the fixed job allow-list before spawning.
- CLI: suite-service replacement and removal require an exact versioned header,
  an intact body checksum and the fixed job identity. Embedded markers, edited
  definitions and older unversioned files require operator migration.
