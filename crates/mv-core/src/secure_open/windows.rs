//! Handle-relative Windows reader. Every component, including those in the
//! supplied root, is inspected as an opened object, with no path-based retry.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, BorrowedHandle};
use std::path::Path;

use mv_win::{disk_kind, link_count, reparse_tag, Directory, DiskKind};

/// Open `relative` under an absolute local drive `root`. Refuse reparse points
/// of every kind at every depth, non-directories along the way, and anything
/// but a regular disk file with exactly one hard link at the end. Share reads,
/// writes and deletion, so replacement cannot redirect the returned reader.
/// Network, device and drive-relative roots are invalid input.
pub fn open_regular(root: &Path, relative: &Path, label: &str) -> io::Result<Box<dyn BufRead>> {
    Ok(Box::new(BufReader::new(open_file(
        root, relative, label, false,
    )?)))
}

/// Shared with the owned-file reader, which must inspect the very same handle.
fn open_file(root: &Path, relative: &Path, label: &str, access_list: bool) -> io::Result<File> {
    let names = relative_names(relative, label)?;
    let (last, parents) = names
        .split_last()
        .expect("relative_names refuses empty paths");
    let mut directory = open_root(root, label)?;
    for name in parents {
        directory = child_directory(&directory, name, label)?;
    }
    let file = if access_list {
        directory.open_file_for_access_query(last)
    } else {
        directory.open_file(last)
    }
    .map_err(|e| open_error(e, label, false))?;
    no_reparse(file.as_handle(), label)?;
    if disk_kind(file.as_handle())? != DiskKind::File {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing a non-regular file",
        ));
    }
    if link_count(file.as_handle())? != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing a hard-linked file",
        ));
    }
    Ok(file)
}

/// Split the supplied text without Path's dot/trailing-separator normalization.
pub(crate) fn open_absolute_file(path: &Path, label: &str) -> io::Result<File> {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let split = units
        .iter()
        .rposition(|&c| c == 47 || c == 92)
        .ok_or_else(|| invalid("expected an absolute local drive path"))?;
    let parent = OsString::from_wide(&units[..=split]);
    let name = OsString::from_wide(&units[split + 1..]);
    open_file(Path::new(&parent), Path::new(&name), label, true)
}

fn relative_names(path: &Path, label: &str) -> io::Result<Vec<OsString>> {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.is_empty() {
        return Err(invalid(&format!("{label} path has no components")));
    }
    // Do not use Path::components: it erases embedded `.` components and would
    // hide a name that the single-component validator must refuse.
    let names = names(&units);
    if names
        .iter()
        .any(|name| name.is_empty() || name == "." || name == "..")
        || path.has_root()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::Prefix(_)))
    {
        return Err(invalid("path must stay below its root"));
    }
    Ok(names)
}

fn names(units: &[u16]) -> Vec<OsString> {
    units
        .split(|&c| c == u16::from(b'\\') || c == u16::from(b'/'))
        .map(OsString::from_wide)
        .collect()
}

fn open_root(root: &Path, label: &str) -> io::Result<Directory> {
    let units: Vec<u16> = root.as_os_str().encode_wide().collect();
    let plain = if units.starts_with(&[92, 92, 63, 92]) {
        &units[4..]
    } else {
        &units[..]
    };
    // Only C:\ and \\?\C:\ forms. In particular, never let the OS resolve a
    // UNC share, device path, C:relative or current-drive rooted path.
    if plain.len() < 3
        || !matches!(plain[0], 65..=90 | 97..=122)
        || plain[1] != u16::from(b':')
        || !matches!(plain[2], 47 | 92)
    {
        return Err(invalid("expected an absolute local drive path; network, device and drive-relative paths are not supported"));
    }
    let mut directory = Directory::open_volume_root(plain[0] as u8)?;
    check_directory(directory.as_handle(), label)?;
    let tail = &plain[3..];
    if !tail.is_empty() {
        let mut parts = names(tail);
        // A trailing separator names the same root directory; interior empty
        // components are still refused by the one-component open.
        if parts.last().is_some_and(|p| p.is_empty()) {
            parts.pop();
        }
        for name in parts {
            directory = child_directory(&directory, &name, label)?;
        }
    }
    Ok(directory)
}

fn child_directory(
    parent: &Directory,
    name: &std::ffi::OsStr,
    label: &str,
) -> io::Result<Directory> {
    let directory = parent
        .open_directory(name)
        .map_err(|e| open_error(e, label, true))?;
    check_directory(directory.as_handle(), label)?;
    Ok(directory)
}

fn check_directory(handle: BorrowedHandle<'_>, label: &str) -> io::Result<()> {
    no_reparse(handle, label)?;
    if disk_kind(handle)? != DiskKind::Directory {
        return Err(non_directory(label));
    }
    Ok(())
}

fn no_reparse(handle: BorrowedHandle<'_>, label: &str) -> io::Result<()> {
    if reparse_tag(handle)?.is_some() {
        return Err(reparse_refusal(label));
    }
    Ok(())
}

fn open_error(error: io::Error, label: &str, directory: bool) -> io::Error {
    match error.raw_os_error() {
        // ERROR_REPARSE_POINT_ENCOUNTERED from OBJ_DONT_REPARSE.
        Some(4395) => reparse_refusal(label),
        // ERROR_DIRECTORY from FILE_DIRECTORY_FILE on a non-directory.
        Some(267) if directory => non_directory(label),
        _ => error,
    }
}

fn reparse_refusal(label: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing a reparse point on the {label} path"),
    )
}

fn non_directory(label: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing a non-directory in the {label} path"),
    )
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

// Win32 flags and codes; mv-core does not depend on windows-sys.
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;

pub(super) fn path_identity(path: &Path) -> io::Result<mv_win::FileIdentity> {
    // Follows links, unlike `mv_win::open_for_query`. A folder opens only with
    // BACKUP_SEMANTICS. std shares reading, writing and deletion.
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(BACKUP_SEMANTICS)
        .open(path)?;
    mv_win::file_identity(file.as_handle())
}

pub(super) fn open_plain(path: &Path) -> io::Result<super::Plain> {
    // Without BACKUP_SEMANTICS, although only that flag opens a folder: for an
    // administrator it "overrides file security checks", and on a real one it
    // also read a file that its holder shares with nobody.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) => {
            // A folder, or a link to one, is refused like a forbidden file.
            if error.kind() == io::ErrorKind::PermissionDenied {
                let entry = mv_win::open_for_query(path)?;
                if reparse_tag(entry.as_handle())?.is_some() {
                    return Ok(super::Plain::Link);
                }
                if disk_kind(entry.as_handle())? == DiskKind::Directory {
                    return Ok(super::Plain::Directory);
                }
            }
            return Err(error);
        }
    };
    if reparse_tag(file.as_handle())?.is_some() {
        return Ok(super::Plain::Link);
    }
    Ok(match disk_kind(file.as_handle())? {
        DiskKind::File => super::Plain::File(file),
        DiskKind::Directory => super::Plain::Directory,
        DiskKind::Other => super::Plain::Other,
    })
}

pub(super) fn file_stamp(file: &File, len: u64) -> io::Result<super::FileStamp> {
    /// 1970 in units of 100 nanoseconds since 1601.
    const UNIX_EPOCH: i128 = 116_444_736_000_000_000;
    let nanos = |time: i64| (i128::from(time) - UNIX_EPOCH) * 100;
    let (dev, id) = mv_win::file_identity(file.as_handle())?.numbers();
    let times = mv_win::file_times(file.as_handle())?;
    Ok(super::FileStamp {
        dev,
        ino: (id as u64) ^ ((id >> 64) as u64),
        len,
        mtime_ns: nanos(times.written),
        ctime_ns: nanos(times.changed),
    })
}

pub(super) fn require_current_user(owner: mv_win::Owner) -> io::Result<()> {
    match owner {
        mv_win::Owner::CurrentUser => Ok(()),
        mv_win::Owner::Administrators | mv_win::Owner::System | mv_win::Owner::Other => {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "must be owned by the current user",
            ))
        }
    }
}

pub(super) fn validate_private_file(file: &File) -> io::Result<()> {
    let handle = file.as_handle();
    no_reparse(handle, "private file")?;
    if disk_kind(handle)? != DiskKind::File || link_count(handle)? != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "must be a regular single-link file",
        ));
    }
    if !mv_win::volume_facts(handle)?.enforces_access_lists {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the volume does not enforce access lists",
        ));
    }
    validate_private_access(mv_win::access_facts(handle)?)
}

fn validate_private_access(facts: mv_win::AccessFacts) -> io::Result<()> {
    require_current_user(facts.owner)?;
    if !facts.private {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "must have a protected access list granting only the current user, Administrators and SYSTEM"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if a trusted system owner is accepted in place of the actual
    /// user, or a public list passes. Synthetic facts cannot be bypassed by
    /// the administrator token on the hosted Windows runner.
    #[test]
    fn private_files_require_the_user_and_a_private_list() {
        for owner in [
            mv_win::Owner::CurrentUser,
            mv_win::Owner::Administrators,
            mv_win::Owner::System,
            mv_win::Owner::Other,
        ] {
            for private in [false, true] {
                assert_eq!(
                    validate_private_access(mv_win::AccessFacts { owner, private }).is_ok(),
                    owner == mv_win::Owner::CurrentUser && private
                );
            }
        }
    }
}
