//! Read-only questions about an open file or folder.
//!
//! Everything is asked of a handle, never of a path, so two answers about the
//! same handle are about the same object even if its name changes in between.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Wdk::Storage::FileSystem::RtlSetThreadPlaceholderCompatibilityMode;
use windows_sys::Win32::Foundation::MAX_PATH;
use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, FileBasicInfo, FileIdInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFileType, GetVolumeInformationByHandleW,
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;

/// Which file a handle refers to: the volume's serial number and the 128-bit
/// file id.
///
/// Two equal values mean the same file only while **both** handles they came
/// from are still open. Windows may give a deleted file's id to a new file, so
/// never store one or compare it with a value taken from a closed handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    volume: u64,
    id: [u8; 16],
}

impl FileIdentity {
    /// The volume's serial number and the file id, as numbers. They are a hint
    /// that a file is still the same one, for a cache that also checks what is
    /// in it, and never a proof: see the type.
    pub fn numbers(self) -> (u64, u128) {
        (self.volume, u128::from_le_bytes(self.id))
    }
}

/// When an open file was last written and last changed in any way, in units of
/// 100 nanoseconds since the start of the year 1601 (UTC). A program can set
/// both, but one that only sets the time of the last write changes the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileTimes {
    pub written: i64,
    pub changed: i64,
}

/// Microsoft: [FILE_BASIC_INFO](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_basic_info).
pub fn file_times(handle: BorrowedHandle<'_>) -> io::Result<FileTimes> {
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: `BorrowedHandle` keeps the handle open for the call. `info` is a
    // live, writable FILE_BASIC_INFO, the type FileBasicInfo fills, and the
    // size passed is its own, so Windows cannot write past it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileTimes {
        written: info.LastWriteTime,
        changed: info.ChangeTime,
    })
}

/// The kind of object referred to by a handle, without opening its name again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskKind {
    Directory,
    File,
    Other,
}

/// Whether this is a directory, a regular disk file, or something else.
/// Reparse attributes are a separate question; callers must check both.
pub fn disk_kind(handle: BorrowedHandle<'_>) -> io::Result<DiskKind> {
    // SAFETY: BorrowedHandle keeps the handle open for this query.
    if unsafe { GetFileType(handle.as_raw_handle()) } != FILE_TYPE_DISK {
        return Ok(DiskKind::Other);
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle stays open and `info` is a live, writable output of
    // exactly the type this API fills.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(if info.dwFileAttributes & FILE_ATTRIBUTE_DEVICE != 0 {
        DiskKind::Other
    } else if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        DiskKind::Directory
    } else {
        DiskKind::File
    })
}

/// What the volume that holds an open file can do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeFacts {
    /// Filesystem name as Windows reports it, for example `NTFS` or `exFAT`.
    pub filesystem: OsString,
    /// Whether the volume stores and enforces access lists. FAT and exFAT do
    /// not, so nothing on them can be private.
    pub enforces_access_lists: bool,
}

/// Open an existing file or folder only to ask questions about it.
///
/// The handle can read attributes and nothing else, and does not stop anyone
/// from reading, writing, renaming or deleting the file. If the last component
/// is a reparse point (symlink, junction, mounted folder), the handle is to
/// the reparse point itself. Reparse points in the folders above it **are**
/// followed. A path that contains a NUL is refused as invalid input.
pub fn open_for_query(path: &Path) -> io::Result<OwnedHandle> {
    open_existing(path, FILE_READ_ATTRIBUTES)
}

/// Like [`open_for_query`], but the handle may also read the owner and the
/// access list. Separate because a file can allow the one and refuse the other.
pub fn open_for_access_query(path: &Path) -> io::Result<OwnedHandle> {
    open_existing(path, FILE_READ_ATTRIBUTES | READ_CONTROL)
}

fn open_existing(path: &Path, access: u32) -> io::Result<OwnedHandle> {
    // std refuses a NUL, keeps the Windows error code and owns the handle, so
    // opening needs no `unsafe` here.
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        // Without BACKUP_SEMANTICS Windows refuses to open a folder.
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map(OwnedHandle::from)
}

/// Identify the open file. See [`FileIdentity`] for how long the answer holds.
///
/// Fails on a filesystem without 128-bit ids. There is no fallback to the
/// older 64-bit id, which is not unique on ReFS.
pub fn file_identity(handle: BorrowedHandle<'_>) -> io::Result<FileIdentity> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `BorrowedHandle` keeps the handle open for the call. `info` is a
    // live, writable FILE_ID_INFO, the type FileIdInfo fills, and the size
    // passed is its own, so Windows cannot write past it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity {
        volume: info.VolumeSerialNumber,
        id: info.FileId.Identifier,
    })
}

/// How many names (hard links) the open file has.
pub fn link_count(handle: BorrowedHandle<'_>) -> io::Result<u32> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `BorrowedHandle` keeps the handle open for the call, and `info`
    // is a live, writable value of the one type this function fills.
    let ok = unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &raw mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks)
}

/// The reparse tag if the handle is to a reparse point, otherwise `None`.
///
/// Windows can disguise the placeholder of a cloud file as an ordinary file
/// from some programs. It is asked not to for this question.
pub fn reparse_tag(handle: BorrowedHandle<'_>) -> io::Result<Option<u32>> {
    let _exposed = ExposedPlaceholders::on_this_thread()?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `BorrowedHandle` keeps the handle open for the call. `info` is a
    // live, writable FILE_ATTRIBUTE_TAG_INFO, the type FileAttributeTagInfo
    // fills, and the size passed is its own, so Windows cannot write past it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // The tag field has no meaning unless the attribute is set.
    Ok((info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(info.ReparseTag))
}

/// While this lives, Windows shows cloud placeholders to this thread as the
/// reparse points they are. The raw pointer type keeps it on this thread.
///
/// Microsoft: [RtlSetThreadPlaceholderCompatibilityMode](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-rtlsetthreadplaceholdercompatibilitymode),
/// since Windows 10, version 1709.
struct ExposedPlaceholders {
    before: i8,
    _this_thread: PhantomData<*const ()>,
}

impl ExposedPlaceholders {
    fn on_this_thread() -> io::Result<Self> {
        /// From that page; windows-sys does not have it.
        const PHCM_EXPOSE_PLACEHOLDERS: i8 = 2;
        // SAFETY: the call takes no pointer and changes only a mode of the
        // calling thread, which `drop` sets back.
        let before = unsafe { RtlSetThreadPlaceholderCompatibilityMode(PHCM_EXPOSE_PLACEHOLDERS) };
        if before < 0 {
            return Err(io::Error::other(
                "Windows did not agree to show cloud placeholders",
            ));
        }
        Ok(Self {
            before,
            _this_thread: PhantomData,
        })
    }
}

impl Drop for ExposedPlaceholders {
    fn drop(&mut self) {
        // SAFETY: as above, with the mode that Windows returned there.
        unsafe { RtlSetThreadPlaceholderCompatibilityMode(self.before) };
    }
}

/// Facts about the volume that holds the open file.
pub fn volume_facts(handle: BorrowedHandle<'_>) -> io::Result<VolumeFacts> {
    let mut flags = 0u32;
    // The documented largest name, plus its NUL.
    let mut name = [0u16; MAX_PATH as usize + 1];
    // SAFETY: `BorrowedHandle` keeps the handle open for the call. `flags` and
    // `name` are live and writable, and the length passed is `name`'s own in
    // UTF-16 units. The outputs passed as null are documented as optional.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &raw mut flags,
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Ok(VolumeFacts {
        filesystem: OsString::from_wide(&name[..end]),
        enforces_access_lists: flags & FILE_PERSISTENT_ACLS != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Read;
    use std::os::windows::io::AsHandle;
    use std::process::Command;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

    fn identity(handle: &OwnedHandle) -> FileIdentity {
        file_identity(handle.as_handle()).unwrap()
    }

    /// Fails if a changed time of the last write leaves no other trace, or if
    /// the two times are mixed up.
    #[test]
    fn setting_the_write_time_changes_the_change_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("name.txt");
        fs::write(&path, "x").unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        let before = file_times(file.as_handle()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        let after = file_times(file.as_handle()).unwrap();
        // 1970 in units of 100 nanoseconds since 1601.
        assert_eq!(after.written, 116_444_736_000_000_000);
        assert!(after.changed > before.changed);
    }

    /// Fails if the identity depends on the spelling of the path or on which
    /// hard link was opened, instead of on the file.
    #[test]
    fn one_file_through_two_names_has_one_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("name.txt");
        fs::write(&path, "x").unwrap();
        fs::hard_link(&path, dir.path().join("second.txt")).unwrap();

        let original = open_for_query(&path).unwrap();
        let other_case = open_for_query(&dir.path().join("NAME.TXT")).unwrap();
        let hard_link = open_for_query(&dir.path().join("second.txt")).unwrap();
        assert_eq!(identity(&original), identity(&other_case));
        assert_eq!(identity(&original), identity(&hard_link));
    }

    /// Fails if the id is dropped or left at zero, which would make every file
    /// on a volume equal. Same content, so only the id can tell them apart.
    #[test]
    fn two_files_have_two_identities() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "x").unwrap();
        fs::write(dir.path().join("b"), "x").unwrap();
        let a = open_for_query(&dir.path().join("a")).unwrap();
        let b = open_for_query(&dir.path().join("b")).unwrap();
        assert_ne!(identity(&a), identity(&b));
    }

    /// Fails if the count is a constant or read from the wrong field. It also
    /// fails if the open handle stops another name from being removed.
    #[test]
    fn link_count_follows_a_second_name_coming_and_going() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let second = dir.path().join("b");
        fs::write(&path, "x").unwrap();
        let handle = open_for_query(&path).unwrap();
        assert_eq!(link_count(handle.as_handle()).unwrap(), 1);
        fs::hard_link(&path, &second).unwrap();
        assert_eq!(link_count(handle.as_handle()).unwrap(), 2);
        fs::remove_file(&second).unwrap();
        assert_eq!(link_count(handle.as_handle()).unwrap(), 1);
    }

    /// Fails if opening follows the junction: the handle would then be to the
    /// target, with the target's identity and no tag. Fails too if `mklink`
    /// did not make a working junction, so it cannot pass without one.
    #[test]
    fn a_junction_is_reported_and_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("marker"), "x").unwrap();
        // Relative names, so the temporary path never needs cmd quoting.
        let output = Command::new("cmd")
            .args(["/c", "mklink", "/J", "junction", "target"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink failed: {output:?}");
        let junction = dir.path().join("junction");
        assert_eq!(fs::read(junction.join("marker")).unwrap(), b"x");

        let link = open_for_query(&junction).unwrap();
        let folder = open_for_query(&target).unwrap();
        assert_eq!(
            reparse_tag(link.as_handle()).unwrap(),
            Some(IO_REPARSE_TAG_MOUNT_POINT)
        );
        assert_ne!(identity(&link), identity(&folder));
    }

    /// Fails if everything is reported as a reparse point, or if folders
    /// cannot be opened.
    #[test]
    fn a_plain_file_and_folder_are_not_reparse_points() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "x").unwrap();
        for plain in [dir.path(), path.as_path()] {
            let handle = open_for_query(plain).unwrap();
            assert_eq!(reparse_tag(handle.as_handle()).unwrap(), None);
        }
    }

    /// Fails if a missing file is created, or if the Windows code is lost.
    #[test]
    fn a_missing_file_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");
        let error = open_for_query(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), Some(ERROR_FILE_NOT_FOUND as i32));
        assert!(!path.exists());
    }

    /// Fails if the path is cut at the NUL, which would open the file `a`.
    #[test]
    fn a_path_with_a_nul_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "x").unwrap();
        let error = open_for_query(&dir.path().join("a\0b")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// Fails if the handle was opened with more access than the queries need.
    #[test]
    fn a_query_handle_cannot_read_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "x").unwrap();
        let mut file = File::from(open_for_query(&path).unwrap());
        let error = file.read(&mut [0u8; 1]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    /// Fails if the flag is read wrongly, if the name is not decoded, or if
    /// the temporary folder really is on a volume without access lists. NTFS
    /// and ReFS are the filesystems a Windows temporary folder can be on that
    /// enforce them.
    #[test]
    fn the_temporary_folder_is_on_a_volume_that_enforces_access_lists() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open_for_query(dir.path()).unwrap();
        let facts = volume_facts(handle.as_handle()).unwrap();
        assert!(facts.enforces_access_lists, "{facts:?}");
        assert!(
            facts.filesystem == "NTFS" || facts.filesystem == "ReFS",
            "{facts:?}"
        );
    }

    /// Fails if a query ignores its result: the zeroed output would then pass
    /// as an answer. A process handle is valid but is not a file.
    #[test]
    fn a_handle_that_is_not_a_file_gives_the_windows_error() {
        let mut child = Command::new("cmd").args(["/c", "exit"]).spawn().unwrap();
        let errors = [
            file_identity(child.as_handle()).unwrap_err(),
            link_count(child.as_handle()).unwrap_err(),
            reparse_tag(child.as_handle()).unwrap_err(),
            volume_facts(child.as_handle()).unwrap_err(),
        ];
        child.wait().unwrap();
        for error in errors {
            assert!(error.raw_os_error().is_some_and(|code| code != 0));
        }
    }
}
