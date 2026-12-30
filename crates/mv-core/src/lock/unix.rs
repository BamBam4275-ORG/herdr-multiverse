//! Unix lock filesystem and flock operations.

use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn check_supported() -> io::Result<()> {
    Ok(())
}

pub(super) fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    match flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        // EWOULDBLOCK equals EAGAIN on the supported Unix targets.
        // EACCES also covers systems with mandatory locking enabled.
        Err(Errno::AGAIN) | Err(Errno::ACCESS) => Ok(false),
        Err(errno) => Err(io::Error::from(errno)),
    }
}

pub(super) fn try_lock_shared(file: &File) -> io::Result<bool> {
    match flock(file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => Ok(true),
        Err(Errno::AGAIN) | Err(Errno::ACCESS) => Ok(false),
        Err(errno) => Err(io::Error::from(errno)),
    }
}

pub(super) fn probe_shared(file: &File) -> io::Result<()> {
    flock(file, FlockOperation::NonBlockingLockShared).map_err(io::Error::from)
}

pub(super) fn unlock(file: &File) -> io::Result<()> {
    flock(file, FlockOperation::Unlock).map_err(io::Error::from)
}

pub(super) fn create_private_dir_all(parent: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    builder.create(parent)
}

/// Open (creating if needed) the lock file itself, refusing to follow a
/// symlink at `path` on unix (`O_NOFOLLOW`, which fails with `ELOOP`), so a
/// symlink swapped in after a caller's own lexical check cannot redirect
/// the lock — or its mode change — onto another file. The `0600` mode is
/// applied to the opened descriptor (`fchmod`), never by path, and is
/// best-effort: a filesystem that refuses it still gets a working lock.
///
/// The file is opened read + append and is neither truncated nor locked
/// here: [`super::acquire`] flocks it, and a caller that keeps its own lock
/// (`mv-state`'s non-blocking sweep lock, say) can reuse this opener and
/// then truncate (`set_len(0)`) before writing a marker through the
/// returned descriptor. Missing parent directories are not created.
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    use rustix::fs::{fchmod, Mode, OFlags};
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let _ = fchmod(&file, Mode::from_raw_mode(0o600));
    Ok(file)
}

pub(super) fn set_owner_only(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

pub(super) fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(dir)
}

// These leaves keep the Unix path-text key and filesystem behavior intact.
pub(super) type LockKey = PathBuf;

pub(super) struct KeyProbe {
    pub key: LockKey,
}

pub(super) fn reentry_key(path: &Path) -> io::Result<Option<KeyProbe>> {
    Ok(Some(KeyProbe {
        key: path.to_path_buf(),
    }))
}

pub(super) fn lock_key(path: &Path, _file: &File) -> io::Result<LockKey> {
    Ok(path.to_path_buf())
}

pub(super) fn verify_name(_file: &File, _path: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) fn prepare_parent(parent: &Path) -> io::Result<()> {
    fs::create_dir_all(parent)?;
    set_owner_only(parent)
}

pub(super) fn create_ticket(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

pub(super) fn open_ticket(path: &Path) -> io::Result<File> {
    File::open(path)
}

pub(super) fn remove_ticket(path: &Path, _file: &File) -> io::Result<()> {
    fs::remove_file(path)
}

// Preserve the existing best-effort Unix ticket hold.
pub(super) fn hold_ticket(file: &File) -> io::Result<()> {
    let _ = try_lock_exclusive(file);
    Ok(())
}
