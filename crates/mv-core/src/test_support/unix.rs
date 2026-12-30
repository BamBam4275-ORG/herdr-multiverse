//! Private directories for permission-checked test fixtures.
//!
//! These helpers operate on trusted fixture paths. They leave existing
//! ancestors alone: broker checks that walk to `/` still require a suitable
//! fixture root, outside world-writable system temporary directories.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tempfile::TempDir;

/// Create a mode-0700 temporary directory whose [`TempDir::path`] is canonical.
///
/// Panics if the system temporary directory cannot be resolved or used.
pub fn private_tempdir() -> TempDir {
    private_tempdir_in(std::env::temp_dir())
}

/// Create a mode-0700 temporary directory in an existing root.
///
/// Resolving the root before creation makes [`TempDir::path`] canonical,
/// including on hosts where the temporary directory has a symlink alias.
/// Panics if the root cannot be resolved or the directory cannot be created.
pub fn private_tempdir_in(root: impl AsRef<Path>) -> TempDir {
    let root = root.as_ref().canonicalize().expect("resolve fixture root");
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .expect("create private fixture directory");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
        .expect("set private fixture directory permissions");
    dir
}

/// Create fixture directories and set each new component and the leaf to 0700.
///
/// An existing leaf is repaired too. Existing ancestors keep their permissions.
pub fn private_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    let mut private = vec![path];
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() || ancestor.try_exists()? {
            break;
        }
        private.push(ancestor);
    }
    fs::create_dir_all(path)?;
    for directory in private.into_iter().rev() {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Whether nobody but the owner has any right to the entry.
pub fn is_private(path: &Path) -> bool {
    let metadata = fs::symlink_metadata(path).expect("read the mode");
    metadata.permissions().mode() & 0o077 == 0
}

/// Make `link` lead to the folder `target`: a symbolic link.
pub fn link_dir(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("create the link");
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::Mode;
    use rustix::process::umask;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    struct RestoreUmask(Mode);

    impl Drop for RestoreUmask {
        fn drop(&mut self) {
            let _ = umask(self.0);
        }
    }

    // Umask is process-wide. Run exactly one test in a child, serially, so
    // unrelated filesystem tests never observe the forced mask. The guard
    // restores it even if an assertion panics.
    fn with_umasks(test: &str, check: impl Fn()) {
        const CHILD_ENV: &str = "MV_CORE_PRIVATE_DIR_UMASK_TEST";
        if std::env::var(CHILD_ENV).as_deref() != Ok(test) {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--test-threads=1"])
                .env(CHILD_ENV, test)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "umask child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        for mask in [0o002, 0o022, 0o077] {
            let _restore = RestoreUmask(umask(Mode::from_raw_mode(mask)));
            check();
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn private_tempdirs_are_private_and_canonical_under_umask() {
        with_umasks(
            "test_support::unix::tests::private_tempdirs_are_private_and_canonical_under_umask",
            || {
                let root = private_tempdir();
                assert_eq!(mode(root.path()), 0o700);
                assert_eq!(root.path(), root.path().canonicalize().unwrap());
                let alias = root.path().join("alias");
                symlink(root.path(), &alias).unwrap();
                let dir = private_tempdir_in(&alias);
                assert_eq!(mode(dir.path()), 0o700);
                assert_eq!(dir.path(), dir.path().canonicalize().unwrap());
                assert_eq!(dir.path().parent(), Some(root.path()));
            },
        );
    }

    #[test]
    fn private_dir_all_protects_new_components_under_umask() {
        with_umasks(
            "test_support::unix::tests::private_dir_all_protects_new_components_under_umask",
            || {
                let root = private_tempdir();
                let leaf = root.path().join("one/two/three");
                private_dir_all(&leaf).unwrap();
                for path in ["one", "one/two", "one/two/three"] {
                    assert_eq!(mode(&root.path().join(path)), 0o700);
                }
            },
        );
    }

    #[test]
    fn private_dir_all_repairs_existing_leaf_under_umask() {
        with_umasks(
            "test_support::unix::tests::private_dir_all_repairs_existing_leaf_under_umask",
            || {
                let root = private_tempdir();
                let parent = root.path().join("existing");
                let leaf = parent.join("leaf");
                fs::create_dir_all(&leaf).unwrap();
                for path in [&parent, &leaf] {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o775)).unwrap();
                }
                private_dir_all(&leaf).unwrap();
                assert_eq!(mode(&leaf), 0o700);
                assert_eq!(mode(&parent), 0o775);
            },
        );
    }
}
