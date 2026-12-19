//! Cached test probe for filesystems that accept non-UTF-8 filenames.

use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

pub const SKIP_REASON: &str = "non-UTF-8 filenames unavailable";

static AVAILABLE: OnceLock<io::Result<bool>> = OnceLock::new();

/// Probe once; unexpected filesystem errors must fail the calling test.
pub fn available() -> bool {
    *AVAILABLE
        .get_or_init(|| probe_with(|path| std::fs::write(path, b"probe")))
        .as_ref()
        .expect("could not probe non-UTF-8 filenames")
}

fn probe_with(create: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<bool> {
    let temp = tempfile::Builder::new()
        .prefix("mv-non-utf8-names-")
        .tempdir()?;
    let name = temp.path().join(std::ffi::OsStr::from_bytes(b"bad-\xff"));
    let result = match create(&name) {
        Ok(()) => Ok(true),
        Err(error)
            if [
                rustix::io::Errno::PERM.raw_os_error(),
                rustix::io::Errno::ACCESS.raw_os_error(),
                rustix::io::Errno::ILSEQ.raw_os_error(),
            ]
            .contains(&error.raw_os_error().unwrap_or(0)) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    };
    // Check cleanup even after an unavailable capability or another error.
    temp.close()?;
    result
}

pub fn skip_if_unavailable() -> bool {
    skip_if_unavailable_into(available(), std::io::stderr())
}

/// Inject a probe result and output sink without changing the host filesystem.
pub fn skip_if_unavailable_into(available: bool, mut out: impl Write) -> bool {
    if available {
        return false;
    }
    let _ = writeln!(out, "skipping: {SKIP_REASON}");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_probe_cleans_up_its_temp_dir() {
        let mut root = None;
        let available = probe_with(|path| {
            assert!(path.file_name().unwrap().to_str().is_none());
            root = Some(path.parent().unwrap().to_path_buf());
            // Simulate support even on a filesystem that rejects the name.
            std::fs::write(path.with_file_name("entry"), b"probe")
        })
        .unwrap();
        assert!(available);
        assert!(!root.unwrap().exists());
        let mut output = Vec::new();
        assert!(!skip_if_unavailable_into(available, &mut output));
        assert!(output.is_empty());
    }

    #[test]
    fn capability_errors_skip_and_clean_up_the_temp_dir() {
        for errno in [
            rustix::io::Errno::PERM,
            rustix::io::Errno::ACCESS,
            rustix::io::Errno::ILSEQ,
        ] {
            let mut root = None;
            let available = probe_with(|path| {
                root = Some(path.parent().unwrap().to_path_buf());
                Err(io::Error::from_raw_os_error(errno.raw_os_error()))
            })
            .unwrap();
            assert!(!available, "{errno}");
            assert!(!root.unwrap().exists());
            let mut output = Vec::new();
            assert!(skip_if_unavailable_into(available, &mut output));
            assert_eq!(output, b"skipping: non-UTF-8 filenames unavailable\n");
        }
    }

    #[test]
    fn unexpected_errors_propagate_and_clean_up_the_temp_dir() {
        for error in [
            io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error()),
            io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error()),
            io::Error::other("injected probe failure"),
        ] {
            let expected_kind = error.kind();
            let mut root = None;
            let error = probe_with(|path| {
                root = Some(path.parent().unwrap().to_path_buf());
                Err(error)
            })
            .unwrap_err();
            assert_eq!(error.kind(), expected_kind);
            assert!(!root.unwrap().exists());
        }
    }
}
