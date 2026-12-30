//! Platform-specific secure open primitives.

// Unix security and process tests need Windows equivalents before they can run there.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::open_absolute_file;
#[cfg(windows)]
pub use windows::open_regular;

#[cfg(not(any(unix, windows)))]
compile_error!("mv-core supports only Unix and Windows targets");

/// Identity of an open file. Keep its handle alive while comparing identities.
#[cfg(unix)]
pub type FileIdentity = (u64, u64);
#[cfg(windows)]
pub use mv_win::FileIdentity;

/// Query the identity of this handle, never a later lookup of its name.
pub fn file_identity(file: &std::fs::File) -> std::io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        mv_win::file_identity(file.as_handle())
    }
}

/// Check an open regular private file before reading any contents. Unix callers
/// supply the uid they checked at open time; Windows checks the token user.
/// Windows also refuses reparse points, multiple links and volumes without ACLs.
/// The caller must open without following links and without blocking on FIFOs.
pub fn validate_private_file(
    file: &std::fs::File,
    #[cfg(unix)] current_uid: u32,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|_| std::io::Error::other("cannot read metadata"))?;
        let reason = if !metadata.is_file() {
            Some("must be a regular file")
        } else if metadata.uid() != current_uid {
            Some("must be owned by the current uid")
        } else if metadata.mode() & 0o077 != 0 {
            Some("must have no group or world permissions")
        } else {
            None
        };
        match reason {
            Some(reason) => Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                reason,
            )),
            None => Ok(()),
        }
    }
    #[cfg(windows)]
    {
        windows::validate_private_file(file)
    }
}

/// Open an absolute private regular file and check the same handle before use.
/// Windows refuses reparse points at every depth; Unix refuses the final link.
pub fn open_private_regular(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    let file = crate::atomic::open_owned_regular(path)?;
    #[cfg(windows)]
    let file = open_absolute_file(path, "private file")?;
    validate_private_file(
        &file,
        #[cfg(unix)]
        rustix::process::getuid().as_raw(),
    )?;
    Ok(file)
}

/// Require this open file to belong to the token user, rather than a trusted
/// system account. Used when replacing operator-owned configuration files.
#[cfg(windows)]
pub fn require_current_user(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsHandle;
    windows::require_current_user(mv_win::access_facts(file.as_handle())?.owner)
}
