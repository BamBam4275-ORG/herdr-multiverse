//! Files and folders that are private from the moment they exist, and the
//! question whether an open one is.
//!
//! "Private" means a protected access list that grants nothing to anyone but
//! the current user, SYSTEM and Administrators. Protected means that nothing is
//! inherited from the folder above. The list and the owner are passed to the
//! call that creates the object, so there is no moment with a looser list.
//!
//! The descriptor is written as text and read back as bytes. Both are
//! documented formats, which leaves only the calls themselves `unsafe`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr::null_mut;
use std::slice;

use windows_sys::Win32::Foundation::{
    LocalFree, GENERIC_EXECUTE, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetKernelObjectSecurity, GetLengthSid, GetTokenInformation, TokenUser,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SE_DACL_PRESENT, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::file::{open_for_access_query, volume_facts, VolumeFacts};

/// The SID of SYSTEM, S-1-5-18, as Windows stores it.
const SYSTEM: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
/// The SID of the Administrators group, S-1-5-32-544, as Windows stores it.
const ADMINISTRATORS: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];

/// Who owns an object. The owner can always change the access list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The user this process runs as, elevated or not.
    CurrentUser,
    /// The Administrators group. Windows may pick it for what an elevated
    /// process creates without naming an owner, so it does not say which
    /// person that was.
    Administrators,
    /// The operating system's own account.
    System,
    /// Anyone else, or no owner at all.
    Other,
}

/// Who controls an open file or folder, and who can reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessFacts {
    pub owner: Owner,
    /// Whether the access list is protected and grants nothing to anyone but
    /// the current user, SYSTEM and Administrators. False for a missing list,
    /// which lets everyone in, and for a list with a type of entry this crate
    /// does not know. It says nothing about the owner, who can change the
    /// list: check both.
    pub private: bool,
}

/// Ownership and whether all grants that can modify the object name only
/// the current user, SYSTEM or Administrators. Read/execute grants to others
/// are permitted; an absent, malformed or unknown list is not trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteAccessFacts {
    pub owner: Owner,
    pub trusted_writers: bool,
}

/// Read the owner and inspect every ACE on this same handle. Unlike
/// [`access_facts`], this does not require a protected list and permits public
/// reading, so callers can apply a policy for reading existing owned files.
/// Failure to read the descriptor is an error, never a trusted answer.
pub fn write_access_facts(handle: BorrowedHandle<'_>) -> io::Result<WriteAccessFacts> {
    let descriptor = read_descriptor(handle)?;
    let user = current_user()?;
    Ok(WriteAccessFacts {
        owner: facts(&descriptor, &user).owner,
        trusted_writers: grants_only_trusted_writes(&descriptor, &user) == Some(true),
    })
}

/// Create a private folder, owned by the current user. Fails if anything
/// already has that name. The folder above must exist and is not changed.
///
/// What is later created inside **without** an access list of its own inherits
/// the same three grants. Windows does not check the folders above when it
/// opens a file, so a private folder does not shield a loose file in it. With
/// nothing to inherit, such a file would get the creating process's default
/// list, which this crate does not control. An inherited list is not
/// protected, so [`access_facts`] still does not call that file private.
///
/// Refuses a volume that does not enforce access lists. An error after
/// creation, when Windows did not keep the list, leaves the empty folder.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    let name = wide(&path)?;
    check_volume(&path)?;
    create_dir(&name, &Descriptor::private(&current_user()?, "OICI")?)?;
    confirm(open_for_access_query(&path)?.as_handle())
}

/// Create a private file, owned by the current user, and open it for reading
/// and writing. Fails if anything already has that name, a dangling symlink
/// included, and leaves that alone.
///
/// Refuses a volume that does not enforce access lists. An error after
/// creation, when Windows did not keep the list, leaves the empty file.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    let path = std::path::absolute(path)?;
    let name = wide(&path)?;
    check_volume(&path)?;
    let file =
        create_file(&name, &Descriptor::private(&current_user()?, "")?).map_err(|error| {
            // Windows calls an existing folder "access denied" here, where an
            // existing file is "already exists". Nothing was created either way.
            let denied = error.kind() == io::ErrorKind::PermissionDenied;
            if denied && std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_dir()) {
                return io::Error::new(io::ErrorKind::AlreadyExists, error);
            }
            error
        })?;
    confirm(file.as_handle())?;
    Ok(file)
}

/// Read who owns the open object and whether it is private. The handle needs
/// the right to read the access list: use [`open_for_access_query`], or any
/// handle opened for reading or writing.
pub fn access_facts(handle: BorrowedHandle<'_>) -> io::Result<AccessFacts> {
    Ok(facts(&read_descriptor(handle)?, &current_user()?))
}

/// Refuse to hand out an object that is not what was asked for. A server can
/// accept an access list and store another one.
pub(crate) fn confirm(handle: BorrowedHandle<'_>) -> io::Result<()> {
    let facts = access_facts(handle)?;
    if facts.private && facts.owner == Owner::CurrentUser {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("created, but Windows did not keep the private access list: {facts:?}"),
    ))
}

/// Refuse when the volume that will hold `path` cannot keep anything private.
fn check_volume(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("a private file or folder needs a folder above it"))?;
    // Unlike `open_for_query` this follows a link: the new object lands on the
    // volume the link leads to, not on the one that holds the link.
    let parent = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)?;
    require_access_lists(&volume_facts(parent.as_handle())?)
}

pub(crate) fn require_access_lists(volume: &VolumeFacts) -> io::Result<()> {
    if volume.enforces_access_lists {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "the volume uses {}, which does not enforce access lists, so nothing on it can be \
             private; use an NTFS volume",
            volume.filesystem.display()
        ),
    ))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// `path`, which must be absolute, as the NUL-terminated text Windows takes.
/// The `\\?\` form has no 260-character limit.
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(invalid("expected a path with a drive or a share"));
    };
    let (start, skip) = match prefix.kind() {
        Prefix::Disk(_) => (r"\\?\", 0),
        // `\\server\share` becomes `\\?\UNC\server\share`.
        Prefix::UNC(..) => (r"\\?\UNC\", 2),
        Prefix::Verbatim(_) | Prefix::VerbatimUNC(..) | Prefix::VerbatimDisk(_) => ("", 0),
        Prefix::DeviceNS(_) => return Err(invalid("a device is not a private file or folder")),
    };
    let mut name: Vec<u16> = start
        .encode_utf16()
        .chain(path.as_os_str().encode_wide().skip(skip))
        .collect();
    if name.contains(&0) {
        return Err(invalid("a path cannot contain a NUL"));
    }
    name.push(0);
    Ok(name)
}

/// A security descriptor in memory that Windows allocated.
pub(crate) struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    /// A protected list with full access for `user`, SYSTEM and
    /// Administrators, owned by `user`. The owner is named because Windows
    /// would otherwise take the process's default one, which can differ
    /// between an elevated and a normal run.
    pub(crate) fn private(user: &[u8], inheritance: &str) -> io::Result<Self> {
        let user = sid_text(user);
        Self::from_sddl(&format!(
            "O:{user}D:P(A;{inheritance};FA;;;{user})(A;{inheritance};FA;;;SY)\
             (A;{inheritance};FA;;;BA)"
        ))
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut raw: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `text` is live and ends in a NUL, and `raw` is a live,
        // writable pointer. The size passed as null is documented as optional.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &raw mut raw,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }

    /// Valid for as long as `self` is.
    pub(crate) fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }

    /// For one create call. The value points into `self`, and the new handle
    /// is not inherited by child processes.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: `from_sddl` is the only constructor. Its pointer came from a
        // call documented to be freed with LocalFree, and is freed only here.
        unsafe { LocalFree(self.0) };
    }
}

/// `name` must come from [`wide`].
fn create_dir(name: &[u16], descriptor: &Descriptor) -> io::Result<()> {
    debug_assert_eq!(name.last(), Some(&0));
    let attributes = descriptor.attributes();
    // SAFETY: `name` is live and ends in a NUL. `attributes` is live, has its
    // own size, and points to the descriptor that `descriptor` keeps alive.
    let ok = unsafe { CreateDirectoryW(name.as_ptr(), &raw const attributes) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `name` must come from [`wide`].
fn create_file(name: &[u16], descriptor: &Descriptor) -> io::Result<File> {
    debug_assert_eq!(name.last(), Some(&0));
    let attributes = descriptor.attributes();
    // SAFETY: `name` is live and ends in a NUL. `attributes` is live, has its
    // own size, and points to the descriptor that `descriptor` keeps alive. The
    // template handle is documented as optional.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &raw const attributes,
            CREATE_NEW,
            // Without OPEN_REPARSE_POINT a dangling symlink is followed and
            // its target created, instead of counting as an existing name.
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so this is an open handle that nothing else
    // owns, and it is closed with CloseHandle, as `File` does.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// The SID of the user this process runs as. It is the same for an elevated
/// and a normal process of one user.
pub(crate) fn current_user() -> io::Result<Vec<u8>> {
    let token = own_token()?;
    // A TOKEN_USER and the largest SID, 68 bytes, with room to spare. As u64
    // so that it is aligned for the pointer in TOKEN_USER.
    let mut buffer = [0u64; 16];
    let mut length = 0u32;
    // SAFETY: `token` is open for the call. `buffer` is live and writable, and
    // the size passed is its own. `length` is live and writable.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &raw mut length,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `buffer` starts with a TOKEN_USER, for
    // which it is large enough and aligned. Its SID pointer leads to a valid
    // SID in `buffer`, which stays alive and unchanged until the copy is made,
    // and GetLengthSid returns the number of bytes of a valid SID.
    let user = unsafe {
        let sid = buffer.as_ptr().cast::<TOKEN_USER>().read().User.Sid;
        slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize).to_vec()
    };
    Ok(user)
}

/// This process's own token, opened only to ask questions about it.
pub(crate) fn own_token() -> io::Result<OwnedHandle> {
    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess returns a constant that is always valid and
    // needs no closing, and `token` is a live, writable handle.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so this is an open handle that nothing else
    // owns, and it is closed with CloseHandle, as `OwnedHandle` does.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// `sid` in the `S-1-...` form. It must be a whole SID.
pub(crate) fn sid_text(sid: &[u8]) -> String {
    let authority = sid[2..8]
        .iter()
        .fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
    let mut text = format!("S-{}-{authority}", sid[0]);
    for part in sid[8..].as_chunks::<4>().0 {
        text.push_str(&format!("-{}", u32::from_le_bytes(*part)));
    }
    text
}

/// The owner and access list of an open object, as one self-relative security
/// descriptor. Zero bytes may follow it.
fn read_descriptor(handle: BorrowedHandle<'_>) -> io::Result<Vec<u8>> {
    // As u32 because a descriptor must be aligned to four bytes.
    let mut buffer = vec![0u32; 128];
    loop {
        let size = size_of_val(buffer.as_slice()) as u32;
        let mut needed = 0u32;
        // SAFETY: `BorrowedHandle` keeps the handle open for the call.
        // `buffer` is live and writable, and the size passed is its own.
        // `needed` is live and writable.
        let ok = unsafe {
            GetKernelObjectSecurity(
                handle.as_raw_handle(),
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                buffer.as_mut_ptr().cast(),
                size,
                &raw mut needed,
            )
        };
        if ok != 0 {
            return Ok(buffer.iter().flat_map(|word| word.to_ne_bytes()).collect());
        }
        let error = io::Error::last_os_error();
        // Only a buffer that is too small is worth another try.
        if needed <= size {
            return Err(error);
        }
        buffer.resize(needed.div_ceil(4) as usize, 0);
    }
}

// The layout below is that of SECURITY_DESCRIPTOR_RELATIVE, ACL, ACE_HEADER
// and SID. Reading past the end gives `None`, which counts as not private.

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let bytes = bytes.get(at..at + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn sid_at(bytes: &[u8], at: usize) -> Option<&[u8]> {
    let parts = usize::from(*bytes.get(at + 1)?);
    bytes.get(at..at + 8 + 4 * parts)
}

fn facts(descriptor: &[u8], user: &[u8]) -> AccessFacts {
    let owner = u32_at(descriptor, 4)
        .filter(|&at| at != 0)
        .and_then(|at| sid_at(descriptor, at as usize));
    let owner = match owner {
        Some(sid) if sid == user => Owner::CurrentUser,
        Some(ADMINISTRATORS) => Owner::Administrators,
        Some(SYSTEM) => Owner::System,
        _ => Owner::Other,
    };
    AccessFacts {
        owner,
        private: is_protected(descriptor) && grants_only_trusted(descriptor, user) == Some(true),
    }
}

fn is_protected(descriptor: &[u8]) -> bool {
    u16_at(descriptor, 2).is_some_and(|control| control & SE_DACL_PROTECTED != 0)
}

/// Where the access list starts, or `None` if there is none, which lets
/// everyone in.
fn list_at(descriptor: &[u8]) -> Option<usize> {
    let at = u32_at(descriptor, 16)?;
    (u16_at(descriptor, 2)? & SE_DACL_PRESENT != 0 && at != 0).then_some(at as usize)
}

/// Whether there is a list and every entry either denies or is for `user`,
/// SYSTEM or Administrators. An entry that only children inherit counts too.
fn grants_only_trusted(descriptor: &[u8], user: &[u8]) -> Option<bool> {
    let list = list_at(descriptor)?;
    let mut entry = list + 8;
    for _ in 0..u16_at(descriptor, list + 4)? {
        match u32::from(*descriptor.get(entry)?) {
            ACCESS_DENIED_ACE_TYPE => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                let sid = sid_at(descriptor, entry + 8)?;
                if sid != user && sid != SYSTEM && sid != ADMINISTRATORS {
                    return Some(false);
                }
            }
            _ => return Some(false),
        }
        entry += usize::from(u16_at(descriptor, entry + 2)?);
    }
    Some(true)
}

/// Fail closed on ACE forms we do not understand. Only read/execute rights
/// may be granted to other SIDs. This also refuses DELETE, WRITE_DAC,
/// WRITE_OWNER, generic write/all and any unknown mask bit. Denials cannot
/// grant access; we conservatively do not try to subtract them from grants.
fn grants_only_trusted_writes(descriptor: &[u8], user: &[u8]) -> Option<bool> {
    let list = list_at(descriptor)?;
    let size = usize::from(u16_at(descriptor, list + 2)?);
    let acl = descriptor.get(list..list.checked_add(size)?)?;
    let count = u16_at(acl, 4)?;
    let mut entry = 8usize;
    for _ in 0..count {
        let size = usize::from(u16_at(acl, entry + 2)?);
        if size < 8 {
            return None;
        }
        let ace = acl.get(entry..entry.checked_add(size)?)?;
        let sid = sid_at(ace, 8)?;
        if sid.first() != Some(&1) || sid.len() < 8 {
            return None;
        }
        match u32::from(*ace.first()?) {
            ACCESS_DENIED_ACE_TYPE => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                let mask = u32_at(ace, 4)?;
                if sid != user
                    && sid != SYSTEM
                    && sid != ADMINISTRATORS
                    && mask
                        & !(FILE_GENERIC_READ
                            | FILE_GENERIC_EXECUTE
                            | GENERIC_READ
                            | GENERIC_EXECUTE)
                        != 0
                {
                    return Some(false);
                }
            }
            _ => return Some(false),
        }
        entry += size;
    }
    Some(true)
}

// Hosted CI runs elevated with UAC off, where access checks prove little. No
// test here tries to open something and expects to be refused by its list:
// each reads the stored list and owner.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::open_for_query;
    use std::ffi::OsString;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::Command;
    use windows_sys::Win32::Security::GetSecurityDescriptorLength;

    const MINE: AccessFacts = AccessFacts {
        owner: Owner::CurrentUser,
        private: true,
    };

    fn facts_of(path: &Path) -> AccessFacts {
        access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap()
    }

    fn stored(path: &Path) -> Vec<u8> {
        read_descriptor(open_for_access_query(path).unwrap().as_handle()).unwrap()
    }

    fn bytes(descriptor: &Descriptor) -> Vec<u8> {
        // SAFETY: the descriptor is valid and self-relative, so it is one block
        // of the length Windows reports, alive as long as `descriptor`.
        unsafe {
            let length = GetSecurityDescriptorLength(descriptor.0) as usize;
            slice::from_raw_parts(descriptor.0.cast::<u8>(), length).to_vec()
        }
    }

    fn sddl(text: &str) -> Vec<u8> {
        bytes(&Descriptor::from_sddl(text).unwrap())
    }

    /// Who each entry of the access list is for, in order.
    fn granted(descriptor: &[u8]) -> Vec<&[u8]> {
        let list = list_at(descriptor).unwrap();
        let mut entry = list + 8;
        (0..u16_at(descriptor, list + 4).unwrap())
            .map(|_| {
                let sid = sid_at(descriptor, entry + 8).unwrap();
                entry += usize::from(u16_at(descriptor, entry + 2).unwrap());
                sid
            })
            .collect()
    }

    fn is_private(descriptor: &[u8]) -> bool {
        facts(descriptor, &current_user().unwrap()).private
    }

    /// A folder whose list gives everyone full access to all that is created
    /// in it with defaults.
    fn loose_folder(root: &Path) -> PathBuf {
        let path = root.join("loose");
        let descriptor = Descriptor::from_sddl("D:P(A;OICI;FA;;;WD)").unwrap();
        create_dir(&wide(&path).unwrap(), &descriptor).unwrap();
        path
    }

    /// Fails if the list is left out or not protected: the new objects would
    /// then have the grant to everyone that the plain file and folder get. It
    /// fails too if those two do not get it, so the parent is known to be loose.
    #[test]
    fn a_folder_that_grants_everyone_does_not_loosen_private_children() {
        let dir = tempfile::tempdir().unwrap();
        let loose = loose_folder(dir.path());
        let user = current_user().unwrap();
        fs::write(loose.join("plain"), "x").unwrap();
        fs::create_dir(loose.join("plain-dir")).unwrap();
        for plain in ["plain", "plain-dir"] {
            let descriptor = stored(&loose.join(plain));
            assert_eq!(grants_only_trusted(&descriptor, &user), Some(false));
            assert!(!is_private(&descriptor));
        }

        let file = create_private_file(&loose.join("file")).unwrap();
        create_private_dir(&loose.join("dir")).unwrap();
        assert_eq!(access_facts(file.as_handle()).unwrap(), MINE);
        assert_eq!(facts_of(&loose.join("file")), MINE);
        assert_eq!(facts_of(&loose.join("dir")), MINE);
    }

    /// Fails if a private folder hands nothing down or hands down a grant to
    /// someone else. A process's default list does not name all three of the
    /// user, SYSTEM and Administrators, so finding exactly those shows where the
    /// list came from. The entries' own flags do not: Windows leaves these
    /// without the mark for inherited ones. Fails too if a list that is not
    /// protected is called private.
    #[test]
    fn a_plain_file_in_a_private_folder_inherits_only_the_trusted_grants() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        create_private_dir(&private).unwrap();
        fs::write(private.join("plain"), "x").unwrap();
        fs::create_dir(private.join("sub")).unwrap();
        fs::write(private.join("sub/plain"), "x").unwrap();
        let user = current_user().unwrap();
        for plain in ["plain", "sub", "sub/plain"] {
            let descriptor = stored(&private.join(plain));
            assert_eq!(grants_only_trusted(&descriptor, &user), Some(true));
            assert_eq!(
                granted(&descriptor),
                [user.as_slice(), SYSTEM, ADMINISTRATORS],
                "{plain}: not handed down"
            );
            assert!(!is_private(&descriptor));
        }
    }

    /// Fails if the owner is left to the process's default. Reading it from a
    /// created file alone would not show that where the default owner is the
    /// user anyway, so this also looks at the descriptor that is passed.
    #[test]
    fn the_owner_is_named_and_is_the_current_user() {
        let user = current_user().unwrap();
        for inheritance in ["", "OICI"] {
            let descriptor = bytes(&Descriptor::private(&user, inheritance).unwrap());
            assert_eq!(facts(&descriptor, &user), MINE);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        create_private_file(&path).unwrap();
        assert_eq!(facts_of(&path).owner, Owner::CurrentUser);
    }

    /// Fails if `current_user` returns another SID of the token, for example a
    /// group, or if the text form is wrong. `whoami` is the second opinion.
    #[test]
    fn the_current_user_is_the_one_whoami_reports() {
        let output = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        assert!(output.status.success(), "whoami failed: {output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        let user = sid_text(&current_user().unwrap());
        assert!(
            text.contains(&format!("\"{user}\"")),
            "{user} not in {text}"
        );
    }

    /// Fails if an existing file is opened, emptied or given a new list, or if
    /// an existing folder is accepted.
    #[test]
    fn an_existing_name_is_refused_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        let folder = dir.path().join("folder");
        fs::write(&file, "keep").unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("child"), "keep").unwrap();
        let before = [stored(&file), stored(&folder)];
        for path in [&file, &folder] {
            let error = create_private_file(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
            let error = create_private_dir(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        }
        assert_eq!(fs::read(&file).unwrap(), b"keep");
        assert_eq!(fs::read(folder.join("child")).unwrap(), b"keep");
        assert_eq!([stored(&file), stored(&folder)], before);
    }

    /// Fails if a dangling symlink is followed, which would create its target.
    /// Making the symlink needs an administrator or Developer Mode; without
    /// either this test fails, it does not pass.
    #[test]
    fn a_dangling_symlink_counts_as_existing() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let target = dir.path().join("target");
        std::os::windows::fs::symlink_file(&target, &link).unwrap();
        let error = create_private_file(&link).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        assert!(!target.exists());
    }

    /// Fails if the folder above is created on the way, or the error is lost.
    #[test]
    fn a_missing_folder_above_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/name");
        let error = create_private_file(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        let error = create_private_dir(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(!dir.path().join("missing").exists());
    }

    /// Fails if a file with no access list, open to everyone, is taken for one
    /// whose list grants nobody anything. The folder hands nothing down, so
    /// the file cannot get a list from there; the first check proves it has
    /// none.
    #[test]
    fn a_file_without_a_list_is_public() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        let user = current_user().unwrap();
        create_dir(
            &wide(&folder).unwrap(),
            &Descriptor::private(&user, "").unwrap(),
        )
        .unwrap();
        let path = folder.join("file");
        let no_list = Descriptor::from_sddl("D:NO_ACCESS_CONTROL").unwrap();
        create_file(&wide(&path).unwrap(), &no_list).unwrap();
        assert_eq!(list_at(&stored(&path)), None);
        assert!(!facts_of(&path).private);
    }

    /// Fails if a missing list passes because the descriptor says protected,
    /// or if the flag that says there is a list is ignored. The unchanged
    /// descriptor is private, so only the change can be the reason.
    #[test]
    fn a_protected_descriptor_without_a_list_is_public() {
        let whole = sddl("D:P(A;;FA;;;SY)");
        assert!(is_private(&whole));
        let mut no_offset = whole.clone();
        no_offset[16..20].fill(0);
        assert!(!is_private(&no_offset));
        let mut no_flag = whole;
        no_flag[2] &= !(SE_DACL_PRESENT as u8);
        assert!(!is_private(&no_flag));
    }

    /// Each line fails if its rule is dropped: protected, every entry looked
    /// at, inherit-only entries counted, denials allowed, an empty list
    /// private.
    #[test]
    fn the_list_decides_whether_an_object_is_private() {
        let user = sid_text(&current_user().unwrap());
        for (text, private) in [
            (format!("D:P(A;;FA;;;{user})(A;;FA;;;SY)(A;;FA;;;BA)"), true),
            (format!("D:(A;;FA;;;{user})(A;;FA;;;SY)(A;;FA;;;BA)"), false),
            (format!("D:P(A;;FA;;;{user})(A;;FR;;;WD)"), false),
            (format!("D:P(A;;FA;;;{user})(A;;FR;;;BU)"), false),
            (format!("D:P(A;;FA;;;{user})(A;OICIIO;FR;;;WD)"), false),
            (format!("D:P(D;;FW;;;WD)(A;;FA;;;{user})"), true),
            ("D:P".to_owned(), true),
            ("O:SY".to_owned(), false),
        ] {
            assert_eq!(is_private(&sddl(&text)), private, "{text}");
        }
    }

    /// Fails if an entry of an unknown type is skipped, or if a list that ends
    /// early is trusted. The entry is for SYSTEM, so only its type or its
    /// length can be the reason.
    #[test]
    fn an_unknown_or_cut_off_entry_is_not_private() {
        let mut descriptor = sddl("D:P(A;;FA;;;SY)");
        let entry = list_at(&descriptor).unwrap() + 8;
        assert!(is_private(&descriptor));
        // The last byte of the entry's SID is missing.
        assert!(!is_private(&descriptor[..entry + 8 + SYSTEM.len() - 1]));
        for kind in 2..=u8::MAX {
            descriptor[entry] = kind;
            assert!(!is_private(&descriptor), "type {kind}");
        }
    }

    /// Fails if an owner that is not the user is reported as the user. Works
    /// on descriptors, because only some processes may give a file away.
    #[test]
    fn other_owners_are_not_the_current_user() {
        let user = current_user().unwrap();
        for (text, owner) in [
            ("O:BAD:P", Owner::Administrators),
            ("O:SYD:P", Owner::System),
            ("O:WDD:P", Owner::Other),
            ("D:P", Owner::Other),
        ] {
            assert_eq!(facts(&sddl(text), &user).owner, owner, "{text}");
        }
    }

    /// Fails if a volume without access lists is accepted, or if the message
    /// does not name its filesystem. The facts are made up, because CI has no
    /// such volume, so this does not show that the create functions ask.
    #[test]
    fn a_volume_that_does_not_enforce_access_lists_is_refused() {
        for name in ["FAT32", "exFAT"] {
            let error = require_access_lists(&VolumeFacts {
                filesystem: OsString::from(name),
                enforces_access_lists: false,
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains(name), "{error}");
        }
        require_access_lists(&VolumeFacts {
            filesystem: OsString::from("NTFS"),
            enforces_access_lists: true,
        })
        .unwrap();
    }

    /// Fails if a device is opened as if it were a new file, or if the path is
    /// cut at the NUL, which would create `a`.
    #[test]
    fn a_device_and_a_path_with_a_nul_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for path in [Path::new(r"\\.\NUL"), &dir.path().join("a\0b")] {
            let error = create_private_file(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            let error = create_private_dir(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Fails if the path goes to Windows without the `\\?\` form, which stops
    /// at 260 characters, or if the returned handle cannot write.
    #[test]
    fn a_long_path_works() {
        let dir = tempfile::tempdir().unwrap();
        let mut path = dir.path().to_owned();
        while path.as_os_str().len() < 300 {
            path.push("a-folder-name-of-some-length");
            create_private_dir(&path).unwrap();
        }
        path.push("file");
        let mut file = create_private_file(&path).unwrap();
        file.write_all(b"x").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"x");
    }

    /// Fails if the result of the query is ignored: the zeroed buffer would
    /// then pass as an answer. A handle from `open_for_query` may not read the
    /// list.
    #[test]
    fn a_handle_without_the_right_to_read_the_list_gives_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open_for_query(dir.path()).unwrap();
        let error = access_facts(handle.as_handle()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }

    /// Fails if public reading is treated as writing, an unprotected list is
    /// refused, or any modifying right can be granted to another principal.
    /// Descriptor inspection works even on elevated CI, unlike access probes.
    #[test]
    fn owned_reads_allow_public_reading_but_only_trusted_writing() {
        let user = sid_text(&current_user().unwrap());
        for (text, accepted) in [
            (format!("O:{user}D:(A;;FA;;;{user})(A;;FRFX;;;WD)"), true),
            (format!("O:{user}D:(A;;FA;;;{user})(A;;GRGX;;;WD)"), true),
            (format!("O:{user}D:P(A;;FA;;;SY)(A;;FA;;;BA)"), true),
            (format!("O:{user}D:P"), true),
            (format!("O:{user}D:NO_ACCESS_CONTROL"), false),
            (format!("O:{user}"), false),
        ] {
            assert_eq!(
                grants_only_trusted_writes(&sddl(&text), &current_user().unwrap()) == Some(true),
                accepted,
                "{text}"
            );
        }
        for right in [
            "FW", "FA", "GW", "GA", "SD", "WD", "WO", "0x2", "0x4", "0x10", "0x100",
        ] {
            let descriptor = sddl(&format!("O:{user}D:P(A;;FA;;;{user})(A;;{right};;;WD)"));
            assert_eq!(
                grants_only_trusted_writes(&descriptor, &current_user().unwrap()),
                Some(false),
                "{right}"
            );
        }
    }

    /// Fails if an unknown ACE is skipped, a zero length loops forever, or a
    /// truncated SID can borrow bytes from outside its own ACE or ACL.
    #[test]
    fn owned_reads_refuse_unknown_and_malformed_lists() {
        let user = current_user().unwrap();
        let whole = sddl("D:P(A;;FA;;;SY)");
        let entry = list_at(&whole).unwrap() + 8;
        assert_eq!(grants_only_trusted_writes(&whole, &user), Some(true));
        for kind in 2..=u8::MAX {
            let mut unknown = whole.clone();
            unknown[entry] = kind;
            assert_ne!(grants_only_trusted_writes(&unknown, &user), Some(true));
        }
        for size in [0u16, 4, 8, 12] {
            let mut short = whole.clone();
            short[entry + 2..entry + 4].copy_from_slice(&size.to_le_bytes());
            assert_ne!(grants_only_trusted_writes(&short, &user), Some(true));
        }
        assert_ne!(
            grants_only_trusted_writes(&whole[..entry + 10], &user),
            Some(true)
        );
    }
}
