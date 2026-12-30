//! Atomic file writes on Windows: private temp file in the target's folder,
//! flush, one POSIX-style rename that is written through. The promises, and
//! where they differ from `unix.rs`, are in `docs/architecture.md`, "Atomic
//! replacement on Windows" and "Guarded folders on Windows".
//!
//! Only `fsync_dir` still refuses.
//! Owned reads use the handle-relative reader and inspect ownership and
//! writing rights.
//!
//! `NamedTempFile` must not hold private data here: it ignores access lists, so
//! its files inherit whatever the folder grants.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsHandle;
use std::path::{Component, Path, Prefix};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mv_win::{Directory, DirectoryUse, DiskKind, EntryName, NameHandle, Owner};

/// How long a rename or a removal keeps trying while another program is in the
/// way, and how long it sleeps in between. Scanners and indexers let go within
/// this time.
const PUBLISH_WAIT: Duration = Duration::from_secs(1);
const PUBLISH_POLL: Duration = Duration::from_millis(20);

// Win32 error codes; mv-core does not depend on windows-sys.
const ACCESS_DENIED: i32 = 5;
const SHARING_VIOLATION: i32 = 32;
const DELETE_PENDING: i32 = 303;
const REPARSE_POINT_ENCOUNTERED: i32 = 4395;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic filesystem operations are not supported on Windows yet",
    )
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Write `contents` to `path` atomically, as a private file: the Windows form
/// of mode `0600`. See [`write_atomic_with_mode`].
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic_with_mode(path, contents, 0o600)
}

/// Create `path` atomically as a private file, refusing any existing entry
/// with `AlreadyExists`: a file, a folder, and a link of any kind, dangling or
/// not. `write` fills a temporary file in the same folder; an error drops that
/// file without publishing it.
///
/// The parent directory must exist. After an error nothing was published,
/// unless its text says that the new file is in place.
pub fn write_atomic_new(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    publish(path, false, write)
}

/// Write `contents` to `path` atomically: a temporary file in the same folder,
/// flushed, then renamed over `path` in one written-through step. A reader sees
/// the whole old or the whole new file, and one that has the old file open
/// keeps it.
///
/// A `mode` without any bit for group or others means private, whatever the
/// owner's bits say. Any other mode is refused with `Unsupported` before
/// anything is created. The new file always has its own private access list,
/// never that of the file it replaces.
///
/// As on Unix, a file or a link to a file under the name is replaced, also a
/// read-only one, and a link is never followed. A folder, a junction and a
/// link to a folder are refused. The folders above must be real ones on a local
/// drive: unlike on Unix, a link among them is refused too.
///
/// A program that has the target open without sharing deletion blocks this. It
/// is retried for a second, and is then an error. After an error the old file is
/// still in place, unless the text says that the new one is.
pub fn write_atomic_with_mode(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    require_private(mode)?;
    publish(path, true, |file| file.write_all(contents))
}

fn require_private(mode: u32) -> io::Result<()> {
    if mode & 0o077 == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "mode {mode:04o} gives the group or others access, which is not supported on Windows: \
             only a private file can be written, with a mode like 0600 or 0700"
        ),
    ))
}

fn publish(
    path: &Path,
    replace: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let (folder, name) = open_target_folder(path)?;
    let (mut file, temp) = Temp::create(&folder, ".tmp")?;
    fault(Step::Write)?;
    write(&mut file)?;
    fault(Step::Sync)?;
    file.sync_all()?;
    // Once published, a handle that may write would get in the way of readers
    // that do not share writing.
    drop(file);
    fault(Step::Rename)?;
    temp.publish(&folder, &name, replace)
}

/// The new file under its temporary name. Dropping it removes the file, unless
/// it was published.
#[derive(Debug)]
pub(crate) struct Temp {
    handle: NameHandle,
    name: String,
    keep: bool,
}

impl Temp {
    /// `.tmp` is what readers of our folders skip and clean up on every system.
    /// Lane guards start with `.lane-guard` instead, also as on Unix. The rest
    /// is as in `heavy_dir` of mv-state.
    pub(crate) fn create(folder: &Directory, start: &str) -> io::Result<(File, Self)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..8 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let name = format!(
                "{start}-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            match mv_win::create_unpublished_file(folder, OsStr::new(&name)) {
                Ok((file, handle)) => {
                    let temp = Self {
                        handle,
                        name,
                        keep: false,
                    };
                    return Ok((file, temp));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        // Not AlreadyExists, which would be taken for an answer about the target.
        Err(io::Error::other(
            "every temporary name that was tried is taken",
        ))
    }

    /// The temporary name, which may be gone already.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn publish(
        mut self,
        folder: &Directory,
        name: &OsStr,
        replace: bool,
    ) -> io::Result<()> {
        let deadline = Instant::now() + PUBLISH_WAIT;
        loop {
            // Microsoft documents that a folder is not replaced, but not for
            // POSIX semantics, where an empty one or a junction may be. A folder
            // that appears after this check is up to the rename.
            if replace && matches!(folder.entry_is_folder(name), Ok(Some(true))) {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("{name:?} is a folder or a link to one, and is not replaced"),
                ));
            }
            let renamed = self.handle.rename(folder, name, replace);
            let Err(error) = renamed.and_then(|()| fault(Step::Renamed)) else {
                self.keep = true;
                return Ok(());
            };
            if !matches!(
                error.raw_os_error(),
                Some(ACCESS_DENIED | SHARING_VIOLATION | DELETE_PENDING)
            ) {
                return Err(self.settle(folder, name, error));
            }
            // "Access denied" can hide an existing entry. That there is one is
            // asked, not guessed.
            if !replace && matches!(folder.entry_is_folder(name), Ok(Some(_))) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, error));
            }
            if Instant::now() >= deadline {
                return Err(blocked(&error, name));
            }
            thread::sleep(PUBLISH_POLL);
        }
    }

    /// Decide what an unexpected error means for the file. It is removed by
    /// handle, so if the rename did happen, removing it would take away the new
    /// file under its final name, with the old one already gone.
    fn settle(&mut self, folder: &Directory, name: &OsStr, error: io::Error) -> io::Error {
        if matches!(
            error.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::AlreadyExists
        ) {
            return error;
        }
        let state = match self.handle.has_name(folder, name) {
            Ok(false) => return error,
            Ok(true) => "the new file is in place, but may not survive a loss of power",
            Err(_) => "the new file may be in place, so nothing was removed",
        };
        self.keep = true;
        io::Error::new(error.kind(), format!("{state}: {error}"))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.keep {
            // As on Unix: the error that led here is the one to report.
            let _ = self.handle.discard();
        }
    }
}

fn blocked(error: &io::Error, name: &OsStr) -> io::Error {
    let kind = if error.raw_os_error() == Some(ACCESS_DENIED) {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::ResourceBusy
    };
    io::Error::new(
        kind,
        format!(
            "could not put the new file in place as {name:?} within {PUBLISH_WAIT:?}, and changed \
             nothing: another program has the old file open without sharing deletion, or its \
             access list or that of the folder forbids it: {error}"
        ),
    )
}

/// Hold the folder of `path` open, and return the last component as it was
/// written. Every folder on the way must be a real one, as for the reader in
/// `secure_open`, so that what is written here can be read there.
fn open_target_folder(path: &Path) -> io::Result<(Directory, OsString)> {
    // Split by hand: `Path` would drop a trailing separator or dot, and with
    // it change which file is meant.
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let split = units
        .iter()
        .rposition(|&unit| unit == u16::from(b'\\') || unit == u16::from(b'/'))
        .ok_or_else(|| invalid("atomic write path has no parent directory"))?;
    let name = OsString::from_wide(&units[split + 1..]);
    mv_win::check_name(&name)?;

    let folder = open_real_folder(Path::new(&OsString::from_wide(&units[..=split])))?;
    Ok((folder, name))
}

/// Hold an existing folder open. It and every folder above it must be a real
/// one on a local drive. The handle can only be used to reach what is below.
pub(crate) fn open_real_folder(path: &Path) -> io::Result<Directory> {
    // Resolves a relative path and `..` by text alone, as Windows does.
    let path = std::path::absolute(path)?;
    let mut parts = path.components();
    let drive = local_drive(parts.next())?;
    let mut folder = Directory::open_volume_root(drive)?;
    refuse_link(&folder)?;
    for part in parts {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => {
                folder = real_folder(folder.open_directory(name))?;
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(invalid("expected plain folder names on the way"));
            }
        }
    }
    Ok(folder)
}

/// Hold the folder `path` open for `last`. It and every folder above it must be
/// a real one on a local drive. Each is opened below the held one above it, so a
/// link is refused before anything behind it is reached, and a folder that is
/// swapped for one meanwhile redirects nothing.
///
/// With `create`, what is missing is created, private from the start. That takes
/// a `last` of [`DirectoryUse::Traverse`] or [`DirectoryUse::Restrict`]. An
/// existing folder is not changed.
pub(crate) fn hold_folder(path: &Path, last: DirectoryUse, create: bool) -> io::Result<Directory> {
    // Resolves a relative path and `..` by text alone, as Windows does.
    let (drive, names) = local_names(&std::path::absolute(path)?)?;
    if names.is_empty() && last != DirectoryUse::Traverse {
        return Err(invalid("expected a folder below the root of the drive"));
    }
    Ok(Folders::open(drive, &names, last, create)?.into_last())
}

/// Make the folder `path` private through the handle that [`hold_folder`] gives.
pub(crate) fn make_folder_private(path: &Path, create: bool) -> io::Result<()> {
    make_private(&hold_folder(path, DirectoryUse::Restrict, create)?)
}

fn local_drive(first: Option<Component<'_>>) -> io::Result<u8> {
    match first {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Ok(drive),
            _ => Err(invalid("network and device paths are not supported")),
        },
        _ => Err(invalid("expected a path on a local drive")),
    }
}

/// A folder that was just opened, or the refusal of a link in its place.
pub(crate) fn real_folder(opened: io::Result<Directory>) -> io::Result<Directory> {
    let folder = opened.map_err(|error| {
        if error.raw_os_error() == Some(REPARSE_POINT_ENCOUNTERED) {
            return link_refusal();
        }
        error
    })?;
    refuse_link(&folder)?;
    Ok(folder)
}

pub(crate) fn refuse_link(folder: &impl AsHandle) -> io::Result<()> {
    if mv_win::reparse_tag(folder.as_handle())?.is_some() {
        return Err(link_refusal());
    }
    Ok(())
}

pub(crate) fn link_refusal() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "refusing a reparse point (a link, a junction, a mounted folder or a cloud placeholder)",
    )
}

/// One fallible step of an atomic write, as in `unix.rs`, so that this
/// module's tests can inject a failure, or a look at the folder, just before
/// it. There is no step for the mode, which is part of creating the file.
/// `Renamed` stands for a rename that happened and still reports an error.
///
/// The others are moments in the functions for guarded folders, between a check
/// and what relies on it: `Folders` before the folders of a batch are checked
/// again, `Look` before an entry is opened to be removed, `Enter` after it
/// turned out to be a folder, and `Remove` before the removal itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Write,
    Sync,
    Rename,
    Renamed,
    Folders,
    Look,
    Enter,
    Remove,
}

/// Test-only fault seam called before each [`Step`]; otherwise `Ok(())`.
#[cfg(not(test))]
#[inline]
pub(crate) fn fault(_step: Step) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) fn fault(step: Step) -> io::Result<()> {
    tests::run_fault(step)
}

#[cfg(test)]
pub(crate) use tests::{at_nth, with_fault};

/// Open a regular single-link disk file through checked directory handles.
/// The owner must be the current user, Administrators or SYSTEM, and its ACL
/// may grant writing only to those principals. Public reading is allowed,
/// just as it is by the Unix reader. Unreadable or missing ACLs are refused.
pub fn open_owned_regular(path: &Path) -> io::Result<File> {
    let file = crate::secure_open::open_absolute_file(path, "migration target")?;
    if !mv_win::volume_facts(file.as_handle())?.enforces_access_lists {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the volume does not enforce access lists",
        ));
    }
    validate_owned_target(mv_win::write_access_facts(file.as_handle())?)?;
    Ok(file)
}

fn validate_owned_target(facts: mv_win::WriteAccessFacts) -> io::Result<()> {
    match facts.owner {
        Owner::CurrentUser | Owner::Administrators | Owner::System => {}
        Owner::Other => {
            return Err(io::Error::other(
                "migration target must be owned by the current user, Administrators or SYSTEM",
            ))
        }
    }
    if !facts.trusted_writers {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "migration target must allow writing only by the current user, Administrators or SYSTEM"));
    }
    Ok(())
}

/// Create `dir` and atomically replace named files in it, through held folder
/// handles. Every folder on this absolute path must be a real one on a local
/// drive: a reparse point of any kind is refused. A folder that is missing is
/// created private. The final folder becomes private, also if it exists; the
/// existing ones above it are never changed.
///
/// Each `(name, contents, mode)` must name a single file. All arguments are
/// checked before anything is created, so one mode with a bit for group or
/// others refuses the whole batch with `Unsupported`: see
/// [`write_atomic_with_mode`], whose rules for the target apply too.
///
/// The files are published one after the other, and the identity of every folder
/// is checked before and after each. If one of them is replaced meanwhile, this
/// is an error, and files may already be published in the original folder, but
/// none in the replacement.
///
/// An existing final folder that is not private yet gets a new access list, and
/// Windows then works out again what the entries in it inherit. A file in there
/// with a second name elsewhere is one file with one list, so that follows too.
pub fn write_atomic_files_nofollow(dir: &Path, files: &[(&str, &[u8], u32)]) -> io::Result<()> {
    let (drive, names) = local_names(dir)?;
    if names.is_empty() {
        return Err(invalid("expected a folder below the root of the drive"));
    }
    for (name, _, _) in files {
        mv_win::check_name(OsStr::new(name))?;
    }
    for (_, _, mode) in files {
        require_private(*mode)?;
    }

    let folders = Folders::open(drive, &names, DirectoryUse::Restrict, true)?;
    folders.verify()?;
    make_private(folders.last())?;
    for (name, contents, _) in files {
        fault(Step::Folders)?;
        folders.verify()?;
        let (mut file, temp) = Temp::create(folders.last(), ".lane-guard")?;
        fault(Step::Write)?;
        file.write_all(contents)?;
        fault(Step::Sync)?;
        file.sync_all()?;
        drop(file);
        folders.verify()?;
        fault(Step::Rename)?;
        temp.publish(folders.last(), OsStr::new(name), true)?;
        folders.verify()?;
    }
    folders.verify()
}

/// Remove a folder and everything in it. `path` must be strictly below `root`,
/// and both absolute, on one local drive, with plain names only, spelled alike.
/// A missing folder gives `false`. Afterwards empty parents are removed up to,
/// but excluding, `root`.
///
/// Every entry is opened below the held folder that lists it, looked at through
/// that handle, and removed through that handle. A reparse point of any kind,
/// anywhere on the path or in the tree, is an error and stays, and so does what
/// it points to. So is a folder that is replaced meanwhile. A read-only file is
/// removed, and so is an entry whose name programs normally cannot use, such as
/// one with a trailing dot.
///
/// A name is gone at once, also while others still have the file open. A file
/// that is open without sharing deletion is tried again for a second, and is
/// then an error that names it. The same holds for a folder that is a process's
/// current folder. If that is `path` itself, nothing is removed. After any other
/// error, what was already removed stays removed. If only an empty parent could
/// not be removed, the text says that the tree is gone.
///
/// `Unsupported` names a file system without this kind of deletion; there is no
/// weaker one instead. The work is not recursive, so a deep tree costs memory
/// and one open handle per level, but no stack. Like the Unix function this does
/// not wait until the deletion would survive a loss of power.
pub fn remove_dir_tree_nofollow(path: &Path, root: &Path) -> io::Result<bool> {
    let (drive, names) = local_names(path)?;
    let (root_drive, root_names) = local_names(root)?;
    let below = names.strip_prefix(root_names.as_slice());
    let (Some((tree, above)), Some([_, ..]), true) =
        (names.split_last(), below, drive == root_drive)
    else {
        return Err(invalid("cleanup path escapes root"));
    };

    let mut folders = Folders::open_drive(drive)?;
    for name in above {
        match real_folder(
            folders
                .last()
                .open_directory_for(name, DirectoryUse::Traverse),
        ) {
            Ok(folder) => folders.push(name.clone(), folder),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    // The right to delete is asked for before anything in it is touched.
    let opened = patiently(tree, || {
        real_folder(
            folders
                .last()
                .open_directory_for(tree, DirectoryUse::Remove),
        )
    });
    match opened {
        Ok(folder) => folders.push(tree.clone(), folder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }

    folders.verify()?;
    // What is left to remove in the tree's folder and in each open one below.
    let mut left = vec![folders.last().names()?];
    while let Some(names) = left.last_mut() {
        if let Some(name) = names.pop() {
            if let Some(folder) = remove_unless_folder(&folders, &name)? {
                folders.push(name, folder);
                left.push(folders.last().names()?);
            }
        } else {
            left.pop();
            folders.verify()?;
            let (name, folder) = folders.pop();
            patiently(&name, || {
                fault(Step::Remove)?;
                mv_win::remove_entry(folder.as_handle())
            })?;
        }
    }

    while folders.names.len() > root_names.len() {
        let (name, held) = folders.pop();
        match remove_if_empty(folders.last(), &name, &held) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("the tree is removed, but not the folders above it: {error}"),
                ))
            }
        }
    }
    Ok(true)
}

/// Remove one entry of the last folder, or hand it out open if it is a folder.
/// One that is gone by itself counts as removed: a program that deletes in the
/// ordinary way holds its name for a moment longer.
fn remove_unless_folder(folders: &Folders, name: &EntryName) -> io::Result<Option<Directory>> {
    let result = patiently(name, || {
        folders.verify()?;
        fault(Step::Look)?;
        let entry = folders.last().open_entry_to_remove(name)?;
        if mv_win::reparse_tag(entry.as_handle())?.is_some() {
            return Err(link_refusal());
        }
        match mv_win::disk_kind(entry.as_handle())? {
            DiskKind::File => {
                fault(Step::Remove)?;
                mv_win::remove_entry(entry.as_handle())?;
                Ok(None)
            }
            DiskKind::Directory => {
                // Listing it takes more rights than a file might grant, so it is
                // opened again. That handle is looked at too, and is the one
                // that is listed and removed.
                drop(entry);
                fault(Step::Enter)?;
                let parent = folders.last();
                real_folder(parent.open_directory_for(name, DirectoryUse::Remove)).map(Some)
            }
            DiskKind::Other => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing what is neither a file nor a folder",
            )),
        }
    });
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

/// Remove the folder `name` if it is still the one that is held and nothing is
/// in it. It is listed first, because opening it for removal fails while it is
/// some process's current folder, which does not matter if it stays anyway.
fn remove_if_empty(above: &Directory, name: &EntryName, held: &Directory) -> io::Result<bool> {
    let open = |usage: DirectoryUse| -> io::Result<Directory> {
        let folder = real_folder(above.open_directory_for(name, usage))?;
        if mv_win::file_identity(folder.as_handle())? != mv_win::file_identity(held.as_handle())? {
            return Err(folder_changed());
        }
        Ok(folder)
    };
    patiently(name, || {
        if !open(DirectoryUse::List)?.names()?.is_empty() {
            return Ok(false);
        }
        let folder = open(DirectoryUse::Remove)?;
        fault(Step::Remove)?;
        match mv_win::remove_entry(folder.as_handle()) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(false),
            Err(error) => Err(error),
        }
    })
}

/// Try to remove `name` until it works, for as long as another program is in
/// the way. Every error names the entry.
pub(crate) fn patiently<T>(
    name: &EntryName,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let deadline = Instant::now() + PUBLISH_WAIT;
    loop {
        let error = match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let kind = match error.raw_os_error() {
            Some(ACCESS_DENIED) => io::ErrorKind::PermissionDenied,
            Some(SHARING_VIOLATION | DELETE_PENDING) => io::ErrorKind::ResourceBusy,
            // An oplock that its holder has not given up yet.
            None if error.kind() == io::ErrorKind::WouldBlock => io::ErrorKind::ResourceBusy,
            _ => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not remove {name:?}: {error}"),
                ))
            }
        };
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                kind,
                format!(
                    "could not remove {name:?} within {PUBLISH_WAIT:?}: another program has it \
                     open without sharing deletion or, if it is a folder, as its current folder, \
                     or an access list forbids it: {error}"
                ),
            ));
        }
        thread::sleep(PUBLISH_POLL);
    }
}

/// An absolute path on a local drive as its drive and its plain names. Like the
/// Unix functions this goes by `Path`'s components, which leave out a `.` and a
/// repeated separator. A `..` is refused.
fn local_names(path: &Path) -> io::Result<(u8, Vec<EntryName>)> {
    let mut parts = path.components();
    let drive = local_drive(parts.next())?;
    if !path.is_absolute() {
        return Err(invalid("expected an absolute path"));
    }
    let names = parts
        .filter(|part| *part != Component::RootDir)
        .map(|part| match part {
            Component::Normal(name) => EntryName::new(name),
            _ => Err(invalid("expected plain folder names in the path")),
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok((drive, names))
}

/// The folders from the root of a drive down to one of them, all held open, each
/// opened below the one before it. None is a reparse point.
struct Folders {
    /// One more than there are names, because the first is the drive's root.
    held: Vec<Directory>,
    names: Vec<EntryName>,
}

impl Folders {
    fn open_drive(drive: u8) -> io::Result<Self> {
        let root = Directory::open_volume_root(drive)?;
        refuse_link(&root)?;
        Ok(Self {
            held: vec![root],
            names: Vec::new(),
        })
    }

    /// The last folder is opened for `last`: with [`DirectoryUse::Restrict`]
    /// [`make_private`] can work on it. With `create`, what is missing is created
    /// private.
    fn open(drive: u8, names: &[EntryName], last: DirectoryUse, create: bool) -> io::Result<Self> {
        let mut folders = Self::open_drive(drive)?;
        for (index, name) in names.iter().enumerate() {
            let usage = if index + 1 == names.len() {
                last
            } else {
                DirectoryUse::Traverse
            };
            let parent = folders.last();
            let mut opened = real_folder(parent.open_directory_for(name, usage));
            if create && matches!(&opened, Err(error) if error.kind() == io::ErrorKind::NotFound) {
                opened = match parent.create_private_directory(name) {
                    // Somebody else was faster, so it is an existing one.
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        real_folder(parent.open_directory_for(name, usage))
                    }
                    created => real_folder(created),
                };
            }
            folders.push(name.clone(), opened?);
        }
        Ok(folders)
    }

    fn last(&self) -> &Directory {
        self.held.last().expect("the drive's root is held")
    }

    fn into_last(mut self) -> Directory {
        self.held.pop().expect("the drive's root is held")
    }

    fn push(&mut self, name: EntryName, folder: Directory) {
        self.names.push(name);
        self.held.push(folder);
    }

    fn pop(&mut self) -> (EntryName, Directory) {
        let name = self.names.pop().expect("the drive's root is never removed");
        (name, self.held.pop().expect("every name has its folder"))
    }

    /// Whether every name still leads to the folder that is held.
    fn verify(&self) -> io::Result<()> {
        for ((above, name), held) in self.held.iter().zip(&self.names).zip(&self.held[1..]) {
            let entry = match above.open_entry_for_query(name) {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(folder_changed())
                }
                Err(error) => return Err(error),
            };
            // An empty folder can become a junction and keep its identity.
            if mv_win::reparse_tag(entry.as_handle())?.is_some()
                || mv_win::file_identity(entry.as_handle())?
                    != mv_win::file_identity(held.as_handle())?
            {
                return Err(folder_changed());
            }
        }
        Ok(())
    }
}

fn folder_changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "a directory changed during the operation",
    )
}

/// The Windows form of mode `0700` for a folder that is held open. It has the
/// rules of `tighten` in `lock/windows.rs`.
pub(crate) fn make_private(folder: &Directory) -> io::Result<()> {
    let refused = |message: &str| Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    let handle = folder.as_handle();
    let volume = mv_win::volume_facts(handle)?;
    if !volume.enforces_access_lists {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "the volume uses {}, which does not enforce access lists, so the folder cannot \
                 be private",
                volume.filesystem.display()
            ),
        ));
    }
    let facts = mv_win::access_facts(handle)?;
    match facts.owner {
        Owner::CurrentUser | Owner::Administrators | Owner::System => {}
        Owner::Other => return refused("the folder belongs to another user"),
    }
    if facts.private {
        return Ok(());
    }
    mv_win::restrict_access_to_owner(handle, true)?;
    if !mv_win::access_facts(handle)?.private {
        return refused("Windows did not keep the private access list of the folder");
    }
    Ok(())
}

/// Refuse rather than silently weaken the durability contract: Windows documents
/// no way to flush a folder. The functions above do not call it. A caller that
/// can go on without that promise uses [`super::flush_entries`].
pub fn fsync_dir(_dir: &Path) -> io::Result<()> {
    Err(unsupported())
}

pub(super) fn flush_entries(dir: &Path) -> io::Result<super::Entries> {
    if !std::fs::metadata(dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a folder", dir.display()),
        ));
    }
    Ok(super::Entries::MayBeLost)
}

/// Creates a brand-new file at `path` and writes `contents` to it, refusing
/// (`ErrorKind::AlreadyExists`) if anything is already there, including a
/// symlink.
///
/// The Windows form of mode `0600`: the file is owned by the current user, and
/// its protected access list names only that user, SYSTEM and Administrators.
/// Both are set at creation, not after, so there is no window where anyone
/// else can read it. A volume that does not enforce access lists is refused.
///
/// As on Unix this is not a crash-atomic write: an error can leave a partial
/// file, which is private too. If Windows did not keep the access list, the
/// error comes before anything is written, and leaves an empty file.
pub fn create_owner_read_write_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = mv_win::create_private_file(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

// The rules for the access list are tested in mv-win. These tests cover what
// this module promises on top of it.
#[cfg(test)]
mod tests {
    use super::*;
    use mv_win::{access_facts, open_for_access_query, AccessFacts};
    use std::cell::RefCell;
    use std::fs;
    use std::process::Command;

    type FaultHook = Box<dyn FnMut(Step) -> io::Result<()>>;

    thread_local! {
        static FAULT: RefCell<Option<FaultHook>> = const { RefCell::new(None) };
    }

    /// [`fault`]'s test body: run this thread's installed hook, if any.
    pub(super) fn run_fault(step: Step) -> io::Result<()> {
        FAULT.with(|hook| match hook.borrow_mut().as_mut() {
            Some(hook) => hook(step),
            None => Ok(()),
        })
    }

    /// Run `body` with `hook` called before every [`Step`] on this thread,
    /// uninstalling it afterwards even if `body` panics.
    pub(crate) fn with_fault<T>(
        hook: impl FnMut(Step) -> io::Result<()> + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        struct Uninstall;
        impl Drop for Uninstall {
            fn drop(&mut self) {
                FAULT.with(|hook| *hook.borrow_mut() = None);
            }
        }
        FAULT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let _uninstall = Uninstall;
        body()
    }

    fn fail_at(step: Step) -> impl FnMut(Step) -> io::Result<()> {
        move |at| {
            if at == step {
                return Err(io::Error::other(format!("injected {step:?} failure")));
            }
            Ok(())
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Every step before anything is published.
    const STEPS: [Step; 3] = [Step::Write, Step::Sync, Step::Rename];
    const MINE: AccessFacts = AccessFacts {
        owner: Owner::CurrentUser,
        private: true,
    };

    fn facts(path: &Path) -> AccessFacts {
        access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap()
    }

    /// Fails if the target is touched before the rename, if a failure at any
    /// step leaves a temporary file, or if a step is never reached. Without a
    /// failure the new file is whole.
    #[test]
    fn a_failure_at_any_step_keeps_the_old_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        write_atomic(&path, b"old").unwrap();
        for step in STEPS {
            let error =
                with_fault(fail_at(step), || write_atomic(&path, b"new-and-longer")).unwrap_err();
            assert_eq!(error.to_string(), format!("injected {step:?} failure"));
            assert_eq!(fs::read(&path).unwrap(), b"old", "{step:?}");
            assert_eq!(names(dir.path()), ["store.json"], "{step:?}");
        }
        write_atomic(&path, b"new-and-longer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new-and-longer");
        assert_eq!(names(dir.path()), ["store.json"]);
    }

    /// Fails if an error after the rename removes the new file, which is then
    /// the only one, or is reported as if nothing had happened.
    #[test]
    fn an_error_after_the_rename_keeps_the_new_file_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let replaced = dir.path().join("replaced");
        let new = dir.path().join("new");
        write_atomic(&replaced, b"old").unwrap();
        let replacing = with_fault(fail_at(Step::Renamed), || write_atomic(&replaced, b"whole"));
        let creating = with_fault(fail_at(Step::Renamed), || {
            write_atomic_new(&new, |file| file.write_all(b"whole"))
        });
        for (path, result) in [(&replaced, replacing), (&new, creating)] {
            let text = result.unwrap_err().to_string();
            assert!(text.contains("the new file is in place"), "{text}");
            assert!(text.contains("injected Renamed failure"), "{text}");
            assert_eq!(fs::read(path).unwrap(), b"whole");
            assert_eq!(facts(path), MINE);
        }
        assert_eq!(names(dir.path()), ["new", "replaced"]);
    }

    /// Fails if anything appears under the name before the rename, or if a
    /// failed step or a failed callback leaves a temporary file.
    #[test]
    fn a_failure_at_any_step_of_a_new_file_publishes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        for step in STEPS {
            let error = with_fault(fail_at(step), || {
                write_atomic_new(&path, |file| file.write_all(b"whole"))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), format!("injected {step:?} failure"));
            assert!(names(dir.path()).is_empty(), "{step:?}");
        }
        let error = write_atomic_new(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("callback failure"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "callback failure");
        assert!(names(dir.path()).is_empty());
    }

    /// Fails if the temporary file is created with defaults, even if it were
    /// tightened later: it is read at every step, in a folder that grants
    /// everyone. The plain target must have that grant, so this fails too if
    /// `icacls` did not loosen the folder. Also fails if the name does not
    /// start with what the readers of our folders skip.
    #[test]
    fn the_temporary_file_is_private_at_every_step_in_a_loose_folder() {
        let dir = tempfile::tempdir().unwrap();
        let loose = loose_folder(dir.path());
        let path = loose.join("store.json");
        fs::write(&path, "old").unwrap();
        assert!(!facts(&path).private);

        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let (log, folder) = (seen.clone(), loose.clone());
        with_fault(
            move |step| {
                let names = names(&folder);
                if step == Step::Renamed {
                    assert_eq!(names, ["store.json"]);
                    return Ok(());
                }
                assert_eq!(names.len(), 2, "{names:?}");
                assert!(names[0].starts_with(".tmp"), "{names:?}");
                assert_eq!(facts(&folder.join(&names[0])), MINE, "{step:?}");
                log.borrow_mut().push(step);
                Ok(())
            },
            || write_atomic(&path, b"secret").unwrap(),
        );
        assert_eq!(*seen.borrow(), STEPS);
        assert_eq!(facts(&path), MINE);
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(names(&loose), ["store.json"]);
    }

    /// Fails if any owner bit makes a mode count as shared, or if a single bit
    /// for the group or others is accepted. The text must name the mode.
    #[test]
    fn only_modes_without_group_and_other_bits_are_private() {
        for mode in [0o600, 0o700, 0o400, 0o000] {
            require_private(mode).unwrap();
        }
        for bit in 0..6 {
            let mode = 0o600 | (1 << bit);
            let error = require_private(mode).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(
                error.to_string().contains(&format!("{mode:04o}")),
                "{error}"
            );
        }
    }

    /// A hook that runs `act` before the `nth` (1-based) occurrence of `step`.
    pub(crate) fn at_nth(
        step: Step,
        nth: usize,
        mut act: impl FnMut() -> io::Result<()>,
    ) -> impl FnMut(Step) -> io::Result<()> {
        let mut seen = 0;
        move |at| {
            if at == step {
                seen += 1;
                if seen == nth {
                    return act();
                }
            }
            Ok(())
        }
    }

    fn junction(root: &Path, name: &str, target: &str) {
        // Relative names, so the temporary path never needs cmd quoting.
        let output = Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", name, target])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink failed: {output:?}");
    }

    /// Fails if a failure on the second file undoes the first, tears the second
    /// or leaves a temporary file, or if a step is never reached.
    #[test]
    fn a_failure_in_a_batch_keeps_earlier_files_and_leaves_no_temp() {
        for step in [
            Step::Folders,
            Step::Write,
            Step::Sync,
            Step::Rename,
            Step::Renamed,
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("bin");
            let old: [(&str, &[u8], u32); 2] =
                [("first", b"old-1", 0o600), ("second", b"old-2", 0o600)];
            let new: [(&str, &[u8], u32); 2] =
                [("first", b"new-1", 0o600), ("second", b"new-2", 0o600)];
            write_atomic_files_nofollow(&dir, &old).unwrap();
            let fail = || Err(io::Error::other("injected failure"));
            let error = with_fault(at_nth(step, 2, fail), || {
                write_atomic_files_nofollow(&dir, &new)
            })
            .unwrap_err();
            assert!(error.to_string().contains("injected failure"), "{error}");
            assert_eq!(fs::read(dir.join("first")).unwrap(), b"new-1", "{step:?}");
            let second: &[u8] = if step == Step::Renamed {
                b"new-2"
            } else {
                b"old-2"
            };
            assert_eq!(fs::read(dir.join("second")).unwrap(), second, "{step:?}");
            assert_eq!(names(&dir), ["first", "second"], "{step:?}");
            assert_eq!(names(root.path()), ["bin"], "{step:?}");
        }
    }

    /// Fails if the final folder is made private only after a file is in it, if
    /// the temporary file has another name than on Unix, or if it is ever open
    /// to others. The folder must start loose.
    #[test]
    fn a_batch_makes_the_folder_private_first_and_every_file_from_its_creation() {
        let root = tempfile::tempdir().unwrap();
        let loose = loose_folder(root.path());
        assert!(!facts(&loose).private);
        let folder = loose.clone();
        let mut seen = 0;
        with_fault(
            move |step| {
                assert!(facts(&folder).private, "{step:?}");
                if STEPS.contains(&step) {
                    let names = names(&folder);
                    assert_eq!(names.len(), 1, "{names:?}");
                    assert!(names[0].starts_with(".lane-guard-"), "{names:?}");
                    assert_eq!(facts(&folder.join(&names[0])), MINE, "{step:?}");
                    seen += 1;
                }
                // Reached only if all three were seen.
                assert!(step != Step::Renamed || seen == STEPS.len());
                Ok(())
            },
            || write_atomic_files_nofollow(&loose, &[("tool", b"secret", 0o700)]).unwrap(),
        );
        assert_eq!(facts(&loose.join("tool")), MINE);
        assert_eq!(names(&loose), ["tool"]);
    }

    /// Fails if a batch goes on after its folder was replaced, or writes into
    /// the replacement, be it a real folder or a junction. What was published
    /// before stays in the original folder.
    #[test]
    fn a_batch_stops_when_its_folder_is_replaced() {
        for link in [false, true] {
            let sandbox = tempfile::tempdir().unwrap();
            let root = sandbox.path().to_owned();
            let dir = root.join("parent/bin");
            write_atomic_files_nofollow(
                &dir,
                &[("first", b"old-1", 0o600), ("second", b"old-2", 0o600)],
            )
            .unwrap();
            let victim = root.join("victim");
            fs::create_dir(&victim).unwrap();
            fs::write(victim.join("first"), "marker-1").unwrap();
            fs::write(victim.join("second"), "marker-2").unwrap();

            let base = root.clone();
            let swap = move || {
                fs::rename(base.join("parent/bin"), base.join("moved"))?;
                if link {
                    junction(&base, r"parent\bin", "victim");
                    return Ok(());
                }
                fs::rename(base.join("victim"), base.join("parent/bin"))
            };
            let error = with_fault(at_nth(Step::Folders, 2, swap), || {
                write_atomic_files_nofollow(
                    &dir,
                    &[("first", b"new-1", 0o600), ("second", b"new-2", 0o600)],
                )
            })
            .unwrap_err();
            assert!(error.to_string().contains("directory changed"), "{error}");
            let moved = root.join("moved");
            assert_eq!(fs::read(moved.join("first")).unwrap(), b"new-1");
            assert_eq!(fs::read(moved.join("second")).unwrap(), b"old-2");
            assert_eq!(names(&moved), ["first", "second"]);
            assert_eq!(fs::read(dir.join("first")).unwrap(), b"marker-1");
            assert_eq!(fs::read(dir.join("second")).unwrap(), b"marker-2");
            assert_eq!(names(&dir), ["first", "second"]);
        }
    }

    /// Settles what Windows does when a folder is moved away while something
    /// below it is held open: Microsoft documents a refusal for files. Run it
    /// with `--nocapture` to see the answers. It passes for a refusal and for a
    /// move, because either must end the batch. It fails if anything gets into
    /// the replacement or if a temporary file stays.
    #[test]
    fn moving_a_folder_of_a_batch_in_use_redirects_nothing() {
        for (step, swapped) in [
            (Step::Folders, "parent"),
            (Step::Write, "parent/bin"),
            (Step::Rename, "parent/bin"),
        ] {
            let sandbox = tempfile::tempdir().unwrap();
            let root = sandbox.path().to_owned();
            let dir = root.join("parent/bin");
            write_atomic_files_nofollow(&dir, &[("tool", b"old", 0o600)]).unwrap();
            fs::create_dir_all(root.join("victim/bin")).unwrap();
            fs::write(root.join("victim/bin/marker"), "marker").unwrap();
            fs::write(root.join("victim/marker"), "marker").unwrap();

            let base = root.clone();
            let swap = move || {
                let moved = fs::rename(base.join(swapped), base.join("moved"));
                println!("moving {swapped} away before {step:?}: {moved:?}");
                moved?;
                junction(&base, &swapped.replace('/', r"\"), "victim");
                Ok(())
            };
            with_fault(at_nth(step, 1, swap), || {
                write_atomic_files_nofollow(&dir, &[("tool", b"new", 0o600)])
            })
            .unwrap_err();
            assert_eq!(names(&root.join("victim")), ["bin", "marker"]);
            assert_eq!(names(&root.join("victim/bin")), ["marker"]);
            let original = match (root.join("moved").exists(), swapped) {
                (false, _) => dir,
                (true, "parent") => root.join("moved/bin"),
                (true, _) => root.join("moved"),
            };
            assert_eq!(names(&original), ["tool"], "{step:?}");
            // After the last check the file still gets its name, but only in the
            // folder that is held.
            let tool = fs::read(original.join("tool")).unwrap();
            assert!(tool == b"old" || (tool == b"new" && step == Step::Rename));
        }
    }

    /// Fails if a delete follows a folder that became a junction after it was
    /// checked, at any of the moments when it can: while the tree's own folder
    /// or one below it is being emptied, and between looking at a folder and
    /// opening it. The marker outside must stay byte for byte.
    #[test]
    fn a_folder_swapped_for_a_junction_during_a_delete_leads_nowhere() {
        for (step, nth, swapped, message, files_left) in [
            (Step::Look, 1, "tree", "directory changed", 2),
            (Step::Look, 2, "tree/inner", "directory changed", 1),
            (Step::Enter, 1, "tree/inner", "reparse point", 2),
        ] {
            let sandbox = tempfile::tempdir().unwrap();
            let root = sandbox.path().to_owned();
            fs::create_dir_all(root.join("tree/inner")).unwrap();
            fs::write(root.join("tree/inner/a"), "inside").unwrap();
            fs::write(root.join("tree/inner/b"), "inside").unwrap();
            // The same names outside, so that a followed junction finds them.
            fs::create_dir_all(root.join("outside/inner")).unwrap();
            for name in ["a", "b", "inner/a", "inner/b"] {
                fs::write(root.join("outside").join(name), "marker").unwrap();
            }

            let base = root.clone();
            let swap = move || {
                fs::rename(base.join(swapped), base.join("moved"))?;
                junction(&base, &swapped.replace('/', r"\"), "outside");
                Ok(())
            };
            let error = with_fault(at_nth(step, nth, swap), || {
                remove_dir_tree_nofollow(&root.join("tree"), &root)
            })
            .unwrap_err();
            assert!(error.to_string().contains(message), "{swapped}: {error}");
            assert_eq!(names(&root.join("outside")), ["a", "b", "inner"]);
            for name in ["a", "b", "inner/a", "inner/b"] {
                assert_eq!(
                    fs::read(root.join("outside").join(name)).unwrap(),
                    b"marker",
                    "{swapped}: {name}"
                );
            }
            // The junction itself stays, and leads to the marker.
            assert_eq!(fs::read(root.join(swapped).join("a")).unwrap(), b"marker");
            let original = if swapped == "tree" {
                root.join("moved/inner")
            } else {
                root.join("moved")
            };
            assert_eq!(names(&original).len(), files_left, "{swapped}");
        }
    }

    /// Fails if an entry is looked at and then deleted by its name: another file
    /// takes the name in between, and that one must stay. The one that was
    /// looked at goes, although it has another name by then.
    #[test]
    fn a_file_swapped_after_the_look_is_not_the_one_that_is_deleted() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().to_owned();
        fs::create_dir(root.join("tree")).unwrap();
        fs::write(root.join("tree/file"), "looked at").unwrap();
        let base = root.clone();
        let swap = move || {
            fs::rename(base.join("tree/file"), base.join("moved"))?;
            fs::write(base.join("tree/file"), "new")
        };
        let error = with_fault(at_nth(Step::Remove, 1, swap), || {
            remove_dir_tree_nofollow(&root.join("tree"), &root)
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty, "{error}");
        assert_eq!(fs::read(root.join("tree/file")).unwrap(), b"new");
        assert_eq!(names(&root), ["tree"]);
    }

    /// A folder in `root` that grants everyone full access to what is created
    /// in it with defaults.
    fn loose_folder(root: &Path) -> std::path::PathBuf {
        fs::create_dir(root.join("loose")).unwrap();
        // S-1-1-0 is Everyone, whose name depends on the system's language.
        let output = Command::new("icacls")
            .args(["loose", "/grant", "*S-1-1-0:(OI)(CI)F"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls failed: {output:?}");
        root.join("loose")
    }

    /// Fails if the file is created with defaults, which take over the grant to
    /// everyone from the folder. The plain file must have it, so this fails too
    /// if `icacls` did not loosen the folder.
    #[test]
    fn create_owner_read_write_only_is_private_in_a_folder_open_to_everyone() {
        let dir = tempfile::tempdir().unwrap();
        let loose = loose_folder(dir.path());
        let plain = loose.join("plain");
        fs::write(&plain, "x").unwrap();
        assert!(!facts(&plain).private);

        let path = loose.join("backup");
        create_owner_read_write_only(&path, b"secret").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(facts(&path), MINE);
    }

    /// Fails if an existing file is overwritten, or if a missing folder is
    /// created on the way.
    #[test]
    fn create_owner_read_write_only_refuses_an_existing_file_and_a_missing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup");
        fs::write(&path, "keep").unwrap();
        let before = facts(&path);
        let error = create_owner_read_write_only(&path, b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        assert_eq!(facts(&path), before);

        let missing = dir.path().join("missing");
        let error = create_owner_read_write_only(&missing.join("backup"), b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(!missing.exists());
    }

    /// Fails if any untrusted owner or writer is accepted, or if the three
    /// trusted owners are not all accepted. Synthetic facts keep this policy
    /// check independent of the administrator rights on hosted Windows CI.
    #[test]
    fn owned_target_policy_requires_a_trusted_owner_and_writers() {
        for owner in [
            Owner::CurrentUser,
            Owner::Administrators,
            Owner::System,
            Owner::Other,
        ] {
            for trusted_writers in [true, false] {
                let result = validate_owned_target(mv_win::WriteAccessFacts {
                    owner,
                    trusted_writers,
                });
                assert_eq!(
                    result.is_ok(),
                    owner != Owner::Other && trusted_writers,
                    "{owner:?}, writers={trusted_writers}"
                );
            }
        }
    }
}
