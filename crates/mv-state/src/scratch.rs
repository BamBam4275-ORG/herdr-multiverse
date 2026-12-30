//! Owned scratch-pane records below `.multiverse/tasks`. Pane creation belongs
//! to the command adapter, which reserves intent under the project lock before
//! splitting, then completes or removes the record.
//! Close verifies the current pane label before closing, then removes the record.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use mv_core::proc::{self, Limits};
use mv_herdr::{argv, run};
use serde::{Deserialize, Serialize};

use crate::worktrees::{guarded_path, private_dir, read_regular, validate_id, WorktreeError};

/// Failure modes for scratch-pane operations: a rejected/guarded path, an
/// underlying filesystem or JSON error, or an explicit refusal (an identity
/// or ownership check failed).
#[derive(Debug, thiserror::Error)]
pub enum ScratchError {
    #[error(transparent)]
    Path(#[from] WorktreeError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Refused(String),
}

type Result<T> = std::result::Result<T, ScratchError>;

/// The on-disk record binding one task to the Herdr pane running its scratch
/// session. An empty `pane` marks a reservation that has not yet been
/// completed with a real pane id (see `ScratchStore::reserve`).
// Field order is Python's json.dumps(sort_keys=True) order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchPane {
    /// Expected scratch label for this task (`scratch-<task>`), checked
    /// against the live pane's actual label to confirm it still belongs to
    /// this record rather than a pane that has since been reused.
    pub name: String,
    /// The Herdr pane id this record targets; empty while the record is
    /// only an open reservation.
    pub pane: String,
    /// The task id this scratch pane belongs to.
    pub task: String,
}

impl ScratchPane {
    /// Builds the record for an already-opened pane, deriving the expected
    /// label from `task` and validating both ids.
    pub fn new(task: &str, pane: &str) -> Result<Self> {
        validate_id(task)?;
        if pane.trim().is_empty() || pane.chars().any(char::is_control) {
            return Err(ScratchError::Refused("invalid scratch pane id".into()));
        }
        Ok(Self {
            name: format!("scratch-{task}"),
            pane: pane.into(),
            task: task.into(),
        })
    }

    fn opening(task: &str) -> Result<Self> {
        validate_id(task)?;
        Ok(Self {
            name: format!("scratch-{task}"),
            pane: String::new(),
            task: task.into(),
        })
    }

    fn validate(&self, task: &str) -> Result<()> {
        let expected = if self.pane.is_empty() {
            Self::opening(task)?
        } else {
            Self::new(task, &self.pane)?
        };
        if self != &expected {
            return Err(ScratchError::Refused(
                "scratch record does not belong to this task".into(),
            ));
        }
        Ok(())
    }

    /// Python's sorted, ASCII JSON, including its spaces and trailing newline.
    pub fn encode(&self) -> Result<String> {
        self.validate(&self.task)?;
        Ok(format!(
            "{{\"name\": {}, \"pane\": {}, \"task\": {}}}\n",
            ascii_json(&self.name)?,
            ascii_json(&self.pane)?,
            ascii_json(&self.task)?
        ))
    }
}

fn ascii_json(value: &str) -> Result<String> {
    let encoded = serde_json::to_string(value)?;
    let mut result = String::new();
    for c in encoded.chars() {
        if c.is_ascii() {
            result.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                result.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(result)
}

/// Identity shared by every scratch operation: the registered lane owns
/// the record, and the routing-log occupant owns the task.
#[derive(Debug)]
pub struct ScratchContext {
    /// Canonical path to the main project checkout (not the lane worktree).
    pub project_root: PathBuf,
    /// Canonical path to the dispatched lane's git worktree — the directory
    /// the scratch pane's shell is actually running in.
    pub lane_root: PathBuf,
    /// The task id that currently owns this lane, per the routing log.
    pub task: String,
}

/// Resolves the ambient task context for a scratch-pane operation: given the
/// calling pane's id and working directory, confirms the pane is running
/// inside a worktree git has actually registered for a dispatched lane, and
/// that it is that lane's current (most recently dispatched) occupant,
/// before returning the project root, lane root, and owning task id.
/// Scratch records are keyed by task id under `.multiverse/tasks`, so every
/// other scratch operation depends on this identity being right.
pub fn resolve_context(pane: Option<&str>, cwd: &Path) -> Result<ScratchContext> {
    let pane = pane
        .map(str::trim)
        .filter(|pane| !pane.is_empty())
        .ok_or_else(|| {
            ScratchError::Refused(
                "refusing scratch outside a dispatched lane: HERDR_PANE_ID is unset".into(),
            )
        })?;
    let cwd = crate::names::canonical(cwd)?;
    let lane = cwd
        .ancestors()
        .find(|candidate| {
            // Identify the lane worktree root by its known directory shape
            // (<project>/.multiverse/worktrees/<lane-id>) rather than
            // assuming cwd itself is the root: a scratch command can run
            // from any subdirectory of the lane.
            candidate.parent().is_some_and(|parent| {
                parent.file_name().is_some_and(|name| name == "worktrees")
                    && parent
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|name| name == ".multiverse")
            })
        })
        .ok_or_else(|| {
            ScratchError::Refused("refusing scratch outside a dispatched lane".into())
        })?;
    let project = lane
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("lane ancestry checked");
    let lane_id = lane
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| ScratchError::Refused("invalid lane id".into()))?;
    let branch = crate::worktrees::branch_name(lane_id)?;
    let mut command = proc::git_command();
    command
        .args(["worktree", "list", "--porcelain", "-z"])
        .current_dir(project);
    let listing = proc::run_bounded(&mut command, None, Limits::git(proc::GIT_TIMEOUT))?
        .finished()
        .ok_or_else(|| {
            ScratchError::Refused("refusing scratch: git worktree list did not finish".into())
        })?;
    let output = String::from_utf8_lossy(&listing.stdout);
    let mut registered_path = None;
    let mut registered = false;
    // Trust only what git itself reports as a registered worktree+branch
    // pair; a directory merely shaped like a lane is not enough.
    for field in output.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            registered_path = Some(PathBuf::from(path));
        } else if let Some(found_branch) = field.strip_prefix("branch refs/heads/") {
            if registered_path.as_deref() == Some(lane) && found_branch == branch {
                registered = true;
            }
        }
    }
    if !listing.status.success() || !registered {
        return Err(ScratchError::Refused(
            "refusing scratch: not a registered dispatched lane".into(),
        ));
    }
    // A lane can be redispatched to a new task while an old scratch pane
    // lingers; take the latest dispatch so a superseded task can't claim it.
    let task = crate::tasks::sweep_tasks_checked(project)
        .map_err(|error| ScratchError::Refused(error.to_string()))?
        .into_iter()
        .filter(|task| task.pane.as_deref() == Some(pane) && task.branch == branch)
        .max_by_key(|task| task.dispatch_ordinal)
        .ok_or_else(|| {
            ScratchError::Refused(format!(
                "refusing scratch: pane {pane} is not the dispatched occupant of lane {lane_id}"
            ))
        })?;
    validate_id(&task.task_id)?;
    let relative = Path::new(".multiverse/tasks").join(&task.task_id);
    let task_root = guarded_path(lane, &relative, false)?;
    if !task_root.is_dir() {
        return Err(ScratchError::Refused(
            "refusing scratch: task directory is missing".into(),
        ));
    }
    // Reject a symlinked record even before opening or contacting Herdr.
    ScratchStore::new(lane)?.record_path(&task.task_id)?;
    Ok(ScratchContext {
        project_root: project.to_owned(),
        lane_root: lane.to_owned(),
        task: task.task_id,
    })
}

/// Injectable for isolated tests; the production adapter uses only mv-herdr.
pub trait ScratchPanes {
    /// Current label Herdr reports for `pane`; used to confirm a record's
    /// claimed pane still carries this task's scratch label.
    fn label(&mut self, pane: &str) -> Result<String>;
    /// Visible contents of `pane`, for display to a caller asking for output.
    fn read(&mut self, pane: &str) -> Result<String>;
    /// Closes `pane` in Herdr. Does not touch the on-disk record.
    fn close(&mut self, pane: &str) -> Result<()>;
}

/// Production `ScratchPanes`, backed by real Herdr pane commands (get/read/close).
pub struct HerdrPanes;

impl ScratchPanes for HerdrPanes {
    fn label(&mut self, pane: &str) -> Result<String> {
        let result = run::run(&argv::pane_get(pane), None)
            .map_err(|e| ScratchError::Refused(e.to_string()))?;
        if !result.ok() {
            return Err(ScratchError::Refused(result.message()));
        }
        result
            .payload
            .as_ref()
            .and_then(|v| v.pointer("/result/pane/label"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| ScratchError::Refused("pane reply has no label".into()))
    }
    fn read(&mut self, pane: &str) -> Result<String> {
        // "visible" reads only the pane's current on-screen content, not
        // its full scrollback.
        let result = run::run(&argv::pane_read(pane, Some("visible"), None), None)
            .map_err(|e| ScratchError::Refused(e.to_string()))?;
        if !result.ok() {
            return Err(ScratchError::Refused(result.message()));
        }
        Ok(result.stdout)
    }
    fn close(&mut self, pane: &str) -> Result<()> {
        let result = run::run(&argv::pane_close(pane), None)
            .map_err(|e| ScratchError::Refused(e.to_string()))?;
        if !result.ok() {
            return Err(ScratchError::Refused(result.message()));
        }
        Ok(())
    }
}

/// Filesystem-backed store of scratch-pane records under a project's
/// `.multiverse/tasks` tree, one record per task.
#[derive(Debug, Clone)]
pub struct ScratchStore {
    project: PathBuf,
}

impl ScratchStore {
    /// Opens the store rooted at `project`, canonicalizing it and confirming
    /// the tasks directory is guarded against symlink escapes before any
    /// record is read or written.
    pub fn new(project: impl AsRef<Path>) -> Result<Self> {
        let project = crate::names::canonical(project)?;
        guarded_path(&project, Path::new(".multiverse/tasks"), true)?;
        Ok(Self { project })
    }

    /// Validated on-disk path for `task`'s scratch record; rejects task ids
    /// or path components that would escape the guarded tasks directory.
    pub fn record_path(&self, task: &str) -> Result<PathBuf> {
        validate_id(task)?;
        Ok(guarded_path(
            &self.project,
            &Path::new(".multiverse/tasks")
                .join(task)
                .join("scratch-pane"),
            true,
        )?)
    }

    /// A record is created exclusively: an existing owner must close first.
    pub fn record(&self, record: &ScratchPane) -> Result<()> {
        self.record_with(record, || Ok(()))
    }

    fn record_with(
        &self,
        record: &ScratchPane,
        after_write: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<()> {
        record.validate(&record.task)?;
        let path = self.record_path(&record.task)?;
        private_dir(path.parent().expect("record parent"))?;
        let contents = record.encode()?;
        mv_core::atomic::write_atomic_new(&path, |file| {
            file.write_all(contents.as_bytes())?;
            after_write()
        })?;
        Ok(())
    }

    /// Caller holds the project lock through split, rename, and completion.
    /// A stale empty intent can be retried; a recorded pane must be closed.
    pub fn reserve(&self, task: &str) -> Result<()> {
        if let Some(saved) = self.load(task)? {
            if !saved.pane.is_empty() {
                return Err(ScratchError::Refused(format!(
                    "scratch pane {} is already recorded; close it first",
                    saved.pane
                )));
            }
            self.unlink(task)?;
        }
        self.record(&ScratchPane::opening(task)?)
    }

    /// Finalizes a reservation once the real pane is known, replacing the
    /// empty "opening" placeholder with the pane's actual record. Refuses if
    /// the opening record was removed or changed since `reserve` — e.g. by a
    /// concurrent close or a second reservation attempt.
    pub fn complete(&self, record: &ScratchPane) -> Result<()> {
        record.validate(&record.task)?;
        if record.pane.is_empty()
            || self.load(&record.task)? != Some(ScratchPane::opening(&record.task)?)
        {
            return Err(ScratchError::Refused(
                "scratch opening record changed".into(),
            ));
        }
        // Atomic replace so a concurrent `load` never observes a
        // half-written record.
        mv_core::atomic::write_atomic(
            &self.record_path(&record.task)?,
            record.encode()?.as_bytes(),
        )?;
        Ok(())
    }

    /// Removes the task's scratch record if one exists. A missing record is
    /// not an error, so cleanup can run unconditionally.
    pub fn unlink(&self, task: &str) -> Result<()> {
        match fs::remove_file(self.record_path(task)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn scratch_lock(&self) -> Result<mv_core::lock::LockGuard> {
        // Match the command adapter's project lock when rooted in a lane.
        let project = self
            .project
            .parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == "worktrees"))
            .and_then(Path::parent)
            .filter(|parent| parent.file_name().is_some_and(|name| name == ".multiverse"))
            .and_then(Path::parent)
            .unwrap_or(&self.project);
        let lock_path = crate::log::ProjectLog::new(project)
            .path()
            .with_file_name("scratch.lock");
        mv_core::lock::acquire_default(&lock_path, "scratch")
            .map_err(|error| ScratchError::Refused(error.to_string()))
    }

    // Caller holds the scratch lock. Only remove temporary names left by
    // write_atomic_new's hard-link fallback, never other links to a record.
    #[cfg(unix)]
    fn recover_temp_links(&self, task: &str) -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let path = self.record_path(task)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.nlink() <= 1 {
            return Ok(());
        }
        let dir = path.parent().expect("record parent");
        let mut removed = 0;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let sibling = entry.path();
            if sibling == path || !entry.file_name().as_encoded_bytes().starts_with(b".tmp") {
                continue;
            }
            let sibling_metadata = fs::symlink_metadata(&sibling)?;
            if sibling_metadata.is_file()
                && sibling_metadata.dev() == metadata.dev()
                && sibling_metadata.ino() == metadata.ino()
            {
                fs::remove_file(&sibling)?;
                removed += 1;
            }
        }
        if removed > 0 {
            mv_core::atomic::fsync_dir(dir)?;
            eprintln!("note: removed {removed} temporary scratch link(s) for {path:?}");
        }
        Ok(())
    }

    /// Reads and validates the task's current record, if any. Used both to
    /// check ownership directly and to resolve the live pane for read/close.
    /// Empty files left by older versions are removed under the project's
    /// scratch lock; they never contained a pane id that could be orphaned.
    /// Same-inode `.tmp*` links left by interrupted publication are recovered
    /// under that lock too; other hard links remain refused.
    pub fn load(&self, task: &str) -> Result<Option<ScratchPane>> {
        let path = self.record_path(task)?;
        // symlink_metadata (not metadata) so a symlinked record is caught
        // without first following it; `read_regular` below enforces this
        // more strictly, but existence must not be checked through the link.
        let metadata = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(metadata) => metadata,
        };
        // On Windows an interrupted publication never leaves a second name, so
        // `read_regular` refuses every one.
        #[cfg(unix)]
        let _recovery_lock =
            if metadata.is_file() && std::os::unix::fs::MetadataExt::nlink(&metadata) > 1 {
                let lock = self.scratch_lock()?;
                self.recover_temp_links(task)?;
                Some(lock)
            } else {
                None
            };
        #[cfg(windows)]
        let _ = metadata;
        let relative = path.strip_prefix(&self.project).expect("guarded path");
        let mut contents = read_regular(&self.project, relative)?;
        if contents.is_empty() {
            let _lock = self.scratch_lock()?;
            // An opener may have replaced the empty file while we waited.
            contents = match read_regular(&self.project, relative) {
                Ok(contents) => contents,
                Err(WorktreeError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            if contents.is_empty() {
                fs::remove_file(&path)?;
                mv_core::atomic::flush_entries(path.parent().expect("record parent"))?;
                eprintln!(
                    "note: removed empty legacy scratch record {}",
                    path.display()
                );
                return Ok(None);
            }
        }
        let record: ScratchPane = serde_json::from_str(&contents)?;
        record.validate(task)?;
        Ok(Some(record))
    }

    /// Contents of the task's scratch pane, provided the caller's record
    /// still matches the live pane's Herdr label.
    pub fn read(&self, task: &str, panes: &mut impl ScratchPanes) -> Result<String> {
        let record = self.owned(task, panes)?;
        panes.read(&record.pane)
    }

    fn owned(&self, task: &str, panes: &mut impl ScratchPanes) -> Result<ScratchPane> {
        let record = self
            .load(task)?
            .ok_or_else(|| ScratchError::Refused("no scratch pane for task".into()))?;
        if record.pane.is_empty() {
            return Err(ScratchError::Refused(
                "refusing scratch: pane is still being opened".into(),
            ));
        }
        // Re-check the live label, not just the on-disk record: Herdr can
        // reuse a pane id after this task's own pane has closed.
        if panes.label(&record.pane)? != record.name {
            return Err(ScratchError::Refused(
                "pane no longer has this task's scratch label".into(),
            ));
        }
        Ok(record)
    }

    /// Closes the task's pane and removes its record, verifying before and
    /// after the close call that the record is still the one this call
    /// started with. Returns `false` (a no-op) if there was no record.
    pub fn close(&self, task: &str, panes: &mut impl ScratchPanes) -> Result<bool> {
        if self.load(task)?.is_none() {
            return Ok(false);
        }
        let record = self.owned(task, panes)?;
        panes.close(&record.pane)?;
        // A new record written while Herdr ran belongs to the new pane.
        if self.load(task)?.as_ref() != Some(&record) {
            return Err(ScratchError::Refused(
                "scratch record changed during close".into(),
            ));
        }
        fs::remove_file(self.record_path(task)?)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{assert_mode, link, TempRepo};

    fn names_of(path: &Path) -> u64 {
        mv_core::secure_open::link_count(&fs::File::open(path).unwrap()).unwrap()
    }

    struct Panes {
        label: String,
        fail: bool,
        closed: bool,
    }
    impl ScratchPanes for Panes {
        fn label(&mut self, _: &str) -> Result<String> {
            Ok(self.label.clone())
        }
        fn read(&mut self, _: &str) -> Result<String> {
            Ok("visible text".into())
        }
        fn close(&mut self, _: &str) -> Result<()> {
            if self.fail {
                return Err(ScratchError::Refused("close failed".into()));
            }
            self.closed = true;
            Ok(())
        }
    }

    #[test]
    fn failed_record_write_leaves_no_record_or_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ScratchStore::new(&root).unwrap();
        let record = ScratchPane::new("task", "p1").unwrap();
        let path = store.record_path("task").unwrap();

        let error = store
            .record_with(&record, || {
                assert!(!path.exists());
                let staged: Vec<_> = fs::read_dir(path.parent().unwrap())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                assert_eq!(staged.len(), 1);
                assert_eq!(
                    fs::read(&staged[0]).unwrap(),
                    record.encode().unwrap().as_bytes()
                );
                Err(std::io::Error::other("injected failure after temp write"))
            })
            .unwrap_err();

        assert!(error.to_string().contains("injected failure"));
        assert!(store.load("task").unwrap().is_none());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 0);
        store.reserve("task").unwrap();
    }

    // Unix only, with the next one: only there can a publication that was cut
    // short leave a second name.
    #[cfg(unix)]
    #[test]
    fn load_recovers_only_same_inode_temporary_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        mv_core::private::restrict_dir(&root).unwrap();
        let store = ScratchStore::new(&root).unwrap();
        let record = ScratchPane::new("task", "p1").unwrap();
        store.record(&record).unwrap();
        let path = store.record_path("task").unwrap();
        let parent = path.parent().unwrap();
        let temp = parent.join(".tmpXXXXXX");
        let other = parent.join(".tmpOther");
        let symlink = parent.join(".tmpSymlink");
        fs::hard_link(&path, &temp).unwrap();
        fs::write(&other, b"unrelated").unwrap();
        std::os::unix::fs::symlink(&path, &symlink).unwrap();

        // Exercise the reentrant case used by command adapters as well.
        let _lock = store.scratch_lock().unwrap();
        assert_eq!(store.load("task").unwrap(), Some(record));
        assert!(!temp.exists());
        assert_eq!(names_of(&path), 1);
        assert_eq!(fs::read(&other).unwrap(), b"unrelated");
        assert_eq!(fs::read_link(symlink).unwrap(), path);
    }

    #[cfg(unix)]
    #[test]
    fn reserve_recovers_temporary_links_to_an_opening_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        mv_core::private::restrict_dir(&root).unwrap();
        let store = ScratchStore::new(&root).unwrap();
        store.reserve("task").unwrap();
        let path = store.record_path("task").unwrap();
        let temp = path.with_file_name(".tmpXXXXXX");
        fs::hard_link(&path, &temp).unwrap();

        store.reserve("task").unwrap();
        assert!(!temp.exists());
        assert_eq!(
            store.load("task").unwrap(),
            Some(ScratchPane::opening("task").unwrap())
        );
        assert_eq!(names_of(&path), 1);
    }

    #[test]
    fn non_temp_hard_links_remain_refused_after_temporary_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        mv_core::private::restrict_dir(&root).unwrap();
        let store = ScratchStore::new(&root).unwrap();
        store
            .record(&ScratchPane::new("task", "p1").unwrap())
            .unwrap();
        let path = store.record_path("task").unwrap();
        let other = path.with_file_name("other-record");
        fs::hard_link(&path, &other).unwrap();
        let before = fs::read(&path).unwrap();
        for with_temp in [false, true] {
            let temp = path.with_file_name(".tmpXXXXXX");
            if with_temp {
                fs::hard_link(&path, &temp).unwrap();
            }
            assert!(store
                .load("task")
                .unwrap_err()
                .to_string()
                .contains("unlinked file"));
            assert!(store.reserve("task").is_err());
            // Windows has no such leftovers of its own, and touches none.
            assert_eq!(temp.exists(), with_temp && cfg!(windows));
            let _ = fs::remove_file(&temp);
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(fs::read(&other).unwrap(), before);
            assert_eq!(names_of(&path), 2);
        }
    }

    #[test]
    fn empty_legacy_record_is_removed_and_reserve_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().canonicalize().unwrap();
        let lane = project.join(".multiverse/worktrees/lane");
        fs::create_dir_all(&lane).unwrap();
        let store = ScratchStore::new(&lane).unwrap();
        let path = store.record_path("task").unwrap();
        private_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();

        assert!(store.load("task").unwrap().is_none());
        assert!(!path.exists());
        let lock_path = crate::log::ProjectLog::new(&project)
            .path()
            .with_file_name("scratch.lock");
        assert!(lock_path.is_file());
        // The command adapter already holds this lock during reserve.
        let _lock = mv_core::lock::acquire_default(&lock_path, "scratch").unwrap();
        fs::write(&path, b"").unwrap();
        store.reserve("task").unwrap();
        assert_eq!(
            store.load("task").unwrap(),
            Some(ScratchPane::opening("task").unwrap())
        );
    }

    #[test]
    fn nonempty_damaged_record_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = ScratchStore::new(&root).unwrap();
        let path = store.record_path("task").unwrap();
        private_dir(path.parent().unwrap()).unwrap();
        for contents in [" ", "{\"pane\":"] {
            fs::write(&path, contents).unwrap();
            assert!(store.load("task").is_err());
            assert!(store.reserve("task").is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[test]
    fn resolve_context_refuses_unreadable_history_for_a_registered_lane() {
        let repo = TempRepo::new();
        let worktrees = crate::worktrees::Worktrees::new(&repo.0).unwrap();
        let lane = worktrees.create("20261221-builder-aaaaaa", "HEAD").unwrap();
        let root = repo.0.canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        fs::create_dir_all(&log).unwrap();
        let error = resolve_context(Some("w1:p1"), &lane.path).unwrap_err();
        assert!(matches!(&error, ScratchError::Refused(_)));
        assert!(
            error.to_string().contains(&log.display().to_string()),
            "{error}"
        );
        assert!(!lane.path.join(".multiverse/tasks").exists());
    }

    #[test]
    fn pending_intent_is_private_retryable_and_cannot_drive_a_pane() {
        let repo = TempRepo::new();
        let store = ScratchStore::new(&repo.0).unwrap();
        store.reserve("task").unwrap();
        assert_eq!(store.load("task").unwrap().unwrap().pane, "");
        assert_mode(&store.record_path("task").unwrap(), 0o600);
        let mut panes = Panes {
            label: "scratch-task".into(),
            fail: false,
            closed: false,
        };
        assert!(store
            .read("task", &mut panes)
            .unwrap_err()
            .to_string()
            .contains("still being opened"));
        assert!(store.close("task", &mut panes).is_err());
        assert!(!panes.closed);
        store.reserve("task").unwrap();
        store
            .complete(&ScratchPane::new("task", "p1").unwrap())
            .unwrap();
        assert!(store.reserve("task").is_err());
        assert_eq!(store.load("task").unwrap().unwrap().pane, "p1");
    }

    #[test]
    fn scratch_path_outside_root_and_symlinks_are_refused() {
        let repo = TempRepo::new();
        let store = ScratchStore::new(&repo.0).unwrap();
        for task in ["../escape", "a/b", ".hidden", ""] {
            assert!(store.record_path(task).is_err());
        }
        let dir = repo.0.join(".multiverse/tasks");
        fs::create_dir_all(&dir).unwrap();
        link(&repo.0, &dir.join("owner"));
        assert!(store.record_path("owner").is_err());
        assert!(store
            .record(&ScratchPane::new("owner", "p1").unwrap())
            .is_err());
    }

    #[test]
    fn sorted_ascii_json_matches_python_and_legacy_ids_read() {
        let repo = TempRepo::new();
        let store = ScratchStore::new(&repo.0).unwrap();
        let record = ScratchPane::new("20261101-fixer-abcdef", "p1").unwrap();
        assert_eq!(record.encode().unwrap(), "{\"name\": \"scratch-20261101-fixer-abcdef\", \"pane\": \"p1\", \"task\": \"20261101-fixer-abcdef\"}\n");
        assert_eq!(ascii_json("é😀").unwrap(), "\"\\u00e9\\ud83d\\ude00\"");
        store.record(&record).unwrap();
        assert_eq!(store.load(&record.task).unwrap(), Some(record.clone()));
        assert!(store.record(&record).is_err());
        assert_mode(&store.record_path(&record.task).unwrap(), 0o600);
    }

    #[test]
    fn close_checks_fresh_ownership_and_preserves_record_on_failure() {
        let repo = TempRepo::new();
        let store = ScratchStore::new(&repo.0).unwrap();
        let record = ScratchPane::new("owner", "p1").unwrap();
        store.record(&record).unwrap();
        let mut panes = Panes {
            label: "foreign".into(),
            fail: false,
            closed: false,
        };
        assert!(store.close("owner", &mut panes).is_err());
        assert!(!panes.closed);
        panes.label = record.name;
        panes.fail = true;
        assert!(store.close("owner", &mut panes).is_err());
        assert!(store.load("owner").unwrap().is_some());
        panes.fail = false;
        assert_eq!(store.read("owner", &mut panes).unwrap(), "visible text");
        assert!(store.close("owner", &mut panes).unwrap());
        assert!(panes.closed);
        assert!(!store.close("owner", &mut panes).unwrap());
    }

    #[test]
    fn record_ownership_and_symlink_file_are_checked() {
        let repo = TempRepo::new();
        let store = ScratchStore::new(&repo.0).unwrap();
        let record = ScratchPane::new("owner", "p1").unwrap();
        store.record(&record).unwrap();
        let path = store.record_path("owner").unwrap();
        fs::write(
            &path,
            "{\"task\":\"other\",\"name\":\"scratch-owner\",\"pane\":\"p1\"}\n",
        )
        .unwrap();
        assert!(store.load("owner").is_err());
        fs::remove_file(&path).unwrap();
        link(&repo.0.join("README.md"), &path);
        assert!(store.load("owner").is_err());
    }

    #[test]
    fn replacement_record_survives_a_concurrent_close() {
        struct ReplacingPanes(PathBuf);
        impl ScratchPanes for ReplacingPanes {
            fn label(&mut self, _: &str) -> Result<String> {
                Ok("scratch-owner".into())
            }
            fn read(&mut self, _: &str) -> Result<String> {
                unreachable!()
            }
            fn close(&mut self, _: &str) -> Result<()> {
                fs::write(&self.0, ScratchPane::new("owner", "p2")?.encode()?)?;
                Ok(())
            }
        }
        let repo = TempRepo::new();
        let store = ScratchStore::new(&repo.0).unwrap();
        store
            .record(&ScratchPane::new("owner", "p1").unwrap())
            .unwrap();
        let mut panes = ReplacingPanes(store.record_path("owner").unwrap());
        assert!(store.close("owner", &mut panes).is_err());
        assert_eq!(store.load("owner").unwrap().unwrap().pane, "p2");
    }
}
