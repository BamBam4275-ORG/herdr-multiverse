//! The parts of the lane store that ask a Unix system directly.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use mv_core::atomic::write_atomic_with_mode;
use mv_core::secure_open::file_stamp;

use super::*;

/// Who owns what this process creates.
pub(super) fn current_user() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// A `core.hooksPath` that holds no hook.
pub(super) fn no_hooks_path() -> io::Result<String> {
    Ok("/dev/null".into())
}

/// Whether this system has all that removing a lane needs.
pub(super) fn can_remove_lanes() -> Result<()> {
    Ok(())
}

/// Makes the name `link` lead to `target`.
pub(super) fn redirect(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// The worktree lock file, opened to note the holder's pid in it.
pub(super) fn open_pid_file(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

/// A private temporary folder for the gitleaks overlay.
pub(super) fn gitleaks_overlay_dir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("mv-gitleaks-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// Restrict the overlay directory before creating any config contents.
pub(super) fn write_gitleaks_overlay(dir: &Path, contents: &[u8]) -> io::Result<()> {
    private_dir(dir)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("config.toml"))?;
    // Creation modes are masked by umask; restore owner access explicitly.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)
}

/// [`write_atomic_with_mode`], preserving the permission bits a regular
/// file already at `path` had so the mode is part of the atomic commit:
/// a concurrent reader sees either the old bytes or the new ones — never
/// a truncated file and never a transient `0600` mode — and a crash
/// cannot leave `path` with the wrong permissions. A missing file, or a
/// symlink (replaced, never followed), uses `0600`.
pub(super) fn write_atomic_keeping_mode(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mode = fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .map(|meta| meta.permissions().mode() & 0o7777)
        .unwrap_or(0o600);
    write_atomic_with_mode(path, contents, mode)
}

/// Open every ancestor relative to a pinned directory, refusing symlinks.
/// Recursion also uses directory handles, so renaming/replacing an ancestor
/// cannot redirect an unlink into a symlink target outside the owner.
pub(super) fn deep_prune_remove(path: &Path, root: &Path) -> Result<()> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| WorktreeError::Refused("cleanup path escapes root".into()))?;
    let mut directory = open(root, flags, Mode::empty()).map_err(io::Error::from)?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(WorktreeError::Refused("cleanup path escapes root".into()));
        };
        if components.peek().is_none() {
            deep_prune_remove_at(&directory, name)?;
        } else {
            directory = openat(&directory, name, flags, Mode::empty()).map_err(io::Error::from)?;
        }
    }
    Ok(())
}

fn deep_prune_remove_at(parent: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) -> io::Result<()> {
    use rustix::fs::{openat, statat, unlinkat, AtFlags, FileType, Mode, OFlags};
    let info = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
        let child = openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        deep_prune_remove_opened(parent, name, &child)?;
    } else {
        unlinkat(parent, name, AtFlags::empty())?;
    }
    Ok(())
}

/// Empties the directory already open as `child`, then removes its `name`
/// from `parent` with `rmdir` only: a file or symlink that has taken the
/// name since the open is an error, never deleted.
fn deep_prune_remove_opened(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    child: &std::os::fd::OwnedFd,
) -> io::Result<()> {
    use rustix::fs::{unlinkat, AtFlags, Dir};
    use std::os::unix::ffi::OsStrExt;
    for entry in Dir::read_from(child)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            deep_prune_remove_at(child, std::ffi::OsStr::from_bytes(name))?;
        }
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

/// [`deep_prune_newest_mtime`] of a directory already open, read through its
/// handle so a swapped path cannot point the walk anywhere else.
fn deep_prune_newest_mtime_at(directory: &std::os::fd::OwnedFd) -> io::Result<SystemTime> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
    let mut newest = File::from(directory.try_clone()?).metadata()?.modified()?;
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let modified = if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
            let child = openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            deep_prune_newest_mtime_at(&child)?
        } else {
            // The integer types of these fields differ between platforms.
            let seconds = u64::try_from(i128::from(info.st_mtime)).unwrap_or(0);
            let nanos = u32::try_from(i128::from(info.st_mtime_nsec)).unwrap_or(0);
            UNIX_EPOCH + Duration::new(seconds, nanos)
        };
        newest = newest.max(modified);
    }
    Ok(newest)
}

/// Removes every regenerable cache tree from the quarantine copy at `copy`,
/// and nothing else: the directories that [`rescue_skip`] calls
/// `Regenerable`, the same ones rescue skips. A regular file or symlink with
/// a cache's name is not a cache tree, so it stays. Every step is relative
/// to a directory handle opened without following symlinks, as in
/// [`deep_prune_remove`], and a cache is emptied through the same handle that
/// proved it is a directory: an entry swapped for a file or symlink after its
/// lstat is left alone. One cache that cannot be removed does not stop the
/// rest; the first error is returned.
///
/// Nothing inside a git repository is touched: a `target` there can be tracked
/// source, or a part of a ref's name. A cache with a repository somewhere in
/// it stays whole.
pub(super) fn drop_quarantined_caches(copy: &Path) -> io::Result<()> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = open(copy, flags, Mode::empty())?;
    drop_quarantined_caches_at(&root, copy, Path::new(""))
}

fn drop_quarantined_caches_at(
    directory: &std::os::fd::OwnedFd,
    path: &Path,
    relative: &Path,
) -> io::Result<()> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt;
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(std::ffi::OsStr::from_bytes(name).to_os_string());
        }
    }
    if repository_kind(&names).is_some() {
        return Ok(());
    }
    let held = File::from(directory.try_clone()?);
    // `prune_quarantine` ages a copy by its newest mtime, directories and
    // caches included. Carry the newest one dropped here onto this
    // directory, so the files left keep the retention they already had.
    let mut newest = Some(held.metadata()?.modified()?);
    let mut dropped = false;
    let mut failed = None;
    for name in names {
        let kind = match statat(directory, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => FileType::from_raw_mode(info.st_mode),
            Err(error) => {
                failed = failed.or(Some(io::Error::from(error)));
                continue;
            }
        };
        if kind != FileType::Directory {
            continue;
        }
        let child = join_relative(relative, &name);
        let regenerable = match rescue_skip(&name, &child, true) {
            RescueSkip::Excluded => continue,
            RescueSkip::Regenerable => true,
            RescueSkip::None => false,
        };
        #[cfg(test)]
        race_window(RaceWindow::BeforeOpen, &path.join(&name));
        let opened = match openat(
            directory,
            name.as_os_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(opened) => opened,
            // No longer a directory, so no longer a cache: leave it.
            Err(Errno::NOTDIR | Errno::LOOP) => continue,
            Err(error) => {
                failed = failed.or(Some(io::Error::from(error)));
                continue;
            }
        };
        #[cfg(test)]
        race_window(RaceWindow::AfterOpen, &path.join(&name));
        let result = if regenerable {
            match holds_repository_at(&opened) {
                Ok(false) => {}
                Ok(true) => continue,
                Err(error) => {
                    failed = failed.or(Some(error));
                    continue;
                }
            }
            newest = newest
                .zip(deep_prune_newest_mtime_at(&opened).ok())
                .map(|(a, b)| a.max(b));
            dropped = true;
            deep_prune_remove_opened(directory, &name, &opened)
        } else {
            drop_quarantined_caches_at(&opened, &path.join(&name), &child)
        };
        if let Err(error) = result {
            failed = failed.or(Some(error));
        }
    }
    if let (true, Some(newest)) = (dropped, newest) {
        held.set_modified(newest)?;
    }
    failed.map_or(Ok(()), Err)
}

/// Whether the directory already open as `directory` is a git repository or
/// has one anywhere below it, read through handles as in
/// [`deep_prune_newest_mtime_at`].
fn holds_repository_at(directory: &std::os::fd::OwnedFd) -> io::Result<bool> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
    use std::os::unix::ffi::OsStrExt;
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(std::ffi::OsStr::from_bytes(name).to_os_string());
        }
    }
    if repository_kind(&names).is_some() {
        return Ok(true);
    }
    for name in &names {
        let info = statat(directory, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
            continue;
        }
        let child = openat(
            directory,
            name.as_os_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if holds_repository_at(&child)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuses `path` when it is a symlink or does not belong to `uid`. Git has
/// its own ownership check, which the operator's `safe.directory` can turn off.
pub(super) fn refuse_foreign(path: &Path, uid: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    let problem = if meta.file_type().is_symlink() {
        "is a symlink"
    } else if meta.uid() != uid {
        "belongs to another user"
    } else {
        return Ok(());
    };
    Err(WorktreeError::Refused(format!(
        "{} {problem}",
        path.display()
    )))
}

/// Opens `path` only if it is a regular file with one name and at most `limit`
/// bytes, and still the same file once it is open.
pub(super) fn open_unswapped(path: &Path, limit: u64) -> Result<(File, FileStamp)> {
    let before = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    if !before.is_file() || before.nlink() != 1 || before.len() > limit {
        return Err(WorktreeError::Refused(
            "expected a regular, unlinked file".into(),
        ));
    }
    let file = File::open(path).map_err(|e| io_at(path, e))?;
    let opened = file_stamp(&file)?;
    let after = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    // Re-check identity after opening: the first stat and the open are two
    // separate syscalls, so the path could have been unlinked and
    // recreated (same name, different file) in between. Comparing the
    // opened fd's own (dev, ino) against the pre-open stat, and re-reading
    // the path's current (ino, file type) afterward, catches a swap on
    // either side of the open rather than trusting either stat alone.
    if opened.dev != before.dev()
        || opened.ino != before.ino()
        || after.ino() != before.ino()
        || after.file_type().is_symlink()
    {
        return Err(WorktreeError::Refused("file changed during open".into()));
    }
    Ok((file, opened))
}

/// Opens a rescue source its caller's lstat called a file. A symlink swapped
/// in since is refused, never followed, and so is anything else whose open
/// handle is not a regular file; `NONBLOCK` keeps a FIFO from hanging the
/// open.
pub(super) fn open_rescue_source(src: &Path) -> Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    use rustix::io::Errno;
    #[cfg(test)]
    race_window(RaceWindow::BeforeOpen, src);
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match open(src, flags, Mode::empty()) {
        Ok(opened) => File::from(opened),
        Err(Errno::LOOP) => {
            let kind = fs::symlink_metadata(src)?.file_type();
            return Err(unsafe_state_artifact(src, kind));
        }
        Err(error) => return Err(io::Error::from(error).into()),
    };
    #[cfg(test)]
    race_window(RaceWindow::AfterOpen, src);
    let kind = file.metadata()?.file_type();
    if !kind.is_file() {
        return Err(unsafe_state_artifact(src, kind));
    }
    Ok(file)
}
