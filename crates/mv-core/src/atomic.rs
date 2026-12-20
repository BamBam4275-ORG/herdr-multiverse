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
    io::Write::write_all(&mut tmp, contents)?;
    set_file_mode(tmp.as_file(), mode)?;
    tmp.as_file().sync_all()?;
    before_persist(&tmp)?;
    tmp.persist(path).map_err(|e| e.error)?;

    fsync_dir(dir)?;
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
            io::Write::write_all(&mut temp, contents)?;
            set_file_mode(&temp, *mode)?;
            temp.sync_all()?;
            verify()?;
            renameat(parent, temp_name.as_str(), parent, *name)?;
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
}
