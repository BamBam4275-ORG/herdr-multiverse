//! The names in a folder, read through its open handle.
//!
//! What Windows writes is taken apart as plain bytes, so that part and its
//! tests need no `unsafe` and run on every host.

use std::io;

/// The names in one buffer of `FILE_NAMES_INFORMATION` entries, without the
/// folder's entries for itself and the one above. An entry that does not lie
/// inside the buffer is an error, never a shorter list.
///
/// Microsoft: [FILE_NAMES_INFORMATION](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_names_information).
fn names_in(buffer: &[u8]) -> io::Result<Vec<Vec<u16>>> {
    /// `NextEntryOffset`, `FileIndex` and `FileNameLength`; the name follows.
    const HEADER: usize = 12;
    let broken = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows returned a folder listing that cannot be read",
        )
    };
    let number = |at: usize| -> io::Result<usize> {
        let bytes = buffer.get(at..).and_then(|rest| rest.first_chunk::<4>());
        let value = u32::from_le_bytes(*bytes.ok_or_else(broken)?);
        usize::try_from(value).map_err(|_| broken())
    };
    let mut names = Vec::new();
    let mut at = 0;
    loop {
        let next = number(at)?;
        let length = number(at + 8)?;
        let start = at + HEADER;
        let end = start.checked_add(length).ok_or_else(broken)?;
        let name = buffer.get(start..end).ok_or_else(broken)?;
        let (units, rest) = name.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(broken());
        }
        let name: Vec<u16> = units.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
        if name != [u16::from(b'.')] && name != [u16::from(b'.'); 2] {
            names.push(name);
        }
        if next == 0 {
            return Ok(names);
        }
        // Forward only, so a wrong offset cannot make this loop forever.
        if next < end - at {
            return Err(broken());
        }
        at = at.checked_add(next).ok_or_else(broken)?;
    }
}

#[cfg(windows)]
mod handles {
    use super::names_in;
    use std::io;
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use std::ptr::{null, null_mut};

    use windows_sys::Wdk::Storage::FileSystem::{FileNamesInformation, NtQueryDirectoryFile};
    use windows_sys::Win32::Foundation::{RtlNtStatusToDosError, STATUS_NO_MORE_FILES};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    use crate::{Directory, EntryName};

    /// Room for hundreds of names per call. One name has at most 255 units.
    const BUFFER_BYTES: usize = 64 * 1024;

    impl Directory {
        /// The names of everything in this folder, read through this handle and
        /// never by path. The folder must have been opened with
        /// [`crate::DirectoryUse::List`] or [`crate::DirectoryUse::Remove`].
        ///
        /// All names are collected before this returns, because Microsoft says
        /// that a change during a listing "may or may not be seen": deleting
        /// while listing could miss an entry. For the same reason an entry that
        /// others add meanwhile can be absent here.
        ///
        /// Microsoft: [NtQueryDirectoryFile](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntquerydirectoryfile).
        pub fn names(&self) -> io::Result<Vec<EntryName>> {
            // As u64, so that it is aligned for the entries.
            let mut buffer = vec![0u64; BUFFER_BYTES / size_of::<u64>()];
            let mut names = Vec::new();
            let mut restart = true;
            loop {
                let mut status_block = IO_STATUS_BLOCK::default();
                // SAFETY: `self` keeps the handle open. `buffer` and
                // `status_block` are live and writable, and the size passed is
                // `buffer`'s own. Every `Directory` is opened for synchronous
                // IO, so Windows keeps neither pointer after return. The event,
                // the routine, its context and the pattern are documented as
                // optional.
                let status = unsafe {
                    NtQueryDirectoryFile(
                        self.as_handle().as_raw_handle(),
                        null_mut(),
                        None,
                        null(),
                        &raw mut status_block,
                        buffer.as_mut_ptr().cast(),
                        BUFFER_BYTES as u32,
                        FileNamesInformation,
                        false,
                        null(),
                        restart,
                    )
                };
                restart = false;
                if status == STATUS_NO_MORE_FILES {
                    return Ok(names);
                }
                // A name that did not fit is a warning, which is negative too.
                if status < 0 {
                    // SAFETY: this pure conversion takes any NTSTATUS value.
                    let code = unsafe { RtlNtStatusToDosError(status) };
                    return Err(io::Error::from_raw_os_error(code as i32));
                }
                let bytes: Vec<u8> = buffer
                    .iter()
                    .flat_map(|word| word.to_ne_bytes())
                    .take(status_block.Information)
                    .collect();
                // Zero bytes means that the next name does not fit. That is an
                // error in `names_in`: the list would not be complete.
                for name in names_in(&bytes)? {
                    names.push(EntryName::listed(name)?);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(next: u32, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut bytes = next.to_le_bytes().to_vec();
        bytes.extend([0; 4]);
        bytes.extend((name.len() as u32).to_le_bytes());
        bytes.extend(name);
        bytes
    }

    fn padded(name: &str, size: usize) -> Vec<u8> {
        let mut bytes = entry(size as u32, name);
        assert!(bytes.len() <= size);
        bytes.resize(size, 0xff);
        bytes
    }

    /// Fails if an entry is lost, if the padding between two entries gets into
    /// a name, or if anything but the two dot entries is left out.
    #[test]
    fn reads_every_name_but_the_dot_entries() {
        let mut buffer = padded(".", 16);
        buffer.extend(padded("..", 16));
        buffer.extend(padded("résumé 文", 40));
        buffer.extend(padded("...", 24));
        buffer.extend(entry(0, "last."));
        let names: Vec<String> = names_in(&buffer)
            .unwrap()
            .iter()
            .map(|name| String::from_utf16(name).unwrap())
            .collect();
        assert_eq!(names, ["résumé 文", "...", "last."]);
    }

    /// Fails if a listing that is cut off or damaged is taken for a complete
    /// one, if it is read past its end, or if an offset can go backwards.
    #[test]
    fn refuses_a_damaged_listing() {
        assert!(names_in(&[]).is_err());
        let whole = entry(0, "name");
        for length in 0..whole.len() {
            assert!(names_in(&whole[..length]).is_err(), "{length}");
        }
        let mut odd = whole.clone();
        odd[8] = 7;
        assert!(names_in(&odd).is_err());
        let mut long = whole.clone();
        long[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(names_in(&long).is_err());
        for next in [1, 12, 19, 20, u32::MAX] {
            assert!(names_in(&entry(next, "name")).is_err(), "{next}");
        }
    }
}

// Hosted CI runs elevated on NTFS. Elevation does not get around sharing, a
// folder that is not empty, or the read-only attribute, so these tests mean the
// same there. The access list is read back, never tried out.
#[cfg(all(test, windows))]
mod windows_tests {
    use crate::{
        access_facts, disk_kind, open_for_access_query, remove_entry, reparse_tag, AccessFacts,
        Directory, DirectoryUse, DiskKind, EntryName, Owner,
    };
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsHandle;
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn name(text: &str) -> EntryName {
        EntryName::new(OsStr::new(text)).unwrap()
    }

    /// Hold the folder at `path`, for use as `usage`. The policy of refusing
    /// links on the way belongs to mv-core.
    fn hold(path: &Path, usage: DirectoryUse) -> Directory {
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            panic!("no drive in {path:?}");
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            panic!("no plain drive in {path:?}");
        };
        let mut folder = Directory::open_volume_root(drive).unwrap();
        let last = path.file_name().unwrap();
        for part in path.parent().unwrap().components() {
            if let Component::Normal(name) = part {
                folder = folder.open_directory(name).unwrap();
            }
        }
        folder
            .open_directory_for(&EntryName::new(last).unwrap(), usage)
            .unwrap()
    }

    fn command(folder: &Path, program: &str, args: &[&str]) {
        // Relative names, so the temporary path never needs cmd quoting.
        let output = Command::new(program)
            .args(args)
            .current_dir(folder)
            .output()
            .unwrap();
        assert!(output.status.success(), "{program} failed: {output:?}");
    }

    /// The form that keeps names as they are, a trailing dot included.
    fn verbatim(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    fn remove(folder: &Directory, name: &EntryName) -> io::Result<()> {
        remove_entry(folder.open_entry_to_remove(name)?.as_handle())
    }

    /// Fails if somebody else can open the file while an unshared opening of it
    /// is held, from its creation on, or still cannot afterwards. Fails too if a
    /// new one is not private or cannot be removed through its handle.
    #[test]
    fn an_unshared_file_is_open_to_nobody_else_until_it_is_closed() {
        const SHARING_VIOLATION: Option<i32> = Some(32);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slot");
        let folder = hold(dir.path(), DirectoryUse::Traverse);
        let slot = OsStr::new("slot");
        let missing = folder.open_file_unshared(slot).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        // A virus scanner may have the new file open for a moment.
        let open_soon = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match folder.open_file_unshared(slot) {
                    Err(error)
                        if error.raw_os_error() == SHARING_VIOLATION
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    opened => return opened.unwrap(),
                }
            }
        };
        for create in [true, false] {
            let held = if create {
                folder.create_file_unshared(slot).unwrap()
            } else {
                open_soon()
            };
            assert!(access_facts(held.as_handle()).unwrap().private);
            for refused in [
                File::open(&path).unwrap_err(),
                folder.open_file(slot).unwrap_err(),
                folder.open_file_unshared(slot).unwrap_err(),
            ] {
                assert_eq!(refused.raw_os_error(), SHARING_VIOLATION, "{refused}");
            }
            drop(held);
            File::open(&path).unwrap();
        }
        let exists = folder.create_file_unshared(slot).unwrap_err();
        assert_eq!(exists.kind(), io::ErrorKind::AlreadyExists);

        let second = folder.create_file_unshared(OsStr::new("second")).unwrap();
        remove_entry(second.as_handle()).unwrap();
        drop(second);
        assert!(!dir.path().join("second").exists());
    }

    /// Fails if only the first buffer is read, if a name is lost, repeated or
    /// changed, or if one that Win32 would change cannot be listed.
    #[test]
    fn lists_more_names_than_one_buffer_holds_and_unusual_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = verbatim(dir.path());
        // Over 100 bytes each, so that these alone need several buffers.
        let mut expected: Vec<OsString> = (0..1500)
            .map(|index| format!("{index:04}-{}", "long-name-".repeat(5)).into())
            .collect();
        expected.extend(["dot.", "space ", "NUL", "résumé 文 🦀"].map(OsString::from));
        expected.push(OsString::from_wide(&[0xd800]));
        for name in &expected {
            fs::write(root.join(name), "").unwrap();
        }
        let mut listed: Vec<String> = hold(dir.path(), DirectoryUse::List)
            .names()
            .unwrap()
            .iter()
            .map(|name| format!("{name:?}"))
            .collect();
        let mut expected: Vec<String> = expected.iter().map(|name| format!("{name:?}")).collect();
        listed.sort();
        expected.sort();
        assert_eq!(listed, expected);
    }

    /// Fails if a listed name is changed on its way back to Windows, which
    /// would reach the neighbour without the dot, or if a read-only file stays.
    #[test]
    fn removes_exactly_the_listed_entry_also_a_read_only_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = verbatim(dir.path());
        for name in ["same", "same.", "NUL"] {
            fs::write(root.join(name), name).unwrap();
            let mut permissions = fs::metadata(root.join(name)).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(root.join(name), permissions).unwrap();
        }
        let folder = hold(dir.path(), DirectoryUse::List);
        for name in folder.names().unwrap() {
            if format!("{name:?}") != "\"same\"" {
                remove(&folder, &name).unwrap();
            }
        }
        assert_eq!(format!("{:?}", folder.names().unwrap()), "[\"same\"]");
        assert_eq!(fs::read(root.join("same")).unwrap(), b"same");
        remove(&folder, &name("same")).unwrap();
        assert!(folder.names().unwrap().is_empty());
    }

    /// Fails if the name stays until the reader closes, which is ordinary
    /// deletion, or if a file open without delete sharing is removed anyway.
    #[test]
    fn a_name_is_gone_at_once_unless_a_reader_does_not_share_deletion() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "old").unwrap();
        let folder = hold(dir.path(), DirectoryUse::List);
        let unshared = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.path().join("a"))
            .unwrap();
        let error = remove(&folder, &name("a")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(32), "{error}");
        drop(unshared);
        let mut reader = File::open(dir.path().join("a")).unwrap();
        remove(&folder, &name("a")).unwrap();
        assert!(folder.names().unwrap().is_empty());
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
    }

    /// Settles what Microsoft's page does not say: POSIX deletion of folders.
    /// Fails if one with something in it goes, or an empty one stays.
    #[test]
    fn only_an_empty_folder_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/child"), "keep").unwrap();
        let folder = hold(dir.path(), DirectoryUse::List);
        let sub = folder
            .open_directory_for(&name("sub"), DirectoryUse::Remove)
            .unwrap();
        let error = remove_entry(sub.as_handle()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty, "{error}");
        assert_eq!(fs::read(dir.path().join("sub/child")).unwrap(), b"keep");
        remove(&sub, &name("child")).unwrap();
        remove_entry(sub.as_handle()).unwrap();
        drop(sub);
        assert!(folder.names().unwrap().is_empty());
    }

    /// Fails if a junction is opened as what it points to, or if a handle for
    /// removing or creating a folder can be had through one.
    #[test]
    fn a_junction_is_seen_as_itself_and_never_entered() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("outside")).unwrap();
        fs::write(dir.path().join("outside/marker"), "marker").unwrap();
        command(
            dir.path(),
            "cmd",
            &["/D", "/C", "mklink", "/J", "link", "outside"],
        );
        let folder = hold(dir.path(), DirectoryUse::List);
        for usage in [
            DirectoryUse::Traverse,
            DirectoryUse::List,
            DirectoryUse::Restrict,
            DirectoryUse::Remove,
        ] {
            // Windows may refuse it, or hand out the junction itself.
            if let Ok(link) = folder.open_directory_for(&name("link"), usage) {
                assert!(reparse_tag(link.as_handle()).unwrap().is_some());
            }
        }
        assert!(folder.create_private_directory(&name("link")).is_err());
        let link = folder.open_entry_to_remove(&name("link")).unwrap();
        assert!(reparse_tag(link.as_handle()).unwrap().is_some());
        assert_eq!(disk_kind(link.as_handle()).unwrap(), DiskKind::Directory);
        remove_entry(link.as_handle()).unwrap();
        drop(link);
        assert!(!dir.path().join("link").exists());
        assert_eq!(
            fs::read(dir.path().join("outside/marker")).unwrap(),
            b"marker"
        );
    }

    /// Fails if Windows does not take the options for a new folder, if the
    /// folder takes over the grant to everyone from the one above, or if an
    /// existing entry is accepted. The plain folder must have that grant.
    #[test]
    fn a_new_folder_is_private_in_a_loose_one() {
        let dir = tempfile::tempdir().unwrap();
        // S-1-1-0 is Everyone, whose name depends on the system's language.
        command(dir.path(), "icacls", &[".", "/grant", "*S-1-1-0:(OI)(CI)F"]);
        fs::create_dir(dir.path().join("plain")).unwrap();
        let facts = |name: &str| {
            let handle = open_for_access_query(&dir.path().join(name)).unwrap();
            access_facts(handle.as_handle()).unwrap()
        };
        assert!(!facts("plain").private);
        let folder = hold(dir.path(), DirectoryUse::Traverse);
        let new = folder.create_private_directory(&name("new")).unwrap();
        assert_eq!(
            facts("new"),
            AccessFacts {
                owner: Owner::CurrentUser,
                private: true,
            }
        );
        // The handle can be worked below at once.
        new.create_private_directory(&name("below")).unwrap();
        assert!(dir.path().join("new/below").is_dir());
        for taken in ["new", "plain"] {
            let error = folder.create_private_directory(&name(taken)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        }
        assert!(!facts("plain").private);
    }
}
