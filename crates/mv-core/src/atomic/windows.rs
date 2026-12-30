//! Creating a private file works on Windows. Everything that also needs an
//! atomic rename still refuses until that is ported. Owned reads use the
//! handle-relative reader and inspect ownership and writing rights.
//!
//! `NamedTempFile` must not hold private data here: it ignores access lists, so
//! its files inherit whatever the folder grants.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic filesystem operations are not supported on Windows yet",
    )
}

/// Refuse before creating a temporary file or changing the destination.
pub fn write_atomic(_path: &Path, _contents: &[u8]) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse without invoking the writer callback.
pub fn write_atomic_new(
    _path: &Path,
    _write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse rather than ignore the requested private mode.
pub fn write_atomic_with_mode(_path: &Path, _contents: &[u8], _mode: u32) -> io::Result<()> {
    Err(unsupported())
}
/// Open a regular single-link disk file through checked directory handles.
/// The owner must be the current user, Administrators or SYSTEM, and its ACL
/// may grant writing only to those principals. Public reading is allowed,
/// just as it is by the Unix reader. Unreadable or missing ACLs are refused.
pub fn open_owned_regular(path: &Path) -> io::Result<File> {
    use std::os::windows::io::AsHandle;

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
    use mv_win::Owner;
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
/// Refuse before creating directories or publishing any files.
pub fn write_atomic_files_nofollow(_dir: &Path, _files: &[(&str, &[u8], u32)]) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse before deleting any entry, including for a missing path.
pub fn remove_dir_tree_nofollow(_path: &Path, _root: &Path) -> io::Result<bool> {
    Err(unsupported())
}
/// Refuse rather than silently weaken the durability contract.
pub fn fsync_dir(_dir: &Path) -> io::Result<()> {
    Err(unsupported())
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
    use mv_win::{access_facts, open_for_access_query, AccessFacts, Owner};
    use std::fs;
    use std::os::windows::io::AsHandle;
    use std::process::Command;

    fn facts(path: &Path) -> AccessFacts {
        access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap()
    }

    /// Fails if the file is created with defaults, which take over the grant to
    /// everyone from the folder. The plain file must have it, so this fails too
    /// if `icacls` did not loosen the folder.
    #[test]
    fn create_owner_read_write_only_is_private_in_a_folder_open_to_everyone() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("loose")).unwrap();
        // S-1-1-0 is Everyone, whose name depends on the system's language.
        let output = Command::new("icacls")
            .args(["loose", "/grant", "*S-1-1-0:(OI)(CI)F"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls failed: {output:?}");
        let plain = dir.path().join("loose/plain");
        fs::write(&plain, "x").unwrap();
        assert!(!facts(&plain).private);

        let path = dir.path().join("loose/backup");
        create_owner_read_write_only(&path, b"secret").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(
            facts(&path),
            AccessFacts {
                owner: Owner::CurrentUser,
                private: true,
            }
        );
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
