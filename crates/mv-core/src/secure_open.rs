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

/// Identify the folder or file that `path` leads to now, following links.
///
/// The answer is about the past once this returns. A later equal answer means
/// that very likely nothing took the place of what was there, but both systems
/// can give the identity of something deleted to something new.
pub fn path_identity(path: &std::path::Path) -> std::io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path)?;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        windows::path_identity(path)
    }
}

/// What a name leads to when a link under it is not followed.
#[derive(Debug)]
pub enum Plain {
    /// A regular file, open for reading.
    File(std::fs::File),
    /// A symbolic link; on Windows any reparse point.
    Link,
    Directory,
    /// A FIFO, a device or the like. It was not read.
    Other,
}

/// Open `path` once for reading, and say what it is by that one opening, so
/// nothing can take its place between the check and the read. Links in the
/// folders above it are followed. A FIFO does not stall this. Others may still
/// read, write, rename and delete the file meanwhile.
pub fn open_plain(path: &std::path::Path) -> std::io::Result<Plain> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let file = match rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => std::fs::File::from(fd),
            Err(rustix::io::Errno::LOOP) => return Ok(Plain::Link),
            Err(errno) => return Err(errno.into()),
        };
        let kind = file.metadata()?.file_type();
        Ok(if kind.is_file() {
            Plain::File(file)
        } else if kind.is_dir() {
            Plain::Directory
        } else {
            Plain::Other
        })
    }
    #[cfg(windows)]
    {
        windows::open_plain(path)
    }
}

/// Identity, length and times of an open file, as numbers for a cache that has
/// to notice a change. On Windows the 128-bit file id is folded into `ino`:
/// NTFS uses only its lower half, so nothing is lost there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    /// Last write, in nanoseconds since 1970.
    pub mtime_ns: i128,
    /// Last change of any kind, in nanoseconds since 1970.
    pub ctime_ns: i128,
}

/// Ask an open file for its [`FileStamp`].
pub fn file_stamp(file: &std::fs::File) -> std::io::Result<FileStamp> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let nanos =
            |seconds: i64, rest: i64| i128::from(seconds) * 1_000_000_000 + i128::from(rest);
        Ok(FileStamp {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mtime_ns: nanos(metadata.mtime(), metadata.mtime_nsec()),
            ctime_ns: nanos(metadata.ctime(), metadata.ctime_nsec()),
        })
    }
    #[cfg(windows)]
    {
        windows::file_stamp(file, metadata.len())
    }
}

/// How many names an open file has. 0 means that it was removed meanwhile.
pub fn link_count(file: &std::fs::File) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        mv_win::link_count(file.as_handle()).map(u64::from)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;

    /// Fails if a second name is not counted, or if a removed file keeps one.
    #[test]
    fn an_open_file_knows_how_many_names_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        fs::write(&one, "x").unwrap();
        let file = fs::File::open(&one).unwrap();
        assert_eq!(link_count(&file).unwrap(), 1);
        fs::hard_link(&one, &two).unwrap();
        assert_eq!(link_count(&file).unwrap(), 2);
        fs::remove_file(&two).unwrap();
        assert_eq!(link_count(&file).unwrap(), 1);
    }

    /// Fails if a file that took the place of another, by rename, has the
    /// identity of the old one, or if two answers about one file differ.
    #[test]
    fn a_path_identity_belongs_to_what_has_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let before = path_identity(&first).unwrap();
        assert_eq!(path_identity(&first).unwrap(), before);
        assert_ne!(path_identity(&second).unwrap(), before);
        fs::rename(&first, dir.path().join("moved")).unwrap();
        fs::rename(&second, &first).unwrap();
        assert_ne!(path_identity(&first).unwrap(), before);
        assert_eq!(path_identity(&dir.path().join("moved")).unwrap(), before);
        assert_eq!(
            path_identity(&second).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    /// Fails if a folder or a missing name is taken for a file, or if the file
    /// is not open at its start.
    #[test]
    fn open_plain_tells_files_folders_and_missing_names_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "text").unwrap();
        let Plain::File(mut file) = open_plain(&path).unwrap() else {
            panic!("a regular file was refused");
        };
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "text");
        assert!(matches!(open_plain(dir.path()).unwrap(), Plain::Directory));
        assert_eq!(
            open_plain(&dir.path().join("missing")).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    /// Fails if an administrator reads a file that its holder shares with
    /// nobody. For other users the ordinary refusal is all there is to see.
    #[cfg(windows)]
    #[test]
    fn open_plain_respects_a_holder_that_shares_nothing() {
        use std::os::windows::fs::OpenOptionsExt;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "text").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let Err(error) = open_plain(&path) else {
            panic!("a file that is not shared was opened");
        };
        assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION));
        drop(held);
        assert!(matches!(open_plain(&path).unwrap(), Plain::File(_)));
    }

    /// Fails if a rewrite of the same length with the old write time looks like
    /// no change, or if the times are not counted from 1970.
    #[test]
    fn a_stamp_notices_a_rewrite_that_keeps_length_and_write_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "one").unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let written = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        file.set_modified(written).unwrap();
        let before = file_stamp(&file).unwrap();
        assert_eq!(before.mtime_ns, 1_700_000_000_000_000_000);
        assert_eq!(before.len, 3);
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(&path, "two").unwrap();
        file.set_modified(written).unwrap();
        let after = file_stamp(&file).unwrap();
        assert_eq!(after.mtime_ns, before.mtime_ns);
        assert_eq!((after.dev, after.ino), (before.dev, before.ino));
        assert!(after.ctime_ns > before.ctime_ns);
    }
}
