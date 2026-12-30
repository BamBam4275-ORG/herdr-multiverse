//! What the tests of this crate need from the system, with one name on Unix
//! and Windows.

use std::fs;
use std::path::{Path, PathBuf};

use crate::worktrees::test_support;
#[cfg(unix)]
use crate::worktrees::Worktrees;

/// Assert that the entry has exactly this mode. On Windows, which has no mode
/// bits, a mode without a bit for group or others means private: a protected
/// access list for the owner, SYSTEM and Administrators.
#[track_caller]
pub(crate) fn assert_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let actual = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(actual, mode, "{}: {actual:o}", path.display());
    }
    #[cfg(windows)]
    {
        assert_eq!(mode & 0o077, 0, "Windows has no such mode");
        assert!(
            mv_core::test_support::is_private(path),
            "{} is not private",
            path.display()
        );
    }
}

/// Put a link under the free name `link`. On Unix it leads to `target`. On
/// Windows it is a junction, which needs no special right but can only lead to
/// a folder, so for a file it leads to the folder that holds it.
pub(crate) fn link(target: &Path, link: &Path) {
    let folder = cfg!(windows) && target.is_file();
    let target = if folder {
        target.parent().unwrap()
    } else {
        target
    };
    mv_core::test_support::link_dir(target, link);
}

/// Remove a link that [`link`] made, and nothing that it leads to.
pub(crate) fn unlink(link: &Path) {
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    #[cfg(unix)]
    fs::remove_file(link).unwrap();
    #[cfg(windows)]
    fs::remove_dir(link).unwrap();
}

/// Wait until another thread very likely waits for the lock file at `path`, which
/// this process holds. Unix can see that the file was opened a second time.
/// Windows cannot, so there it is only time in which a thread that skips the
/// lock gets done: check afterwards that it did not.
pub(crate) fn wait_for_waiter(path: &Path) {
    #[cfg(unix)]
    test_support::wait_for_open_descriptors(path, 2);
    #[cfg(windows)]
    {
        assert!(path.is_file());
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// Set the time of the last write. Windows asks for a handle that may write.
pub(crate) fn set_modified(path: &Path, time: std::time::SystemTime) {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(path)
        .unwrap();
    file.set_modified(time).unwrap();
}

/// A file that cannot be opened for reading until this is dropped: mode `000`
/// on Unix, and on Windows a handle that shares nothing. An access list that
/// denies reading would prove nothing for an administrator there.
pub(crate) struct Unreadable<'a> {
    path: &'a Path,
    #[cfg(windows)]
    _held: fs::File,
}

impl<'a> Unreadable<'a> {
    /// `None` if this process can read the file all the same, as root can.
    pub(crate) fn new(path: &'a Path) -> Option<Self> {
        #[cfg(unix)]
        let this = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            Self { path }
        };
        #[cfg(windows)]
        let this = {
            use std::os::windows::fs::OpenOptionsExt;
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .unwrap();
            Self { path, _held: held }
        };
        if fs::read(this.path).is_ok() {
            return None;
        }
        Some(this)
    }
}

impl Drop for Unreadable<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.path, fs::Permissions::from_mode(0o600));
        }
    }
}

/// A git repository of its own with one commit, removed on drop.
pub(crate) struct TempRepo(pub PathBuf);
impl TempRepo {
    pub(crate) fn new() -> Self {
        Self::with_initial_branch("main")
    }

    pub(crate) fn with_initial_branch(branch: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "mv-lanes-{}-{}",
            std::process::id(),
            crate::worktrees::nonce()
        ));
        fs::create_dir(&path).unwrap();
        Self::init(mv_core::path::canonical(path).unwrap(), branch)
    }

    /// A repository in `path`, an existing canonical directory.
    pub(crate) fn init(path: PathBuf, branch: &str) -> Self {
        let repo = Self(path);
        repo.fixture_git(&["init", "-b", branch]);
        // Card `20261212-b-dd1ba7`: repo-local, so the production git
        // calls under test (lane worktrees, merges, reflog rewrites)
        // never start a detached auto gc or maintenance that could race
        // Drop's `remove_dir_all` or prune a vanished lane's metadata.
        for (key, value) in [
            ("user.name", "Lane Test"),
            ("user.email", "lane@example.invalid"),
            ("commit.gpgsign", "false"),
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("gc.worktreePruneExpire", "never"),
        ] {
            repo.fixture_git(&["config", key, value]);
        }
        fs::write(repo.0.join(".gitignore"), ".multiverse/\nignored/\n").unwrap();
        fs::write(repo.0.join("README.md"), "initial\n").unwrap();
        repo.fixture_git(&["add", "."]);
        repo.fixture_git(&["commit", "-m", "initial"]);
        repo
    }
    /// The fixture's own git, isolated from the host's config by
    /// [`test_support::git`].
    pub(crate) fn fixture_git(&self, args: &[&str]) {
        let output = test_support::git()
            .arg("-C")
            .arg(&self.0)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // Unix only, as the lane tests that use it.
    #[cfg(unix)]
    pub(crate) fn store(&self) -> Worktrees {
        Worktrees::new(&self.0).unwrap()
    }
}
impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
