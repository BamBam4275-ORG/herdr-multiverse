//! Refuse locks before opening files, creating parents or invoking callbacks.

use std::fs::File;
use std::io;
use std::path::Path;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "file locking is not supported on Windows yet",
    )
}

pub(super) fn check_supported() -> io::Result<()> {
    Err(unsupported())
}
pub(super) fn try_lock_exclusive(_file: &File) -> io::Result<bool> {
    Err(unsupported())
}
pub(super) fn probe_shared(_file: &File) -> io::Result<()> {
    Err(unsupported())
}
pub(super) fn unlock(_file: &File) -> io::Result<()> {
    Err(unsupported())
}
pub(super) fn create_private_dir_all(_path: &Path) -> io::Result<()> {
    Err(unsupported())
}
pub(super) fn create_private_dir(_path: &Path) -> io::Result<()> {
    Err(unsupported())
}
pub(super) fn set_owner_only(_path: &Path) -> io::Result<()> {
    Err(unsupported())
}

/// Windows locking refuses before opening or creating the lock file.
pub fn open_lock_file(_path: &Path) -> io::Result<File> {
    Err(unsupported())
}
