//! Private directories for permission-checked test fixtures.
//!
//! The Windows form of `test_support/unix.rs`: private means a protected access
//! list, as for [`crate::private`].

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// Console-group fixture support; the token can only signal a group it made.
pub use mv_win::{spawn_console_group, ConsoleGroup};

/// Create a private temporary directory. Its [`TempDir::path`] has no link and
/// no short name in it, and no `\\?\` in front, which `git` and `cmd.exe` do
/// not take everywhere.
///
/// Panics if the system temporary directory cannot be resolved or used.
pub fn private_tempdir() -> TempDir {
    private_tempdir_in(std::env::temp_dir())
}

/// [`private_tempdir`] in an existing root.
pub fn private_tempdir_in(root: impl AsRef<Path>) -> TempDir {
    let root = root.as_ref().canonicalize().expect("resolve fixture root");
    let dir = tempfile::Builder::new()
        .tempdir_in(without_verbatim_prefix(&root))
        .expect("create private fixture directory");
    crate::private::restrict_dir(dir.path()).expect("make the fixture directory private");
    dir
}

/// Create fixture directories. Each new component and the leaf are private.
///
/// An existing leaf is repaired too. Existing ancestors keep their access list.
pub fn private_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    crate::private::ensure_dir(path.as_ref())
}

/// `\\?\C:\folder` as `C:\folder`. Any other path stays as it is.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => path.to_path_buf(),
    }
}

/// Whether the entry is private, by the access list and owner that Windows
/// stores. An attempt to read it as somebody else would prove nothing on a
/// build host that runs as administrator.
pub fn is_private(path: &Path) -> bool {
    use std::os::windows::io::AsHandle;
    let handle = mv_win::open_for_access_query(path).expect("open the entry");
    mv_win::access_facts(handle.as_handle())
        .expect("read the access list")
        .private
}

/// Make `link` lead to the folder `target`: a junction, which needs no right
/// that an ordinary user lacks.
pub fn link_dir(target: &Path, link: &Path) {
    // Joined again with `\`: `mklink` takes `/` for the start of an option.
    let target: PathBuf = target.components().collect();
    let output = Command::new("cmd.exe")
        .current_dir(link.parent().expect("parent of the link"))
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link.file_name().expect("name of the link"))
        .arg(target)
        .output()
        .expect("run cmd.exe");
    assert!(output.status.success(), "mklink failed: {output:?}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if the fixture folder is loose, if its path has the prefix that
    /// `cmd.exe` refuses as a current folder, or if a new folder stays loose.
    #[test]
    fn fixture_folders_are_private_and_have_plain_paths() {
        let dir = private_tempdir();
        assert!(is_private(dir.path()));
        assert!(!dir.path().to_str().unwrap().starts_with(r"\\?\"));
        assert!(dir.path().is_dir());
        let leaf = dir.path().join("one").join("two");
        private_dir_all(&leaf).unwrap();
        assert!(is_private(leaf.parent().unwrap()));
        assert!(is_private(&leaf));
        link_dir(&dir.path().join("one/two"), &dir.path().join("link"));
        let link = std::fs::symlink_metadata(dir.path().join("link")).unwrap();
        assert!(!link.file_type().is_dir());
    }
}
