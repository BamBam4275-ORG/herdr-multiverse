//! Byte-range locks, and immediate removal of queue tickets and other entries.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, OwnedHandle};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION,
    ERROR_NOT_SUPPORTED,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfoEx, LockFileEx, SetFileInformationByHandle, UnlockFile,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
};
use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

use crate::file::volume_facts;
use crate::private::{current_user, sid_text};

/// The Windows on-disk lock agreement: one byte at offset 2^62.
///
/// Every version and every shared/exclusive probe must use this exact range.
/// It is reserved for locking, never for content. LockFileEx permits a range
/// past EOF without growing the file. Keeping it away from content leaves
/// diagnostic reads, writes and truncation available while a lock is held.
pub const LOCK_BYTE_OFFSET: u64 = 1 << 62;

fn range() -> OVERLAPPED {
    OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: LOCK_BYTE_OFFSET as u32,
                OffsetHigh: (LOCK_BYTE_OFFSET >> 32) as u32,
            },
        },
        ..OVERLAPPED::default()
    }
}

/// Try an exclusive lock without waiting. `false` means contention; every
/// other failure is an error. FAIL_IMMEDIATELY also prevents a pending
/// request on an asynchronous handle.
///
/// Microsoft: [LockFileEx](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex).
/// A child cannot inherit this hold; use [`refuse_lock_handover_to_child`].
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    try_lock(file, LOCKFILE_EXCLUSIVE_LOCK)
}

/// Try a shared lock of the same reserved byte without waiting. `false`
/// means contention. Independent shared holders can coexist.
pub fn try_lock_shared(file: &File) -> io::Result<bool> {
    try_lock(file, 0)
}

fn try_lock(file: &File, mode: u32) -> io::Result<bool> {
    let mut overlapped = range();
    // SAFETY: File keeps a valid handle open. `overlapped` is live, writable,
    // has a zero event and a fully initialized offset. FAIL_IMMEDIATELY
    // prevents a pending request, so Windows retains no pointer after return.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            mode | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &raw mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Release one lock on the exact reserved byte. An unmatched unlock is an
/// error. Closing the handle also releases locks, but release after process
/// death may be delayed; callers must poll rather than infer life from busy.
///
/// Microsoft: [UnlockFile](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-unlockfile).
/// The synchronous API has no OVERLAPPED pointer that an asynchronous handle
/// could retain after this safe function returns.
pub fn unlock(file: &File) -> io::Result<()> {
    // SAFETY: File keeps its handle open, and UnlockFile takes no buffer or
    // retained pointer. The offset and length exactly match the locked range.
    let ok = unsafe {
        UnlockFile(
            file.as_raw_handle(),
            LOCK_BYTE_OFFSET as u32,
            (LOCK_BYTE_OFFSET >> 32) as u32,
            1,
            0,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Remove this open file's name using POSIX disposition, then close this
/// delete handle before returning. It needs DELETE access. Other handles
/// must permit delete sharing; they can keep reading/writing the old file.
///
/// There is deliberately no fallback to delayed Windows deletion. A volume
/// or Windows version without this operation returns Unsupported and keeps
/// the ticket. Queue polling can later pass an old, stopped ticket.
///
/// Microsoft: [FILE_DISPOSITION_INFORMATION_EX](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntddk/ns-ntddk-_file_disposition_information_ex).
pub fn remove_file_posix(handle: OwnedHandle) -> io::Result<()> {
    delete_posix(handle.as_handle(), 0).map_err(|error| {
        if is_unknown_request(&error) {
            return io::Error::new(
                io::ErrorKind::Unsupported,
                format!("POSIX queue-ticket deletion is unavailable: {error}"),
            );
        }
        error
    })
}

/// Remove the very file, empty folder or link that this handle is open on,
/// whatever its name is by now. The handle needs DELETE access: see
/// [`crate::Directory::open_entry_to_remove`] and
/// [`crate::DirectoryUse::Remove`]. A link is removed itself, never followed,
/// so a caller that must not remove links asks for the reparse tag first.
///
/// The name is gone as soon as this handle is closed, also while others still
/// have the entry open. A read-only file is removed too. A folder with
/// something in it is `DirectoryNotEmpty` and stays.
///
/// There is no fallback to ordinary deletion, which would keep the name until
/// the last handle is closed: `Unsupported` names the file system.
///
/// Microsoft: [FILE_DISPOSITION_INFORMATION_EX](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntddk/ns-ntddk-_file_disposition_information_ex).
/// The page does not mention folders.
pub fn remove_entry(handle: BorrowedHandle<'_>) -> io::Result<()> {
    delete_posix(handle, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE).map_err(|error| {
        if is_unknown_request(&error) {
            let filesystem = volume_facts(handle).map_or_else(
                |_| "unknown".to_owned(),
                |volume| volume.filesystem.to_string_lossy().into_owned(),
            );
            return io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the file system {filesystem}, or this version of Windows, cannot remove a \
                     name at once (POSIX deletion): {error}"
                ),
            );
        }
        error
    })
}

/// What Windows answers to a request that a file system or an older version
/// does not know.
fn is_unknown_request(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
    )
}

fn delete_posix(
    handle: BorrowedHandle<'_>,
    extra: FILE_DISPOSITION_INFO_EX_FLAGS,
) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS | extra,
    };
    // SAFETY: BorrowedHandle keeps the handle open for the call. `info` has
    // the exact type and size required by this information class, and remains
    // live for the synchronous call.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Replace an existing object's DACL with protected full-access grants for
/// its owner, the current user, SYSTEM and Administrators. The current user is
/// named because an object that belongs to Administrators would otherwise shut
/// out a process of the same person that is not elevated. Does not change the
/// owner, contents or name. The handle needs READ_CONTROL and WRITE_DAC. Callers
/// decide which owners to trust and verify the resulting access facts themselves.
///
/// This is the handle equivalent of tightening an existing Unix lock file.
/// New files must instead use [`crate::create_private_file`] so they are
/// private from creation.
///
/// Pass `folder` for a folder: its grants are then handed down. Windows works
/// out the inherited part of every list below it again when a folder's list
/// changes, so without grants to hand down, what is already in the folder would
/// lose the access it had from there, and new files would get no list from it.
///
/// Microsoft: [GetSecurityInfo](https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-getsecurityinfo),
/// [SetSecurityInfo](https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-setsecurityinfo).
pub fn restrict_access_to_owner(handle: BorrowedHandle<'_>, folder: bool) -> io::Result<()> {
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the borrowed handle is live. All non-null output pointers are
    // writable locals; GetSecurityInfo allocates the descriptor and returns
    // an owner pointer into it, which Allocation keeps live below.
    let error = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let _descriptor = Allocation(descriptor);
    if owner.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file has no owner SID",
        ));
    }
    let mut text = null_mut();
    // SAFETY: owner is a valid SID in the live descriptor from GetSecurityInfo;
    // text is a writable output for a newly allocated, NUL-terminated string.
    if unsafe { ConvertSidToStringSidW(owner, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _text = Allocation(text.cast());
    // SAFETY: ConvertSidToStringSidW succeeded, so text points to a live
    // NUL-terminated UTF-16 string, kept alive by _text throughout this copy.
    let owner = unsafe {
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    let down = if folder { "OICI" } else { "" };
    let mut sddl = format!("D:P(A;{down};FA;;;{owner})(A;{down};FA;;;SY)(A;{down};FA;;;BA)");
    let user = sid_text(&current_user()?);
    if user != owner {
        sddl.push_str(&format!("(A;{down};FA;;;{user})"));
    }
    let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut restricted = null_mut();
    // SAFETY: sddl is live and NUL-terminated; restricted is a writable output.
    // The returned descriptor is owned by Allocation until after SetSecurityInfo.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut restricted,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let _restricted = Allocation(restricted);
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl = null_mut();
    // SAFETY: restricted is a valid live security descriptor. The three
    // output pointers are writable locals. dacl points into that descriptor.
    if unsafe {
        GetSecurityDescriptorDacl(
            restricted,
            &raw mut present,
            &raw mut dacl,
            &raw mut defaulted,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if present == 0 || dacl.is_null() {
        return Err(io::Error::other("private DACL is missing"));
    }
    // SAFETY: the borrowed handle and restricted descriptor are still live;
    // dacl came from that descriptor. Only the DACL is changed; all unused
    // SID and SACL pointers are null as documented.
    let error = unsafe {
        SetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error as i32))
    }
}

struct Allocation(*mut core::ffi::c_void);

impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: each Allocation is made only from a successful API output
        // documented as LocalAlloc storage, is not copied, and is freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// Windows byte locks cannot be handed to a child by handle inheritance. A slot
/// that must outlast its holder is taken with `mv_core::proc::suite` instead.
pub fn refuse_lock_handover_to_child() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Windows byte-range lock hand-over to a child is unsupported; take the slot with mv_core::proc::suite, whose suite ends with its wrapper",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    /// Fails if either mode uses a different range, exclusive is weakened,
    /// shared is exclusive, or unlock does not release LockFileEx's range.
    #[test]
    fn shared_and_exclusive_use_the_same_byte_and_unlock_releases_it() {
        assert_eq!(LOCK_BYTE_OFFSET, 0x4000_0000_0000_0000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let first = crate::create_private_file(&path).unwrap();
        let second = File::open(&path).unwrap();
        let third = File::open(&path).unwrap();
        assert!(try_lock_shared(&first).unwrap());
        assert!(try_lock_shared(&second).unwrap());
        assert!(!try_lock_exclusive(&third).unwrap());
        unlock(&first).unwrap();
        assert!(!try_lock_exclusive(&third).unwrap());
        unlock(&second).unwrap();
        assert!(try_lock_exclusive(&third).unwrap());
        assert!(!try_lock_shared(&first).unwrap());
        assert!(!try_lock_exclusive(&second).unwrap());
        unlock(&third).unwrap();
        assert!(try_lock_exclusive(&first).unwrap());
        assert_eq!(first.metadata().unwrap().len(), 0, "a lock grew the file");
        unlock(&first).unwrap();
        assert!(unlock(&first).is_err(), "an unmatched unlock succeeded");
    }

    /// Fails for a whole-file mandatory lock, an offset near diagnostics, or
    /// a handle that stops another process opening the file for writing.
    #[test]
    fn held_lock_leaves_contents_readable_writable_and_truncatable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let mut held = crate::create_private_file(&path).unwrap();
        held.write_all(b"holder text").unwrap();
        assert!(try_lock_exclusive(&held).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"holder text");
        let mut writer = OpenOptions::new().write(true).open(&path).unwrap();
        writer.write_all(b"other text!").unwrap();
        held.set_len(0).unwrap();
        held.seek(SeekFrom::Start(0)).unwrap();
        held.write_all(b"new holder").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new holder");
        unlock(&held).unwrap();
    }

    /// Fails if access errors are mistaken for ordinary contention. A query
    /// handle has neither generic read nor write access required for locking.
    #[test]
    fn non_content_handle_errors_are_not_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let _file = crate::create_private_file(&path).unwrap();
        let query = File::from(crate::open_for_query(&path).unwrap());
        assert!(try_lock_exclusive(&query).is_err());
        assert!(try_lock_shared(&query).is_err());
    }

    /// Fails if FAIL_IMMEDIATELY is omitted for an asynchronous handle, or
    /// unlock cannot release an async handle's completed byte-range lock.
    #[test]
    fn asynchronous_handles_also_return_busy_without_a_pending_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let held = crate::create_private_file(&path).unwrap();
        let other = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(&path)
            .unwrap();
        assert!(try_lock_exclusive(&held).unwrap());
        assert!(!try_lock_exclusive(&other).unwrap());
        unlock(&held).unwrap();
        assert!(try_lock_exclusive(&other).unwrap());
        unlock(&other).unwrap();
        assert!(try_lock_exclusive(&held).unwrap());
        unlock(&held).unwrap();
    }

    /// Fails for delayed deletion: the old reader stays open while the name
    /// disappears and a distinct new file takes the very same name.
    #[test]
    fn posix_delete_removes_the_name_while_another_handle_reads_old_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ticket");
        let mut held = crate::create_private_file(&path).unwrap();
        held.write_all(b"old").unwrap();
        let mut reader = File::open(&path).unwrap();
        let delete = OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)
            .unwrap();
        remove_file_posix(delete.into()).unwrap();
        assert!(!path.exists(), "deleted ticket still occupies its name");
        let mut replacement = crate::create_private_file(&path).unwrap();
        replacement.write_all(b"new").unwrap();
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_ne!(
            crate::file_identity(held.as_handle()).unwrap(),
            crate::file_identity(replacement.as_handle()).unwrap()
        );
    }

    /// Fails if the wrapper reports success after a refused deletion.
    #[test]
    fn posix_delete_without_delete_access_errors_and_keeps_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ticket");
        let _held = crate::create_private_file(&path).unwrap();
        assert!(remove_file_posix(File::open(&path).unwrap().into()).is_err());
        assert!(path.exists());
    }

    /// Fails if child hand-over ever silently becomes a successful no-op.
    #[test]
    fn child_handover_is_explicitly_unsupported() {
        assert_eq!(
            refuse_lock_handover_to_child().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
