//! The Windows form of `unix.rs`. What is not possible yet is an error.

use mv_core::folder::{Folder, FolderUse};
use mv_core::secure_open::{file_stamp, link_count, open_plain, Plain};

use super::*;

/// Stands for the user that this process runs as; Windows has no number for
/// one.
#[derive(Clone, Copy)]
pub(super) struct CurrentUser;

pub(super) fn current_user() -> CurrentUser {
    CurrentUser
}

/// A `core.hooksPath` that holds no hook: this program itself, which is a file.
/// `/dev/null` would name a folder on the current drive, and there any user can
/// make one.
pub(super) fn no_hooks_path() -> io::Result<String> {
    let program = std::env::current_exe()?;
    program
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("the path of this program is not Unicode"))
}

/// Removing a lane moves its state away and leaves a link in its place, for
/// programs that still write there. The only link everybody can make on Windows
/// is a junction, and `git worktree remove` may delete what a junction leads
/// to. Until that is settled, nothing is moved and nothing removed.
pub(super) fn can_remove_lanes() -> Result<()> {
    Err(WorktreeError::Refused(
        "removing a lane is not supported on Windows yet".into(),
    ))
}

/// Never reached: see [`can_remove_lanes`].
pub(super) fn redirect(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "redirecting a folder is not supported on Windows yet",
    ))
}

/// The worktree lock file, opened to note the holder's pid in it.
pub(super) fn open_pid_file(path: &Path) -> io::Result<File> {
    mv_core::private::open_file(path, false)
}

/// A temporary folder for the gitleaks overlay. [`write_gitleaks_overlay`] makes
/// it private before anything is in it.
pub(super) fn gitleaks_overlay_dir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix("mv-gitleaks-").tempdir()
}

/// Restrict the overlay directory before creating any config contents.
pub(super) fn write_gitleaks_overlay(dir: &Path, contents: &[u8]) -> io::Result<()> {
    private_dir(dir)?;
    // The temporary folder of the system can have links or short names in it,
    // and those belong to the user, not to the project.
    let folder = Folder::open(&fs::canonicalize(dir)?)?;
    folder.create_file("config.toml")?.write_all(contents)
}

/// Replaces `path` in one step, as a private file. A loose access list that a
/// file there had is not kept, which is stricter than on Unix.
pub(super) fn write_atomic_keeping_mode(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic(path, contents)
}

/// Removes `path`, below `root`, and everything in it. Every folder on the way
/// is held and must be a real one; a link in the tree is removed itself.
pub(super) fn deep_prune_remove(path: &Path, root: &Path) -> Result<()> {
    let escapes = || WorktreeError::Refused("cleanup path escapes root".into());
    let relative = path.strip_prefix(root).map_err(|_| escapes())?;
    let mut folder = Folder::open(root)?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(escapes());
        };
        if components.peek().is_none() {
            folder.remove_tree(name)?;
        } else {
            let name = name
                .to_str()
                .ok_or_else(|| WorktreeError::Refused("cleanup path is not Unicode".into()))?;
            folder = folder
                .child(name, FolderUse::Look)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        }
    }
    Ok(())
}

/// Never reached: only removing a lane makes a quarantine copy, see
/// [`can_remove_lanes`].
pub(super) fn drop_quarantined_caches(_copy: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "dropping quarantined caches is not supported on Windows yet",
    ))
}

/// Refuses `path` when it is a link or belongs to somebody else. SYSTEM and
/// Administrators are not somebody else: they can change anything anyway, and
/// own what a program running as administrator creates.
pub(super) fn refuse_foreign(path: &Path, _user: CurrentUser) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    let problem = if meta.file_type().is_symlink() {
        "is a symlink"
    } else if mv_core::private::belongs_to_another_user(path).map_err(|e| io_at(path, e))? {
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
/// bytes. One opening answers all of it, so nothing can be swapped in between.
pub(super) fn open_unswapped(path: &Path, limit: u64) -> Result<(File, FileStamp)> {
    let refused = || WorktreeError::Refused("expected a regular, unlinked file".into());
    let Plain::File(file) = open_plain(path).map_err(|e| io_at(path, e))? else {
        return Err(refused());
    };
    let opened = file_stamp(&file)?;
    if link_count(&file)? != 1 || opened.len > limit {
        return Err(refused());
    }
    Ok((file, opened))
}

/// Opens a rescue source its caller's lstat called a file. A link swapped in
/// since is refused, never followed, and so is anything else that is not a
/// regular file.
pub(super) fn open_rescue_source(src: &Path) -> Result<File> {
    #[cfg(test)]
    race_window(RaceWindow::BeforeOpen, src);
    let opened = open_plain(src)?;
    #[cfg(test)]
    race_window(RaceWindow::AfterOpen, src);
    match opened {
        Plain::File(file) => Ok(file),
        Plain::Link | Plain::Directory | Plain::Other => {
            let kind = fs::symlink_metadata(src)?.file_type();
            Err(unsafe_state_artifact(src, kind))
        }
    }
}
