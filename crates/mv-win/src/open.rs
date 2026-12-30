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

/// The rule for a name that Windows itself listed. It is opened as it is, by
/// the native call, which does not reinterpret names. So a trailing dot or a
/// device name is harmless here, and only what could lead out of the folder or
/// into a stream is refused.
fn check_listed(name: &[u16]) -> io::Result<()> {
    let dot = u16::from(b'.');
    if name.is_empty()
        || name == [dot]
        || name == [dot, dot]
        || name
            .iter()
            .any(|&c| c == 0 || b"\\/:".iter().any(|&b| c == u16::from(b)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the folder lists a name that is not one plain entry",
        ));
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
pub use handles::{check_name, Directory, DirectoryUse, EntryName};
#[cfg(windows)]
pub(crate) use handles::{component_units, SHARE_ALL};

#[cfg(windows)]
mod handles {
    use super::{check_component, check_listed, invalid_name};
    use std::ffi::{OsStr, OsString};
    use std::fmt;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_COMPLETE_IF_OPLOCKED, FILE_CREATE, FILE_DIRECTORY_FILE,
        FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT, FILE_WRITE_THROUGH, NTCREATEFILE_CREATE_OPTIONS,
    };
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, OBJECT_ATTRIBUTE_FLAGS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
        STATUS_OPLOCK_BREAK_IN_PROGRESS, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetVolumeNameForVolumeMountPointW, DELETE, FILE_ACCESS_RIGHTS,
        FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
    };
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    use crate::file::{disk_kind, volume_facts, DiskKind};
    use crate::lock::remove_entry;
    use crate::private::{confirm, current_user, require_access_lists, Descriptor};

    /// Lets everyone else read, write, rename and delete meanwhile.
    pub(crate) const SHARE_ALL: FILE_SHARE_MODE =
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    /// Every other opening to read, write or delete is a sharing violation, and
    /// so is this one while there is another.
    const SHARE_NOTHING: FILE_SHARE_MODE = 0;

    /// Refuse anything but one plain name, as every function that takes a name
    /// below a [`Directory`] does. For a caller that has to know before it
    /// starts something that would have to be undone.
    pub fn check_name(name: &OsStr) -> io::Result<()> {
        component_units(name).map(drop)
    }

    /// One checked name as UTF-16. Its length in bytes fits in a `u16`.
    pub(crate) fn component_units(name: &OsStr) -> io::Result<Vec<u16>> {
        let units: Vec<u16> = name.encode_wide().collect();
        check_component(&units)?;
        if u16::try_from(size_of_val(units.as_slice())).is_err() {
            return Err(invalid_name());
        }
        Ok(units)
    }

    /// The name of one entry below a [`Directory`]: either a plain one that a
    /// caller gave, or one that Windows listed.
    #[derive(Clone, PartialEq, Eq)]
    pub struct EntryName {
        /// Not empty, one component, and its length in bytes fits in a `u16`.
        units: Vec<u16>,
        listed: bool,
    }

    impl EntryName {
        /// Refuses what [`check_name`] refuses. Upper and lower case count as
        /// the same when the entry is looked up, as everywhere on Windows.
        pub fn new(name: &OsStr) -> io::Result<Self> {
            Ok(Self {
                units: component_units(name)?,
                listed: false,
            })
        }

        /// The name as Windows spells it.
        pub fn to_os_string(&self) -> OsString {
            OsString::from_wide(&self.units)
        }

        /// A name from a listing of the folder in which it will be looked up,
        /// as it is. Names that programs normally cannot use, such as one with
        /// a trailing dot, are accepted.
        pub(crate) fn listed(units: Vec<u16>) -> io::Result<Self> {
            check_listed(&units)?;
            if u16::try_from(size_of_val(units.as_slice())).is_err() {
                return Err(invalid_name());
            }
            Ok(Self {
                units,
                listed: true,
            })
        }
    }

    impl fmt::Debug for EntryName {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Debug::fmt(&self.to_os_string(), f)
        }
    }

    /// What a folder is opened for, which decides the rights that are asked
    /// for. Every use can open what is below the folder.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum DirectoryUse {
        /// Nothing more.
        Traverse,
        /// Also [`Directory::names`].
        List,
        /// Also reading and replacing its access list.
        Restrict,
        /// Also [`Directory::names`], and reading and replacing its access list.
        Manage,
        /// Also creating folders in it. No function here needs the right on its
        /// handle; opening the folder for it tells whether this user has it.
        AddFolder,
        /// Also [`Directory::names`], [`crate::remove_entry`] and
        /// [`crate::rename_folder`]. Windows
        /// refuses this while a program has the folder open without sharing
        /// deletion, as it does for a process's current folder.
        Remove,
    }

    /// An existing directory held open independently of its name. The handle
    /// has read/traverse rights, and those of its [`DirectoryUse`]. Creating or
    /// renaming a file below it needs no more: Windows checks those rights
    /// against the folder itself.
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
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .map(|file| Self(file.into()))
        }

        /// Open one existing child as a directory, relative to this handle.
        /// Never follows a reparse point. The caller also checks the returned
        /// handle's attributes, since OPEN_REPARSE_POINT can open the point itself.
        pub fn open_directory(&self, name: &OsStr) -> io::Result<Self> {
            self.open_directory_for(&EntryName::new(name)?, DirectoryUse::Traverse)
        }

        /// Like [`Self::open_directory`], for a given use.
        pub fn open_directory_for(
            &self,
            name: &EntryName,
            usage: DirectoryUse,
        ) -> io::Result<Self> {
            let rights = match usage {
                DirectoryUse::Traverse => 0,
                DirectoryUse::List => FILE_LIST_DIRECTORY,
                DirectoryUse::Restrict => READ_CONTROL | WRITE_DAC,
                DirectoryUse::Manage => FILE_LIST_DIRECTORY | READ_CONTROL | WRITE_DAC,
                DirectoryUse::AddFolder => FILE_ADD_SUBDIRECTORY,
                DirectoryUse::Remove => FILE_LIST_DIRECTORY | DELETE,
            };
            self.open_entry(
                name,
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE | rights,
                OBJ_DONT_REPARSE,
                SHARE_ALL,
                // Windows takes only a few options together with
                // FILE_DIRECTORY_FILE, and answers ERROR_INVALID_PARAMETER to
                // FILE_OPEN_NO_RECALL.
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                None,
            )
            .map(Self)
        }

        /// Create a folder below this one and hold it open. It is private from
        /// its creation, with the owner and the list of
        /// [`crate::create_private_dir`], which are read back. Any existing
        /// entry is an error and stays as it is.
        ///
        /// Refuses a volume that does not enforce access lists. An error after
        /// creation, when Windows did not keep the list, leaves the empty folder.
        ///
        /// The options are among those that Microsoft lists as compatible with
        /// FILE_DIRECTORY_FILE. OBJ_DONT_REPARSE alone keeps a link from being
        /// followed. FILE_WRITE_THROUGH asks for the new entry to reach the
        /// disk; no page promises that for a folder.
        ///
        /// Microsoft: [NtCreateFile](https://learn.microsoft.com/en-us/windows/win32/api/winternl/nf-winternl-ntcreatefile).
        pub fn create_private_directory(&self, name: &EntryName) -> io::Result<Self> {
            require_access_lists(&volume_facts(self.as_handle())?)?;
            let folder = self.open_entry(
                name,
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE | READ_CONTROL,
                OBJ_DONT_REPARSE,
                SHARE_ALL,
                FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_WRITE_THROUGH,
                Some(&Descriptor::private(&current_user()?, "OICI")?),
            )?;
            confirm(folder.as_handle())?;
            Ok(Self(folder))
        }

        /// Open one existing child for synchronous reading, sharing reads, writes
        /// and deletion. The caller checks that
        /// the returned object is a regular disk file, not a reparse point.
        pub fn open_file(&self, name: &OsStr) -> io::Result<File> {
            self.open_child(name, false).map(File::from)
        }

        /// Like [`Self::open_file`], requesting READ_CONTROL as well, for a
        /// caller that must inspect the owner and access list on this handle.
        pub fn open_file_for_access_query(&self, name: &OsStr) -> io::Result<File> {
            self.open_child(name, true).map(File::from)
        }

        /// Open one existing child for synchronous reading and writing, and to
        /// read and replace its access list. Writes go to the handle's own
        /// position, not to the end. The caller checks what was opened, as for
        /// [`Self::open_file`], before it changes anything.
        pub fn open_file_to_update(&self, name: &OsStr) -> io::Result<File> {
            self.open_to_update(name, SHARE_ALL)
        }

        /// Like [`Self::open_file_to_update`], and nobody else can open the file
        /// to read, write or delete it until the last handle to this opening is
        /// closed, in whatever process that is. While somebody else has it open,
        /// this is Windows' sharing violation.
        pub fn open_file_unshared(&self, name: &OsStr) -> io::Result<File> {
            self.open_to_update(name, SHARE_NOTHING)
        }

        fn open_to_update(&self, name: &OsStr, share: FILE_SHARE_MODE) -> io::Result<File> {
            self.open_entry(
                &EntryName::new(name)?,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | WRITE_DAC,
                OBJ_DONT_REPARSE,
                share,
                FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
                None,
            )
            .map(File::from)
        }

        /// Create a file below this one that nobody else can open, as by
        /// [`Self::open_file_unshared`], from the moment it exists. It has the
        /// owner and the access list of [`crate::create_private_file`], which
        /// are read back. Any existing entry is `AlreadyExists` and stays as it
        /// is. The handle may also be passed to [`crate::remove_entry`].
        ///
        /// Refuses a volume that does not enforce access lists. A failure leaves
        /// no file behind.
        pub fn create_file_unshared(&self, name: &OsStr) -> io::Result<File> {
            require_access_lists(&volume_facts(self.as_handle())?)?;
            let descriptor = Descriptor::private(&current_user()?, "")?;
            let file = self.create_file(name, SHARE_NOTHING, &descriptor)?;
            if let Err(error) = confirm(file.as_handle()) {
                // The first error is the one to report.
                let _ = remove_entry(file.as_handle());
                return Err(error);
            }
            Ok(file)
        }

        /// Whether the entry under `name` is a folder, or `None` if there is no
        /// such entry. A link is not followed: a junction and a link to a
        /// folder are folders themselves, and a link to a file is not. The
        /// answer can be out of date as soon as it is given.
        ///
        /// Reads attributes only, so no other program's sharing refuses it.
        pub fn entry_is_folder(&self, name: &OsStr) -> io::Result<Option<bool>> {
            match self.open_entry_for_query(&EntryName::new(name)?) {
                Ok(entry) => Ok(Some(disk_kind(entry.as_handle())? == DiskKind::Directory)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }

        /// Open whatever has this name, a link itself included, only to ask
        /// about it. No other program's sharing refuses this.
        pub fn open_entry_for_query(&self, name: &EntryName) -> io::Result<OwnedHandle> {
            self.open_any(name, FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        }

        /// Open whatever has this name, a link itself included, to look at it
        /// and then pass the same handle to [`crate::remove_entry`]. The caller
        /// decides by the handle what may be removed: this does not refuse a
        /// link or a folder.
        ///
        /// Fails while a program has the entry open without sharing deletion.
        pub fn open_entry_to_remove(&self, name: &EntryName) -> io::Result<OwnedHandle> {
            self.open_any(name, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        }

        /// Open a file or a folder without knowing which. These options are not
        /// combined with FILE_DIRECTORY_FILE, which would not allow them.
        fn open_any(
            &self,
            name: &EntryName,
            access: FILE_ACCESS_RIGHTS,
        ) -> io::Result<OwnedHandle> {
            self.open_entry(
                name,
                access,
                // One name below a held folder, and the open is of a reparse
                // point itself, so there is nothing for OBJ_DONT_REPARSE to
                // refuse but the very entry that is asked about.
                0,
                SHARE_ALL,
                FILE_OPEN_REPARSE_POINT
                    | FILE_OPEN_NO_RECALL
                    | FILE_COMPLETE_IF_OPLOCKED
                    | FILE_SYNCHRONOUS_IO_NONALERT,
                None,
            )
        }

        /// Create a file with this owner and access list, open for reading,
        /// writing and deleting. Any existing entry is `AlreadyExists`, and is
        /// not followed. The caller reads back whether Windows kept the list.
        pub(crate) fn create_file(
            &self,
            name: &OsStr,
            share: FILE_SHARE_MODE,
            descriptor: &Descriptor,
        ) -> io::Result<File> {
            self.open_entry(
                &EntryName::new(name)?,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
                OBJ_DONT_REPARSE,
                share,
                FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
                Some(descriptor),
            )
            .map(File::from)
        }

        fn open_child(&self, name: &OsStr, access_list: bool) -> io::Result<OwnedHandle> {
            self.open_entry(
                &EntryName::new(name)?,
                FILE_READ_ATTRIBUTES
                    | SYNCHRONIZE
                    | FILE_READ_DATA
                    | if access_list { READ_CONTROL } else { 0 },
                OBJ_DONT_REPARSE,
                SHARE_ALL,
                FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT
                    | FILE_OPEN_NO_RECALL
                    | FILE_COMPLETE_IF_OPLOCKED,
                None,
            )
        }

        /// The one native open. `options` must ask for synchronous IO. With a
        /// `descriptor` it creates the entry, which must not exist yet, and
        /// without one it opens an existing entry.
        fn open_entry(
            &self,
            name: &EntryName,
            access: FILE_ACCESS_RIGHTS,
            lookup: OBJECT_ATTRIBUTE_FLAGS,
            share: FILE_SHARE_MODE,
            options: NTCREATEFILE_CREATE_OPTIONS,
            descriptor: Option<&Descriptor>,
        ) -> io::Result<OwnedHandle> {
            debug_assert_ne!(options & FILE_SYNCHRONOUS_IO_NONALERT, 0);
            // A listed name means exactly one entry, also where a folder tells
            // upper and lower case apart. Without the flag Windows uses "the
            // default system settings", by the page on OBJECT_ATTRIBUTES.
            let case = if name.listed { 0 } else { OBJ_CASE_INSENSITIVE };
            let disposition = if descriptor.is_some() {
                FILE_CREATE
            } else {
                FILE_OPEN
            };
            let mut units = name.units.clone();
            let length = size_of_val(units.as_slice()) as u16;
            let name = UNICODE_STRING {
                Length: length,
                MaximumLength: length,
                Buffer: units.as_mut_ptr(),
            };
            let attributes = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: self.0.as_raw_handle(),
                ObjectName: &raw const name,
                Attributes: lookup | case,
                SecurityDescriptor: descriptor.map_or(null(), |d| d.as_ptr().cast_const().cast()),
                SecurityQualityOfService: null(),
            };
            let mut handle = null_mut();
            let mut status_block = IO_STATUS_BLOCK::default();
            // SAFETY: the parent stays open through `self`. `name` contains
            // exactly one checked component in a live UTF-16 buffer; all
            // pointers in `attributes`, with the descriptor that `descriptor`
            // keeps alive, remain valid until the call returns. Both output
            // objects are writable and live. Every caller in this module asks
            // for synchronous IO, so Windows keeps no pointer after return.
            let status = unsafe {
                NtCreateFile(
                    &raw mut handle,
                    access,
                    &raw const attributes,
                    &raw mut status_block,
                    null(),
                    // Counts only for a file that this call creates.
                    FILE_ATTRIBUTE_NORMAL,
                    share,
                    disposition,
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

    /// Fails if a listed name could leave its folder, open a stream or be cut
    /// off, or if one that Windows can store and list is refused: such an entry
    /// could then never be deleted.
    #[test]
    fn listed_names_are_refused_only_if_they_are_not_one_entry() {
        for name in ["", ".", "..", "a/b", r"a\b", r"\a", "a:b", ":b", "a\0b"] {
            let units: Vec<u16> = name.encode_utf16().collect();
            assert_eq!(
                check_listed(&units).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{name:?}"
            );
        }
        for name in ["a", "a.", "a ", "...", "NUL", "com1.txt", "résumé", "文"] {
            check_listed(&name.encode_utf16().collect::<Vec<_>>()).unwrap();
        }
        // Half of a surrogate pair, which Windows allows in a name.
        check_listed(&[0xd800]).unwrap();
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
