//! The Windows form of `unix.rs`, and how a lane is removed there.
//!
//! # Removing a lane
//!
//! Windows does not say which processes work in a folder, but it does not rename
//! a folder that one works in ([`mv_core::in_use`]). So a removal starts by
//! renaming the lane, and does the rest where nobody looks for it. Every step
//! leaves a state that the next run can tell from the others
//! ([`Worktrees::recover_set_aside`]):
//!
//! | after the step | on the disk | the next run |
//! | --- | --- | --- |
//! | 1. renamed to `.mv-removing-<task>-<nonce>` | whole lane, Git's record | gives the name back |
//! | 2. state copied to the project | the same, and the copies | gives the name back |
//! | 3. `.multiverse/` moved to `worktree-state/<task>-<nonce>` | lane without it, Git's record | moves it back, gives the name back |
//! | 4. Git's record removed | lane without it, no record | deletes the folder |
//! | 5. folder deleted | nothing of the lane but its branch | settles the branch, as on Unix |
//!
//! A lane that is put back is judged anew, like any other. Up to step 4 every
//! error puts it back at once. From then on it is removed: all that was only in
//! it is archived, and what cannot be deleted is left for the next run. A power
//! loss can undo steps out of order, since Windows documents no way to flush a
//! rename of a folder.

use std::ffi::OsStr;
use std::os::windows::fs::OpenOptionsExt;

use mv_core::folder::{Folder, FolderUse};
use mv_core::in_use::{self, NotSetAside};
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

/// What the folder of a lane is called while it is removed: this, the task id
/// and the [`nonce`] that its quarantine copy has too.
const REMOVING: &str = ".mv-removing-";
/// The same while a lane is only asked whether it is in use. Such a folder is
/// never deleted, because nothing was checked or archived.
const CHECKING: &str = ".mv-checking-";
/// How long a rename waits for a virus scanner or an indexer.
const PATIENCE: Duration = Duration::from_secs(10);

/// A moment in a removal or a check at which this process may be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Moment {
    /// Renamed only to see whether it is in use.
    Checking,
    SetAside,
    StateCopied,
    StateMoved,
    RecordGone,
    FolderGone,
}

#[cfg(not(test))]
fn reached(_moment: Moment) {}

#[cfg(test)]
type Hook = Box<dyn FnOnce()>;

// What a test does at one moment, once. Thread-local, as `RACE_SWAP` is.
#[cfg(test)]
thread_local! {
    pub(super) static AT_MOMENT: std::cell::RefCell<Option<(Moment, Hook)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn reached(moment: Moment) {
    let due = AT_MOMENT.with(|slot| slot.borrow_mut().take_if(|(at, _)| *at == moment));
    if let Some((_, hook)) = due {
        hook();
    }
}

/// A lane's folder under the name that a removal or a check gave it.
struct SetAside {
    path: PathBuf,
    task: String,
    /// In parts, because later ones are greater.
    nonce: (u128, u64),
    removing: bool,
}

impl SetAside {
    /// `None` for a name that [`set_lane_aside`] does not give.
    fn parse(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let (removing, rest) = match name.strip_prefix(REMOVING) {
            Some(rest) => (true, rest),
            None => (false, name.strip_prefix(CHECKING)?),
        };
        let (rest, next) = rest.rsplit_once('-')?;
        let (task, nanos) = rest.rsplit_once('-')?;
        validate_id(task).ok()?;
        if !is_quarantine_of(&format!("{task}-{nanos}-{next}"), task) {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            task: task.to_owned(),
            nonce: (nanos.parse().ok()?, next.parse().ok()?),
            removing,
        })
    }
}

/// Renames the lane, which fails if some process uses it.
fn set_lane_aside(lane: &Lane, prefix: &str, nonce: &str) -> Result<PathBuf> {
    let name = format!("{prefix}{}-{nonce}", lane.task);
    in_use::set_aside(&lane.path, OsStr::new(&name)).map_err(|error| {
        WorktreeError::Refused(match error {
            NotSetAside::InUse => format!(
                "lane is in use: a process works in it or has a file in it open, and Windows does \
                 not say which one. End the agents, terminals and editors that use {}, leave it \
                 with this terminal too, then retry",
                lane.path.display()
            ),
            NotSetAside::CannotTell(_) => format!("{error}; the lane was not touched"),
        })
    })
}

fn put_lane_back(aside: &Path, lane: &Lane) -> Result<()> {
    in_use::put_back(aside, &lane.path).map_err(|error| WorktreeError::Refused(error.to_string()))
}

/// `fs::rename`, repeated while another program has something in it open.
fn rename_patiently(from: &Path, to: &Path) -> io::Result<()> {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    let deadline = Instant::now() + PATIENCE;
    loop {
        match fs::rename(from, to) {
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(ACCESS_DENIED | SHARING_VIOLATION)
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

/// Deletes what is left of a removed lane. Links in it go as entries.
fn delete_set_aside(aside: &Path) -> Result<()> {
    let above = aside
        .parent()
        .ok_or_else(|| WorktreeError::Refused("cleanup path escapes root".into()))?;
    deep_prune_remove(aside, above)
}

impl Worktrees {
    /// Refuses a lane that some process uses, by renaming it and giving it its
    /// name back. For the moment before something is recorded or merged; the
    /// answer is old as soon as it is given, so a removal decides for itself.
    pub(super) fn refuse_lane_in_use(&self, lane: &Lane) -> Result<()> {
        // Or `recover_set_aside` could meet the folder under its other name.
        let _lock = lock(&self.project)?;
        let aside = set_lane_aside(lane, CHECKING, &nonce())?;
        reached(Moment::Checking);
        put_lane_back(&aside, lane)
    }

    /// Removes a lane in the steps that the module names. Returns where its
    /// `.multiverse/` is kept. After an error the lane is as it was, or the
    /// error says where it is.
    pub(super) fn remove_lane(
        &self,
        lane: &Lane,
        allow_state_commits: bool,
        allow_ignored: bool,
        branchless: bool,
        regenerable: &[String],
    ) -> Result<Option<PathBuf>> {
        let (last, before) = self.before_removal(
            lane,
            allow_state_commits,
            allow_ignored,
            branchless,
            regenerable,
        )?;
        let copies = guarded_path(&self.project, Path::new(".multiverse/worktree-state"), true)?;
        private_dir(&copies)?;
        let nonce = nonce();
        let retained = copies.join(format!("{}-{nonce}", lane.task));

        let aside = set_lane_aside(lane, REMOVING, &nonce)?;
        reached(Moment::SetAside);
        let archived = (|| {
            let state = aside.join(".multiverse");
            // Both look at the time before the rename. After it nobody has a
            // file in the lane open or finds it by its name.
            if snapshot_state(&state)? != before {
                return Err(WorktreeError::Refused(
                    "late state write detected; removal refused".into(),
                ));
            }
            self.refuse_late_writes(&aside, last.as_deref(), allow_ignored, regenerable)?;
            self.rescue_state(&state)?;
            reached(Moment::StateCopied);
            rename_patiently(&state, &retained)?;
            reached(Moment::StateMoved);
            self.forget_record(lane)
        })();
        if let Err(error) = archived {
            return Err(self.undo_removal(lane, &aside, &retained, error));
        }
        reached(Moment::RecordGone);
        if let Err(error) = delete_set_aside(&aside) {
            eprintln!(
                "warning: {} is removed, but not all of its folder could be deleted: {error}. \
                 What is left is {}; the next worktrees --prune --yes deletes it",
                lane.task,
                aside.display()
            );
        }
        reached(Moment::FolderGone);
        if let Err(error) = drop_quarantined_caches(&retained) {
            eprintln!(
                "warning: could not drop every regenerable cache from {}: {error}; \
                 kept until quarantine retention ends",
                retained.display()
            );
        }
        Ok(Some(retained))
    }

    /// Removes Git's record of a lane whose folder has another name. `git
    /// worktree remove` accepts a missing folder and then deletes the record
    /// alone; a folder that somebody made there meanwhile has no `.git` file, so
    /// Git refuses it. An error means that the record is still there.
    fn forget_record(&self, lane: &Lane) -> Result<()> {
        // As Git spells the path that it recorded.
        let path = utf8_path(&lane.path)?.replace('\\', "/");
        let removed = git(
            &self.project,
            &["worktree", "remove", "--force", &path],
            None,
        );
        let Err(error) = removed else {
            return Ok(());
        };
        // Only a list that Git could give, and without the lane, says so.
        match self.registrations() {
            Ok(known) if !known.contains_key(&lane.path) => {
                eprintln!(
                    "warning: git removed its record of {} only in part: {error}; \
                     git worktree prune removes the rest",
                    lane.task
                );
                Ok(())
            }
            _ => Err(error),
        }
    }

    /// Puts a lane back whose removal failed with `error` before Git's record
    /// of it was gone, and returns what to report.
    fn undo_removal(
        &self,
        lane: &Lane,
        aside: &Path,
        retained: &Path,
        error: WorktreeError,
    ) -> WorktreeError {
        match put_whole_lane_back(aside, retained, lane) {
            Ok(()) => error,
            Err(undo) => WorktreeError::Refused(format!(
                "{error}. The lane could not be put back: {undo}. Nothing of it was deleted; the \
                 next worktrees --prune --yes or --merge tries again"
            )),
        }
    }

    /// The task whose lane folder `path` is, if a removal or a check gave it the
    /// name that it has.
    pub fn task_set_aside(path: &Path) -> Option<String> {
        SetAside::parse(path).map(|aside| aside.task)
    }

    /// Settles every lane that an interrupted removal or check left under
    /// another name, or only those of `only`: gives it back while Git still has
    /// its record, and else deletes what is left of it, if its state is
    /// archived. Returns one line for each. What fits neither is kept and named.
    pub fn recover_set_aside(&self, only: Option<&[String]>) -> Result<Vec<String>> {
        let _lock = lock(&self.project)?;
        let root = guarded_path(&self.project, Path::new(".multiverse/worktrees"), true)?;
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(aside) = SetAside::parse(&entry.path()) else {
                continue;
            };
            let wanted = only.is_none_or(|names| names.contains(&aside.task));
            if wanted && entry.file_type()?.is_dir() {
                found.push(aside);
            }
        }
        // The newest first: Git's record can only be that one's. Rests of an
        // older lane with the same task id then meet a lane that is back.
        found.sort_by(|a, b| (&a.task, b.nonce).cmp(&(&b.task, a.nonce)));
        Ok(found
            .iter()
            .map(|aside| match self.recover(aside) {
                Ok(line) => line,
                Err(error) => format!("kept {}: {error}", aside.path.display()),
            })
            .collect())
    }

    fn recover(&self, aside: &SetAside) -> Result<String> {
        let task = &aside.task;
        let lane = self.lane(task, true)?;
        let taken = match fs::symlink_metadata(&lane.path) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(io_at(&lane.path, e)),
        };
        let recorded = self.registrations()?.get(&lane.path) == Some(&lane.branch);
        if recorded && !taken {
            let (nanos, next) = aside.nonce;
            let retained = mv_core::path::join(&self.project, ".multiverse/worktree-state")
                .join(format!("{task}-{nanos}-{next}"));
            put_whole_lane_back(&aside.path, &retained, &lane)?;
            return Ok(format!(
                "{task}: an earlier run was interrupted; its lane has its name back"
            ));
        }
        // A removal moves the state away only when everything is checked and
        // copied, and it made sure before that there is one.
        let archived = aside.removing && !aside.path.join(".multiverse").try_exists()?;
        // With a lane of its own under the name, the record is that one's.
        let replaced = lane.path.join(".git").is_file();
        if archived && (!recorded || replaced) {
            delete_set_aside(&aside.path)?;
            return Ok(format!(
                "{task}: an earlier removal was interrupted; the rest of its folder is deleted"
            ));
        }
        Err(WorktreeError::Refused(if taken {
            format!(
                "an interrupted run left the lane {task} here, but something else is at {}; move \
                 that away and retry",
                lane.path.display()
            )
        } else {
            format!(
                "an interrupted run left the lane {task} here, and git no longer has a record of \
                 it; save what you need from it, then delete it by hand"
            )
        }))
    }
}

/// Moves the state back into the lane if it was moved, then gives the lane its
/// name back. In this order, so that a crash in between looks like one of the
/// steps of a removal.
fn put_whole_lane_back(aside: &Path, retained: &Path, lane: &Lane) -> Result<()> {
    let state = aside.join(".multiverse");
    if !state.try_exists()? && retained.try_exists()? {
        rename_patiently(retained, &state)?;
    }
    put_lane_back(aside, lane)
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

/// Removes every regenerable cache tree from the quarantine copy at `copy`, by
/// the rules of `unix::drop_quarantined_caches`: nothing in a git repository, no
/// file or link with a cache's name, and one failure does not stop the rest.
///
/// Folders are reached and trees removed through handles. What an entry is is
/// looked up by path, which is enough here: nobody else knows the copy.
pub(super) fn drop_quarantined_caches(copy: &Path) -> io::Result<()> {
    let (Some(above), Some(name)) = (copy.parent(), copy.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let folder = look_into(&Folder::open(above)?, name)?;
    drop_caches_in(&folder, copy, Path::new(""))
}

fn look_into(folder: &Folder, name: &OsStr) -> io::Result<Folder> {
    let name = name
        .to_str()
        .ok_or_else(|| io::Error::other("a folder name is not Unicode"))?;
    folder
        .child(name, FolderUse::Look)?
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

fn drop_caches_in(folder: &Folder, path: &Path, relative: &Path) -> io::Result<()> {
    let names = folder.names()?;
    if repository_kind(&names).is_some() {
        return Ok(());
    }
    // The copy ages by its newest time, which a removal in it would renew.
    let mut newest = Some(fs::symlink_metadata(path)?.modified()?);
    let mut dropped = false;
    let mut failed = None;
    for name in names {
        let at = path.join(&name);
        match fs::symlink_metadata(&at) {
            // Never a link, so not a junction either.
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(error) => {
                failed = failed.or(Some(error));
                continue;
            }
        }
        let child = join_relative(relative, &name);
        let result = match rescue_skip(&name, &child, true) {
            RescueSkip::Excluded => continue,
            RescueSkip::None => {
                look_into(folder, &name).and_then(|inner| drop_caches_in(&inner, &at, &child))
            }
            RescueSkip::Regenerable => match nested_repositories(&at) {
                Ok(repositories) if repositories.is_empty() => {
                    newest = newest
                        .zip(deep_prune_newest_mtime(&at))
                        .map(|(a, b)| a.max(b));
                    dropped = true;
                    folder.remove_tree(&name)
                }
                Ok(_) => continue,
                Err(error) => Err(io::Error::other(error.to_string())),
            },
        };
        if let Err(error) = result {
            failed = failed.or(Some(error));
        }
    }
    if let (true, Some(newest)) = (dropped, newest) {
        set_folder_time(path, newest)?;
    }
    failed.map_or(Ok(()), Err)
}

/// Sets the time of a folder's last change. A folder is opened only with
/// FILE_FLAG_BACKUP_SEMANTICS
/// ([CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)),
/// and its time needs FILE_WRITE_ATTRIBUTES
/// ([SetFileTime](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setfiletime)).
fn set_folder_time(path: &Path, time: SystemTime) -> io::Result<()> {
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?
        .set_modified(time)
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
