//! Platform-specific atomic primitives.

// Unix security and process tests need Windows equivalents before they can run there.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(unix, windows)))]
compile_error!("mv-core supports only Unix and Windows targets");

/// What is known about the names in a folder after [`flush_entries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entries {
    /// Every name that was created, changed or removed before the call survives
    /// a loss of power.
    Flushed,
    /// The system has no way to ask for that. A file that was created, renamed
    /// or removed a moment ago may be back under its old name, or missing, after
    /// a loss of power. After a crash of the program alone nothing is lost.
    MayBeLost,
}

/// Make the names in `dir` survive a loss of power, as far as the system can.
///
/// On Unix this is [`fsync_dir`]. Windows documents no such call for a folder:
/// [FlushFileBuffers](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-flushfilebuffers)
/// speaks of files and volumes only. There the answer is always
/// [`Entries::MayBeLost`], and only a missing folder is an error. A caller for
/// which that is not enough must refuse. The atomic writers in this module do
/// not need this call: they write their rename through.
pub fn flush_entries(dir: &std::path::Path) -> std::io::Result<Entries> {
    #[cfg(unix)]
    {
        fsync_dir(dir).map(|()| Entries::Flushed)
    }
    #[cfg(windows)]
    {
        windows::flush_entries(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if a system claims more than it does, or if a missing folder is
    /// taken for a flushed one.
    #[test]
    fn flush_entries_says_what_the_system_can_promise() {
        let dir = tempfile::tempdir().unwrap();
        let expected = if cfg!(windows) {
            Entries::MayBeLost
        } else {
            Entries::Flushed
        };
        assert_eq!(flush_entries(dir.path()).unwrap(), expected);
        let error = flush_entries(&dir.path().join("missing")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
