//! A new private file and the one step that gives it its real name.
//!
//! Everything happens below a held [`Directory`], so replacing that folder's
//! own name with a junction redirects nothing. There is one kind of rename for
//! such a file and no weaker fallback: a file system without it gets
//! `Unsupported`. Renaming a folder is something else, see [`rename_folder`].

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};

use windows_sys::Wdk::Storage::FileSystem::{
    FileRenameInformation, FileRenameInformationEx, NtSetInformationFile, FILE_INFORMATION_CLASS,
    FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS,
    FILE_RENAME_REPLACE_IF_EXISTS,
};
use windows_sys::Win32::Foundation::{
    RtlNtStatusToDosError, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, ReOpenFile, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::file::{file_identity, volume_facts};
use crate::lock::remove_file_posix;
use crate::open::{component_units, SHARE_ALL};
use crate::private::{confirm, current_user, require_access_lists, Descriptor};
use crate::{Directory, EntryName};

/// Create a private file called `name` in `folder`, and return it open for
/// reading and writing, with a second handle that can rename or remove it.
///
/// The owner and the access list are those of [`crate::create_private_file`],
/// set at creation and read back. Any existing entry, a link included, is
/// `AlreadyExists` and stays as it is. A volume that does not enforce access
/// lists is refused. A failure leaves no file behind.
pub fn create_unpublished_file(folder: &Directory, name: &OsStr) -> io::Result<(File, NameHandle)> {
    require_access_lists(&volume_facts(folder.as_handle())?)?;
    let file = folder.create_file(name, SHARE_ALL, &Descriptor::private(&current_user()?, "")?)?;
    let reopened = confirm(file.as_handle()).and_then(|()| reopen_for_name(&file));
    match reopened {
        Ok(handle) => Ok((file, NameHandle(handle))),
        Err(error) => {
            // The first error is the one to report.
            let _ = remove(&file.into());
            Err(error)
        }
    }
}

/// A second handle to the same open file, found without its name.
///
/// It is opened write-through, which "also causes NTFS to flush any metadata
/// changes, such as [...] a rename operation, that result from processing the
/// request": see "Caching Behavior" in Microsoft's
/// [CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew).
/// The handle for the contents is not, or every small write would wait for the
/// disk.
///
/// Microsoft: [ReOpenFile](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-reopenfile).
fn reopen_for_name(file: &File) -> io::Result<OwnedHandle> {
    // SAFETY: `file` keeps its handle open for the call, which takes no pointer.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so this is a new open handle that nothing
    // else owns, and it is closed with CloseHandle, as `OwnedHandle` does.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// The right to rename or remove one file, whatever its name is by now. Made
/// only by [`create_unpublished_file`], so the handle is synchronous, may
/// delete, and writes a rename through.
#[derive(Debug)]
pub struct NameHandle(OwnedHandle);

impl NameHandle {
    /// Give the file the name `name` in `folder`, in one step: whoever opens
    /// the name gets either the entry that was there or this file, whole.
    ///
    /// Without `replace`, any existing entry is an error and stays. With it, a
    /// file or a link to a file that has the name is replaced, also a read-only
    /// one, and also while others have it open and share deletion. They keep
    /// the old file. A link is replaced itself, never followed. The new file
    /// keeps its own access list.
    ///
    /// This does **not** promise to refuse an empty folder or a junction under
    /// that name: ask [`Directory::entry_is_folder`] first.
    ///
    /// `Unsupported` names a file system that has no such rename. An error can
    /// in principle come after the rename, for example when the disk fails to
    /// write it through: [`Self::has_name`] tells.
    ///
    /// Microsoft: [FILE_RENAME_INFORMATION](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information).
    pub fn rename(&self, folder: &Directory, name: &OsStr, replace: bool) -> io::Result<()> {
        let mut flags = FILE_RENAME_POSIX_SEMANTICS;
        if replace {
            flags |= FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE;
        }
        let units = component_units(name)?;
        let Err(code) = set_name(
            self.0.as_handle(),
            folder,
            &units,
            FileRenameInformationEx,
            flags,
        ) else {
            return Ok(());
        };
        Err(rename_error(code, || {
            volume_facts(folder.as_handle()).map_or_else(
                |_| "unknown".to_owned(),
                |volume| volume.filesystem.to_string_lossy().into_owned(),
            )
        }))
    }

    /// Whether this very file is what has the name `name` in `folder`.
    pub fn has_name(&self, folder: &Directory, name: &OsStr) -> io::Result<bool> {
        match folder.open_entry_for_query(&EntryName::new(name)?) {
            // Both handles are open, so equal ids mean the same file.
            Ok(entry) => {
                Ok(file_identity(entry.as_handle())? == file_identity(self.0.as_handle())?)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Remove the file, under whatever name it has by now. Its name is gone at the latest when this handle and
    /// all others to the file are closed.
    pub fn discard(&self) -> io::Result<()> {
        remove(&self.0)
    }
}

/// Give the real folder `folder`, which is in `above`, the name `name` there.
/// `folder` must have been opened for [`crate::DirectoryUse::Remove`]. Any
/// existing entry of that name is `AlreadyExists` and stays.
///
/// This is the plain rename and not the POSIX one, because of what its page
/// says: "A directory cannot be renamed if it or any of its subdirectories
/// contains a file that has open handles". Windows answers "access denied"
/// then, and also if this user may not create a folder in `above`.
///
/// Microsoft: [FILE_RENAME_INFORMATION](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information).
pub fn rename_folder(folder: &Directory, above: &Directory, name: &OsStr) -> io::Result<()> {
    let units = component_units(name)?;
    // No flags is `ReplaceIfExists` false, which shares their place.
    set_name(folder.as_handle(), above, &units, FileRenameInformation, 0)
        .map_err(|code| io::Error::from_raw_os_error(code as i32))
}

/// The one native rename, of a synchronous handle that may delete. `class` is
/// one of the two that take a FILE_RENAME_INFORMATION. The error is a Windows
/// error code.
fn set_name(
    handle: BorrowedHandle<'_>,
    folder: &Directory,
    units: &[u16],
    class: FILE_INFORMATION_CLASS,
    flags: u32,
) -> Result<(), u32> {
    let name_bytes = size_of_val(units);
    // The page asks for the whole structure plus the name, although the
    // structure already has room for the first unit.
    let size = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
    // As u64 so that it is aligned for the handle in the structure.
    let mut buffer = vec![0u64; size.div_ceil(size_of::<u64>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: `buffer` is zeroed, live, aligned, and large enough for the
    // structure with the whole name after it, so every field and all of
    // `units` land inside it. `info` points to the start of that buffer
    // and nothing else uses it meanwhile.
    unsafe {
        (&raw mut (*info).Anonymous.Flags).write(flags);
        (&raw mut (*info).RootDirectory).write(folder.as_handle().as_raw_handle());
        (&raw mut (*info).FileNameLength).write(name_bytes as u32);
        (&raw mut (*info).FileName)
            .cast::<u16>()
            .copy_from_nonoverlapping(units.as_ptr(), units.len());
    }
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: both handles stay open through `handle` and `folder`. `buffer`
    // is live and holds `size` bytes of the structure that both information
    // classes take. `handle` is synchronous, as every handle that this crate
    // passes here, so Windows keeps neither pointer after return.
    let status = unsafe {
        NtSetInformationFile(
            handle.as_raw_handle(),
            &raw mut status_block,
            buffer.as_ptr().cast(),
            size as u32,
            class,
        )
    };
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: this pure conversion takes any NTSTATUS value.
    Err(unsafe { RtlNtStatusToDosError(status) })
}

/// These codes are what Windows gives for a request that a file system or an
/// older version does not know. The request itself is always well formed.
fn rename_error(code: u32, filesystem: impl FnOnce() -> String) -> io::Error {
    let error = io::Error::from_raw_os_error(code as i32);
    if !matches!(
        code,
        ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED
    ) {
        return error;
    }
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "the file system {} cannot rename a file in one step (POSIX rename): {error}",
            filesystem()
        ),
    )
}

/// Remove a file that nobody was promised. Unlike a queue ticket it may use
/// ordinary deletion where POSIX deletion is missing: its name is not reused,
/// so it does not matter that the name stays until the last handle closes.
fn remove(handle: &OwnedHandle) -> io::Result<()> {
    match remove_file_posix(handle.try_clone()?) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => remove_on_close(handle),
        result => result,
    }
}

/// Microsoft: [FILE_DISPOSITION_INFO](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_disposition_info).
fn remove_on_close(handle: &OwnedHandle) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: `handle` stays open for the call. `info` is live and has the
    // exact type and size of this information class.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Hosted CI runs elevated, so no test here expects an access list to refuse
// something: the private ones read the stored list and owner.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access_facts, open_for_access_query, AccessFacts, Owner};
    use std::fs;
    use std::io::{Read, Write};
    use std::path::{Component, Path, Prefix};
    use std::process::Command;

    /// Hold the folder at `path`. The policy of refusing links on the way
    /// belongs to mv-core.
    fn hold(path: &Path) -> Directory {
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            panic!("no drive in {path:?}");
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            panic!("no plain drive in {path:?}");
        };
        let mut folder = Directory::open_volume_root(drive).unwrap();
        for part in parts {
            if let Component::Normal(name) = part {
                folder = folder.open_directory(name).unwrap();
            }
        }
        folder
    }

    fn unpublished(folder: &Directory, contents: &[u8]) -> NameHandle {
        let (mut file, handle) = create_unpublished_file(folder, OsStr::new(".tmp-test")).unwrap();
        file.write_all(contents).unwrap();
        file.sync_all().unwrap();
        handle
    }

    fn names(path: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn junction(root: &Path, name: &str, target: &str) {
        // Relative names, so the temporary path never needs cmd quoting.
        let output = Command::new("cmd")
            .args(["/c", "mklink", "/J", name, target])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink failed: {output:?}");
    }

    /// Fails if the rename is not a POSIX one, which Windows refuses while the
    /// target is open, or if the old reader or the new name get the wrong file.
    #[test]
    fn replacing_keeps_an_old_reader_and_gives_new_ones_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target");
        fs::write(&path, "old").unwrap();
        let mut reader = File::open(&path).unwrap();
        let folder = hold(dir.path());
        unpublished(&folder, b"new")
            .rename(&folder, OsStr::new("target"), true)
            .unwrap();
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(names(dir.path()), ["target"]);
    }

    /// Fails if the replace flag is always set, or if the refused rename moved
    /// or lost either file.
    #[test]
    fn without_replace_an_existing_file_stays() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target"), "old").unwrap();
        let folder = hold(dir.path());
        let handle = unpublished(&folder, b"new");
        let error = handle
            .rename(&folder, OsStr::new("target"), false)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(fs::read(dir.path().join("target")).unwrap(), b"old");
        assert_eq!(fs::read(dir.path().join(".tmp-test")).unwrap(), b"new");
        // Fails if the answer is about some file instead of this one.
        assert!(!handle.has_name(&folder, OsStr::new("target")).unwrap());
        assert!(!handle.has_name(&folder, OsStr::new("absent")).unwrap());
        handle.rename(&folder, OsStr::new("absent"), false).unwrap();
        assert!(handle.has_name(&folder, OsStr::new("absent")).unwrap());
        assert!(!handle.has_name(&folder, OsStr::new(".tmp-test")).unwrap());
        assert_eq!(fs::read(dir.path().join("absent")).unwrap(), b"new");
        assert_eq!(names(dir.path()), ["absent", "target"]);
    }

    /// Fails if the file or its new name are looked up by path: the folder is
    /// swapped for a junction after it was opened, and both must still land in
    /// the folder that is held. The marker shows that the junction works.
    #[test]
    fn a_folder_swapped_for_a_junction_redirects_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("folder")).unwrap();
        fs::create_dir(root.join("outside")).unwrap();
        fs::write(root.join("outside/target"), "marker").unwrap();
        let folder = hold(&root.join("folder"));
        fs::rename(root.join("folder"), root.join("moved")).unwrap();
        junction(root, "folder", "outside");
        assert_eq!(fs::read(root.join("folder/target")).unwrap(), b"marker");

        unpublished(&folder, b"new")
            .rename(&folder, OsStr::new("target"), true)
            .unwrap();
        assert_eq!(fs::read(root.join("moved/target")).unwrap(), b"new");
        assert_eq!(names(&root.join("moved")), ["target"]);
        assert_eq!(fs::read(root.join("outside/target")).unwrap(), b"marker");
        assert_eq!(names(&root.join("outside")), ["target"]);
    }

    /// Shows what Windows itself does with a folder under the name, which no
    /// Microsoft page says for POSIX semantics. Run it with `--nocapture` to
    /// see the answers. It passes for either answer to an empty folder and a
    /// junction, because mv-core refuses those with a check of its own. It fails
    /// if a folder with something in it is replaced, if the rename reaches
    /// through a junction, or if an error loses either side.
    #[test]
    fn what_the_rename_itself_does_with_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("outside")).unwrap();
        fs::write(root.join("outside/marker"), "marker").unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::create_dir(root.join("full")).unwrap();
        fs::write(root.join("full/child"), "child").unwrap();
        junction(root, "junction", "outside");
        let folder = hold(root);
        for name in ["empty", "junction", "full"] {
            assert_eq!(
                folder.entry_is_folder(OsStr::new(name)).unwrap(),
                Some(true),
                "{name}"
            );
            let handle = unpublished(&folder, b"new");
            let result = handle.rename(&folder, OsStr::new(name), true);
            println!("POSIX rename of a file over a folder ({name}): {result:?}");
            let is_file = fs::symlink_metadata(root.join(name)).unwrap().is_file();
            assert_eq!(result.is_ok(), is_file, "{name}");
            if result.is_ok() {
                assert_eq!(fs::read(root.join(name)).unwrap(), b"new");
            } else {
                handle.discard().unwrap();
            }
            drop(handle);
            assert!(!root.join(".tmp-test").exists(), "{name}");
        }
        assert_eq!(fs::read(root.join("full/child")).unwrap(), b"child");
        assert_eq!(fs::read(root.join("outside/marker")).unwrap(), b"marker");
        assert_eq!(names(&root.join("outside")), ["marker"]);
    }

    /// Fails if the new file takes over the grant to everyone that its folder
    /// hands down, before or after the rename. The plain file must have it, so
    /// this fails too if the folder is not loose.
    #[test]
    fn the_file_is_private_before_and_after_the_rename_in_a_loose_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("loose")).unwrap();
        // S-1-1-0 is Everyone, whose name depends on the system's language.
        let output = Command::new("icacls")
            .args(["loose", "/grant", "*S-1-1-0:(OI)(CI)F"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls failed: {output:?}");
        let loose = dir.path().join("loose");
        let facts =
            |path: &Path| access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap();
        let mine = AccessFacts {
            owner: Owner::CurrentUser,
            private: true,
        };
        fs::write(loose.join("target"), "old").unwrap();
        assert!(!facts(&loose.join("target")).private);

        let folder = hold(&loose);
        let handle = unpublished(&folder, b"new");
        assert_eq!(facts(&loose.join(".tmp-test")), mine);
        handle.rename(&folder, OsStr::new("target"), true).unwrap();
        assert_eq!(facts(&loose.join("target")), mine);
    }

    /// Fails if an existing entry is opened or emptied, or if a dangling
    /// symlink is followed, which would create its target. Making the symlink
    /// needs an administrator or Developer Mode; without either this fails.
    #[test]
    fn creating_refuses_an_existing_name_and_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file"), "keep").unwrap();
        std::os::windows::fs::symlink_file(dir.path().join("nowhere"), dir.path().join("link"))
            .unwrap();
        let folder = hold(dir.path());
        for name in ["file", "link"] {
            assert!(
                create_unpublished_file(&folder, OsStr::new(name)).is_err(),
                "{name}"
            );
        }
        let error = create_unpublished_file(&folder, OsStr::new("file")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"keep");
        assert_eq!(names(dir.path()), ["file", "link"]);
    }

    /// Fails if either way of removing leaves the name behind once the
    /// handles are closed. The second is the one for a file system without
    /// POSIX deletion, which CI does not have.
    #[test]
    fn discarding_removes_the_file_with_and_without_posix_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let folder = hold(dir.path());
        let handle = unpublished(&folder, b"x");
        handle.discard().unwrap();
        drop(handle);
        assert!(names(dir.path()).is_empty());
        let handle = unpublished(&folder, b"x");
        remove_on_close(&handle.0).unwrap();
        drop(handle);
        assert!(names(dir.path()).is_empty());
    }

    /// Fails if a target name reaches Windows unchecked: it could lead out of
    /// the folder, into a stream, or to a device.
    #[test]
    fn a_name_that_is_not_plain_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let folder = hold(dir.path());
        let handle = unpublished(&folder, b"x");
        for name in ["", "..", r"sub\a", "sub/a", r"\a", "a:b", ":b", "NUL", "a."] {
            let error = handle.rename(&folder, OsStr::new(name), true).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name:?}");
            assert!(crate::check_name(OsStr::new(name)).is_err(), "{name:?}");
        }
        assert_eq!(names(dir.path()), [".tmp-test", "sub"]);
        assert!(names(&dir.path().join("sub")).is_empty());
    }

    /// Fails if a file system without this rename is not named, or if another
    /// error is taken for that. The codes are made up, because CI has no such
    /// volume, so this does not show which code a real one gives.
    #[test]
    fn an_unknown_request_is_unsupported_and_names_the_file_system() {
        for code in [
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_SUPPORTED,
        ] {
            let error = rename_error(code, || "SomeFS".to_owned());
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{code}");
            assert!(error.to_string().contains("SomeFS"), "{error}");
        }
        for code in [5, 32, 183] {
            let error = rename_error(code, || panic!("asked for the file system"));
            assert_eq!(error.raw_os_error(), Some(code as i32));
        }
    }
}
