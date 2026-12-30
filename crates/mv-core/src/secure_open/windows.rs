//! Windows refuses reads until handle-relative no-reparse checks are ported.

use std::io::{self, BufRead};
use std::path::Path;

/// Refuse before opening any component of the supplied path.
pub fn open_regular(_root: &Path, _relative: &Path, _label: &str) -> io::Result<Box<dyn BufRead>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure file reads are not supported on Windows yet",
    ))
}
