//! Private files and folders that a store keeps open or appends to. Files that
//! are written whole belong to [`crate::atomic`].
//!
//! On Unix private means mode `0600` for a file and `0700` for a folder. On
//! Windows it means a protected access list that names only the current user,
//! SYSTEM and Administrators. See `docs/architecture.md`, "Private files on
//! Windows".

use std::fs::File;
use std::io;
use std::path::Path;

/// Open `path` for reading and writing, and create it if it is missing. It is
/// private from its creation, and an existing file is made private through the
/// open handle. A link in the last component is refused; its target is not
/// touched. The folder must exist.
///
/// With `append`, a write on Unix goes to the end of the file wherever the
/// position is. Windows cannot combine that with the right to cut a file short,
/// so there a write goes to the position, which is 0 after this call: seek to
/// the end before writing, on every system. That is safe only while a lock
/// keeps other writers away.
pub fn open_file(path: &Path, append: bool) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .append(append)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(windows)]
    {
        let _ = append;
        crate::lock::open_lock_file(path)
    }
}

/// Make a file that is open for writing private, through its handle. The
/// caller has checked that it is a plain file.
///
/// Windows refuses a file that belongs to another user (other than SYSTEM or
/// Administrators), and a handle that may not change the access list: those of
/// [`open_file`] and of `folder::Folder::open_or_create_file` may.
pub fn restrict_open_file(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        crate::lock::tighten(file)
    }
}

/// Create one private folder. Its parent must exist; anything that already has
/// the name is `AlreadyExists` and stays as it is.
pub fn create_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(windows)]
    {
        mv_win::create_private_dir(path)
    }
}

/// Make sure that `path` is a folder and private. Missing folders above it are
/// created private too; existing ones above it stay as they are.
///
/// On Windows every folder on the way must be a real one on a local drive. Each
/// is opened or created below the held one above it, and the last is made private
/// through its handle, so nothing is created or changed behind a link, not even
/// behind one that is put there meanwhile. Unix follows links above `path`.
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        restrict_dir(path)
    }
    #[cfg(windows)]
    {
        crate::atomic::make_folder_private(path, true)
    }
}

/// Make an existing folder private.
///
/// Windows then works out again what the entries in it inherit. It refuses a
/// link anywhere on the way, as [`ensure_dir`] does, and a folder that belongs to
/// another user (other than SYSTEM or Administrators).
pub fn restrict_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        crate::atomic::make_folder_private(path, false)
    }
}

/// Whether the entry belongs to somebody whom this user need not trust. A link
/// is asked about itself.
///
/// On Unix that is every other user id. On Windows it is not SYSTEM and not
/// Administrators: both can change anything of this user anyway, and what a
/// program running as administrator creates can belong to the group.
pub fn belongs_to_another_user(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::symlink_metadata(path)?.uid();
        Ok(owner != rustix::process::geteuid().as_raw())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let entry = mv_win::open_for_access_query(path)?;
        Ok(matches!(
            mv_win::access_facts(entry.as_handle())?.owner,
            mv_win::Owner::Other
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Seek, SeekFrom, Write};

    /// Whether the entry is private, by what the system stores about it. An
    /// attempt to read it as somebody else would prove nothing on a build host
    /// that runs as administrator.
    fn is_private(path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path).unwrap().permissions().mode() & 0o077 == 0
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsHandle;
            let handle = mv_win::open_for_access_query(path).unwrap();
            mv_win::access_facts(handle.as_handle()).unwrap().private
        }
    }

    /// Fails if a new or an existing file stays open to others, if opening
    /// empties it, or if a caller that seeks first does not write at the end.
    #[test]
    fn an_opened_file_is_private_and_keeps_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let (new, old) = (dir.path().join("new"), dir.path().join("old"));
        fs::write(&old, "one\n").unwrap();
        for path in [&new, &old] {
            let mut file = open_file(path, true).unwrap();
            assert!(is_private(path));
            file.seek(SeekFrom::End(0)).unwrap();
            file.write_all(b"two\n").unwrap();
        }
        assert_eq!(fs::read_to_string(&new).unwrap(), "two\n");
        assert_eq!(fs::read_to_string(&old).unwrap(), "one\ntwo\n");
    }

    /// Fails if a handle for appending cannot cut off a damaged end, which a
    /// Windows handle that may only append could not.
    #[test]
    fn a_file_for_appending_can_be_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        fs::write(&path, "whole\ntorn").unwrap();
        let mut file = open_file(&path, true).unwrap();
        file.set_len(6).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"next\n").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "whole\nnext\n");
    }

    /// Fails if this user's own entry counts as foreign, on Unix also if a
    /// folder of root does not, or if a missing entry counts as either.
    #[test]
    fn only_what_somebody_else_owns_is_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(!belongs_to_another_user(dir.path()).unwrap());
        assert!(!belongs_to_another_user(&file).unwrap());
        #[cfg(unix)]
        assert_eq!(
            belongs_to_another_user(Path::new("/")).unwrap(),
            !rustix::process::geteuid().is_root()
        );
        belongs_to_another_user(&dir.path().join("missing")).unwrap_err();
    }

    /// Fails if a missing folder is created loose, if an existing leaf stays
    /// loose, or if one level is created where an entry already is.
    #[test]
    fn folders_are_private_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("one").join("two");
        ensure_dir(&leaf).unwrap();
        assert!(is_private(leaf.parent().unwrap()));
        assert!(is_private(&leaf));
        let loose = dir.path().join("loose");
        fs::create_dir(&loose).unwrap();
        fs::write(loose.join("kept"), "x").unwrap();
        ensure_dir(&loose).unwrap();
        assert!(is_private(&loose));
        assert_eq!(fs::read_to_string(loose.join("kept")).unwrap(), "x");
        let single = dir.path().join("single");
        create_dir(&single).unwrap();
        assert!(is_private(&single));
        assert_eq!(
            create_dir(&single).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            create_dir(&dir.path().join("no").join("parent"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    /// Fails if a junction on the way is followed: the folder behind it would get
    /// a new folder in it, or a new access list. The lock functions create the
    /// folders of their lock file, so they are asked too.
    #[cfg(windows)]
    #[test]
    fn a_junction_on_the_way_is_refused_and_nothing_behind_it_changes() {
        use crate::lock::{acquire, acquire_sidecar_preserving_parent, LockError};
        let dir = tempfile::tempdir().unwrap();
        let (outside, state) = (dir.path().join("outside"), dir.path().join("state"));
        let existing = outside.join("existing");
        fs::create_dir_all(&existing).unwrap();
        fs::create_dir(&state).unwrap();
        // Relative names, so the temporary path never needs cmd quoting.
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", r"state\link", "outside"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink failed: {output:?}");
        assert!(!is_private(&outside) && !is_private(&existing));

        let link = state.join("link");
        assert!(link.join("existing").is_dir(), "the junction leads nowhere");
        for path in [
            link.clone(),
            link.join("existing"),
            link.join("child"),
            link.join("child").join("deep"),
        ] {
            for refused in [ensure_dir(&path), restrict_dir(&path)] {
                let error = refused.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            }
            let lock = path.join("lock");
            for refused in [
                acquire(&lock, "test", std::time::Duration::ZERO),
                acquire_sidecar_preserving_parent(&lock, "test"),
            ] {
                assert!(matches!(refused, Err(LockError::Io(_))), "{path:?}");
            }
        }
        let behind: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(behind, ["existing"]);
        assert_eq!(fs::read_dir(&existing).unwrap().count(), 0);
        assert!(!is_private(&outside) && !is_private(&existing));
    }
}
