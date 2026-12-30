//! Handle-relative Windows reader. Every component, including those in the
//! supplied root, is inspected as an opened object, with no path-based retry.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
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
