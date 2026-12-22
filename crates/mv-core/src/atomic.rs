//! Atomic file writes: same-directory temp file, mode, fsync, rename,
//! directory fsync.
//!
//! Every store in the Python original duplicates this shape under a
//! different name (`seatstate._atomic_write`, `breaker._atomic_write`,
//! `limits._atomic_write_gauge_store`, `mail._write_file_fsync` +
//! `_fsync_dir`, `accounts._append`'s file-creation branch): write to a
//! temp file in the target's own directory so the rename is same-filesystem
//! and therefore atomic, set its mode on the open temp descriptor, fsync
//! the temp file's contents and metadata, rename it over the destination,
//! then fsync the directory so the rename itself — a new directory entry —
//! survives a crash (POSIX does not make fsyncing a file imply anything
//! about the directory entry that names it).

use std::fs::{self, File};
use std::io;
use std::path::Path;

use tempfile::NamedTempFile;

/// Write `contents` to `path` durably and atomically at mode `0600`: temp
/// file in the same directory, `fchmod 0600`, fsync, rename over `path`,
/// then fsync the directory so the rename survives a crash.
///
/// `path`'s parent directory must already exist — this function does not
/// create it, the same way none of the Python `_atomic_write` variants it
/// mirrors do; callers that need the directory created (`ensure_state_dir`
/// and friends) do so first.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic_with_mode(path, contents, 0o600)
}

/// Create `path` atomically at mode `0600`, refusing any existing entry,
/// including a dangling symlink. `write` fills a same-directory temporary
/// file; an error drops that file without publishing it. After chmod and
/// fsync, a no-replace rename publishes the complete inode on Linux/macOS.
/// If unsupported, or on other targets, hard link and unlink publish it
/// without replacing an existing entry. The directory is then synced.
///
/// The parent directory must exist. An error after publication can leave a
/// complete destination, but never a partially written one.
pub fn write_atomic_new(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    write_atomic_new_with_publish(path, write, rename_new, |from, to| fs::hard_link(from, to))
}

fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = (from, to);
        Err(rustix::io::Errno::NOSYS.into())
    }
}

fn publish_unsupported(error: &io::Error) -> bool {
    use rustix::io::Errno;
    [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS]
        .iter()
        .any(|errno| error.raw_os_error() == Some(errno.raw_os_error()))
}

/// Publication callbacks let tests force unsupported filesystem operations.
fn write_atomic_new_with_publish(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    write_atomic_new_with_cleanup(path, write, rename, link, NamedTempFile::close, |path| {
        fs::remove_file(path)
    })
}

fn write_atomic_new_with_cleanup(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    close: impl FnOnce(NamedTempFile) -> io::Result<()>,
    unlink: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no parent directory",
        )
    })?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    fault(Step::Write)?;
    write(tmp.as_file_mut())?;
    fault(Step::Mode)?;
    set_file_mode(tmp.as_file(), 0o600)?;
    fault(Step::Sync)?;
    tmp.as_file().sync_all()?;
    fault(Step::Rename)?;
    match rename(tmp.path(), path) {
        Ok(()) => drop(tmp),
        Err(error) if publish_unsupported(&error) => {
            // A hard link publishes the complete inode and refuses every
            // existing destination (including dangling symlinks). Unlink the
            // temporary name before syncing the directory. A crash between
            // link and unlink can leave two names; scratch readers recover
            // same-inode temporary siblings under the scratch lock.
            link(tmp.path(), path).map_err(|error| {
                if publish_unsupported(&error) {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "filesystem can't publish {} without replacing: {error}",
                            path.display()
                        ),
                    )
                } else {
                    error
                }
            })?;
            let temp_path = tmp.path().to_owned();
            if close(tmp).is_err() {
                if let Err(error) = unlink(&temp_path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        eprintln!(
                            "warning: published {path:?}, but could not remove temporary file {temp_path:?}: {error}"
                        );
                    }
                }
            }
        }
        Err(error) => return Err(error),
    }
    fault(Step::FsyncDir)?;
    fsync_dir(dir)
}

/// Write `contents` to `path` durably and atomically with Unix permission
/// bits `mode`: temp file in the same directory, `fchmod` on the open temp
/// descriptor, fsync, rename over `path`, then fsync the directory.
///
/// Setting `mode` on the open temp file before fsync and rename makes the
/// mode part of the atomic commit: no reader ever observes the published
/// inode with a transient `0600` mode, and a crash between rename and a
/// follow-up `chmod` cannot leave `path` with the wrong permissions. On
/// non-Unix targets `mode` is ignored.
pub fn write_atomic_with_mode(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    write_atomic_with_mode_hook(path, contents, mode, |_| Ok(()))
}

fn write_atomic_with_mode_hook<F>(
    path: &Path,
    contents: &[u8],
    mode: u32,
    before_persist: F,
) -> io::Result<()>
where
    F: FnOnce(&NamedTempFile) -> io::Result<()>,
{
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no parent directory",
        )
    })?;

    let mut tmp = NamedTempFile::new_in(dir)?;
    fault(Step::Write)?;
    io::Write::write_all(&mut tmp, contents)?;
    fault(Step::Mode)?;
    set_file_mode(tmp.as_file(), mode)?;
    fault(Step::Sync)?;
    tmp.as_file().sync_all()?;
    before_persist(&tmp)?;
    fault(Step::Rename)?;
    tmp.persist(path).map_err(|e| e.error)?;

    fault(Step::FsyncDir)?;
    fsync_dir(dir)?;
    Ok(())
}

/// One fallible step of an atomic write, named so this module's unit tests
/// can inject a failure, or a concurrent change, just before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Write,
    Mode,
    Sync,
    Rename,
    FsyncDir,
}

/// Test-only fault seam called before each [`Step`]. Outside `cfg(test)` it
/// is an inlined `Ok(())`, so production runs exactly the unseamed sequence.
#[cfg(not(test))]
#[inline]
fn fault(_step: Step) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
fn fault(step: Step) -> io::Result<()> {
    tests::run_fault(step)
}

/// Open a resolved migration target without following a final symlink or
/// blocking on a FIFO. Only regular files owned by the current Unix user
/// are accepted. Callers may resolve an operator-selected symlink first.
pub fn open_owned_regular(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    validate_migration_target(&metadata, rustix::process::getuid().as_raw())?;
    Ok(file)
}

fn validate_migration_target(metadata: &fs::Metadata, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !metadata.is_file() {
        return Err(io::Error::other("migration target must be a regular file"));
    }
    if metadata.uid() != uid {
        return Err(io::Error::other(
            "migration target must be owned by the current user",
        ));
    }
    Ok(())
}

/// Create `dir` and atomically replace named files using held directory
/// descriptors. Every component of this absolute path must be a real directory,
/// never a symlink. New directories and the final directory have mode `0700`.
/// Existing ancestor permissions are unchanged.
///
/// Each `(name, contents, mode)` must name a single file. Temporary creation,
/// chmod, sync and rename are descriptor-relative; directory identities are
/// checked before and after publication. A concurrent rename can cause refusal
/// and partial publication in the original directory, but cannot redirect writes
/// into a replacement directory. Callers must keep the parent outside the
/// writer's sandbox; this does not prevent a same-uid process changing it later.
pub fn write_atomic_files_nofollow(dir: &Path, files: &[(&str, &[u8], u32)]) -> io::Result<()> {
    write_atomic_files_nofollow_hook(dir, files, || Ok(()))
}

fn write_atomic_files_nofollow_hook(
    dir: &Path,
    files: &[(&str, &[u8], u32)],
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use rustix::fs::{mkdirat, openat, renameat, unlinkat, AtFlags, Mode, OFlags, CWD};
    use std::ffi::OsString;
    use std::path::Component;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute directory and single file names",
        )
    };
    if !dir.is_absolute()
        || files.iter().any(|(name, _, _)| {
            let mut parts = Path::new(name).components();
            !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some()
        })
    {
        return Err(invalid());
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
    let mut dirs = vec![File::from(openat(CWD, "/", flags, Mode::empty())?)];
    let mut names = Vec::<OsString>::new();
    for component in dir.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(invalid()),
        };
        let parent = dirs.last().expect("root descriptor");
        let opened = match openat(parent, name, flags, Mode::empty()) {
            Err(rustix::io::Errno::NOENT) => {
                match mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
                    Ok(()) => parent.sync_all()?,
                    Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                openat(parent, name, flags, Mode::empty())
            }
            result => result,
        };
        let child = opened.map_err(|error| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("not a real directory on atomic write path: {error}"),
            )
        })?;
        dirs.push(File::from(child));
        names.push(name.to_owned());
    }
    // Never chmod the filesystem root, even for an empty batch.
    if names.is_empty() {
        return Err(invalid());
    }
    let verify = || -> io::Result<()> {
        for (index, name) in names.iter().enumerate() {
            let entry = rustix::fs::statat(&dirs[index], name, AtFlags::SYMLINK_NOFOLLOW)?;
            let held = rustix::fs::fstat(&dirs[index + 1])?;
            if entry.st_dev != held.st_dev || entry.st_ino != held.st_ino {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "directory changed during atomic write",
                ));
            }
        }
        Ok(())
    };
    verify()?;
    let parent = dirs.last().expect("final directory descriptor");
    set_file_mode(parent, 0o700)?;
    before_publish()?;
    verify()?;
    for (name, contents, mode) in files {
        verify()?;
        let (temp_name, mut temp) = loop {
            let temp_name = format!(
                ".lane-guard-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            );
            match openat(
                parent,
                temp_name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(fd) => break (temp_name, File::from(fd)),
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let written = (|| -> io::Result<()> {
            fault(Step::Write)?;
            io::Write::write_all(&mut temp, contents)?;
            fault(Step::Mode)?;
            set_file_mode(&temp, *mode)?;
            fault(Step::Sync)?;
            temp.sync_all()?;
            verify()?;
            fault(Step::Rename)?;
            renameat(parent, temp_name.as_str(), parent, *name)?;
            fault(Step::FsyncDir)?;
            parent.sync_all()?;
            verify()
        })();
        let _ = unlinkat(parent, temp_name.as_str(), AtFlags::empty());
        written?;
    }
    parent.sync_all()?;
    verify()
}

/// Remove a directory tree strictly below `root` without following symlinks,
/// including in absolute ancestors. Missing directories return `false`.
/// Afterwards remove empty parents up to, but excluding, `root`.
/// Descriptor-relative operations prevent replaced ancestors redirecting deletes;
/// detected directory replacements or symlinks cause an error.
pub fn remove_dir_tree_nofollow(path: &Path, root: &Path) -> io::Result<bool> {
    use rustix::fs::{open, openat, unlinkat, AtFlags, Mode, OFlags};
    use std::path::Component;

    if !root.is_absolute()
        || !path.starts_with(root)
        || path == root
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cleanup path escapes root",
        ));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dirs = vec![open("/", flags, Mode::empty())?];
    let mut names = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let parent = dirs.last().expect("root descriptor");
        match openat(parent, name, flags, Mode::empty()) {
            Ok(child) => dirs.push(child),
            Err(rustix::io::Errno::NOENT) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        names.push(name);
    }
    let verify = || -> io::Result<()> {
        for (index, name) in names.iter().enumerate() {
            verify_directory_entry(&dirs[index], name, &dirs[index + 1])?;
        }
        Ok(())
    };
    verify()?;
    remove_directory_contents(dirs.last().expect("task descriptor"), &verify)?;
    verify()?;
    let last = names.len() - 1;
    unlinkat(&dirs[last], names[last], AtFlags::REMOVEDIR)?;
    let root_depth = root
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    for index in (root_depth..last).rev() {
        verify_directory_entry(&dirs[index], names[index], &dirs[index + 1])?;
        match unlinkat(&dirs[index], names[index], AtFlags::REMOVEDIR) {
            Ok(()) => {}
            Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

fn verify_directory_entry(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    child: &std::os::fd::OwnedFd,
) -> io::Result<()> {
    use rustix::fs::{fstat, statat, AtFlags, FileType};
    let entry = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let held = fstat(child)?;
    if FileType::from_raw_mode(entry.st_mode) != FileType::Directory
        || entry.st_dev != held.st_dev
        || entry.st_ino != held.st_ino
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory changed during cleanup",
        ));
    }
    Ok(())
}

fn remove_directory_contents(
    directory: &std::os::fd::OwnedFd,
    verify: &dyn Fn() -> io::Result<()>,
) -> io::Result<()> {
    use rustix::fs::{openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags};
    use std::os::unix::ffi::OsStrExt;
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = std::ffi::OsStr::from_bytes(bytes);
        verify()?;
        let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(info.st_mode) {
            FileType::Directory => {
                let child = openat(
                    directory,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                let verify_child = || {
                    verify()?;
                    verify_directory_entry(directory, name, &child)
                };
                remove_directory_contents(&child, &verify_child)?;
                verify_child()?;
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            }
            FileType::Symlink => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "symlink on cleanup path",
                ))
            }
            _ => {
                verify()?;
                unlinkat(directory, name, AtFlags::empty())?;
            }
        }
    }
    Ok(())
}

/// fsync `dir` so a create, rename, or unlink inside it is durable once this
/// returns. Pairs with [`write_atomic`] and [`write_atomic_with_mode`],
/// which call this after their rename.
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Creates a brand-new file at `path`, mode `0600`, and writes `contents`
/// to it — refusing (`ErrorKind::AlreadyExists`) if anything is already
/// there, including a symlink, since `O_CREAT | O_EXCL` rejects the open
/// on the directory entry itself regardless of what it resolves to.
///
/// For a pre-overwrite backup copy made *before* the live file is
/// touched, where a partial write is simply re-run rather than
/// load-bearing: unlike [`write_atomic`] this is not a crash-atomic
/// temp-file-then-rename, and the mode is set at creation — not chmod'd
/// after — so there is no window where the file is readable by group or
/// other.
pub fn create_owner_read_write_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = open_new_owner_read_write_only(path)?;
    io::Write::write_all(&mut file, contents)?;
    file.sync_all()
}

#[cfg(unix)]
fn open_new_owner_read_write_only(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_new_owner_read_write_only(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_file_mode(_file: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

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
    fn with_fault<T>(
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

    /// A hook failing only the `nth` (0-based) occurrence of `step`.
    fn fail_at(step: Step, nth: usize) -> impl FnMut(Step) -> io::Result<()> {
        let mut seen = 0;
        move |at| {
            if at != step {
                return Ok(());
            }
            seen += 1;
            if seen == nth + 1 {
                Err(io::Error::other(format!("injected {step:?} failure")))
            } else {
                Ok(())
            }
        }
    }

    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn write_atomic_new_publishes_complete_private_file_without_temps() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("state.json");
        write_atomic_new(&path, |file| {
            io::Write::write_all(file, b"{\"complete\":true}\n")?;
            assert!(!path.exists());
            Ok(())
        })
        .unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"{\"complete\":true}\n");
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(metadata.nlink(), 1);
        assert_eq!(entries(&root), vec![std::ffi::OsString::from("state.json")]);
    }

    #[test]
    fn write_atomic_new_refuses_existing_entries_without_temps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("state.json");
        fs::write(&path, b"old").unwrap();
        let error = write_atomic_new(&path, |file| io::Write::write_all(file, b"new")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"old");

        fs::remove_file(&path).unwrap();
        let nowhere = root.join("nowhere");
        std::os::unix::fs::symlink(&nowhere, &path).unwrap();
        let error = write_atomic_new(&path, |file| io::Write::write_all(file, b"new")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_link(&path).unwrap(), nowhere);
        assert!(!nowhere.exists());
        assert_eq!(entries(&root), vec![std::ffi::OsString::from("state.json")]);
    }

    #[test]
    fn write_atomic_new_falls_back_when_rename_is_unsupported() {
        use rustix::io::Errno;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        for errno in [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            let path = root.join("state.json");
            let synced_root = root.clone();
            with_fault(
                move |step| {
                    if step == Step::FsyncDir {
                        assert_eq!(
                            entries(&synced_root),
                            vec![std::ffi::OsString::from("state.json")]
                        );
                        assert_eq!(
                            fs::metadata(synced_root.join("state.json"))
                                .unwrap()
                                .nlink(),
                            1
                        );
                    }
                    Ok(())
                },
                || {
                    write_atomic_new_with_publish(
                        &path,
                        |file| {
                            assert!(!path.exists());
                            io::Write::write_all(file, b"whole")
                        },
                        |_, _| Err(errno.into()),
                        |from, to| fs::hard_link(from, to),
                    )
                    .unwrap();
                },
            );
            assert_eq!(fs::read(&path).unwrap(), b"whole");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(entries(&root), vec![std::ffi::OsString::from("state.json")]);
        }
    }

    #[test]
    fn write_atomic_new_retries_unlink_and_keeps_publication_on_cleanup_failure() {
        use std::cell::Cell;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::rc::Rc;

        for retry_fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            let path = root.join("state.json");
            let synced = Rc::new(Cell::new(false));
            let observed_sync = Rc::clone(&synced);
            let synced_path = path.clone();
            let retried = Cell::new(false);
            with_fault(
                move |step| {
                    if step == Step::FsyncDir {
                        observed_sync.set(true);
                        assert_eq!(
                            fs::metadata(&synced_path).unwrap().nlink(),
                            if retry_fails { 2 } else { 1 }
                        );
                    }
                    Ok(())
                },
                || {
                    write_atomic_new_with_cleanup(
                        &path,
                        |file| io::Write::write_all(file, b"whole"),
                        |_, _| Err(rustix::io::Errno::INVAL.into()),
                        |from, to| fs::hard_link(from, to),
                        |tmp| {
                            // Keep the name to model close failing to unlink it.
                            let (file, _) = tmp.keep().unwrap();
                            drop(file);
                            Err(io::Error::other("injected unlink failure"))
                        },
                        |temp| {
                            assert!(!retried.replace(true), "unlink retried more than once");
                            if retry_fails {
                                Err(io::Error::other("injected retry failure"))
                            } else {
                                fs::remove_file(temp)
                            }
                        },
                    )
                    .unwrap();
                },
            );
            assert!(retried.get());
            assert!(synced.get(), "cleanup failure skipped directory sync");
            assert_eq!(fs::read(&path).unwrap(), b"whole");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let names = entries(&root);
            assert_eq!(names.len(), if retry_fails { 2 } else { 1 });
            if retry_fails {
                assert!(names[0].as_encoded_bytes().starts_with(b".tmp"));
            }
        }
    }

    #[test]
    fn write_atomic_new_fallback_refuses_existing_entries_without_temps() {
        use rustix::io::Errno;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.join("state.json");
        let nowhere = root.join("nowhere");
        for symlink in [false, true] {
            if symlink {
                fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink(&nowhere, &path).unwrap();
            } else {
                fs::write(&path, b"old").unwrap();
            }
            let error = write_atomic_new_with_publish(
                &path,
                |file| io::Write::write_all(file, b"new"),
                |_, _| Err(Errno::INVAL.into()),
                |from, to| fs::hard_link(from, to),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
            if symlink {
                assert_eq!(fs::read_link(&path).unwrap(), nowhere);
                assert!(!nowhere.exists());
            } else {
                assert_eq!(fs::read(&path).unwrap(), b"old");
            }
            assert_eq!(entries(&root), vec![std::ffi::OsString::from("state.json")]);
        }
    }

    #[test]
    fn write_atomic_new_reports_unsupported_publish_with_path() {
        use rustix::io::Errno;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.join("state.json");
        for errno in [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS] {
            let error = write_atomic_new_with_publish(
                &path,
                |file| io::Write::write_all(file, b"whole"),
                |_, _| Err(Errno::INVAL.into()),
                |_, _| Err(errno.into()),
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            let message = error.to_string();
            assert!(message.contains(path.to_str().unwrap()), "{message}");
            assert!(message.contains("filesystem can't publish"), "{message}");
            assert!(message.contains("without replacing"), "{message}");
            assert!(entries(&root).is_empty());
        }
    }

    #[test]
    fn write_atomic_new_does_not_fall_back_for_other_rename_errors() {
        use rustix::io::Errno;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        for errno in [Errno::EXIST, Errno::ACCESS, Errno::IO] {
            let error = write_atomic_new_with_publish(
                &root.join("state.json"),
                |file| io::Write::write_all(file, b"whole"),
                |_, _| Err(errno.into()),
                |_, _| panic!("unexpected hard-link fallback for {errno}"),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno.raw_os_error()));
            assert!(entries(&root).is_empty());
        }
    }

    #[test]
    fn write_atomic_new_failures_leave_absent_or_complete_destination() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("state.json");
        let error = write_atomic_new(&path, |file| {
            io::Write::write_all(file, b"partial")?;
            Err(io::Error::other("injected write failure"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("injected write failure"));
        assert!(entries(&root).is_empty());

        for step in [Step::Write, Step::Mode, Step::Sync, Step::Rename] {
            with_fault(fail_at(step, 0), || {
                assert!(
                    write_atomic_new(&path, |file| io::Write::write_all(file, b"whole")).is_err()
                );
            });
            assert!(!path.exists(), "destination published before {step:?}");
            assert!(entries(&root).is_empty(), "temp left after {step:?}");
        }
        with_fault(fail_at(Step::FsyncDir, 0), || {
            assert!(write_atomic_new(&path, |file| io::Write::write_all(file, b"whole")).is_err());
        });
        assert_eq!(fs::read(&path).unwrap(), b"whole");
        assert_eq!(entries(&root), vec![std::ffi::OsString::from("state.json")]);
    }

    #[test]
    fn nofollow_cleanup_trims_empty_parents_but_keeps_root_and_neighbors() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap().join("lane-guard");
        let path = root.join("project/tasks/task");
        fs::create_dir_all(path.join("guard-bin")).unwrap();
        fs::write(path.join("guard-bin/wrapper"), "guard").unwrap();
        fs::write(root.join("neighbor"), "keep").unwrap();
        assert!(remove_dir_tree_nofollow(&path, &root).unwrap());
        assert!(!root.join("project").exists());
        assert_eq!(fs::read_to_string(root.join("neighbor")).unwrap(), "keep");
        assert!(!remove_dir_tree_nofollow(&path, &root).unwrap());
        assert!(remove_dir_tree_nofollow(&root, &root).is_err());
        assert!(remove_dir_tree_nofollow(&root.join("../neighbor"), &root).is_err());
        assert!(remove_dir_tree_nofollow(sandbox.path(), &root).is_err());
    }

    #[test]
    fn nofollow_batch_creates_and_regenerates_with_modes_and_no_temps() {
        use std::os::unix::fs::PermissionsExt;
        let sandbox = tempfile::tempdir().unwrap();
        let dir = sandbox.path().canonicalize().unwrap().join("new/task/bin");
        for contents in [b"old".as_slice(), b"new".as_slice()] {
            write_atomic_files_nofollow(&dir, &[("tool", contents, 0o755)]).unwrap();
            assert_eq!(fs::read(dir.join("tool")).unwrap(), contents);
            assert_eq!(
                fs::metadata(dir.join("tool")).unwrap().permissions().mode() & 0o777,
                0o755
            );
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        }
    }

    #[test]
    fn nofollow_batch_refuses_symlinks_in_any_component() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for dir in [link.clone(), link.join("nested/bin")] {
            assert!(write_atomic_files_nofollow(&dir, &[("tool", b"changed", 0o755)]).is_err());
        }
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    }

    /// Swap either the final directory or an ancestor after it has been opened.
    /// Both a real replacement and a symlink must refuse before temp creation,
    /// leaving the original file and the replacement target unchanged.
    #[test]
    fn nofollow_batch_refuses_directory_swaps_without_redirecting_writes() {
        for ancestor in [false, true] {
            for symlink in [false, true] {
                let sandbox = tempfile::tempdir().unwrap();
                let root = sandbox.path().canonicalize().unwrap();
                let dir = root.join("parent/bin");
                write_atomic_files_nofollow(&dir, &[("tool", b"original", 0o755)]).unwrap();
                let swapped = if ancestor {
                    root.join("parent")
                } else {
                    dir.clone()
                };
                let moved = root.join("moved");
                let target = root.join("target");
                fs::create_dir(&target).unwrap();
                let replacement_bin = if ancestor {
                    target.join("bin")
                } else {
                    target.clone()
                };
                fs::create_dir_all(&replacement_bin).unwrap();
                fs::write(replacement_bin.join("tool"), b"victim").unwrap();
                let error =
                    write_atomic_files_nofollow_hook(&dir, &[("tool", b"changed", 0o755)], || {
                        fs::rename(&swapped, &moved)?;
                        if symlink {
                            std::os::unix::fs::symlink(&target, &swapped)?;
                        } else {
                            fs::rename(&target, &swapped)?;
                        }
                        Ok(())
                    })
                    .unwrap_err();
                assert!(error.to_string().contains("directory changed"), "{error}");
                let original_bin = if ancestor { moved.join("bin") } else { moved };
                let replacement_bin = if ancestor {
                    swapped.join("bin")
                } else {
                    swapped
                };
                assert_eq!(fs::read(original_bin.join("tool")).unwrap(), b"original");
                assert_eq!(fs::read(replacement_bin.join("tool")).unwrap(), b"victim");
                assert_eq!(fs::read_dir(original_bin).unwrap().count(), 1);
                assert_eq!(fs::read_dir(replacement_bin).unwrap().count(), 1);
            }
        }
    }

    #[test]
    fn nofollow_batch_replaces_file_symlink_without_touching_target() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let target = root.join("target");
        fs::write(&target, b"victim").unwrap();
        let dir = root.join("bin");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("tool")).unwrap();
        write_atomic_files_nofollow(&dir, &[("tool", b"wrapper", 0o755)]).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"victim");
        assert_eq!(fs::read(dir.join("tool")).unwrap(), b"wrapper");
        assert!(!fs::symlink_metadata(dir.join("tool")).unwrap().is_symlink());
    }

    #[test]
    fn nofollow_batch_refuses_relative_paths_and_escaping_names() {
        let sandbox = tempfile::tempdir().unwrap();
        let dir = sandbox.path().canonicalize().unwrap();
        assert!(write_atomic_files_nofollow(Path::new("relative/bin"), &[]).is_err());
        for name in ["", ".", "..", "../tool", "/tool", "nested/tool"] {
            assert!(write_atomic_files_nofollow(&dir, &[(name, b"x", 0o755)]).is_err());
        }
    }

    #[test]
    fn creates_the_file_with_the_given_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");

        write_atomic(&path, b"{\"a\":1}\n").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":1}\n");
    }

    #[test]
    #[cfg(unix)]
    fn writes_the_file_at_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");

        write_atomic(&path, b"{}").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn replaces_existing_contents_wholesale_with_no_leftover_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");

        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second-and-longer-replacement").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"second-and-longer-replacement");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "store.json")
            .collect();
        assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    }

    #[test]
    fn fsync_dir_succeeds_on_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        fsync_dir(dir.path()).unwrap();
    }

    #[test]
    fn rejects_a_path_with_no_parent() {
        let err = write_atomic(Path::new(""), b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn write_atomic_with_mode_rejects_a_path_with_no_parent() {
        let err = write_atomic_with_mode(Path::new(""), b"x", 0o700).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// Card `20261206-b-c52281`: the target mode must be applied on the
    /// open temp file *before* `persist` (rename), so the published inode
    /// already carries it from the instant it appears at `path`.
    /// Falsifier: move `set_file_mode` after `tmp.persist(path)` and the
    /// `before_persist` observation sees `0o600` instead of the target
    /// mode.
    #[test]
    #[cfg(unix)]
    fn write_atomic_with_mode_sets_mode_before_persist() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target");
        write_atomic(&path, b"old").unwrap();

        for target_mode in [0o700, 0o644, 0o444] {
            let mut observed_pre_persist = None;
            write_atomic_with_mode_hook(&path, b"new", target_mode, |tmp| {
                // Before persist, the temp inode already has `target_mode`
                // on both the open fd and its directory entry.
                let fd_mode = tmp.as_file().metadata()?.permissions().mode() & 0o7777;
                let path_mode = fs::metadata(tmp.path())?.permissions().mode() & 0o7777;
                assert_eq!(fd_mode, path_mode);
                observed_pre_persist = Some(fd_mode);
                Ok(())
            })
            .unwrap();

            assert_eq!(
                observed_pre_persist,
                Some(target_mode),
                "temp file mode before persist did not match {target_mode:o}"
            );
            assert_eq!(fs::read(&path).unwrap(), b"new");
            let published_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(
                published_mode, target_mode,
                "published inode mode was {published_mode:o}, expected {target_mode:o}"
            );
        }

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "target")
            .collect();
        assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    }

    #[test]
    #[cfg(unix)]
    fn create_owner_read_write_only_writes_contents_at_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.toml");

        create_owner_read_write_only(&path, b"the original").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"the original");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn create_owner_read_write_only_refuses_an_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.toml");
        fs::write(&path, "already here").unwrap();

        let err = create_owner_read_write_only(&path, b"new").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&path).unwrap(), "already here");
    }

    #[test]
    #[cfg(unix)]
    fn create_owner_read_write_only_refuses_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.toml");
        fs::write(&target, "victim").unwrap();
        let link = dir.path().join("backup.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = create_owner_read_write_only(&link, b"new").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&target).unwrap(), "victim");
    }

    #[test]
    #[cfg(unix)]
    fn write_atomic_onto_a_directory_fails_the_rename_and_leaves_it_and_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inside"), b"keep me").unwrap();

        let err = write_atomic(&path, b"new").unwrap_err();

        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::ISDIR.raw_os_error()),
            "{err}"
        );
        assert!(fs::symlink_metadata(&path).unwrap().is_dir());
        assert_eq!(fs::read(path.join("inside")).unwrap(), b"keep me");
        assert_eq!(entries(&path), ["inside"]);
        assert_eq!(entries(dir.path()), ["store.json"]);
    }

    /// Every step up to and including the rename can fail without the
    /// destination ever seeing the new bytes or mode, and the temp file
    /// is removed on the way out.
    #[test]
    #[cfg(unix)]
    fn write_atomic_failures_up_to_the_rename_keep_the_old_file_and_no_temp() {
        use std::os::unix::fs::PermissionsExt;

        for step in [Step::Write, Step::Mode, Step::Sync, Step::Rename] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("store.json");
            write_atomic(&path, b"old").unwrap();

            let err = with_fault(fail_at(step, 0), || {
                write_atomic_with_mode(&path, b"new-and-longer", 0o644)
            })
            .unwrap_err();

            assert_eq!(err.to_string(), format!("injected {step:?} failure"));
            assert_eq!(fs::read(&path).unwrap(), b"old", "{step:?}");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600,
                "{step:?}"
            );
            assert_eq!(entries(dir.path()), ["store.json"], "{step:?}");
        }
    }

    /// A failed directory fsync comes after the rename: the whole new file
    /// is already published, never a torn one, and the error still reaches
    /// the caller so it knows durability is unconfirmed.
    #[test]
    fn write_atomic_directory_fsync_failure_is_reported_after_a_whole_publish() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        write_atomic(&path, b"old").unwrap();

        let err = with_fault(fail_at(Step::FsyncDir, 0), || {
            write_atomic(&path, b"new-and-longer")
        })
        .unwrap_err();

        assert_eq!(err.to_string(), "injected FsyncDir failure");
        assert_eq!(fs::read(&path).unwrap(), b"new-and-longer");
        assert_eq!(entries(dir.path()), ["store.json"]);
    }

    /// The documented partial publication, made explicit: files are
    /// published one at a time, so a failure on the second file leaves the
    /// first one already replaced. The failed file keeps its old bytes
    /// unless its own rename already happened, its temp is removed, and
    /// nothing outside the target directory changes.
    #[test]
    fn nofollow_batch_failure_on_a_later_file_keeps_earlier_publications_and_no_temp() {
        for step in [
            Step::Write,
            Step::Mode,
            Step::Sync,
            Step::Rename,
            Step::FsyncDir,
        ] {
            let sandbox = tempfile::tempdir().unwrap();
            let root = sandbox.path().canonicalize().unwrap();
            let dir = root.join("bin");
            let neighbor = root.join("neighbor");
            fs::create_dir(&neighbor).unwrap();
            fs::write(neighbor.join("second"), b"neighbor").unwrap();
            write_atomic_files_nofollow(
                &dir,
                &[("first", b"old-1", 0o644), ("second", b"old-2", 0o644)],
            )
            .unwrap();

            let err = with_fault(fail_at(step, 1), || {
                write_atomic_files_nofollow(
                    &dir,
                    &[("first", b"new-1", 0o755), ("second", b"new-2", 0o755)],
                )
            })
            .unwrap_err();

            assert_eq!(err.to_string(), format!("injected {step:?} failure"));
            assert_eq!(fs::read(dir.join("first")).unwrap(), b"new-1", "{step:?}");
            let second: &[u8] = if step == Step::FsyncDir {
                b"new-2"
            } else {
                b"old-2"
            };
            assert_eq!(fs::read(dir.join("second")).unwrap(), second, "{step:?}");
            assert_eq!(entries(&dir), ["first", "second"], "{step:?}");
            assert_eq!(fs::read(neighbor.join("second")).unwrap(), b"neighbor");
            assert_eq!(entries(&root), ["bin", "neighbor"], "{step:?}");
        }
    }

    /// The doc's concurrent-rename case mid-batch: the directory is swapped
    /// for a replacement while the second file is being written. The batch
    /// refuses, the first file stays published in the original (moved)
    /// directory, the second file's temp is removed there, and the
    /// replacement directory is never written.
    #[test]
    fn nofollow_batch_swap_mid_batch_refuses_with_partial_publication_in_the_original() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let dir = root.join("parent/bin");
        write_atomic_files_nofollow(
            &dir,
            &[("first", b"old-1", 0o644), ("second", b"old-2", 0o644)],
        )
        .unwrap();
        let moved = root.join("moved");
        let replacement = root.join("replacement");
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join("first"), b"victim-1").unwrap();
        fs::write(replacement.join("second"), b"victim-2").unwrap();

        let (swap_dir, swap_moved, swap_replacement) =
            (dir.clone(), moved.clone(), replacement.clone());
        let mut writes = 0;
        let err = with_fault(
            move |step| {
                if step == Step::Write {
                    writes += 1;
                    if writes == 2 {
                        fs::rename(&swap_dir, &swap_moved)?;
                        fs::rename(&swap_replacement, &swap_dir)?;
                    }
                }
                Ok(())
            },
            || {
                write_atomic_files_nofollow(
                    &dir,
                    &[("first", b"new-1", 0o755), ("second", b"new-2", 0o755)],
                )
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("directory changed"), "{err}");
        assert_eq!(fs::read(moved.join("first")).unwrap(), b"new-1");
        assert_eq!(fs::read(moved.join("second")).unwrap(), b"old-2");
        assert_eq!(entries(&moved), ["first", "second"]);
        assert_eq!(fs::read(dir.join("first")).unwrap(), b"victim-1");
        assert_eq!(fs::read(dir.join("second")).unwrap(), b"victim-2");
        assert_eq!(entries(&dir), ["first", "second"]);
    }

    /// Extends `nofollow_batch_refuses_symlinks_in_any_component` from the
    /// first and final components to every one: a symlink at any depth of
    /// `tree/a/b/c/bin` is refused even though the target holds the rest of
    /// the path, so following it would have succeeded.
    #[test]
    fn nofollow_batch_refuses_a_symlink_at_every_intermediate_component() {
        use std::os::unix::fs::PermissionsExt;

        let components = ["a", "b", "c", "bin"];
        for linked in 0..components.len() {
            let sandbox = tempfile::tempdir().unwrap();
            let root = sandbox.path().canonicalize().unwrap();
            let real: PathBuf = components[..linked]
                .iter()
                .fold(root.join("tree"), |path, name| path.join(name));
            fs::create_dir_all(&real).unwrap();
            let target = root.join("target");
            let resolved: PathBuf = components[linked + 1..]
                .iter()
                .fold(target.clone(), |path, name| path.join(name));
            fs::create_dir_all(&resolved).unwrap();
            fs::set_permissions(&resolved, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&target, real.join(components[linked])).unwrap();
            let dir = components
                .iter()
                .fold(root.join("tree"), |path, name| path.join(name));

            // Refused while walking the components, before any descriptor
            // on the target is held, not only by the later identity check.
            let err = write_atomic_files_nofollow(&dir, &[("tool", b"changed", 0o755)])
                .expect_err("followed a symlink");
            assert!(
                err.to_string().contains("not a real directory"),
                "component {linked}: {err}"
            );
            assert!(entries(&resolved).is_empty(), "component {linked}");
            assert_eq!(
                fs::metadata(&resolved).unwrap().permissions().mode() & 0o777,
                0o755,
                "component {linked}"
            );
        }
    }
    #[test]
    fn migration_target_requires_a_regular_file_and_matching_owner() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "original").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        validate_migration_target(&metadata, metadata.uid()).unwrap();
        let error =
            validate_migration_target(&metadata, metadata.uid().wrapping_add(1)).unwrap_err();
        assert!(error.to_string().contains("owned by the current user"));
        assert!(open_owned_regular(dir.path())
            .unwrap_err()
            .to_string()
            .contains("regular file"));
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
    }
}
