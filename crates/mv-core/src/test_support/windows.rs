//! Windows private fixtures refuse until access permissions can be enforced.

use std::io;
use std::path::Path;
use tempfile::TempDir;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "private test fixtures are not supported on Windows yet",
    )
}

/// Refuse before creating a fixture. Unlike Unix, this placeholder is fallible.
pub fn private_tempdir() -> io::Result<TempDir> {
    Err(unsupported())
}
/// Refuse before resolving the root or creating a fixture.
pub fn private_tempdir_in(_root: impl AsRef<Path>) -> io::Result<TempDir> {
    Err(unsupported())
}
/// Refuse before creating or changing fixture directories.
pub fn private_dir_all(_path: impl AsRef<Path>) -> io::Result<()> {
    Err(unsupported())
}
