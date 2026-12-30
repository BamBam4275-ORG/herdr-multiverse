//! Windows leaves for the shared reentry, queue and deadline machinery.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, OwnedHandle};
use std::path::Path;

use mv_win::{access_facts, file_identity, reparse_tag, volume_facts, FileIdentity, Owner};

// Win32 file access/share/flag values; mv-core does not depend on windows-sys.
const DELETE: u32 = 0x0001_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const SHARE_ALL: u32 = 1 | 2 | 4;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LockKey(FileIdentity);

pub(super) struct KeyProbe {
    pub key: LockKey,
    // Retain the queried identity while the shared code compares it with
    // keys whose owning lock handles are also still open.
    _handle: OwnedHandle,
}

pub(super) fn reentry_key(path: &Path) -> io::Result<Option<KeyProbe>> {
    match mv_win::open_for_query(path) {
        Ok(handle) => {
            if reparse_tag(handle.as_handle())?.is_some() {
                return Err(refused("lock file is a reparse point"));
            }
            Ok(Some(KeyProbe {
                key: LockKey(file_identity(handle.as_handle())?),
                _handle: handle,
            }))
        }
        // There is no lexical fallback for a not-yet-created file. The open
        // creates it privately, and only its live handle supplies a key.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn lock_key(_path: &Path, file: &File) -> io::Result<LockKey> {
    file_identity(file.as_handle()).map(LockKey)
}

pub(super) fn verify_name(file: &File, path: &Path) -> io::Result<()> {
    let named = mv_win::open_for_query(path)?;
    if reparse_tag(named.as_handle())?.is_some()
        || file_identity(named.as_handle())? != file_identity(file.as_handle())?
    {
        return Err(refused("lock file was replaced while acquiring it"));
    }
    Ok(())
}

pub(super) fn check_supported() -> io::Result<()> {
    Ok(())
}

pub(super) fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    mv_win::try_lock_exclusive(file)
}

pub(super) fn try_lock_shared(file: &File) -> io::Result<bool> {
    mv_win::try_lock_shared(file)
}

pub(super) fn probe_shared(file: &File) -> io::Result<()> {
    if try_lock_shared(file)? {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::WouldBlock, "ticket is busy"))
    }
}

pub(super) fn unlock(file: &File) -> io::Result<()> {
    mv_win::unlock(file)
}

pub(super) fn prepare_parent(parent: &Path) -> io::Result<()> {
    create_private_dir_all(parent)?;
    set_owner_only(parent)
}

pub(crate) fn create_private_dir_all(path: &Path) -> io::Result<()> {
    // absolute also gives a relative one-component path a real parent.
    let path = std::path::absolute(path)?;
    match fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(refused("lock parent is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_private_dir_all(parent)?;
            }
            match create_private_dir(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if fs::metadata(&path)?.is_dir() {
                        Ok(())
                    } else {
                        Err(refused("lock parent is not a directory"))
                    }
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    mv_win::create_private_dir(path)
}

pub(crate) fn tighten(file: &File, folder: bool) -> io::Result<()> {
    if !volume_facts(file.as_handle())?.enforces_access_lists {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "lock files require a volume with enforced access lists",
        ));
    }
    let facts = access_facts(file.as_handle())?;
    // SYSTEM and Administrators can already control private objects. The
    // latter can also own files made by an elevated older version.
    if !matches!(
        facts.owner,
        Owner::CurrentUser | Owner::Administrators | Owner::System
    ) {
        return Err(refused("lock object belongs to another user"));
    }
    if !facts.private {
        mv_win::restrict_access_to_owner(file.as_handle(), folder)?;
        if !access_facts(file.as_handle())?.private {
            return Err(refused("Windows did not keep the private lock access list"));
        }
    }
    Ok(())
}

pub(crate) fn set_owner_only(path: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)
        .share_mode(SHARE_ALL)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)?;
    if reparse_tag(file.as_handle())?.is_some() || !file.metadata()?.is_dir() {
        return Err(refused("lock parent is not a plain directory"));
    }
    tighten(&file, true)
}

/// Open or privately create a regular lock file, without following a reparse
/// point in the final component. Existing loose access is tightened through
/// the open handle, never by name; a failure refuses the lock.
///
/// The handle permits read/write/delete sharing. It is synchronous and has
/// write-data access so callers can truncate diagnostics before writing. On
/// Windows it is read/write rather than append-only: seek explicitly when
/// retaining old diagnostics. Missing parents are not created here.
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    let file = match mv_win::create_private_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let file = OpenOptions::new()
                .access_mode(GENERIC_READ | GENERIC_WRITE | READ_CONTROL | WRITE_DAC)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(path)?;
            if reparse_tag(file.as_handle())?.is_some() || !file.metadata()?.is_file() {
                return Err(refused("lock file is not a plain regular file"));
            }
            tighten(&file, false)?;
            file
        }
        Err(error) => return Err(error),
    };
    verify_name(&file, path)?;
    Ok(file)
}

/// Open or privately create a slot file for [`crate::proc::suite`] in a way
/// that lets nobody else open it to read, write or delete until the last handle
/// to this opening is closed, in whatever process that handle is. While somebody
/// else has the file open, that is Windows' sharing violation. The file is
/// checked and tightened as in [`open_lock_file`]; its folder must exist.
pub(crate) fn open_unshared(path: &Path) -> io::Result<File> {
    let open = || {
        OpenOptions::new()
            .access_mode(GENERIC_READ | GENERIC_WRITE | READ_CONTROL | WRITE_DAC)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)
    };
    let file = match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match mv_win::create_private_file(path) {
                // Closed at once: this handle shares the file.
                Ok(created) => drop(created),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            open()?
        }
        opened => opened?,
    };
    if reparse_tag(file.as_handle())?.is_some() || !file.metadata()?.is_file() {
        return Err(refused("slot file is not a plain regular file"));
    }
    tighten(&file, false)?;
    verify_name(&file, path)?;
    Ok(file)
}

/// Open an existing slot file only to read it. It fails with a sharing violation
/// while the file is open through [`open_unshared`], and keeps that from
/// working for as long as the result is open.
pub(crate) fn open_to_look(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_ALL)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    if reparse_tag(file.as_handle())?.is_some() || !file.metadata()?.is_file() {
        return Err(refused("slot file is not a plain regular file"));
    }
    Ok(file)
}

pub(super) fn create_ticket(path: &Path) -> io::Result<File> {
    mv_win::create_private_file(path)
}

pub(super) fn open_ticket(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_ALL)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    if reparse_tag(file.as_handle())?.is_some() || !file.metadata()?.is_file() {
        return Err(refused("queue ticket is not a plain regular file"));
    }
    Ok(file)
}

pub(super) fn remove_ticket(path: &Path, file: &File) -> io::Result<()> {
    let delete = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    // Both the probed/held file and the delete handle stay open for this
    // comparison. A replacement ticket must never be removed in its place.
    if reparse_tag(delete.as_handle())?.is_some()
        || file_identity(delete.as_handle())? != file_identity(file.as_handle())?
    {
        return Err(refused("queue ticket was replaced before removal"));
    }
    mv_win::remove_file_posix(delete.into())
}

fn refused(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

pub(super) fn hold_ticket(file: &File) -> io::Result<()> {
    if try_lock_exclusive(file)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "new ticket is busy",
        ))
    }
}
