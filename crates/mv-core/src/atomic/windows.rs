//! Windows refuses atomic/private filesystem operations until their security contracts are ported.

use std::fs::File;
use std::io;
use std::path::Path;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic filesystem operations are not supported on Windows yet",
    )
}

/// Refuse before creating a temporary file or changing the destination.
pub fn write_atomic(_path: &Path, _contents: &[u8]) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse without invoking the writer callback.
pub fn write_atomic_new(
    _path: &Path,
    _write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse rather than ignore the requested private mode.
pub fn write_atomic_with_mode(_path: &Path, _contents: &[u8], _mode: u32) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse rather than skip ownership or no-follow checks.
pub fn open_owned_regular(_path: &Path) -> io::Result<File> {
    Err(unsupported())
}
/// Refuse before creating directories or publishing any files.
pub fn write_atomic_files_nofollow(_dir: &Path, _files: &[(&str, &[u8], u32)]) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse before deleting any entry, including for a missing path.
pub fn remove_dir_tree_nofollow(_path: &Path, _root: &Path) -> io::Result<bool> {
    Err(unsupported())
}
/// Refuse rather than silently weaken the durability contract.
pub fn fsync_dir(_dir: &Path) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse before creating a file with inherited access permissions.
pub fn create_owner_read_write_only(_path: &Path, _contents: &[u8]) -> io::Result<()> {
    Err(unsupported())
}
