//! One-component opens relative to a held directory. Name validation is pure
//! UTF-16 code, so its tests run on every host, even though the handles do not.

use std::io;

fn check_component(name: &[u16]) -> io::Result<()> {
    let text = String::from_utf16_lossy(name);
    if name.is_empty()
        || matches!(text.as_str(), "." | "..")
        || text.ends_with(['.', ' '])
        || name.iter().any(|&c| {
            c < 32 || (127..=159).contains(&c) || b"\\/:<>\"|?*".iter().any(|&b| c == u16::from(b))
        })
    {
        return Err(invalid_name());
    }
    // Windows reserves these even with an extension, and treats superscript
    // 1, 2 and 3 as digits in COM/LPT device names. See Microsoft's "Naming
    // Files, Paths, and Namespaces". Be conservative about spaces before a dot.
    let base = text
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_uppercase();
    let numbered = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"));
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || numbered.is_some_and(|n| {
        matches!(
            n,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }) {
        return Err(invalid_name());
    }
    Ok(())
}

fn invalid_name() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected one plain Windows filename component",
    )
}

#[cfg(windows)]
pub use handles::Directory;

#[cfg(windows)]
mod handles {
    use super::{check_component, invalid_name};
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_COMPLETE_IF_OPLOCKED, FILE_DIRECTORY_FILE, FILE_OPEN,
        FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
        STATUS_OPLOCK_BREAK_IN_PROGRESS, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetVolumeNameForVolumeMountPointW, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    /// An existing directory held open independently of its name. This type
    /// owns only read/traverse rights today; later mutations will need explicit
    /// access rights, rather than reopening the directory by its old path.
    #[derive(Debug)]
    pub struct Directory(OwnedHandle);

    impl Directory {
        /// Open a drive's root, without accepting a path or a device name.
        /// Remote drives and aliases that are not volume mount points are refused.
        /// The caller must inspect this handle's reparse tag before using it
        /// as a trusted root.
        pub fn open_volume_root(drive: u8) -> io::Result<Self> {
            if !drive.is_ascii_alphabetic() {
                return Err(invalid_name());
            }
            let plain = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
            // SAFETY: `plain` is a live, NUL-terminated drive-root string.
            if unsafe { GetDriveTypeW(plain.as_ptr()) } == DRIVE_REMOTE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "network paths are not supported",
                ));
            }
            // Resolve only the drive mount point to a volume GUID, then open
            // that volume root. This avoids following an arbitrary SUBST
            // mapping through unchecked directory components. Non-volume
            // aliases fail here instead of silently changing the root.
            let mut volume = [0u16; 50];
            // SAFETY: the input is NUL terminated and both buffers stay live;
            // the writable output length is exactly its allocated capacity.
            if unsafe {
                GetVolumeNameForVolumeMountPointW(
                    plain.as_ptr(),
                    volume.as_mut_ptr(),
                    volume.len() as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let end = volume
                .iter()
                .position(|&c| c == 0)
                .ok_or_else(invalid_name)?;
            let path = OsString::from_wide(&volume[..end]);
            OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .map(|file| Self(file.into()))
        }

        /// Open one existing child as a directory, relative to this handle.
        /// Never follows a reparse point. The caller also checks the returned
        /// handle's attributes, since OPEN_REPARSE_POINT can open the point itself.
        pub fn open_directory(&self, name: &OsStr) -> io::Result<Self> {
            self.open_child(name, true, false).map(Self)
        }

        /// Open one existing child for synchronous reading, sharing reads, writes
        /// and deletion. The caller checks that
        /// the returned object is a regular disk file, not a reparse point.
        pub fn open_file(&self, name: &OsStr) -> io::Result<File> {
            self.open_child(name, false, false).map(File::from)
        }

        /// Like [`Self::open_file`], requesting READ_CONTROL as well, for a
        /// caller that must inspect the owner and access list on this handle.
        pub fn open_file_for_access_query(&self, name: &OsStr) -> io::Result<File> {
            self.open_child(name, false, true).map(File::from)
        }

        fn open_child(
            &self,
            name: &OsStr,
            directory: bool,
            access_list: bool,
        ) -> io::Result<OwnedHandle> {
            let mut units: Vec<u16> = name.encode_wide().collect();
            check_component(&units)?;
            let length = units
                .len()
                .checked_mul(2)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(invalid_name)?;
            let name = UNICODE_STRING {
                Length: length,
                MaximumLength: length,
                Buffer: units.as_mut_ptr(),
            };
            let attributes = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: self.0.as_raw_handle(),
                ObjectName: &raw const name,
                Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                SecurityDescriptor: null(),
                SecurityQualityOfService: null(),
            };
            let mut handle = null_mut();
            let mut status_block = IO_STATUS_BLOCK::default();
            let access = FILE_READ_ATTRIBUTES
                | SYNCHRONIZE
                | if directory {
                    FILE_TRAVERSE
                } else {
                    FILE_READ_DATA
                }
                | if access_list { READ_CONTROL } else { 0 };
            let options = FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_NO_RECALL
                | FILE_COMPLETE_IF_OPLOCKED
                | FILE_SYNCHRONOUS_IO_NONALERT
                | if directory { FILE_DIRECTORY_FILE } else { 0 };
            // SAFETY: the parent stays open through `self`. `name` contains
            // exactly one checked component in a live UTF-16 buffer; all
            // pointers in `attributes` remain valid until the call returns.
            // Both output objects are writable and live. FILE_OPEN creates
            // nothing, and no asynchronous IO is requested.
            let status = unsafe {
                NtCreateFile(
                    &raw mut handle,
                    access,
                    &raw const attributes,
                    &raw mut status_block,
                    null(),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    FILE_OPEN,
                    options,
                    null(),
                    0,
                )
            };
            if status < 0 {
                // SAFETY: this pure conversion takes any NTSTATUS value.
                let code = unsafe { RtlNtStatusToDosError(status) };
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            // SAFETY: synchronous NtCreateFile succeeded, returning a new
            // owned handle. It is transferred once and closed by OwnedHandle.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            if status == STATUS_OPLOCK_BREAK_IN_PROGRESS {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "file has an oplock break in progress",
                ));
            }
            Ok(handle)
        }
    }

    impl AsHandle for Directory {
        fn as_handle(&self) -> BorrowedHandle<'_> {
            self.0.as_handle()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if any path separator, stream name, device alias, wildcard,
    /// control character or Win32-normalized suffix reaches the OS.
    #[test]
    fn rejects_paths_devices_streams_and_ambiguous_names() {
        for name in [
            "",
            ".",
            "..",
            "a/b",
            r"a\b",
            "a:b",
            "a\0b",
            "a\nb",
            "a\u{7f}",
            "a\u{85}",
            "a*",
            "a?",
            "a<",
            "a>",
            "a|",
            "a\"",
            "a.",
            "a ",
            "NUL",
            "nul.txt",
            "CON",
            "PRN.csv",
            "AUX",
            "COM1",
            "com9.txt",
            "LPT1",
            "lpt9.log",
            "COM¹.txt",
            "LPT²",
            "LPT³",
            "CON .txt",
            "CONIN$",
            "CONOUT$",
        ] {
            assert_eq!(
                check_component(&name.encode_utf16().collect::<Vec<_>>())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "{name:?}"
            );
        }
        for control in (0..32).chain(127..=159) {
            assert!(
                check_component(&[b'a' as u16, control]).is_err(),
                "{control}"
            );
        }
    }

    /// Fails if validation rejects ordinary Unicode, leading dots, internal
    /// spaces or names that merely start with a device name.
    #[test]
    fn accepts_plain_components() {
        for name in [
            "a",
            ".multiverse",
            "result.md",
            "two words",
            "résumé",
            "文",
            "COM10",
            "LPT0",
            "NULx",
            "x.y",
        ] {
            check_component(&name.encode_utf16().collect::<Vec<_>>()).unwrap();
        }
    }
}
