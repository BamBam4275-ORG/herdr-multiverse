//! Task directories: status is `done|blocked|failed` only, and
//! absence means still running.
//!
//! Mirrors [`TaskStatus`] (`brief.py:47-70`) and the read side of
//! `runner.read_status` (`runner.py:703-722`): a missing status file,
//! an unreadable one, or one holding anything outside these three
//! tokens all collapse to "still running" — a crashed agent never
//! writes anything, so absence must never be promoted to any of the
//! three terminal states on its own (spec §5/§3.1).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use mv_core::proc::{self, Capture, GroupChild, Limits};
use mv_core::time::{format_seconds_utc, now_utc};
use mv_herdr::envelope::AgentState;
use mv_herdr::listing::{parse_herdr_listing, HerdrListing, NeedsCwd};
use mv_herdr::{argv, run};
use time::OffsetDateTime;

use crate::backlog::{self, json_encode_str};
use crate::index::{records as index_records, IndexedRecord, Selector};
use crate::log::{with_lock_retry, LogError, ProjectLog};
use crate::worktrees::{checked_git, checked_git_output, WorktreeError};

/// The three values a specialist may write to its status file.
///
/// All three are terminal — that is the point of the file (§3.1:
/// "never act on assumptions from a still-running task; read
/// `result.md` only when `status` is terminal"). A running task has no
/// status file at all; absence is the non-terminal case, represented
/// here by [`read_status`] returning `None` rather than a fourth
/// variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    Done,
    Blocked,
    Failed,
}

impl TaskStatus {
    /// All three values, in the order offered to a specialist.
    pub const ALL: [TaskStatus; 3] = [TaskStatus::Done, TaskStatus::Blocked, TaskStatus::Failed];

    /// The exact token a specialist writes to the status file.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Done => "done",
            TaskStatus::Blocked => "blocked",
            TaskStatus::Failed => "failed",
        }
    }

    /// Parse a status file's contents. Whitespace and case are
    /// forgiven (a trailing newline from `echo` is the common case);
    /// anything else is rejected rather than promoted to a fourth
    /// status — an agent that wrote `"complete"` or `"ok"` did not
    /// follow the protocol.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "done" => Some(TaskStatus::Done),
            "blocked" => Some(TaskStatus::Blocked),
            "failed" => Some(TaskStatus::Failed),
            _ => None,
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The three permitted status values, rendered as backticked prose
/// (`` `done`, `blocked`, `failed` ``) for the brief's "On completion"
/// section.
///
/// Derived from [`TaskStatus::ALL`] rather than written out a second
/// time, so a brief can never list a value this reader does not
/// accept, or omit one it does (mirrors `_status_values`,
/// `brief.py:73-80`).
pub fn status_values_markdown() -> String {
    TaskStatus::ALL
        .iter()
        .map(|status| format!("`{status}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Some agents finished from inside their task directory and repeated the
/// relative task path. Read that nested copy only when the canonical entry
/// is missing; invalid, stale, empty or unreadable canonical files still win.
/// Nested entries must be regular files, never symlinks to other outcomes.
/// This compatibility lookup never writes or moves either file.
fn task_read_path(path: &Path) -> PathBuf {
    if !matches!(std::fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
    {
        return path.to_path_buf();
    }
    let Some(task_dir) = path.parent() else {
        return path.to_path_buf();
    };
    let Some(task_id) = task_dir.file_name().and_then(|name| name.to_str()) else {
        return path.to_path_buf();
    };
    if !mv_core::id::is_valid_identifier(task_id)
        || task_dir.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new("tasks"))
        || task_dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            != Some(std::ffi::OsStr::new(".multiverse"))
    {
        return path.to_path_buf();
    }
    let Some(file) = path.file_name() else {
        return path.to_path_buf();
    };
    let nested = task_dir.join(".multiverse/tasks").join(task_id).join(file);
    if std::fs::symlink_metadata(&nested).is_ok_and(|meta| meta.file_type().is_file()) {
        nested
    } else {
        path.to_path_buf()
    }
}

/// Read a task's status file.
///
/// `None` means "still running" — the file is absent, unreadable, or
/// holds something other than one of [`TaskStatus`]'s three tokens. A
/// handful of retries absorb a truncate-then-write race a plain
/// overwrite can expose to a reader for one read (`runner.py:703-722`
/// notes the same race on the Python side).
pub fn read_status(status_path: &Path) -> Option<TaskStatus> {
    let status_path = task_read_path(status_path);
    for _attempt in 0..3 {
        match std::fs::read_to_string(&status_path) {
            Ok(text) => {
                if let Some(status) = TaskStatus::parse(&text) {
                    return Some(status);
                }
                return None;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => continue,
        }
    }
    None
}

/// How far before a run's own start a status file's mtime may fall and
/// still count as that run's. The start is a full-precision
/// `SystemTime::now()`, but a filesystem stamps mtimes from its own, coarser
/// clock (Linux ext4 was seen about 5 ms behind), so a status written just
/// after the start can carry an earlier mtime. Two seconds also covers
/// one-second mtimes and small clock skew.
///
/// The window cannot let in an earlier run's status: dispatch never reuses
/// a task id that has a branch, a task directory or a routing-log record,
/// and creates the new task directory exclusively, so it starts with no
/// status file. The mtime check is a second line of defence behind that.
/// `dispatch --wait` skips it while the directory is still the one it
/// created. Readers of recorded history skip it when the directory's
/// [`LAUNCH_ID_FILE`] holds the id the run's `event=dispatch` recorded, and
/// rely on it otherwise.
const STATUS_MTIME_TOLERANCE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a file stamped `modified` is too old to belong to the run that
/// started at `since`, allowing for [`STATUS_MTIME_TOLERANCE`].
fn predates_run(modified: std::time::SystemTime, since: std::time::SystemTime) -> bool {
    since
        .duration_since(modified)
        .is_ok_and(|age| age > STATUS_MTIME_TOLERANCE)
}

/// Whether a status file exists at `status_path` but is older than the run
/// that started at `since` — the case [`read_status_since`] reports as the
/// same `None` a missing file gets.
pub fn status_predates_run(status_path: &Path, since: std::time::SystemTime) -> bool {
    std::fs::metadata(task_read_path(status_path))
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| predates_run(modified, since))
}

/// Like [`read_status`], but a status file whose mtime predates `since`
/// by more than two seconds reads as absent rather than terminal — the rule
/// Python's `_status_predates_run` applies (`tasks.py:811-839`), plus a
/// tolerance for coarse filesystem timestamps: a status file left over from
/// a previous occupant of this task id must never be read as *this* run's
/// own terminal state. A caller driving automatic completion detection
/// across a same-id redispatch (e.g. `mv_engine::runner::wait_for_result`)
/// should use this instead of [`read_status`] (`critic-history-compat.md`
/// finding 6).
pub fn read_status_since(status_path: &Path, since: std::time::SystemTime) -> Option<TaskStatus> {
    let status_path = task_read_path(status_path);
    let modified = std::fs::metadata(&status_path).ok()?.modified().ok()?;
    if predates_run(modified, since) {
        return None;
    }
    read_status(&status_path)
}

/// The file in a task directory naming the run that created it: 32 lowercase
/// hex digits, no newline, mode 0600. The dispatch runner writes it before
/// the brief, and the run's `event=dispatch` line repeats it as `launch_id=`.
/// A task dispatched by an older version has neither.
pub const LAUNCH_ID_FILE: &str = "launch-id";

const LAUNCH_ID_LEN: usize = 32;

/// Write a fresh random [`LAUNCH_ID_FILE`] into `task_dir`, which the caller
/// has just created exclusively.
pub fn write_launch_id(task_dir: &Path) -> std::io::Result<()> {
    use std::io::Read;

    let mut bytes = [0u8; LAUNCH_ID_LEN / 2];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    mv_core::atomic::write_atomic(&task_dir.join(LAUNCH_ID_FILE), id.as_bytes())
}

/// The launch id in `task_dir`. `None` when the file is absent, unreadable,
/// not a plain regular file, or not exactly what [`write_launch_id`] writes.
pub fn read_launch_id(task_dir: &Path) -> Option<String> {
    use std::io::Read;

    let file = mv_core::secure_open::open_regular(task_dir, Path::new(LAUNCH_ID_FILE), "launch id")
        .ok()?;
    let mut id = String::new();
    file.take(LAUNCH_ID_LEN as u64 + 1)
        .read_to_string(&mut id)
        .ok()?;
    let valid = id.len() == LAUNCH_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid.then_some(id)
}

/// Whether the task directory holding `status_path` is the one the run
/// recorded as `launch_id` created. That directory started empty, so any
/// status in it is that run's whatever its mtime says.
fn in_run_task_dir(status_path: &Path, launch_id: Option<&str>) -> bool {
    launch_id.is_some() && status_path.parent().and_then(read_launch_id).as_deref() == launch_id
}

/// The start a status file at `status_path` must not predate, or `None` when
/// its mtime does not matter: the start is unknown, or the launch id already
/// ties the file to the run. The id is read only for a file the mtime check
/// would reject, so the usual read opens nothing extra.
fn status_cutoff(
    status_path: &Path,
    launch_id: Option<&str>,
    since: Option<OffsetDateTime>,
) -> Option<std::time::SystemTime> {
    let since = since.and_then(offset_to_system_time)?;
    let own = status_predates_run(status_path, since) && in_run_task_dir(status_path, launch_id);
    (!own).then_some(since)
}

fn offset_to_system_time(when: OffsetDateTime) -> Option<std::time::SystemTime> {
    let unix = when.unix_timestamp();
    if unix < 0 {
        return None;
    }
    Some(std::time::UNIX_EPOCH + std::time::Duration::new(unix as u64, when.nanosecond()))
}

/// `task`'s lane worktree directory after validating `lane_task_id` is a
/// single identifier component — Python's `_safe_lane_root`. A hostile
/// `branch=` tail must never join past `.multiverse/worktrees/`.
pub fn safe_lane_root(project_root: &Path, lane_task_id: &str) -> Option<PathBuf> {
    if !mv_core::id::is_valid_identifier(lane_task_id) {
        return None;
    }
    Some(
        project_root
            .join(".multiverse/worktrees")
            .join(lane_task_id),
    )
}

/// `None` when `task_id` is not a single identifier component — the same
/// guard [`safe_lane_root`] applies to `lane_task_id`, just above, before
/// either is joined into a path. A hostile `task_id` (e.g. `../x`) must
/// never be joined past `.multiverse/tasks/`.
fn status_path_under(parent: &Path, task_id: &str) -> Option<PathBuf> {
    if !mv_core::id::is_valid_identifier(task_id) {
        return None;
    }
    Some(
        parent
            .join(".multiverse/tasks")
            .join(task_id)
            .join("status"),
    )
}

fn read_status_maybe_since(
    path: &Path,
    since: Option<std::time::SystemTime>,
) -> Option<TaskStatus> {
    match since {
        Some(since) => read_status_since(path, since),
        None => read_status(path),
    }
}

/// A task's own id paired with the lane id its worktree status file
/// lives under — named fields instead of two adjacent `&str`s so a
/// cross-crate call site can't transpose them without the swap being
/// visible in the field names at the call site itself.
pub struct TaskRef<'a> {
    pub task_id: &'a str,
    pub lane_task_id: &'a str,
    /// `launch_id=` on the task's newest `event=dispatch` line; `None` when
    /// that line has none (a dispatch by an older version).
    pub launch_id: Option<&'a str>,
}

/// Writer status is read from the lane worktree first, then the project
/// `.multiverse/tasks/` tree. A status whose mtime predates `since`
/// (this run's `event=started`, else `event=dispatch`) is ignored as an
/// earlier occupant's leftover — Python's `resolve` / `_status_predates_run`
/// — unless the launch id beside it matches [`TaskRef::launch_id`].
pub fn read_writer_status(
    root: &Path,
    task: TaskRef,
    since: Option<OffsetDateTime>,
) -> Option<TaskStatus> {
    match read_writer_status_verbose(root, task, since) {
        StatusRead::Terminal(status) => Some(status),
        StatusRead::Absent | StatusRead::Unrecognized(_) => None,
    }
}

/// Like [`read_status_verbose`], but a status file whose mtime predates
/// `since` reads as [`StatusRead::Absent`] rather than whatever it holds —
/// the same `since` rule [`read_status_maybe_since`] applies for the
/// terminal-only reader.
fn read_status_verbose_maybe_since(
    path: &Path,
    since: Option<std::time::SystemTime>,
) -> StatusRead {
    let path = task_read_path(path);
    if let Some(since) = since {
        match std::fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
        {
            Some(modified) if predates_run(modified, since) => return StatusRead::Absent,
            Some(_) => {}
            None => return StatusRead::Absent,
        }
    }
    read_status_verbose(&path)
}

/// Like [`read_writer_status`], but keeps an unrecognized status file's raw
/// contents instead of collapsing it to the same `None` a never-written
/// file reads as — the read [`sweep_tasks`] needs so a garbled token
/// (card `20261117-b-437eeb`) can be told apart from a silent crash
/// downstream, in [`SweepTask::unrecognized_status`].
///
/// Same lane-then-root precedence as [`read_writer_status`]: a *terminal*
/// value at either location wins outright (lane first). Failing that, an
/// unrecognized value from either location is still worth surfacing — the
/// lane's own copy first, since that is where a dispatched writer's status
/// file actually lives — rather than letting a root-side absence erase
/// evidence the lane side already found.
pub fn read_writer_status_verbose(
    root: &Path,
    task: TaskRef,
    since: Option<OffsetDateTime>,
) -> StatusRead {
    let TaskRef {
        task_id,
        lane_task_id,
        launch_id,
    } = task;
    let read = |path: PathBuf| {
        read_status_verbose_maybe_since(&path, status_cutoff(&path, launch_id, since))
    };
    let lane_read = safe_lane_root(root, lane_task_id)
        .and_then(|lane| status_path_under(&lane, task_id))
        .map(read)
        .unwrap_or(StatusRead::Absent);
    if matches!(lane_read, StatusRead::Terminal(_)) {
        return lane_read;
    }
    let root_read = status_path_under(root, task_id)
        .map(read)
        .unwrap_or(StatusRead::Absent);
    if matches!(root_read, StatusRead::Terminal(_)) {
        return root_read;
    }
    match lane_read {
        StatusRead::Unrecognized(_) => lane_read,
        _ => root_read,
    }
}

fn lane_holds_current_status(root: &Path, task: &SweepTask) -> bool {
    let Some(lane) = safe_lane_root(root, lane_task_id(task)) else {
        return false;
    };
    let Some(path) = status_path_under(&lane, &task.task_id) else {
        return false;
    };
    let cutoff = status_cutoff(
        &path,
        task.launch_id.as_deref(),
        task.started_at.or(task.dispatched_at),
    );
    read_status_maybe_since(&path, cutoff).is_some()
}

/// `result.md` for a `done` outcome: the lane copy when that is where
/// this run's status lives, else the main checkout — Python `reconcile`'s
/// `result_root` choice.
fn has_usable_result_for(root: &Path, task: &SweepTask) -> bool {
    if lane_holds_current_status(root, task) {
        if let Some(lane) = safe_lane_root(root, lane_task_id(task)) {
            return has_usable_result(&lane, &task.task_id);
        }
    }
    has_usable_result(root, &task.task_id)
}

/// What [`read_status`]'s `None` collapses away: a status file that was
/// never written at all, versus one that was written but holds something
/// outside the three terminal tokens (the live fleet has seen `donedone`,
/// `donedonedone`, `doneblocked` from partial writes). Listing reads
/// (`read_status`) rightly treat both as "still running"; `result`'s
/// refusal text must tell them apart — "no status file" is ambiguous
/// (could still be running), "unrecognized status" is a reader refusing
/// to guess at a value it has never seen before (spec-on-disk-contract.md's
/// `tasks/<task-id>/status` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusRead {
    Absent,
    Unrecognized(String),
    Terminal(TaskStatus),
}

/// Like [`read_status`], but keeps the raw (trimmed) contents on failure
/// instead of discarding them, and keeps "never written" distinct from
/// "written, not one of the three tokens".
pub fn read_status_verbose(status_path: &Path) -> StatusRead {
    let status_path = task_read_path(status_path);
    for _attempt in 0..3 {
        match std::fs::read_to_string(&status_path) {
            Ok(text) => {
                return match TaskStatus::parse(&text) {
                    Some(status) => StatusRead::Terminal(status),
                    None => StatusRead::Unrecognized(text.trim().to_string()),
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return StatusRead::Absent,
            Err(_) => continue,
        }
    }
    StatusRead::Absent
}

/// Fields an `event=result` line must carry before it counts as a *usable*
/// outcome (`accounts.py`'s `_USABLE_RESULT_FIELD_PREFIXES`).
const RESULT_FIELDS: &[&str] = &["status", "state", "revisions"];

/// Fields an `event=supersede` line must carry before it counts as a
/// *usable* correction (`accounts.py`'s `_USABLE_SUPERSEDE_FIELD_PREFIXES`).
const SUPERSEDE_FIELDS: &[&str] = &["supersedes", "status", "state", "reason"];

/// A reason/note body's limit, matching `activity.MAX_BODY_BYTES`
/// (`activity.py:305`) — the same bound `supersede_log_line` enforces via
/// `activity._validate_body`.
const MAX_REASON_BYTES: usize = 4096;

/// Every line ordinal one task's own outcome records could be named by
/// (`--supersedes`/`--acknowledges`), what (if anything) has already
/// superseded each one, and each one's own `when` for display.
///
/// Mirrors `accounts._outcome_targets`: ordinals are 1-based positions over
/// **every raw line** the routing log has, not just the ones recognized
/// here — [`crate::index`] already counts that way (`IndexEntry::ordinal`
/// is 0-based; this adds the `+1` the display convention elsewhere in this
/// crate already uses for `#<line>`).
#[derive(Debug, Default, Clone)]
pub struct OutcomeTargets {
    /// Ordinals of every `event=result`/`event=supersede` line that carries
    /// a complete set of outcome fields — the only lines `--supersedes`/
    /// `--acknowledges` may name.
    pub targetable: BTreeSet<u64>,
    /// Ordinal of an already-superseded target mapped to the
    /// `(status, state)` it was corrected to, so a repeat of the same
    /// correction can be recognized as a no-op instead of a conflict.
    pub applied: BTreeMap<u64, (String, String)>,
    /// Ordinal mapped to that line's own `when`, kept only so error text can
    /// list known outcome lines for a human to recognize.
    pub when_by_ordinal: BTreeMap<u64, String>,
}

/// Scan `root`'s routing log for every outcome record `task` has written —
/// `event=result` or `event=supersede`, each carrying a complete set of
/// outcome fields. Only meaningful as a snapshot: a concurrent writer can
/// invalidate it before a caller acts on it, the same caveat
/// `accounts._outcome_targets` states for itself.
pub fn outcome_targets(
    root: &Path,
    task: &str,
) -> Result<OutcomeTargets, crate::log::HistoryUnreadable> {
    let mut out = OutcomeTargets::default();
    let (_, snapshot) = crate::log::read_history_for_root(root)?;
    let recs = snapshot.records(Selector::Tasks);
    for rec in &recs {
        let Ok(parsed) = rec.parse() else { continue };
        if parsed.fields.get("task").map(String::as_str) != Some(task) {
            continue;
        }
        let ordinal = rec.entry.ordinal + 1;
        match parsed.event() {
            "result" if RESULT_FIELDS.iter().all(|f| parsed.fields.contains_key(*f)) => {
                out.targetable.insert(ordinal);
                out.when_by_ordinal.insert(ordinal, parsed.when.clone());
            }
            "supersede"
                if SUPERSEDE_FIELDS
                    .iter()
                    .all(|f| parsed.fields.contains_key(*f)) =>
            {
                out.targetable.insert(ordinal);
                out.when_by_ordinal.insert(ordinal, parsed.when.clone());
                if let Some(target) = parsed
                    .fields
                    .get("supersedes")
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    let status = parsed.fields.get("status").cloned().unwrap_or_default();
                    let state = parsed.fields.get("state").cloned().unwrap_or_default();
                    out.applied.insert(target, (status, state));
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Every ordinal `task` already has an `event=acknowledged` record for
/// (`accounts._acknowledged_targets`).
fn acknowledged_targets(
    root: &Path,
    task: &str,
) -> Result<BTreeSet<u64>, crate::log::HistoryUnreadable> {
    let mut out = BTreeSet::new();
    let (_, snapshot) = crate::log::read_history_for_root(root)?;
    let recs = snapshot.records(Selector::Tasks);
    for rec in &recs {
        let Ok(parsed) = rec.parse() else { continue };
        if parsed.fields.get("task").map(String::as_str) != Some(task) {
            continue;
        }
        if parsed.event() != "acknowledged" {
            continue;
        }
        if let Some(target) = parsed
            .fields
            .get("acknowledges")
            .and_then(|v| v.parse::<u64>().ok())
        {
            out.insert(target);
        }
    }
    Ok(out)
}

/// Every task whose newest outcome record is itself acknowledged.
///
/// An acknowledgement names one line, so an outcome recorded after it is new
/// again, and one that names an older line says nothing about the newest. A
/// `status=none` result is no outcome.
pub fn acknowledged_tasks(records: &[IndexedRecord]) -> BTreeSet<String> {
    let mut acknowledged: BTreeMap<&str, BTreeSet<u64>> = BTreeMap::new();
    for record in records.iter().filter(|r| r.entry.event == "acknowledged") {
        let target = record
            .parse()
            .ok()
            .and_then(|parsed| parsed.fields.get("acknowledges")?.parse::<u64>().ok());
        if let Some(target) = target {
            let task = record.entry.task.as_str();
            acknowledged.entry(task).or_default().insert(target);
        }
    }
    let mut newest: BTreeMap<&str, u64> = BTreeMap::new();
    for record in records {
        let task = record.entry.task.as_str();
        if !matches!(record.entry.event.as_str(), "result" | "supersede")
            || !acknowledged.contains_key(task)
        {
            continue;
        }
        let outcome = record.parse().is_ok_and(|parsed| {
            parsed.event() == "supersede"
                || parsed.fields.get("status").map(String::as_str) != Some("none")
        });
        if outcome {
            newest.insert(task, record.entry.ordinal + 1);
        }
    }
    newest
        .into_iter()
        .filter(|(task, line)| acknowledged[task].contains(line))
        .map(|(task, _)| task.to_string())
        .collect()
}

/// `task`'s outcome record at line `ordinal`'s own `status`/`state` fields,
/// read straight off the routing log — `"?"` for either field a damaged or
/// unexpectedly short line is missing (`accounts._current_outcome_fields`).
pub fn current_outcome_fields(root: &Path, ordinal: u64) -> (String, String) {
    let log_path = ProjectLog::new(root).path().to_path_buf();
    let Ok(text) = std::fs::read_to_string(&log_path) else {
        return ("?".to_string(), "?".to_string());
    };
    let Some(line) = text.lines().nth((ordinal.saturating_sub(1)) as usize) else {
        return ("?".to_string(), "?".to_string());
    };
    let parts: Vec<&str> = line.split('\t').collect();
    let status = parts
        .iter()
        .find_map(|p| p.strip_prefix("status="))
        .unwrap_or("?")
        .to_string();
    let state = parts
        .iter()
        .find_map(|p| p.strip_prefix("state="))
        .unwrap_or("?")
        .to_string();
    (status, state)
}

/// The known-outcome-lines listing every `UnknownSupersedeTargetError`/
/// `UnknownAcknowledgeTargetError` message carries.
fn known_lines_listing(when_by_ordinal: &BTreeMap<u64, String>) -> String {
    if when_by_ordinal.is_empty() {
        return "  (no outcome records at all)".to_string();
    }
    when_by_ordinal
        .iter()
        .map(|(ordinal, when)| format!("  - line {ordinal} ({when})"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Rejects a `task`/`status`/`state` value that could smuggle a duplicate
/// field into the tab-separated routing-log line: a tab, CR, or LF breaks
/// the line's own field separator, and `=` lets the value be read back as
/// `key=value` once it lands inside a field that is itself `key=<this>`
/// (card `20261116-b-5f49bd` — a tab in `--state` let a duplicate `status=`
/// field through, after which `outcome_targets` and `current_outcome_fields`
/// disagreed about what the line said). Leading/trailing space is rejected
/// too, as a value that was never meant to look like this.
fn validate_log_field(flag: &str, value: &str) -> Result<(), String> {
    if value.contains(['\t', '\r', '\n', '=']) {
        return Err(format!(
            "{flag}: must not contain a tab, carriage return, line feed, or '=' — any of those \
             could smuggle an extra field into the tab-separated routing-log line (got {value:?})"
        ));
    }
    if value.starts_with(' ') || value.ends_with(' ') {
        return Err(format!(
            "{flag}: must not have a leading or trailing space (got {value:?})"
        ));
    }
    Ok(())
}

fn validate_reason(reason: &str) -> Result<(), SupersedeError> {
    let bytes = reason.as_bytes();
    if bytes.contains(&0) {
        return Err(SupersedeError::InvalidReason(
            "message body must not contain a NUL byte".to_string(),
        ));
    }
    if bytes.len() > MAX_REASON_BYTES {
        return Err(SupersedeError::InvalidReason(format!(
            "message body is {} bytes; the limit is {MAX_REASON_BYTES} (4 KiB)",
            bytes.len()
        )));
    }
    Ok(())
}

/// `SupersedeError::Conflicting`'s payload, boxed so the common,
/// cheap-to-construct variants of [`SupersedeError`] stay small
/// (`clippy::result_large_err`).
#[derive(Debug)]
pub struct ConflictingSupersede {
    /// The task whose outcome record is being superseded.
    pub task: String,
    /// Ordinal of the outcome record the new correction targets.
    pub supersedes: u64,
    /// `when` of the correction already on file for this target.
    pub when: String,
    /// `status` the existing correction recorded.
    pub existing_status: String,
    /// `state` the existing correction recorded.
    pub existing_state: String,
    /// `status` the new, refused correction tried to record.
    pub attempted_status: String,
    /// `state` the new, refused correction tried to record.
    pub attempted_state: String,
}

impl fmt::Display for ConflictingSupersede {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}@line {} ({}) was already superseded with status={} state={}; refusing to also \
             record status={} state={} for the same target — supersede the corrector instead, \
             not the same target twice",
            self.task,
            self.supersedes,
            self.when,
            self.existing_status,
            self.existing_state,
            self.attempted_status,
            self.attempted_state
        )
    }
}

/// Every reason a correction is refused — mirrors `accounts.SupersedeError`
/// and its subclasses.
#[derive(Debug, thiserror::Error)]
pub enum SupersedeError {
    #[error(
        "refusing to supersede {task}@line {supersedes} with no reason: a correction with no \
         evidence is the same unsupported assertion this mechanism exists to fix"
    )]
    MissingReason { task: String, supersedes: u64 },
    #[error("--reason: {0}")]
    InvalidReason(String),
    #[error("{0}")]
    InvalidField(String),
    #[error(
        "{task} has no outcome record at line {supersedes} to supersede.\nknown outcome record \
         lines for {task}:\n{listing}"
    )]
    UnknownTarget {
        task: String,
        supersedes: u64,
        listing: String,
    },
    #[error("{0}")]
    Conflicting(Box<ConflictingSupersede>),
    #[error(transparent)]
    HistoryUnreadable(#[from] crate::log::HistoryUnreadable),
    #[error(transparent)]
    Log(#[from] LogError),
}

/// Append a correction for `task`'s outcome record at line ordinal
/// `supersedes`, unless this exact correction is already there.
///
/// Mirrors `accounts.append_supersede_if_absent`: never a rewrite, never a
/// delete, and `reason` is mandatory. Returns whether it appended — `false`
/// means this exact correction (same target, status, state) was already
/// recorded.
#[allow(clippy::too_many_arguments)]
pub fn append_supersede_if_absent(
    root: &Path,
    task: &str,
    supersedes: u64,
    status: &str,
    state: &str,
    reason: &str,
    revisions: i64,
    when: Option<OffsetDateTime>,
) -> Result<bool, SupersedeError> {
    validate_log_field("--supersede", task).map_err(SupersedeError::InvalidField)?;
    validate_log_field("--status", status).map_err(SupersedeError::InvalidField)?;
    validate_log_field("--state", state).map_err(SupersedeError::InvalidField)?;
    if reason.is_empty() {
        return Err(SupersedeError::MissingReason {
            task: task.to_string(),
            supersedes,
        });
    }
    validate_reason(reason)?;

    let log = ProjectLog::new(root);
    let lock = log.lock()?;
    let targets = outcome_targets(root, task)?;
    if !targets.targetable.contains(&supersedes) {
        return Err(SupersedeError::UnknownTarget {
            task: task.to_string(),
            supersedes,
            listing: known_lines_listing(&targets.when_by_ordinal),
        });
    }
    let attempted = (status.to_string(), state.to_string());
    if let Some(existing) = targets.applied.get(&supersedes) {
        if existing == &attempted {
            return Ok(false);
        }
        return Err(SupersedeError::Conflicting(Box::new(
            ConflictingSupersede {
                task: task.to_string(),
                supersedes,
                when: targets
                    .when_by_ordinal
                    .get(&supersedes)
                    .cloned()
                    .unwrap_or_default(),
                existing_status: existing.0.clone(),
                existing_state: existing.1.clone(),
                attempted_status: attempted.0,
                attempted_state: attempted.1,
            },
        )));
    }

    let moment = when.unwrap_or_else(now_utc);
    let stamp = format_seconds_utc(moment);
    let supersedes_when = targets
        .when_by_ordinal
        .get(&supersedes)
        .cloned()
        .unwrap_or_default();
    let reason_json = json_encode_str(reason);
    let line = format!(
        "{stamp}\tevent=supersede\ttask={task}\tsupersedes={supersedes}\t\
         supersedes_when={supersedes_when}\tstatus={status}\tstate={state}\t\
         revisions={revisions}\treason={reason_json}"
    );
    lock.append(&line)?;
    Ok(true)
}

/// Every reason an acknowledgement is refused — mirrors
/// `accounts.AcknowledgeError`.
#[derive(Debug, thiserror::Error)]
pub enum AcknowledgeError {
    #[error(
        "{task} has no outcome record at line {acknowledges} to acknowledge.\nknown outcome \
         record lines for {task}:\n{listing}"
    )]
    UnknownTarget {
        task: String,
        acknowledges: u64,
        listing: String,
    },
    #[error("{0}")]
    InvalidField(String),
    #[error(transparent)]
    HistoryUnreadable(#[from] crate::log::HistoryUnreadable),
    #[error(transparent)]
    Log(#[from] LogError),
}

/// Append an acknowledgement of `task`'s outcome record at line ordinal
/// `acknowledges`, unless it is already there.
///
/// Mirrors `accounts.append_acknowledge_if_absent`: never touches `status`
/// or `state`. Returns whether it appended.
pub fn append_acknowledge_if_absent(
    root: &Path,
    task: &str,
    acknowledges: u64,
    when: Option<OffsetDateTime>,
) -> Result<bool, AcknowledgeError> {
    validate_log_field("--acknowledge", task).map_err(AcknowledgeError::InvalidField)?;
    let log = ProjectLog::new(root);
    let lock = log.lock()?;
    let targets = outcome_targets(root, task)?;
    if !targets.targetable.contains(&acknowledges) {
        return Err(AcknowledgeError::UnknownTarget {
            task: task.to_string(),
            acknowledges,
            listing: known_lines_listing(&targets.when_by_ordinal),
        });
    }
    if acknowledged_targets(root, task)?.contains(&acknowledges) {
        return Ok(false);
    }
    let moment = when.unwrap_or_else(now_utc);
    let stamp = format_seconds_utc(moment);
    let line = format!("{stamp}\tevent=acknowledged\ttask={task}\tacknowledges={acknowledges}");
    lock.append(&line)?;
    Ok(true)
}

// ---------------------------------------------------------------------
// `multiverse sweep` support: reconcile settled-but-unrecorded tasks,
// reclaim a clean recorded task's still-open pane.
// ---------------------------------------------------------------------

/// One pane Herdr currently reports as live, trimmed to the one field
/// sweep's reconcile/reclaim comparisons need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAgent {
    /// The Herdr pane id this live agent occupies.
    pub pane_id: String,
}

/// One pane Herdr currently reports as live, carrying the agent name and
/// Herdr status token a reclaim confirmation needs (finding 3/7) that
/// [`LiveAgent`] deliberately does not — added as its own type, not new
/// fields on [`LiveAgent`], so every existing `AgentPanes::list` caller
/// and fake keeps compiling unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAgentStatus {
    /// The Herdr pane id this live agent occupies.
    pub pane_id: String,
    /// The agent's dispatch-time name, when Herdr's listing includes one —
    /// used to confirm a pane's current occupant still matches who it was
    /// handed to, not just that the pane id is still live.
    pub name: Option<String>,
    /// The agent's current Herdr status token, when known — lets a reclaim
    /// confirmation check readiness without a second round trip.
    pub status: Option<AgentState>,
}

/// One pane Herdr has open, whether or not an agent is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPane {
    /// The Herdr pane id.
    pub pane_id: String,
    /// The pane's label, which ends in the task id for a dispatched pane.
    pub label: Option<String>,
}

/// What [`AgentPanes::confirm_live`] found when asked, right now, whether
/// one specific name is still live in one specific pane.
///
/// `state_change_seq` is carried along only when the implementor can
/// actually read it (card `20261105-b-bfc75b`): a continuing Herdr session
/// never sees its own counter go backwards, so a caller that captured an
/// earlier value and sees a lower one here has proof this is a *different*
/// session now answering to the same name in the same pane — not a stale
/// read of the one it found before. `None` means "can't tell" and must
/// never be read as "no change" or "reset to zero".
///
/// `cwd` and `terminal_id` (card `20261106-b-9d70c7`) exist for the same
/// reason: a reissued deterministic name occupying a *recycled* pane id
/// (after a Herdr restart) still matches on name, pane id, and even
/// readiness — `unfinished_agent_names` reserves a name only until its
/// agent has started, so after that uniqueness at mint time is only the
/// live `agent list`. `cwd` is the one field here that is actually
/// dispatch-unique for a task with its own worktree
/// (`occupant_cwd_confirms_lane`'s own caller requires it to
/// canonicalize to that lane). `terminal_id` is carried for the same
/// "can't tell" posture but is not itself a gate: this port has no
/// evidence it survives a Herdr restart, only that `fake-herdr` derives
/// it from the pane id (so a unit test against the fake could not prove
/// reuse with it either way).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveConfirmation {
    /// Whether the confirmed agent is currently ready for input.
    pub ready: bool,
    /// Herdr's state-change counter at confirmation time, when the
    /// implementor can read it. `None` means "can't tell"; a lower value
    /// than one captured earlier proves a different session now answers to
    /// this name in this pane (see the struct doc above).
    pub state_change_seq: Option<u64>,
    /// The confirmed agent's current working directory, when known — the
    /// one field here that is dispatch-unique for a task with its own
    /// worktree, so callers use it to confirm the occupant is actually
    /// this task's lane and not a reissued name elsewhere.
    pub cwd: Option<PathBuf>,
    /// The confirmed agent's terminal id, when known. Carried for the same
    /// "can't tell" posture as `state_change_seq`, but is not itself a gate
    /// — this port has no evidence it survives a Herdr restart.
    pub terminal_id: Option<String>,
}

/// Reads Herdr's live agent list and closes a settled pane.
/// [`HerdrAgents`] is the real implementation; a sweep's own tests inject
/// a scripted fake instead — the same seam `scratch::ScratchPanes`/
/// `HerdrPanes` already establishes, so `cargo test` never reaches a real
/// Herdr socket.
pub trait AgentPanes {
    /// Every pane Herdr currently reports as live. A failed probe must
    /// collapse to an empty list here — callers that need to tell that
    /// apart from a confirmed-empty fleet should use
    /// [`AgentPanes::list_checked`] instead.
    fn list(&mut self) -> Vec<LiveAgent>;
    /// Closes `pane_id`. Returns whether Herdr itself reported success.
    fn close(&mut self, pane_id: &str) -> bool;

    /// Same probe as [`AgentPanes::list`], but distinguishes "Herdr
    /// confirmed the fleet empty" from "the probe itself failed" (finding
    /// 2: a failed listing must never be read as "no panes live"), and
    /// carries each pane's agent name/status for the idle/done reclaim
    /// confirmation (finding 3/7). `None` means the probe failed; `Some`
    /// (possibly empty) means Herdr actually answered. The default
    /// forwards to [`AgentPanes::list`], folding a failure into "empty"
    /// and leaving name/status unknown — the same posture every existing
    /// implementor already has, left unchanged unless it opts in.
    fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
        Some(
            self.list()
                .into_iter()
                .map(|agent| LiveAgentStatus {
                    pane_id: agent.pane_id,
                    name: None,
                    status: None,
                })
                .collect(),
        )
    }

    /// Visible text of `pane_id`, or `None` if the read itself failed
    /// (could not ask). A completed-but-unsuccessful read still returns
    /// its stdout — possibly empty — matching `_read_parked_pane_text`.
    /// Default is "could not ask" so existing fakes keep compiling.
    fn read_visible(&mut self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Confirms `name` is live in `pane_id` right now, asked directly
    /// rather than re-derived from a `pane_id` match against a separate
    /// `list`/`list_checked` snapshot: a pane id is reusable, and (same
    /// role/seat) an agent name is reissuable by a later, unrelated
    /// dispatch, so matching both against one listing already taken is not
    /// durable identity on its own (card `20261105-b-bfc75b`). `None`
    /// means `name` is not live in `pane_id` at all right now — gone,
    /// moved, or the probe itself failed — which a caller must treat
    /// exactly like "not live", never like "probably still fine".
    ///
    /// Default forwards to [`AgentPanes::list_checked`] and never reports
    /// [`LiveConfirmation::state_change_seq`] (`None`) — existing fakes
    /// keep compiling and behave exactly as before this method existed.
    /// [`HerdrAgents`] overrides with a single `agent get <name>`, the
    /// closest primitive available to asking Herdr "is this exact name
    /// still here" without a new command of its own.
    fn confirm_live(&mut self, pane_id: &str, name: &str) -> Option<LiveConfirmation> {
        let agents = self.list_checked()?;
        let agent = agents
            .into_iter()
            .find(|agent| agent.pane_id == pane_id && agent.name.as_deref() == Some(name))?;
        Some(LiveConfirmation {
            ready: agent.status.is_some_and(AgentState::is_ready_for_input),
            state_change_seq: None,
            cwd: None,
            terminal_id: None,
        })
    }

    /// Direct `pane get <pane_id>`'s own `label` right now — read
    /// separately from [`AgentPanes::confirm_live`]'s `agent get <name>`
    /// because the label lives on the *pane* record, not the agent's.
    /// `runner::pane_rename` always ends a dispatched pane's label with
    /// the dispatching task's own id, so this is the occupancy witness
    /// `supersede_collision_predecessor` and the reclaim paths use to
    /// catch a reissued name occupying a pane this codebase itself
    /// labelled for a different task (card `20261106-b-9d70c7`). `None`
    /// means "can't tell" (the read failed, or the reply had no label at
    /// all) — the caller must fail closed, exactly like every other probe
    /// failure here. Default forwards to nothing (`None`): a fake that
    /// never models labels keeps compiling but never confirms this gate.
    fn pane_label(&mut self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Visible text of `pane_id` whether or not Herdr detected an agent in
    /// it, which [`AgentPanes::read_visible`] needs. `None` when Herdr did
    /// not answer with the screen: that is not an empty pane.
    fn read_pane(&mut self, pane_id: &str) -> Option<String> {
        self.read_visible(pane_id)
    }

    /// [`AgentPanes::read_pane`] with the terminal's styling kept, for a
    /// reader of the agent's input box: only the styling tells a grey
    /// suggestion from typed text. `None` when Herdr did not answer with the
    /// screen, and by default.
    fn read_styled(&mut self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Every pane Herdr has open, including one with no agent in it, which
    /// [`AgentPanes::list_checked`] never names. `None` means "can't tell"
    /// and must never be read as "no panes". The default is `None`, so a
    /// fake that does not model panes proves nothing open or gone.
    fn open_panes(&mut self) -> Option<Vec<OpenPane>> {
        None
    }

    /// Whether `pane_id` is still open, agent or no agent. Unlike
    /// [`AgentPanes::list_checked`] this sees a pane whose agent never came
    /// up or has exited, and unlike [`AgentPanes::pane_label`] it tells a
    /// pane that is gone from a read that failed. Dispatch needs both before
    /// it starts a retry of the task that pane belonged to.
    ///
    /// Default answers from [`AgentPanes::list_checked`], so an existing fake
    /// has only the panes its agents are in.
    fn probe_pane(&mut self, pane_id: &str) -> PaneProbe {
        match self.list_checked() {
            None => PaneProbe::Unknown,
            Some(live) if live.iter().any(|agent| agent.pane_id == pane_id) => PaneProbe::Open {
                label: self.pane_label(pane_id),
            },
            Some(_) => PaneProbe::Gone,
        }
    }
}

/// [`AgentPanes::probe_pane`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneProbe {
    /// Herdr listed its panes and this one is not among them.
    Gone,
    /// The pane is open, under this label if it has one.
    Open {
        /// The pane record's own `label`.
        label: Option<String>,
    },
    /// Herdr could not be asked, or its reply was malformed.
    Unknown,
}

/// An `agent list` reply's records through mv-herdr's strict
/// [`parse_herdr_listing`], the reader the board, `status` and dispatch
/// share. `Err` names why the reply is malformed (not JSON, no `result`
/// object or `result.agents` array, a record that is not an object or has
/// no string `pane_id`) so a sweep never reconciles against a roster the
/// reply did not actually give.
pub fn checked_live_agents(stdout: &str) -> Result<Vec<LiveAgentStatus>, String> {
    Ok(
        parse_herdr_listing(stdout, HerdrListing::Agents, NeedsCwd::Never)?
            .into_iter()
            .map(|record| LiveAgentStatus {
                pane_id: record.pane_id,
                name: record.name,
                status: record
                    .agent_status
                    .as_deref()
                    .and_then(|status| status.parse::<AgentState>().ok()),
            })
            .collect(),
    )
}

/// The real [`AgentPanes`] implementation, talking to Herdr over the
/// `run::run`/`argv` subprocess helpers. Unit-less marker type: all state
/// lives in the Herdr process itself, not here.
pub struct HerdrAgents;

impl AgentPanes for HerdrAgents {
    /// A spawn failure, or a reply with no JSON `result`, collapses to
    /// "nothing known live" — sweep must never promote a failed probe to
    /// "every pane is gone" with more confidence than the probe earns.
    fn list(&mut self) -> Vec<LiveAgent> {
        let Ok(result) = run::run(&argv::agent_list(), None) else {
            return Vec::new();
        };
        result
            .payload
            .as_ref()
            .and_then(|payload| payload["result"]["agents"].as_array())
            .map(|agents| {
                agents
                    .iter()
                    .filter_map(|agent| agent["pane_id"].as_str())
                    .map(|pane_id| LiveAgent {
                        pane_id: pane_id.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn close(&mut self, pane_id: &str) -> bool {
        run::run(&argv::pane_close(pane_id), None).is_ok_and(|result| result.ok())
    }

    /// A subprocess failure, a zero-exit reply Herdr itself marked failed
    /// (`CommandResult::ok` false), or a reply [`checked_live_agents`]
    /// refuses as malformed is a probe failure (`None`) — never "zero
    /// agents". A malformed reply also prints one stderr warning naming
    /// why. Only a well-formed reply Herdr itself calls OK, whose
    /// `result.agents` array genuinely lists zero (or N) agents, is
    /// "confirmed empty".
    fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
        let Ok(result) = run::run(&argv::agent_list(), None) else {
            return None;
        };
        if !result.ok() {
            return None;
        }
        match checked_live_agents(&result.stdout) {
            Ok(agents) => Some(agents),
            Err(reason) => {
                eprintln!("warning: herdr listing unavailable: {reason}");
                None
            }
        }
    }

    fn read_visible(&mut self, pane_id: &str) -> Option<String> {
        match run::run(&argv::agent_read(pane_id, Some("visible"), None), None) {
            Ok(result) => Some(result.stdout),
            Err(_) => None,
        }
    }

    fn read_pane(&mut self, pane_id: &str) -> Option<String> {
        let result = run::run(&argv::pane_read(pane_id, Some("visible"), None), None).ok()?;
        result.ok().then_some(result.stdout)
    }

    fn read_styled(&mut self, pane_id: &str) -> Option<String> {
        let result = run::run(&argv::pane_read_styled(pane_id), None).ok()?;
        result.ok().then_some(result.stdout)
    }

    /// `agent get <name>` directly, rather than `agent list` plus a
    /// `pane_id` scan — the lookup is keyed by the identity that matters
    /// (`name`), with `pane_id` as confirmation rather than the other way
    /// around, and it is the one call that can actually report
    /// `state_change_seq` for [`LiveConfirmation`]'s same-session witness.
    fn confirm_live(&mut self, pane_id: &str, name: &str) -> Option<LiveConfirmation> {
        let result = run::run(&argv::agent_get(name), None).ok()?;
        if !result.ok() {
            return None;
        }
        let agent = result.payload.as_ref()?.get("result")?.get("agent")?;
        if agent["pane_id"].as_str() != Some(pane_id) {
            return None;
        }
        let ready = agent["agent_status"]
            .as_str()
            .and_then(|s| s.parse::<AgentState>().ok())
            .is_some_and(AgentState::is_ready_for_input);
        // Python `_cwd_of`: `foreground_cwd`, else `cwd`.
        let cwd = agent["foreground_cwd"]
            .as_str()
            .or_else(|| agent["cwd"].as_str())
            .map(PathBuf::from);
        let terminal_id = agent["terminal_id"].as_str().map(str::to_owned);
        Some(LiveConfirmation {
            ready,
            state_change_seq: agent["state_change_seq"].as_u64(),
            cwd,
            terminal_id,
        })
    }

    /// `pane get <pane_id>`, sanity-checking the reply actually names the
    /// pane asked about before trusting its `label` — the same posture
    /// `confirm_live` already takes with `agent get`'s own `pane_id`.
    fn pane_label(&mut self, pane_id: &str) -> Option<String> {
        let result = run::run(&argv::pane_get(pane_id), None).ok()?;
        if !result.ok() {
            return None;
        }
        let pane = result.payload.as_ref()?.get("result")?.get("pane")?;
        if pane["pane_id"].as_str() != Some(pane_id) {
            return None;
        }
        pane["label"].as_str().map(str::to_owned)
    }

    fn open_panes(&mut self) -> Option<Vec<OpenPane>> {
        let result = run::run(&argv::pane_list(None), None).ok()?;
        if !result.ok() {
            return None;
        }
        match parse_herdr_listing(&result.stdout, HerdrListing::Panes, NeedsCwd::Never) {
            Ok(records) => Some(
                records
                    .into_iter()
                    .map(|record| OpenPane {
                        pane_id: record.pane_id,
                        label: record.label,
                    })
                    .collect(),
            ),
            Err(reason) => {
                eprintln!("warning: herdr pane listing unavailable: {reason}");
                None
            }
        }
    }

    /// `pane list`, read through the same strict [`parse_herdr_listing`] as
    /// the agent listing, so a malformed reply is never "the pane is gone".
    fn probe_pane(&mut self, pane_id: &str) -> PaneProbe {
        let Ok(result) = run::run(&argv::pane_list(None), None) else {
            return PaneProbe::Unknown;
        };
        if !result.ok()
            || parse_herdr_listing(&result.stdout, HerdrListing::Panes, NeedsCwd::Never).is_err()
        {
            return PaneProbe::Unknown;
        }
        let Some(panes) = result
            .payload
            .as_ref()
            .and_then(|payload| payload["result"]["panes"].as_array())
        else {
            return PaneProbe::Unknown;
        };
        panes
            .iter()
            .find(|pane| pane["pane_id"].as_str() == Some(pane_id))
            .map_or(PaneProbe::Gone, |pane| PaneProbe::Open {
                label: pane["label"].as_str().map(str::to_owned),
            })
    }
}

/// One task's history, gathered from its directory and `routing.log`,
/// just far enough for sweep's and `tasks --reconcile`'s reconcile/reclaim
/// comparisons: the dispatch record's `branch` (`worktrees::
/// dispatched_lane_is_clean`, reclaim condition 3) and `role` (the
/// writing-role gate `lane_is_dirty` below needs, mirroring Python's
/// `roles.writes`), the most recently known pane (`result`'s own `pane`
/// field when a result was already written, else `started`'s), and
/// whether a `result`/`supersede` event already closed the loop.
#[derive(Debug, Clone)]
pub struct SweepTask {
    /// This task's own identifier, as used under `.multiverse/tasks/`.
    pub task_id: String,
    /// The branch this task's dispatch record named — `worktrees::
    /// dispatched_lane_is_clean`'s input for reclaim condition 3.
    pub branch: String,
    /// The role this task was dispatched to (e.g. Builder, Critic) — feeds
    /// [`is_writing_role`] so write-capable roles get the stricter
    /// dirty-lane handling non-writing roles don't need.
    pub role: String,
    /// The most recently known pane for this task: `result`'s own `pane`
    /// field when a result was already written, else `started`'s, else
    /// the durable `event=pane` line `record_pane` appends the instant the
    /// pane exists — before `started` ever lands (Scout 67a619 finding 1).
    /// A pre-fix log with no `event=pane` line for an old dispatch simply
    /// has nothing to fall back to here, same as before this field existed.
    pub pane: Option<String>,
    /// This task's status *file* contents, when readable — distinct from
    /// [`Self::status`] (the routing log's recorded outcome).
    pub file_status: Option<TaskStatus>,
    /// The raw (trimmed) contents of this task's status file when it holds
    /// something other than one of [`TaskStatus`]'s three tokens — `None`
    /// both when the file is simply absent (a crashed agent that wrote
    /// nothing) and when [`Self::recorded`] already made reading it moot.
    /// [`Self::file_status`] collapses both cases to `None` alike, by
    /// design, for every consumer that only needs "terminal or not"; this
    /// field is what lets a garbled write (e.g. `donedone` from a
    /// truncated write) be told apart from silence downstream — card
    /// `20261117-b-437eeb`.
    pub unrecognized_status: Option<String>,
    /// Whether an `event=result`/`event=supersede` record already closed
    /// this task's loop in the routing log.
    pub recorded: bool,
    /// The Herdr agent name this task was dispatched under (`agent=` on
    /// its `dispatch` line) — reclaim's same-agent-name confirmation
    /// (finding 3/7) needs this to tell "this task's own agent is still
    /// idle in this pane" from "a different agent now occupies the same
    /// pane id".
    pub agent: Option<String>,
    /// The seat name this task was dispatched under (`account=` on its
    /// `dispatch` line) — `expire_awaiting`'s per-account lease override
    /// (finding 4) is keyed by this, not by role.
    pub account: Option<String>,
    /// This run's own `event=dispatch` line's `launch_id=`, matched against
    /// the task directory's [`LAUNCH_ID_FILE`]. `None` on older history.
    pub launch_id: Option<String>,
    /// This run's own `event=dispatch` timestamp.
    pub dispatched_at: Option<OffsetDateTime>,
    /// This run's own `event=started` timestamp, when the prompt is known
    /// to have landed — `expire_awaiting`'s `_last_seen`: the closer of
    /// the two to "how long has nothing been heard from this run" when
    /// it is known at all.
    pub started_at: Option<OffsetDateTime>,
    /// This task's own `event=dispatch` line's append-order position in
    /// `routing.log` — `lane_reuse_index`'s ordering key, never
    /// `dispatched_at`: two `--into` dispatches landing in the same
    /// lane within the same second are otherwise indistinguishable
    /// (mirrors `tasks.Task.dispatch_ordinal`).
    pub dispatch_ordinal: u64,
    /// The routing log's own recorded outcome status
    /// (`event=result`/`event=supersede`'s `status=`), parsed — distinct
    /// from [`Self::file_status`] (the task's own status *file*, a
    /// different surface entirely). `None` until something records an
    /// outcome.
    pub status: Option<TaskStatus>,
    /// That outcome record's free-text `state=` field — e.g. `"done"`,
    /// `ABANDONED_UNMERGED`, or, once [`auto_supersede`] has run,
    /// [`SUPERSEDED_MERGED`]/[`SUPERSEDED_REDISPATCHED`].
    pub outcome_state: Option<String>,
    /// That outcome record's own 1-based line ordinal — the `supersedes`
    /// target [`append_supersede_if_absent`] needs to correct it,
    /// numbered the same way [`outcome_targets`] numbers one (mirrors
    /// `Task.outcome_ordinal`).
    pub outcome_ordinal: Option<u64>,
    /// That outcome record's own `revisions=` field, carried forward
    /// unchanged on a correction (mirrors `Task.revisions`). `0` until
    /// an outcome exists.
    pub revisions: i64,
    /// Whether this run failed to start because its brief was held back for
    /// text in the pane's input line ([`BRIEF_HELD`]). The pane was left
    /// open with that text in it: whoever would close it has to look at the
    /// input line first. A later correction of the outcome keeps this.
    pub brief_held: bool,
    /// Whether a later run was started in [`Self::pane`]: Herdr gave the
    /// pane id out again, so what it lists there is not this run's.
    pub pane_reused: bool,
}

/// Whether the agent Herdr lists as `listed` can be the one a run was
/// dispatched under as `recorded`. An empty name, on old history or in a
/// listing that carries none, proves nothing and does not rule it out.
pub fn may_be_same_agent(recorded: &str, listed: &str) -> bool {
    recorded.is_empty() || listed.is_empty() || recorded == listed
}

impl SweepTask {
    /// The agent `live` lists in this run's pane, if it can still be this
    /// run's own. Herdr uses pane ids again, so the id alone may name
    /// somebody else's pane: a later run started there
    /// ([`Self::pane_reused`]), or the agent has another name.
    pub fn own_agent<'a>(&self, live: &'a [LiveAgentStatus]) -> Option<&'a LiveAgentStatus> {
        let pane = self.pane.as_deref().filter(|_| !self.pane_reused)?;
        live.iter()
            .find(|agent| agent.pane_id == pane)
            .filter(|agent| {
                may_be_same_agent(
                    self.agent.as_deref().unwrap_or(""),
                    agent.name.as_deref().unwrap_or(""),
                )
            })
    }

    /// Whether this run is recorded [`FAILED_TO_START`]. A person may have
    /// typed in the pane it left open, so an automatic clean-up looks at the
    /// input line right before it closes that pane. A later correction of a
    /// [`Self::brief_held`] outcome does not change the answer.
    pub fn failed_to_start(&self) -> bool {
        self.brief_held || (self.recorded && self.outcome_state.as_deref() == Some(FAILED_TO_START))
    }
}

/// The `state=` of the `event=result` a dispatch gets when its start never
/// landed. Nothing the agent wrote is behind it, only a start check's
/// verdict, so a later `event=started` for the same run overrides it.
pub const FAILED_TO_START: &str = "failed-to-start";

/// How the `reason=` of a [`FAILED_TO_START`] outcome starts when the first
/// brief was held back because somebody's text was in the pane's input line.
pub const BRIEF_HELD: &str = "needs-attention:input-line";

/// Whether `record` is a [`FAILED_TO_START`] outcome. An `event=started`
/// after one reopens the task (card `20261225-b-d9cf34`): reconcile found
/// the lane running and adopted it. Every reader that folds outcomes has to
/// apply this, or it goes on treating a running lane as failed. No other
/// outcome is reopened by `event=started`.
pub fn is_failed_start(record: &crate::log::LogRecord) -> bool {
    record.event() == "result"
        && record.fields.get("state").map(String::as_str) == Some(FAILED_TO_START)
}

#[derive(Default)]
struct TaskEvents {
    branch: String,
    role: String,
    agent: Option<String>,
    account: Option<String>,
    launch_id: Option<String>,
    dispatched_at: Option<OffsetDateTime>,
    dispatch_ordinal: u64,
    /// `event=pane`'s own `pane=` field — written the instant the pane
    /// exists, before `started_pane` (Scout 67a619 finding 1).
    pane_event_pane: Option<String>,
    started_pane: Option<String>,
    started_at: Option<OffsetDateTime>,
    result_pane: Option<String>,
    result_status: Option<String>,
    result_state: Option<String>,
    result_ordinal: Option<u64>,
    revisions: i64,
    brief_held: bool,
    pane_reused: bool,
}

impl TaskEvents {
    /// What [`SweepTask::pane`] holds.
    fn pane(&self) -> Option<&String> {
        self.result_pane
            .as_ref()
            .or(self.started_pane.as_ref())
            .or(self.pane_event_pane.as_ref())
    }
}

/// One pass over `routing.log`'s task-lifecycle events, mirroring Python's
/// `read_log`: the task universe is whatever the log itself names, never a
/// raw directory listing. `sweep_tasks` used to list `.multiverse/tasks`
/// directly and treat every entry matching the generic task-id pattern as
/// a task — which also matched a stray loose file left directly under
/// `tasks/` (e.g. a wayward `<id>-result.md`, never a directory) and a
/// task directory whose own dispatch predates the routing log's earliest
/// surviving entry. Python's `read_log` only ever knows about a task
/// through its own log events, so neither phantom ever reaches `resolve`/
/// `reconcile` on that side (card `20261102-b-1b2d80`: Rust counted both
/// as permanently "unrecorded" — 34 loose files on one real project, 4
/// pre-log directories on another — while Python counted zero either way).
///
/// A `dispatch` event resets every field below for its task id, matching
/// `read_log`'s own per-dispatch reset: a fix round that reuses a task id
/// must not inherit an earlier round's pane or outcome. An `event=result`
/// whose `status=none` is skipped entirely, matching `read_log`'s own
/// `continue` for that value — a runner bug once wrote it for a turn that
/// only looked settled, and it was never a real outcome. A `started` after
/// a [`FAILED_TO_START`] outcome clears it ([`is_failed_start`]). `supersede`
/// replaces the recorded status the same way a later `result` would,
/// without touching the pane (`read_log` never updates `task.pane` from a
/// `supersede` line either).
fn task_events_from(records: &[IndexedRecord]) -> HashMap<String, TaskEvents> {
    let mut by_task: HashMap<String, TaskEvents> = HashMap::new();
    // The task that was started last in each pane.
    let mut pane_owner: HashMap<String, String> = HashMap::new();
    for record in records {
        let Ok(parsed) = record.parse() else {
            continue;
        };
        let Some(task_id) = parsed.fields.get("task").cloned() else {
            continue;
        };
        if matches!(parsed.event(), "pane" | "started") {
            if let Some(pane) = parsed.fields.get("pane") {
                pane_owner.insert(pane.clone(), task_id.clone());
            }
        }
        // `outcome_targets`'s own numbering (`accounts._outcome_targets`):
        // a 1-based line ordinal, so [`append_supersede_if_absent`]'s
        // `supersedes` target always lines up with what that function
        // (and a human reading the raw log) would call "line N".
        let line_ordinal = record.entry.ordinal + 1;
        match parsed.event() {
            "dispatch" => {
                by_task.insert(
                    task_id,
                    TaskEvents {
                        branch: parsed.fields.get("branch").cloned().unwrap_or_default(),
                        role: parsed.fields.get("role").cloned().unwrap_or_default(),
                        agent: parsed.fields.get("agent").cloned(),
                        account: parsed.fields.get("account").cloned(),
                        launch_id: parsed.fields.get("launch_id").cloned(),
                        dispatched_at: mv_core::time::parse_flexible(&parsed.when).ok(),
                        dispatch_ordinal: record.entry.ordinal,
                        pane_event_pane: None,
                        started_pane: None,
                        started_at: None,
                        result_pane: None,
                        result_status: None,
                        result_state: None,
                        result_ordinal: None,
                        revisions: 0,
                        brief_held: false,
                        pane_reused: false,
                    },
                );
            }
            "pane" => {
                let entry = by_task.entry(task_id).or_default();
                entry.pane_event_pane = parsed.fields.get("pane").cloned();
            }
            "started" => {
                let entry = by_task.entry(task_id).or_default();
                entry.started_pane = parsed.fields.get("pane").cloned();
                entry.started_at = mv_core::time::parse_flexible(&parsed.when).ok();
                if entry.result_state.as_deref() == Some(FAILED_TO_START) {
                    entry.result_pane = None;
                    entry.result_status = None;
                    entry.result_state = None;
                    entry.result_ordinal = None;
                    entry.revisions = 0;
                    entry.brief_held = false;
                }
            }
            "result" => {
                let status = parsed.fields.get("status").cloned().unwrap_or_default();
                if status != "none" {
                    let entry = by_task.entry(task_id).or_default();
                    entry.result_pane = parsed.fields.get("pane").cloned();
                    entry.result_status = Some(status);
                    entry.result_state = parsed.fields.get("state").cloned();
                    entry.result_ordinal = Some(line_ordinal);
                    entry.brief_held = is_failed_start(&parsed)
                        && parsed
                            .fields
                            .get("reason")
                            .is_some_and(|reason| reason.starts_with(BRIEF_HELD));
                    entry.revisions = parsed
                        .fields
                        .get("revisions")
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(0);
                }
            }
            "supersede" => {
                let entry = by_task.entry(task_id).or_default();
                entry.result_status =
                    Some(parsed.fields.get("status").cloned().unwrap_or_default());
                entry.result_state = parsed.fields.get("state").cloned();
                entry.result_ordinal = Some(line_ordinal);
                entry.revisions = parsed
                    .fields
                    .get("revisions")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);
            }
            _ => {}
        }
    }
    for (task_id, events) in &mut by_task {
        events.pane_reused = events
            .pane()
            .and_then(|pane| pane_owner.get(pane))
            .is_some_and(|owner| owner != task_id);
    }
    by_task
}

/// For every task `root`'s routing log currently resolves a pane for,
/// that pane's id paired with the agent name its *current* record named
/// (`dispatch`'s own `agent=` field) — [`sweep_tasks`]'s own per-task
/// fold (`task_events`'s per-task, per-dispatch reset), not a forever-
/// union of every pane any dispatch round of that task id has ever
/// named. `tasks --reconcile`'s orphan-pane report (card
/// `20261118-b-fde912`) used to key on raw pane-id membership in that
/// forever-union (the old `known_panes`), which meant a pane recorded
/// once stayed "known" even after Herdr closed it and recycled the same
/// id for a completely different, never-dispatched agent — a real orphan
/// that read as accounted for (card `20261118-b-c328a3` M1). Keying on
/// the (pane, agent) pair instead mirrors the same reused-pane-id
/// identity check `is_awaiting` already makes for a *recorded* task's
/// own liveness: a live agent only reads as "this project's own" when
/// both the pane *and* the name currently match what the log says
/// belongs there.
pub fn current_pane_agents(
    root: &Path,
) -> Result<HashMap<String, HashSet<String>>, crate::log::HistoryUnreadable> {
    Ok(current_pane_agents_from(&sweep_tasks_checked(root)?))
}

/// Like [`current_pane_agents`], folding an already-loaded [`SweepTask`]
/// snapshot instead of re-reading `routing.log`. Recording an outcome
/// changes neither `pane` nor `agent`, so a caller that already holds the
/// pass's snapshot can reuse it directly.
pub fn current_pane_agents_from(tasks: &[SweepTask]) -> HashMap<String, HashSet<String>> {
    // Every agent recorded on a pane, not just one: Herdr can reuse a pane
    // id, so a finished task and a live recorded lane may share it, and a
    // single-valued map would keep whichever task came last and could list
    // the live lane as an orphan.
    let mut panes: HashMap<String, HashSet<String>> = HashMap::new();
    for task in tasks {
        if let Some(pane) = task.pane.as_deref().filter(|pane| !pane.is_empty()) {
            panes
                .entry(pane.to_owned())
                .or_default()
                .insert(task.agent.clone().unwrap_or_default());
        }
    }
    panes
}

#[cfg(test)]
mod current_pane_agents_tests {
    use super::*;

    #[test]
    fn a_reused_pane_keeps_every_recorded_agent() {
        let root = std::env::temp_dir().join(format!(
            "mv-current-pane-agents-reuse-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let log = "\
2026-11-18T01:00:00+00:00\tevent=dispatch\ttask=20261118-builder-bbbbbb\tproject=p\trole=builder\taccount=claude\tagent=lane-new\n\
2026-11-18T01:00:01+00:00\tevent=started\ttask=20261118-builder-bbbbbb\tpane=w1:p1\n\
2026-11-18T00:00:00+00:00\tevent=dispatch\ttask=20261118-builder-aaaaaa\tproject=p\trole=builder\taccount=claude\tagent=lane-old\n\
2026-11-18T00:00:01+00:00\tevent=started\ttask=20261118-builder-aaaaaa\tpane=w1:p1\n\
2026-11-18T00:30:00+00:00\tevent=result\ttask=20261118-builder-aaaaaa\tstatus=done\tstate=reconciled\trevisions=0\tpane=w1:p1\n";
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();
        let panes = current_pane_agents(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let agents = panes.get("w1:p1").expect("pane recorded");
        assert!(agents.contains("lane-new"), "{panes:?}");
        assert!(agents.contains("lane-old"), "{panes:?}");
    }
}

/// Every task `root`'s routing log knows about, joined with each one's own
/// status file. Compatibility reader: a missing or unreadable log is empty.
/// Admission and reporting callers must use [`sweep_tasks_checked`] instead.
///
/// Remaining production callers are conservative empty-work adapters:
/// `reconcile_project`, `reconcile_project_inner`'s stale pass,
/// `sweep_project_with_live`, `close_stranded`, and `reclaimable_panes`.
/// Empty tasks authorize no records, expiries, or pane closes in these
/// adapters. Cross-crate test fixtures also use this compatibility reader.
pub fn sweep_tasks(root: &Path) -> Vec<SweepTask> {
    sweep_tasks_checked(root).unwrap_or_default()
}

/// Read tasks without treating an unreadable routing log as empty history.
/// A missing log is still an empty project.
pub fn sweep_tasks_checked(root: &Path) -> Result<Vec<SweepTask>, crate::log::HistoryUnreadable> {
    let (_, snapshot) = crate::log::read_history_for_root(root)?;
    Ok(sweep_tasks_from(root, &snapshot.records(Selector::Tasks)))
}

/// Like [`sweep_tasks`], folding an already-loaded task-selector snapshot
/// instead of re-reading `routing.log`. Takes [`IndexedRecord`] (not
/// [`crate::log::LogRecord`]) so `dispatch_ordinal` / `outcome_ordinal`
/// stay the 0-/1-based line positions in the full log.
pub fn sweep_tasks_from(root: &Path, records: &[IndexedRecord]) -> Vec<SweepTask> {
    let mut by_task = task_events_from(records);
    let mut entries: Vec<String> = by_task.keys().cloned().collect();
    entries.sort();

    entries
        .into_iter()
        .map(|task_id| {
            let events = by_task.remove(&task_id).unwrap_or_default();
            let recorded = events.result_status.is_some();
            // Every consumer of `file_status` (`is_reconcile_candidate`,
            // `is_tasks_reconcile_candidate`, `dirty_done_detail`) checks
            // `recorded` first and short-circuits before ever reading it for
            // an already-recorded task — so a recorded task's own two status
            // reads (lane worktree, then main checkout) are pure overhead.
            // At fleet scale this was the dominant cost of a sweep pass:
            // nearly every task in a project's history is long since
            // recorded, and each one paid for a status file neither read nor
            // needed (card `20261105-b-69a655`).
            let (file_status, unrecognized_status) = if recorded {
                (None, None)
            } else {
                let lane_id = events
                    .branch
                    .strip_prefix("multiverse/")
                    .unwrap_or(&task_id);
                match read_writer_status_verbose(
                    root,
                    TaskRef {
                        task_id: &task_id,
                        lane_task_id: lane_id,
                        launch_id: events.launch_id.as_deref(),
                    },
                    events.started_at.or(events.dispatched_at),
                ) {
                    StatusRead::Terminal(status) => (Some(status), None),
                    StatusRead::Unrecognized(raw) => (None, Some(raw)),
                    StatusRead::Absent => (None, None),
                }
            };
            let pane = events.pane().cloned();
            let status = events.result_status.as_deref().and_then(TaskStatus::parse);
            SweepTask {
                task_id,
                branch: events.branch,
                role: events.role,
                pane,
                file_status,
                unrecognized_status,
                recorded,
                agent: events.agent,
                account: events.account,
                launch_id: events.launch_id,
                dispatched_at: events.dispatched_at,
                started_at: events.started_at,
                dispatch_ordinal: events.dispatch_ordinal,
                status,
                outcome_state: events.result_state,
                outcome_ordinal: events.result_ordinal,
                revisions: events.revisions,
                brief_held: events.brief_held,
                pane_reused: events.pane_reused,
            }
        })
        .collect()
}

/// The two roles Python's reference gives their own worktree and branch
/// (`roles.WRITING_ROLES`: Builder, Artisan — see
/// `AGENTS.md`'s new-name list). Every other role's dispatch never gets a
/// lane, so `lane_is_dirty` never asks git a question that role was
/// never given the means to answer honestly (`_dirty_lane_detail`'s own
/// reasoning). `pub`: `sweep.rs`'s own closing of a merged backlog link
/// needs the same writes-or-not gate Python's `_close_merged_backlog_links`
/// takes from `roles.writes`.
pub fn is_writing_role(role: &str) -> bool {
    matches!(role, "fixer" | "builder" | "designer" | "artisan")
}

/// The task id that actually names `task`'s worktree directory and branch
/// — ordinarily its own id, but a task dispatched `--into` another task's
/// lane records that owner's branch instead (`_lane_task_id`). `pub`:
/// `sweep.rs`'s own closing of a merged backlog link needs the same lane
/// name `auto_supersede`/`close_stranded` already resolve here.
pub fn lane_task_id(task: &SweepTask) -> &str {
    task.branch
        .strip_prefix("multiverse/")
        .unwrap_or(&task.task_id)
}

/// Whether a pane's own label (`AgentPanes::pane_label`) names `task_id`
/// as a contiguous substring — the occupancy witness
/// `supersede_collision_predecessor` and `reclaimable_panes` both require
/// in addition to the bare name match, since a reissued dispatch name can
/// still answer at a pane this codebase labelled for someone else's task
/// (card `20261106-b-9d70c7`). `None` (the read failed, or found no
/// label) never confirms — the caller fails closed exactly like every
/// other probe failure here.
pub fn label_names_task(label: Option<&str>, task_id: &str) -> bool {
    label.is_some_and(|label| label.contains(task_id))
}

/// Whether `cwd` canonicalizes to the same path as `lane_root` — the
/// second occupancy witness alongside [`label_names_task`], required only
/// when the task actually has its own worktree (card `20261106-b-9d70c7`).
/// `None`, or either path failing to canonicalize (gone, or never
/// existed), is "can't tell" and never reads as a match.
pub fn cwd_confirms_lane(cwd: Option<&Path>, lane_root: &Path) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let (Ok(cwd), Ok(lane_root)) = (std::fs::canonicalize(cwd), std::fs::canonicalize(lane_root))
    else {
        return false;
    };
    cwd == lane_root
}

/// Whether `task`'s own lane still holds uncommitted work — the one
/// contradiction `reconcile` refuses to paper over: a status file saying
/// `done` while the tree disagrees (`_dirty_done`/`_dirty_lane_detail`).
/// Reserved for exactly a writing role's `done` outcome, same as Python:
/// every other combination (a read-only role, a non-`done` status, or a
/// lane this build cannot find on disk — the common case in a rehearsal
/// sandbox, which never copies worktree checkouts) answers `false`,
/// mirroring `_dirty_lane_detail`'s own "nothing to show" `None`. A lane
/// that is still on disk but whose `git status` failed or did not finish
/// answers `true`: nobody knows it is clean, so no `done` is recorded for
/// it (card `20261229-b-b74759`). The lane's own `.multiverse` audit
/// state never counts ([`without_lane_state`], card `20261219-b-1288cd`).
fn lane_is_dirty(root: &Path, task: &SweepTask, cache: &mut LaneProbeCache) -> bool {
    if task.file_status != Some(TaskStatus::Done) || !is_writing_role(&task.role) {
        return false;
    }
    cached_lane_porcelain(root, lane_task_id(task), cache)
        .is_some_and(|text| !without_lane_state(&text).is_empty())
}

/// `porcelain` (`git status --porcelain`, v1) without the lane's own
/// `.multiverse` state: a writer's brief, result and status live inside
/// its worktree under `.multiverse/tasks/<id>/`, and nothing adds
/// `.multiverse/` to a lane's ignore rules, so a project whose
/// `.gitignore` lacks it shows `?? .multiverse/` in every done lane (card
/// `20261219-b-1288cd`). Drops each line whose path is `.multiverse` or
/// under `.multiverse/` — the same rule the merge gate's
/// `worktrees::branchless_changes` (`skip_state`) and
/// `disposable_ignored` apply — including the default untracked mode's
/// collapsed `?? .multiverse/` entry; `.multiverse` sits at the lane's
/// root, so that collapse never folds anything else into it. A rename
/// counts as state only when both of its sides are. Every other line is
/// kept verbatim, so a modified tracked file or an untracked file outside
/// `.multiverse/` still reads dirty. `pub` so `board_data`'s own
/// dirty-lane detail applies the identical rule.
pub fn without_lane_state(porcelain: &str) -> String {
    let mut kept = String::new();
    for line in porcelain.lines() {
        let state = line
            .get(3..)
            .is_some_and(|paths| paths.split(" -> ").all(is_lane_state_path));
        if !state {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// `.multiverse` itself or anything under it, as a porcelain v1 path —
/// possibly C-quoted, so a leading `"` is skipped first.
fn is_lane_state_path(path: &str) -> bool {
    let path = path.strip_prefix('"').unwrap_or(path);
    path == ".multiverse" || path.starts_with(".multiverse/")
}

/// What's dirty in an unrecorded writing-role `done` lane, or `None` when
/// there is nothing to show. Same gate as `lane_is_dirty` plus the
/// narrowed `DirtyDetail.describe()` wording `board_data` already uses
/// (modified/untracked counts and up to three paths; no commits-ahead).
/// `cmd_sweep` prints this as Python's `needs a decision:` line
/// (`cli.py:12882-12899`).
///
/// The dirty check and the detail text share a single
/// `git status --porcelain` spawn — this function used to probe the same
/// worktree twice (card `20261115-b-ca59eb`).
pub fn dirty_done_detail(root: &Path, task: &SweepTask) -> Option<String> {
    let mut cache = LaneProbeCache::new();
    dirty_done_detail_cached(root, task, &mut cache)
}

/// Like [`dirty_done_detail`], but reuses a [`LaneProbeCache`] the caller
/// already has instead of spawning a fresh one — what
/// `collect_dirty_details` calls, once per task, off the exact cache
/// `sweep_project_with_live`'s own reconcile/reclaim gating already built
/// this pass, so a lane that check already probed is a cache hit here,
/// never a second `git status --porcelain` for the same worktree (card
/// `20261115-b-1ba758`).
pub fn dirty_done_detail_cached(
    root: &Path,
    task: &SweepTask,
    cache: &mut LaneProbeCache,
) -> Option<String> {
    if task.recorded || !lane_is_dirty(root, task, cache) {
        return None;
    }
    let porcelain = without_lane_state(&cached_lane_porcelain(root, lane_task_id(task), cache)?);
    if porcelain.is_empty() {
        return None;
    }
    Some(describe_dirty(&porcelain))
}

/// Narrowed `worktrees.DirtyDetail.describe()`: counts plus up to three
/// example paths. Drops the trailing "N commits ahead" clause, matching
/// `board_data::describe_dirty`.
fn describe_dirty(porcelain: &str) -> String {
    if let Some(why) = lane_status_unknown(porcelain) {
        return format!("{why}, so uncommitted work cannot be ruled out");
    }
    let mut lines: Vec<String> = porcelain.lines().map(str::to_string).collect();
    if let Some(first) = lines.first_mut() {
        if first.len() > 2 && first.as_bytes().get(2) != Some(&b' ') {
            first.insert(0, ' ');
        }
    }
    let untracked = lines.iter().filter(|line| line.starts_with("??")).count();
    let modified = lines.len() - untracked;
    let shown: Vec<&str> = lines
        .iter()
        .take(3)
        .map(|line| line.get(3..).unwrap_or(""))
        .collect();
    let more = lines.len().saturating_sub(shown.len());
    let counts = format!("{modified} modified + {untracked} untracked");
    if shown.is_empty() {
        return counts;
    }
    let mut named = shown.join(", ");
    if more > 0 {
        named.push_str(&format!(", and {more} more"));
    }
    format!("{counts}: {named}")
}

/// What [`lane_porcelain`] answers for a `git status` cut off before it
/// finished. It reads as a dirty lane, not as `None`: `None` lets
/// reconcile record a `done`, and nothing here proved the lane clean.
const LANE_STATUS_UNFINISHED: &str = "?? git status did not finish";

/// What [`lane_porcelain`] answers when `git status` failed in a lane
/// directory that exists. Not `None`, for the same reason. Porcelain v1
/// quotes a path holding a space, so no real entry reads as either answer.
const LANE_STATUS_UNREADABLE: &str = "?? git status could not be read";

/// Why `porcelain`, an answer of [`lane_porcelain`], says nothing about the
/// lane, or `None` when it is git's own.
fn lane_status_unknown(porcelain: &str) -> Option<&'static str> {
    [LANE_STATUS_UNFINISHED, LANE_STATUS_UNREADABLE]
        .into_iter()
        .find(|answer| porcelain.trim_end() == *answer)
        .map(|answer| &answer[3..])
}

/// `git status --porcelain` for `lane_task_id`'s own worktree directory —
/// shared by [`lane_is_dirty`] (reconcile's "done but dirty" refusal) and
/// `close_stranded`'s own uncommitted-work check below. `None` only when
/// the lane directory is simply gone (never dirty by omission). A `git`
/// that ran past [`crate::worktrees::quick_git_timeout`] (a stuck
/// filesystem, an fsmonitor that never answers) must not hang the sweep,
/// reconcile or dispatch that asked: it answers [`LANE_STATUS_UNFINISHED`],
/// and one that failed answers [`LANE_STATUS_UNREADABLE`]; neither is ever
/// empty, so neither reads as a clean lane.
///
/// Spawns `git` every time it is called; callers that may ask about the
/// same lane more than once in a single sweep/reconcile/close-stranded
/// pass (a lane revisited by a later `--into` dispatch sharing the same
/// branch, or [`dirty_done_detail`] following [`lane_is_dirty`]) should
/// go through [`cached_lane_porcelain`] instead so the second ask costs a
/// map lookup, not a second subprocess — git's own status plumbing has no
/// way to answer for more than one worktree in a single invocation, so a
/// repeat ask of the *same* worktree is the only spawn this file can avoid
/// (card `20261115-b-ca59eb`, mirroring `board_data`'s `LaneProbeCache`).
fn lane_porcelain(root: &Path, lane_task_id: &str) -> Option<String> {
    let timeout = crate::worktrees::quick_git_timeout();
    lane_porcelain_with("git", root, lane_task_id, timeout)
}

/// [`lane_porcelain`] with the `git` program and its bound named, so a test
/// can hang one without touching `PATH`.
fn lane_porcelain_with(
    git: &str,
    root: &Path,
    lane_task_id: &str,
    timeout: Duration,
) -> Option<String> {
    let lane_root = root.join(".multiverse/worktrees").join(lane_task_id);
    if !lane_root.is_dir() {
        return None;
    }
    #[cfg(test)]
    LANE_GIT_PROBES.with(|count| count.set(count.get() + 1));
    let mut command = proc::git_command_at(git);
    command
        .arg("-C")
        .arg(&lane_root)
        .args(["status", "--porcelain"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let limits = Limits {
        stdout: Capture::First(argv::MAX_OUTPUT_BYTES),
        stderr: Capture::First(argv::MAX_OUTPUT_BYTES),
        ..Limits::git(timeout)
    };
    // Retried like a Herdr call: a spawn lost to a brief resource shortage
    // would otherwise leave a finished lane unrecorded for another pass.
    let output = GroupChild::spawn_with(&mut command, |command| {
        run::spawn_with_retry(|| command.spawn(), git)
    })
    .ok()
    .and_then(|child| child.finish(None, limits).ok());
    if output.as_ref().is_some_and(|output| output.truncated) {
        return Some(LANE_STATUS_UNFINISHED.to_string());
    }
    match output.map(|output| output.finished()) {
        Some(None) => Some(LANE_STATUS_UNFINISHED.to_string()),
        Some(Some(output)) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        // A lane removed while git was reading it is gone, not unreadable.
        _ => lane_root
            .is_dir()
            .then(|| LANE_STATUS_UNREADABLE.to_string()),
    }
}

// Counts actual `git` spawns from `lane_porcelain` — a thread-local so
// parallel `#[test]` functions (cargo's default) never see each other's
// probes, since each test runs on its own OS thread. Test-only: this is
// the "counting fake" a real git runner seam does not exist for here,
// proving a pass's [`LaneProbeCache`] actually elides a repeat spawn
// rather than merely returning the same string by coincidence. Mirrors
// `board_data`'s `LANE_GIT_PROBES`.
#[cfg(test)]
thread_local! {
    static LANE_GIT_PROBES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_lane_git_probe_count() {
    LANE_GIT_PROBES.with(|count| count.set(0));
}

#[cfg(test)]
fn lane_git_probe_count() -> u32 {
    LANE_GIT_PROBES.with(std::cell::Cell::get)
}

/// One pass's worth of `lane_porcelain` results, keyed by
/// `lane_task_id`, scoped to a single [`sweep_project_with_live`] /
/// [`reconcile_project`] / [`close_stranded`] / [`reclaimable_panes`]
/// call — the unit of batching git's per-worktree status actually allows,
/// since a `git status` reads one worktree's own index and cannot answer
/// for several at once. Several historical task ids can name the same
/// lane (a task dispatched `--into` an existing lane keeps dispatching
/// more work into that same branch/worktree), and each one reaching the
/// UNRECORDED-done check used to re-spawn `git` for a directory this same
/// pass had already read.
pub type LaneProbeCache = HashMap<String, Option<String>>;

fn cached_lane_porcelain(
    root: &Path,
    lane_task_id: &str,
    cache: &mut LaneProbeCache,
) -> Option<String> {
    if let Some(hit) = cache.get(lane_task_id) {
        return hit.clone();
    }
    let result = lane_porcelain(root, lane_task_id);
    cache.insert(lane_task_id.to_string(), result.clone());
    result
}

/// A `done` outcome needs a readable, non-empty `result.md` in its own
/// task directory before sweep's own automatic reconcile leg
/// (`is_reconcile_candidate`) will record it (`_usable_result`). `tasks
/// --reconcile`'s own gate (`is_tasks_reconcile_candidate`) still calls
/// this, but no longer to decide *whether* to record — only to choose
/// [`DONE_WITHOUT_RESULT`] over the ordinary `reconciled` state (Scout
/// `20261117-scout-9c0832` rank 2: a `done` status with no usable
/// `result.md` used to be unrecordable by any command at all). Unlike
/// Python, this never falls back to a lane-root copy of the same file —
/// see this task's result.md for why that fallback was left out.
///
/// `pub` (card `20261102-b-b4ede0`) so `mv_engine::sweep_nudges` can reuse
/// it for the identical "did this task leave a result behind" question
/// Python's own `result_written` answers for `finish_nudge_eligible` — the
/// same narrowed (main-checkout-only) reading, not a second copy of it.
pub fn has_usable_result(root: &Path, task_id: &str) -> bool {
    let path = root
        .join(".multiverse/tasks")
        .join(task_id)
        .join("result.md");
    std::fs::read_to_string(task_read_path(&path))
        .map(|text| !text.trim().is_empty())
        .unwrap_or(false)
}

/// Whether sweep's own reconcile leg would record `task`'s outcome: not
/// already recorded, a terminal status file on disk, its own agent
/// ([`SweepTask::own_agent`]) not currently WORKING, and — for a `done` writing role — a clean lane and a
/// usable `result.md`. Python's `tasks.reconcile` only ever skips a pane
/// whose live state is exactly `herdr.AgentState.WORKING` — "a `running`
/// task is left alone" — never a merely-live idle/done/blocked one, the
/// same distinction [`is_tasks_reconcile_candidate`] already draws for
/// `tasks --reconcile`; a broader "is the pane live" would leave a settled
/// pane Herdr has not yet dropped from its listing unrecorded a sweep pass
/// too long.
/// Unlike [`is_tasks_reconcile_candidate`], this still skips a `done`
/// status with no usable `result.md` outright — sweep's own unattended
/// background pass stays conservative about writing a terminal outcome
/// nobody explicitly asked it to; only `tasks --reconcile`'s own gate was
/// taught to record that case instead.
fn is_reconcile_candidate(
    root: &Path,
    task: &SweepTask,
    live: &[LiveAgentStatus],
    cache: &mut LaneProbeCache,
) -> bool {
    if task.recorded {
        return false;
    }
    if task.file_status.is_none() {
        return false;
    }
    if own_agent_is_working(task, live) {
        return false;
    }
    if lane_is_dirty(root, task, cache) {
        return false;
    }
    if task.file_status == Some(TaskStatus::Done) && !has_usable_result_for(root, task) {
        return false;
    }
    true
}

/// Whether `task`'s own agent is listed `Working`: a fix round still
/// spending.
fn own_agent_is_working(task: &SweepTask, live: &[LiveAgentStatus]) -> bool {
    task.own_agent(live)
        .is_some_and(|agent| agent.status == Some(AgentState::Working))
}

/// Python `reconcile`'s candidate gate: skip a live WORKING pane (a fix
/// round still spending), but record an idle/done/blocked/unknown live
/// pane so `_close_settled_panes` can tidy it. Distinct from
/// [`is_reconcile_candidate`], which sweep uses and which treats any live
/// pane as still in flight — and which still skips a `done` status with
/// no usable `result.md` outright, left unchanged. This gate no longer
/// does: a `done` status with no usable `result.md` is still a candidate
/// here, so [`reconcile_project`]'s write leg can record it as
/// [`DONE_WITHOUT_RESULT`] instead of leaving it permanently unrecorded
/// with no command able to clear it.
///
/// Just [`tasks_reconcile_skip`] answering "no reason to skip", so the
/// `tasks` listing's note and this gate cannot disagree (card
/// `20261219-b-c5c71a`).
fn is_tasks_reconcile_candidate(
    root: &Path,
    task: &SweepTask,
    live: &[LiveAgentStatus],
    cache: &mut LaneProbeCache,
) -> bool {
    tasks_reconcile_skip(root, task, live, cache).is_none()
}

/// Why `tasks --reconcile` leaves `task` unrecorded — [`tasks_reconcile_skip`]'s
/// answer, one variant per leg of `tasks --reconcile`'s candidate gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TasksReconcileSkip {
    /// An `event=result`/`event=supersede` already closed this run.
    Recorded,
    /// No current terminal status file (absent, garbled, or older than
    /// this run's own `started`/`dispatch`).
    NoStatus,
    /// The task's *own* agent ([`SweepTask::own_agent`]) is live and
    /// `Working` — a fix round still spending. Keyed by
    /// [`SweepTask::pane`], never the lane owner's: an `--into` task runs in
    /// its own pane.
    PaneWorking,
    /// A writing role's `done` lane (named by [`lane_task_id`]) has
    /// uncommitted changes; the text is [`dirty_done_detail_cached`]'s.
    DirtyLane(String),
    /// The same lane, still on disk, whose `git status` failed or did not
    /// finish, so nobody knows whether it has any; the text is
    /// [`dirty_done_detail_cached`]'s.
    UnreadableLane(String),
}

/// The one reason `tasks --reconcile` would skip `task`, or `None` when it
/// records it. The write leg's own candidate gate is this answering `None`,
/// and `tasks`' listing note is built from the same answer, so the note
/// never says "`--reconcile` records it" for a task this skips (card
/// `20261219-b-c5c71a`). `live` is the listing the reconcile pass itself
/// uses; an unavailable listing is `&[]`, the same as reconcile's own
/// `unwrap_or_default`.
pub fn tasks_reconcile_skip(
    root: &Path,
    task: &SweepTask,
    live: &[LiveAgentStatus],
    cache: &mut LaneProbeCache,
) -> Option<TasksReconcileSkip> {
    if task.recorded {
        return Some(TasksReconcileSkip::Recorded);
    }
    if task.file_status.is_none() {
        return Some(TasksReconcileSkip::NoStatus);
    }
    if own_agent_is_working(task, live) {
        return Some(TasksReconcileSkip::PaneWorking);
    }
    let detail = dirty_done_detail_cached(root, task, cache)?;
    let unknown = cached_lane_porcelain(root, lane_task_id(task), cache)
        .is_some_and(|text| lane_status_unknown(&text).is_some());
    Some(if unknown {
        TasksReconcileSkip::UnreadableLane(detail)
    } else {
        TasksReconcileSkip::DirtyLane(detail)
    })
}

/// Whether `task` was recorded [`FAILED_TO_START`] but its own agent is alive
/// in its own pane and on its brief: Herdr lists that pane under the task's
/// agent name, and the agent is `Working` or has left this run's status
/// file. An idle agent with no status file proves nothing, since the start
/// may have failed before the brief was sent. Nor does a working one whose
/// brief was held back ([`SweepTask::brief_held`]): it is working on what
/// the person in its pane submitted.
///
/// The run is identified by its launch id, as a status file is
/// ([`in_run_task_dir`]); a task logged without one is never adopted. A
/// later dispatch under the same agent name (`newest_dispatch`) means the
/// listed agent is that one's.
fn failed_start_is_running(
    root: &Path,
    task: &SweepTask,
    live: &[LiveAgentStatus],
    newest_dispatch: &HashMap<String, u64>,
) -> bool {
    if !task.recorded || task.outcome_state.as_deref() != Some(FAILED_TO_START) {
        return false;
    }
    let (Some(pane), Some(agent)) = (task.pane.as_deref(), task.agent.as_deref()) else {
        return false;
    };
    if pane.is_empty()
        || agent.is_empty()
        || newest_dispatch.get(agent) != Some(&task.dispatch_ordinal)
    {
        return false;
    }
    let Some(occupant) = live
        .iter()
        .find(|current| current.pane_id == pane && current.name.as_deref() == Some(agent))
    else {
        return false;
    };
    own_status_path(root, task).is_some_and(|path| {
        if task.brief_held {
            read_status(&path).is_some()
        } else {
            on_its_brief(occupant, Some(&path))
        }
    })
}

/// Where `task`'s own run writes its status file: the task directory, in its
/// lane or the main checkout, that carries the run's launch id.
fn own_status_path(root: &Path, task: &SweepTask) -> Option<PathBuf> {
    safe_lane_root(root, lane_task_id(task))
        .and_then(|lane| status_path_under(&lane, &task.task_id))
        .into_iter()
        .chain(status_path_under(root, &task.task_id))
        .find(|path| in_run_task_dir(path, task.launch_id.as_deref()))
}

/// Whether `occupant` is working, or its run has left a status file at
/// `own_status` (a path whose launch id already matched the run).
fn on_its_brief(occupant: &LiveAgentStatus, own_status: Option<&Path>) -> bool {
    occupant.status == Some(AgentState::Working)
        || own_status.is_some_and(|path| read_status(path).is_some())
}

/// Why the pane of a lane recorded [`FAILED_TO_START`] must stay open, or
/// `None` when nothing Herdr lists in it (`live`) needs it. The match is the
/// one that adopts such a lane ([`reconcile_project`]): the task's own agent
/// name in its own pane, working or with this run's status file behind it.
/// It errs towards keeping the pane: an agent under another name, a working
/// agent whose launch id could not be matched, and a blocked agent, which is
/// waiting for a human, keep it too.
///
/// `own_status` is the run's status path once its launch id has matched, or
/// `None` when it did not. The caller must also have matched the pane's
/// label to the task ([`label_names_task`]).
pub fn failed_start_pane_in_use(
    live: &[LiveAgentStatus],
    pane: &str,
    agent: &str,
    own_status: Option<&Path>,
) -> Option<&'static str> {
    let occupant = live.iter().find(|current| current.pane_id == pane)?;
    if occupant
        .name
        .as_deref()
        .is_some_and(|name| !name.is_empty() && name != agent)
    {
        return Some("another agent is in it");
    }
    if on_its_brief(occupant, own_status) {
        return Some("its agent is alive and on this task's brief");
    }
    (occupant.status == Some(AgentState::Blocked))
        .then_some("needs a human: unrecognised dialog (its agent is blocked)")
}

/// Adopt every lane recorded [`FAILED_TO_START`] that is in fact running
/// ([`failed_start_is_running`]), and return their ids. A start check can
/// give up on a loaded host just before the agent comes up; the lane then
/// ran on uncounted against the fleet cap, and its result was never read
/// (card `20261225-b-d9cf34`). The pane's own label must name the task too
/// ([`label_names_task`]), asked only for a lane that passed the rest.
///
/// Appends `event=started`, stamped with the run's own dispatch time so the
/// staleness floor for its status file stays where it was, and reopens the
/// task in `tasks` so the rest of the pass treats it as any running or
/// finished lane. `apply == false` only names the lanes.
fn adopt_failed_starts(
    root: &Path,
    tasks: &mut [SweepTask],
    live: &[LiveAgentStatus],
    only_task: Option<&str>,
    apply: bool,
    agents: &mut impl AgentPanes,
) -> Vec<String> {
    let mut newest_dispatch: HashMap<String, u64> = HashMap::new();
    for task in tasks.iter() {
        if let Some(agent) = &task.agent {
            let newest = newest_dispatch.entry(agent.clone()).or_default();
            *newest = (*newest).max(task.dispatch_ordinal);
        }
    }
    let mut adopted = Vec::new();
    for task in tasks.iter_mut() {
        if only_task.is_some_and(|only| only != task.task_id)
            || !failed_start_is_running(root, task, live, &newest_dispatch)
        {
            continue;
        }
        let Some(pane) = task.pane.clone() else {
            continue;
        };
        if !label_names_task(agents.pane_label(&pane).as_deref(), &task.task_id) {
            continue;
        }
        if apply {
            let started_at = task.dispatched_at.unwrap_or_else(now_utc);
            match append_adoption(root, task, &pane, started_at) {
                Ok(true) => reopen_adopted(root, task, started_at),
                Ok(false) => continue,
                Err(error) => {
                    eprintln!(
                        "warning: {error}; did not record event=started for {}",
                        task.task_id
                    );
                    continue;
                }
            }
        }
        adopted.push(task.task_id.clone());
    }
    adopted
}

/// What [`adopt_failed_start`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedStart {
    /// Not a lane recorded [`FAILED_TO_START`] that is in fact running.
    NotRunning,
    /// It is running, and is now recorded as started.
    Adopted,
    /// It is running, but this call recorded nothing: the append failed (a
    /// warning said why), or another pass changed the outcome first.
    RunningNotRecorded,
}

/// The adoption [`reconcile_project`] makes, for one task: dispatch asks this
/// before it starts a retry of `task_id`. `tasks` is the whole project's snapshot, since a later
/// dispatch under the same agent name rules the adoption out, and `live` a
/// listing Herdr has just answered.
pub fn adopt_failed_start(
    root: &Path,
    tasks: &mut [SweepTask],
    live: &[LiveAgentStatus],
    task_id: &str,
    agents: &mut impl AgentPanes,
) -> FailedStart {
    let mut adopt = |apply| {
        let adopted = adopt_failed_starts(root, tasks, live, Some(task_id), apply, agents);
        !adopted.is_empty()
    };
    if !adopt(false) {
        FailedStart::NotRunning
    } else if adopt(true) {
        FailedStart::Adopted
    } else {
        FailedStart::RunningNotRecorded
    }
}

/// The append behind [`adopt_failed_starts`], under the project lock and only
/// while the log still holds the outcome `task` was read with. `Ok(false)`
/// means another pass adopted it, or a correction replaced the outcome, first.
fn append_adoption(
    root: &Path,
    task: &SweepTask,
    pane: &str,
    started_at: OffsetDateTime,
) -> Result<bool, LogError> {
    with_lock_retry(|| {
        let log = ProjectLog::new(root);
        let lock = log.lock()?;
        let unchanged = sweep_tasks(root).iter().any(|current| {
            current.task_id == task.task_id
                && current.outcome_state.as_deref() == Some(FAILED_TO_START)
                && current.outcome_ordinal == task.outcome_ordinal
        });
        if !unchanged {
            return Ok(false);
        }
        let when = format_seconds_utc(started_at);
        lock.append(&format!(
            "{when}\tevent=started\ttask={}\tpane={pane}",
            task.task_id
        ))?;
        Ok(true)
    })
}

/// Bring an in-memory `task` in line with the `event=started` just appended
/// for it, as a fresh [`sweep_tasks`] would read it.
fn reopen_adopted(root: &Path, task: &mut SweepTask, started_at: OffsetDateTime) {
    task.recorded = false;
    task.started_at = Some(started_at);
    task.status = None;
    task.outcome_state = None;
    task.outcome_ordinal = None;
    task.revisions = 0;
    let read = read_writer_status_verbose(
        root,
        TaskRef {
            task_id: &task.task_id,
            lane_task_id: lane_task_id(task),
            launch_id: task.launch_id.as_deref(),
        },
        task.started_at,
    );
    (task.file_status, task.unrecognized_status) = match read {
        StatusRead::Terminal(status) => (Some(status), None),
        StatusRead::Unrecognized(raw) => (None, Some(raw)),
        StatusRead::Absent => (None, None),
    };
}

/// Options for [`reconcile_project`] — the shared write path `tasks`
/// listing (auto and `--reconcile`) and, next, `board` both call.
pub struct ReconcileRequest<'a> {
    /// Restrict reconcile to one task id, or scan every candidate task when
    /// absent — `tasks --reconcile <id>` vs. a full sweep.
    pub only_task: Option<&'a str>,
    /// Close each just-recorded pane when a fresh listing shows it idle/done
    /// (never WORKING/BLOCKED). Python `reconcile(close_panes=...)`.
    pub close_panes: bool,
    /// Run `converge_stale` (auto-supersede then lease-expire AWAITING).
    pub expire_stale: bool,
    /// Default lease length, in minutes, before an AWAITING task is treated
    /// as stale by [`expire_awaiting`].
    pub lease_minutes: u32,
    /// Per-account overrides of `lease_minutes`, keyed by the seat name a
    /// task was dispatched under — [`expire_awaiting`]'s finding-4 gate.
    pub lease_overrides: &'a HashMap<String, u32>,
    /// The instant this reconcile pass treats as "now", for every elapsed-
    /// time comparison it makes — passed in rather than read live so a
    /// caller's whole pass is consistent and a test can fix it.
    pub now: OffsetDateTime,
    /// Automatic listing must not guess when Herdr is down. Explicit
    /// `--reconcile` is allowed to record without a live listing.
    pub require_live: bool,
}

/// What [`reconcile_project`] actually wrote.
#[derive(Debug, Clone, Default)]
pub struct ReconcileOutcome {
    /// Task ids recorded [`FAILED_TO_START`] that this pass found running and
    /// reopened as started.
    pub adopted: Vec<String>,
    /// Task ids whose settled-but-unrecorded outcome this pass just wrote
    /// to the routing log.
    pub recorded: Vec<String>,
    /// How many settled panes this pass confirmed idle/done and closed,
    /// including a pane left open by an earlier pass.
    pub closed_panes: usize,
    /// How many AWAITING tasks this pass lease-expired.
    pub expired: usize,
    /// Every auto-supersede this pass applied while converging stale tasks.
    pub superseded: Vec<SupersedeResult>,
    /// Set when `require_live` was set and the live listing itself failed —
    /// every other field is then left at its default, since this pass
    /// refused to record anything without a live listing to check against.
    pub herdr_down: bool,
    /// Settled task ids whose outcome this pass owed but could not append
    /// (the batched routing-log write failed), sorted. Empty on a healthy
    /// pass. The tasks stay unrecorded, so the next pass retries them; this
    /// field is what lets a caller say so instead of rendering as if the
    /// history were complete (card `20261218-b-79595e`).
    pub append_failed: Vec<String>,
}

/// Shared reconcile: record UNRECORDED outcomes, optionally close settled
/// panes, optionally `converge_stale`. Mirrors `tasklog.reconcile` plus
/// `converge_stale` so board can call the same function next.
/// `input_line_is_free` is the caller's input-line guard, asked once, after
/// identity and readiness checks, immediately before each pane close.
pub fn reconcile_project<A: AgentPanes>(
    root: &Path,
    req: ReconcileRequest<'_>,
    agents: &mut A,
    input_line_is_free: impl FnMut(&SweepTask, &mut A) -> bool,
) -> ReconcileOutcome {
    let live = agents.list_checked();
    if req.require_live && live.is_none() {
        return ReconcileOutcome {
            herdr_down: true,
            ..ReconcileOutcome::default()
        };
    }
    let mut tasks = sweep_tasks(root);
    reconcile_project_inner(
        root,
        req,
        agents,
        live.unwrap_or_default(),
        &mut tasks,
        input_line_is_free,
    )
}

/// Like [`reconcile_project`], reusing a [`sweep_tasks`] snapshot the caller
/// already loaded and updating newly recorded tasks in place so callers with
/// `expire_stale: false` can render from the same snapshot without folding
/// `routing.log` a second time.
pub fn reconcile_project_with_tasks<A: AgentPanes>(
    root: &Path,
    req: ReconcileRequest<'_>,
    agents: &mut A,
    tasks: &mut [SweepTask],
    input_line_is_free: impl FnMut(&SweepTask, &mut A) -> bool,
) -> ReconcileOutcome {
    let live = agents.list_checked();
    if req.require_live && live.is_none() {
        return ReconcileOutcome {
            herdr_down: true,
            ..ReconcileOutcome::default()
        };
    }
    reconcile_project_inner(
        root,
        req,
        agents,
        live.unwrap_or_default(),
        tasks,
        input_line_is_free,
    )
}

fn reconcile_project_inner<A: AgentPanes>(
    root: &Path,
    req: ReconcileRequest<'_>,
    agents: &mut A,
    live_status: Vec<LiveAgentStatus>,
    tasks: &mut [SweepTask],
    input_line_is_free: impl FnMut(&SweepTask, &mut A) -> bool,
) -> ReconcileOutcome {
    // Feeds `auto_supersede`/`expire_awaiting`'s own `is_awaiting` gate
    // below, not a same-occupant check by itself: `None` when the pane id
    // is gone from the listing, `Some(name)` (possibly empty) when it is
    // still listed. Card 20261108-b-152b33 keeps the reused-pane half (a
    // confirmed *different* name reads as gone); card 20261106-b-2c3d2f
    // Decision 1 keeps a merely unconfirmed (missing/empty) name from
    // reading as gone too.
    let live_name = |pane: &str| {
        live_status
            .iter()
            .find(|current| current.pane_id == pane)
            .map(|current| current.name.clone().unwrap_or_default())
    };
    let mut lane_probe_cache = LaneProbeCache::new();
    let adopted = adopt_failed_starts(root, tasks, &live_status, req.only_task, true, agents);

    struct PendingOutcome {
        task_idx: usize,
        task_id: String,
        status: TaskStatus,
        state: &'static str,
        pane: Option<String>,
    }

    // Phase A (no lock): select candidates and determine their outcome state
    // using the exact same predicates as before.
    let mut pending: Vec<PendingOutcome> = Vec::new();
    for (task_idx, task) in tasks.iter().enumerate() {
        if let Some(only) = req.only_task {
            if task.task_id != only {
                continue;
            }
        }
        if !is_tasks_reconcile_candidate(root, task, &live_status, &mut lane_probe_cache) {
            continue;
        }
        let status = task
            .file_status
            .expect("is_reconcile_candidate already required a status file");
        // A `done` status with no usable `result.md` is recorded as the
        // status the file actually said — matching every other
        // reconciliation's literal transcription — with `state` carrying
        // the missing-evidence annotation instead of inventing a fourth
        // terminal status, or (the old behavior) leaving it unrecorded
        // forever with no command able to clear it.
        let state = if status == TaskStatus::Done && !has_usable_result_for(root, task) {
            DONE_WITHOUT_RESULT
        } else {
            "reconciled"
        };
        pending.push(PendingOutcome {
            task_idx,
            task_id: task.task_id.clone(),
            status,
            state,
            pane: task.pane.clone(),
        });
    }

    // Phase B (one lock hold): fold the log once for every pending candidate,
    // append all missing lines in one batched write leg, then release the lock
    // before mutating in-memory tasks.
    let mut append_failed: Vec<String> = Vec::new();
    let written_indices: Vec<usize> = if pending.is_empty() {
        Vec::new()
    } else {
        let log = ProjectLog::new(root);
        match with_lock_retry(|| {
            let lock = log.lock()?;
            let pending_ids: HashSet<&str> =
                pending.iter().map(|item| item.task_id.as_str()).collect();
            let mut already_recorded = recorded_among(root, &pending_ids);
            let mut batch_indices = Vec::new();
            let mut batch_lines = Vec::new();
            for (pending_idx, item) in pending.iter().enumerate() {
                if already_recorded.contains(item.task_id.as_str()) {
                    continue;
                }
                already_recorded.insert(item.task_id.clone());
                let when = mv_core::time::now_stamp();
                let line = format_outcome_line(
                    &when,
                    &item.task_id,
                    item.status,
                    item.state,
                    item.pane.as_deref(),
                );
                batch_indices.push(pending_idx);
                batch_lines.push(line);
            }
            if batch_lines.is_empty() {
                return Ok(Vec::new());
            }
            lock.append_lines(&batch_lines)?;
            Ok(batch_indices)
        }) {
            Ok(indices) => indices,
            Err(error) => {
                eprintln!("warning: {error}; did not record reconcile outcomes");
                #[cfg(test)]
                RECONCILE_WRITE_ERROR.with(|slot| *slot.borrow_mut() = Some(error));
                append_failed = pending.iter().map(|item| item.task_id.clone()).collect();
                append_failed.sort();
                Vec::new()
            }
        }
    };

    let mut recorded_ids = Vec::new();
    let mut recorded_panes: Vec<(usize, Option<AgentState>)> = Vec::new();
    for pending_idx in written_indices {
        let item = &pending[pending_idx];
        let task = &mut tasks[item.task_idx];
        task.recorded = true;
        task.status = Some(item.status);
        task.file_status = None;
        task.unrecognized_status = None;
        task.outcome_state = Some(item.state.to_string());
        recorded_ids.push(task.task_id.clone());
        // A pane that a later run was started in is that run's to close.
        if let Some(pane) = task.pane.as_deref().filter(|_| !task.pane_reused) {
            let first = live_status
                .iter()
                .find(|agent| agent.pane_id == pane)
                .and_then(|agent| agent.status);
            recorded_panes.push((item.task_idx, first));
        }
    }

    // A pane kept for a draft is already recorded on the next pass. Revisit
    // finished, clean lanes too, without re-recording their outcomes. Failed
    // starts have separate dialog/occupancy checks in the reclaim command.
    if req.close_panes {
        let is_live = |pane: &str| live_status.iter().any(|agent| agent.pane_id == pane);
        let checks = reclaim_lane_checks(root, tasks, &is_live, &mut lane_probe_cache);
        for (index, task) in tasks.iter().enumerate() {
            if !task.recorded
                || task.failed_to_start()
                || task.pane_reused
                || req.only_task.is_some_and(|only| only != task.task_id)
                || recorded_ids.contains(&task.task_id)
                || !reclaim_lane_is_safe(task, &checks)
            {
                continue;
            }
            let Some(current) = task.own_agent(&live_status) else {
                continue;
            };
            if !current.status.is_some_and(AgentState::is_ready_for_input) {
                continue;
            }
            if task.agent.is_some()
                && !label_names_task(
                    agents.pane_label(&current.pane_id).as_deref(),
                    &task.task_id,
                )
            {
                continue;
            }
            let lane_root = root.join(".multiverse/worktrees").join(lane_task_id(task));
            if lane_root.is_dir()
                && !agents
                    .confirm_live(&current.pane_id, task.agent.as_deref().unwrap_or(""))
                    .is_some_and(|confirmed| {
                        cwd_confirms_lane(confirmed.cwd.as_deref(), &lane_root)
                    })
            {
                continue;
            }
            recorded_panes.push((index, current.status));
        }
    }

    let mut closed_panes = 0;
    if req.close_panes && !recorded_panes.is_empty() {
        closed_panes = close_settled_panes(agents, tasks, &recorded_panes, input_line_is_free);
    }

    let mut superseded = Vec::new();
    let mut expired = 0;
    if req.expire_stale {
        let mut remaining = sweep_tasks(root);
        superseded = auto_supersede(root, &mut remaining, true, &live_name);
        let handled: HashSet<&str> = superseded.iter().map(|r| r.task_id.as_str()).collect();
        let expire_candidates: Vec<SweepTask> = remaining
            .iter()
            .filter(|t| !handled.contains(t.task_id.as_str()))
            .cloned()
            .collect();
        let expiries = expire_awaiting(
            root,
            &expire_candidates,
            req.lease_minutes,
            req.lease_overrides,
            req.now,
            // `tasks --reconcile`/`board`'s own stale-convergence pass has
            // no host-sleep tally of its own to offer — only `sweep`'s own
            // call below does (critic-codex-areas.md H1).
            0,
            true,
            &live_name,
        );
        expired = expiries.iter().filter(|expiry| expiry.recorded).count();
    }

    ReconcileOutcome {
        adopted,
        recorded: recorded_ids,
        closed_panes,
        expired,
        superseded,
        herdr_down: false,
        append_failed,
    }
}

/// Close each settled pane only when a *second* listing still shows
/// it idle/done — never WORKING/BLOCKED, never an unknown status — and
/// still hosts the same agent this task was dispatched under. Python
/// `_close_settled_panes`. The pane id a task was recorded under is
/// reusable: by the time this second listing lands, Herdr may have handed
/// that id to an unrelated agent, and closing on the id alone would
/// destroy that agent's session instead of merely freeing a slot nobody
/// needs anymore (card 20261108-b-37df85, mirroring `reclaim_pane_is_safe`/
/// `reclaim_stale_panes`'s own same-agent-name confirmation).
fn close_settled_panes<A: AgentPanes>(
    agents: &mut A,
    tasks: &[SweepTask],
    recorded_panes: &[(usize, Option<AgentState>)],
    mut input_line_is_free: impl FnMut(&SweepTask, &mut A) -> bool,
) -> usize {
    let eligible: Vec<&SweepTask> = recorded_panes
        .iter()
        .filter(|(_, status)| {
            !matches!(
                status,
                Some(AgentState::Working) | Some(AgentState::Blocked)
            )
        })
        .map(|(index, _)| &tasks[*index])
        .collect();
    if eligible.is_empty() {
        return 0;
    }
    let Some(fresh) = agents.list_checked() else {
        return 0;
    };
    let mut closed = 0;
    for task in eligible {
        let pane = task.pane.as_deref().expect("recorded pane");
        let recorded_agent = task.agent.as_deref();
        let Some(current) = fresh.iter().find(|agent| agent.pane_id == pane) else {
            continue;
        };
        if current.name.as_deref().unwrap_or("") != recorded_agent.unwrap_or("") {
            continue;
        }
        if !current.status.is_some_and(AgentState::is_ready_for_input) {
            continue;
        }
        if input_line_is_free(task, agents) && agents.close(pane) {
            closed += 1;
        }
    }
    closed
}

/// `tasks --reconcile`'s record-only write leg. Pane close and
/// `converge_stale` go through [`reconcile_project`].
pub fn reconcile_settled(
    root: &Path,
    only_task: Option<&str>,
    agents: &mut impl AgentPanes,
) -> Vec<String> {
    let empty = HashMap::new();
    reconcile_project(
        root,
        ReconcileRequest {
            only_task,
            close_panes: false,
            expire_stale: false,
            lease_minutes: 60,
            lease_overrides: &empty,
            now: now_utc(),
            require_live: false,
        },
        agents,
        |_, _| true,
    )
    .recorded
}

#[cfg(test)]
thread_local! {
    static LOCKED_RECORD_FOLDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RECONCILE_WRITE_ERROR: std::cell::RefCell<Option<LogError>> =
        const { std::cell::RefCell::new(None) };
}

/// The error behind this thread's last "did not record reconcile
/// outcomes" warning, if any since the previous call. `reconcile_settled`
/// reports that failure only on stderr, so a test needs this to tell a
/// `LockTimeout` from any other write failure.
#[cfg(test)]
fn take_reconcile_write_error() -> Option<LogError> {
    RECONCILE_WRITE_ERROR.with(std::cell::RefCell::take)
}

fn read_task_index_records(log_path: &Path) -> std::io::Result<Vec<crate::index::IndexedRecord>> {
    #[cfg(test)]
    if crate::log::any_lock_held_on_thread() {
        LOCKED_RECORD_FOLDS.with(|count| count.set(count.get() + 1));
    }
    index_records(log_path, Selector::Tasks)
}

fn is_usable_result_fields(fields: &BTreeMap<String, String>) -> bool {
    fields.get("status").map(String::as_str) != Some("none")
        && fields.contains_key("status")
        && fields.contains_key("state")
        && fields.contains_key("revisions")
}

/// Forward-fold equivalent of [`has_recorded_result`] for a batch of task ids
/// under one held [`ProjectLog::lock`]: reads `routing.log` once and returns
/// the subset of `pending_ids` whose latest relevant event is a usable
/// `event=result` (resetting to unrecorded on `event=dispatch`, or on
/// `event=started` after a [`FAILED_TO_START`] outcome, skipping
/// `status=none` and lines missing `status`/`state`/`revisions`).
fn recorded_among(root: &Path, pending_ids: &HashSet<&str>) -> HashSet<String> {
    let mut recorded = HashSet::new();
    if pending_ids.is_empty() {
        return recorded;
    }
    let Ok(log_path) = crate::log::routing_log_path_for_root(root) else {
        return recorded;
    };
    let Ok(records) = read_task_index_records(&log_path) else {
        return recorded;
    };
    let mut failed_starts: HashSet<&str> = HashSet::new();
    for record in &records {
        let task_id = record.entry.task.as_str();
        if !pending_ids.contains(task_id) {
            continue;
        }
        let text = String::from_utf8_lossy(&record.bytes);
        let line = text.strip_suffix('\n').unwrap_or(&text);
        let (_, fields) = crate::log::split_fields(line);
        match fields.get("event").map(String::as_str) {
            Some("dispatch") => {
                recorded.remove(task_id);
                failed_starts.remove(task_id);
            }
            Some("started") => {
                if failed_starts.remove(task_id) {
                    recorded.remove(task_id);
                }
            }
            Some("result") if is_usable_result_fields(&fields) => {
                recorded.insert(record.entry.task.clone());
                if fields.get("state").map(String::as_str) == Some(FAILED_TO_START) {
                    failed_starts.insert(task_id);
                } else {
                    failed_starts.remove(task_id);
                }
            }
            Some("supersede") => {
                failed_starts.remove(task_id);
            }
            _ => {}
        }
    }
    recorded
}

fn format_outcome_line(
    when: &str,
    task_id: &str,
    status: TaskStatus,
    state: &str,
    pane: Option<&str>,
) -> String {
    let pane = pane.unwrap_or("");
    format!(
        "{when}\tevent=result\ttask={task_id}\tstatus={status}\tstate={state}\trevisions=0\tpane={pane}"
    )
}

/// Whether `root`'s routing log already has a *usable* `event=result` line
/// for `task_id` — Python's `accounts._has_recorded_result`. Only read
/// inside [`append_outcome_if_absent`]'s lock; a caller elsewhere sees a
/// snapshot a concurrent writer can invalidate before it acts on it, which
/// is the exact race that function exists to close (critic-codex-areas.md
/// M1).
///
/// Only outcomes after the latest `event=dispatch` for this id count, so a
/// same-id redispatch's previous outcome never vetoes a recovered result.
/// Nor does a [`FAILED_TO_START`] outcome with an `event=started` after it.
/// A line missing `status=`/`state=`/`revisions=`, or carrying
/// `status=none` (a past runner bug), is not usable and never vetoes a
/// real write — a false negative here only risks one harmless extra line,
/// folded away by the log's own last-result-wins read; a false positive
/// would lose an outcome permanently.
fn has_recorded_result(root: &Path, task_id: &str) -> bool {
    let Ok(log_path) = crate::log::routing_log_path_for_root(root) else {
        return false;
    };
    let Ok(records) = read_task_index_records(&log_path) else {
        return false;
    };
    let mut started_since = false;
    for record in records.iter().rev() {
        if record.entry.task != task_id {
            continue;
        }
        let text = String::from_utf8_lossy(&record.bytes);
        let line = text.strip_suffix('\n').unwrap_or(&text);
        let (_, fields) = crate::log::split_fields(line);
        match fields.get("event").map(String::as_str) {
            Some("dispatch") => return false,
            Some("started") => {
                started_since = true;
                continue;
            }
            Some("supersede") => {
                started_since = false;
                continue;
            }
            Some("result") => {}
            _ => continue,
        }
        if is_usable_result_fields(&fields) {
            return !(started_since
                && fields.get("state").map(String::as_str) == Some(FAILED_TO_START));
        }
    }
    false
}

/// Append a first-time terminal outcome for `task_id`, unless the routing
/// log already has a usable one — Python's `accounts.append_outcome_if_absent`.
/// Holds the project lock across the read, the check, and the append
/// (re-entering the lock a caller already holds rather than blocking on
/// it, the same reentrant `flock` `mv_core::lock` already gives every
/// nested [`ProjectLog`] user), so two reconcilers racing the same settled
/// task — two sweeps, or a sweep racing `tasks --reconcile`/`board` —
/// produce exactly one result line, never two (critic-codex-areas.md M1).
/// Returns whether it appended; `false` means a usable result was already
/// there, which a caller should treat as already recorded, not a failure.
fn append_outcome_if_absent(
    root: &Path,
    task_id: &str,
    status: TaskStatus,
    state: &str,
    pane: Option<&str>,
) -> bool {
    try_append_outcome_if_absent(root, task_id, status, state, pane).unwrap_or(false)
}

/// [`append_outcome_if_absent`], keeping a failed write distinct from
/// "already recorded": `Ok(false)` is a usable result already present,
/// `Err` is a lock or append failure (still warned about on stderr here)
/// that left the task unrecorded. Sweep's reconcile leg needs the
/// difference to report a degraded pass rather than a quiet one (card
/// `20261218-b-79595e`).
fn try_append_outcome_if_absent(
    root: &Path,
    task_id: &str,
    status: TaskStatus,
    state: &str,
    pane: Option<&str>,
) -> Result<bool, LogError> {
    with_lock_retry(|| {
        let log = ProjectLog::new(root);
        let lock = log.lock()?;
        if has_recorded_result(root, task_id) {
            return Ok(false);
        }
        let when = mv_core::time::now_stamp();
        let line = format_outcome_line(&when, task_id, status, state, pane);
        lock.append(&line)?;
        Ok(true)
    })
    .inspect_err(|error| {
        eprintln!("warning: {error}; did not record outcome for {task_id}");
    })
}

/// `tasks --reconcile`'s own state for a `done` status with no usable
/// `result.md` behind it — the mirror image of [`ABANDONED_PARTIAL_RESULT`]
/// (a `result.md` with no status file). Recorded with `status=done`,
/// matching the status file's own literal claim rather than downgrading it
/// to `failed`: every other reconciliation already transcribes the status
/// file as-is without second-guessing the evidence behind it, and
/// `status=done` is what keeps `tasks`'s own listing from still flagging
/// this task as needing a look once it is recorded. This `state` is the
/// part that preserves the missing-evidence fact for anyone reading
/// `routing.log` (Scout `20261117-scout-9c0832` rank 2).
pub const DONE_WITHOUT_RESULT: &str = "done-without-result";

/// Appends the `event=result` line sweep's reconcile leg owes a settled,
/// unrecorded task: the same legacy (unversioned) shape `dispatch`/
/// `started` already use. `state=reconciled` marks this as sweep's own
/// write, distinct from a `result` event the dispatched agent would have
/// written itself. Idempotent (critic-codex-areas.md M1), via
/// [`append_outcome_if_absent`] — the same read-check-append
/// `record_stranded_closure` below uses — so two reconcilers over the
/// same project settle on exactly one line per task, mirroring Python's
/// `tasks.reconcile`.
fn record_reconciled(
    root: &Path,
    task_id: &str,
    status: TaskStatus,
    pane: Option<&str>,
) -> Result<bool, LogError> {
    try_append_outcome_if_absent(root, task_id, status, "reconciled", pane)
}

/// One project's `multiverse sweep` pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepReport {
    /// Task ids recorded [`FAILED_TO_START`] that this pass found running and
    /// reopened as started, or would have under a dry run.
    pub adopted: Vec<String>,
    /// How many tasks this pass found still unrecorded before it ran,
    /// counting the ones it adopted.
    pub in_progress_before: usize,
    /// How many of those remain unrecorded after this pass — the delta
    /// against [`Self::in_progress_before`] is what this pass settled.
    pub in_progress_after: usize,
    /// How many settled-but-unrecorded tasks this pass just wrote an
    /// outcome for.
    pub recorded: usize,
    /// How many already-recorded tasks' still-open panes this pass closed.
    pub reclaimed: usize,
    /// AWAITING tasks [`expire_awaiting`] recorded `failed` this pass for
    /// outliving their lease (finding 4) — previews the would-be count
    /// under a dry run, the same posture `recorded`/`reclaimed` already
    /// take.
    pub expired: usize,
    /// What [`auto_supersede`] did (or, under `--dry-run`, would have
    /// done) this pass — named per task, not just counted, mirroring
    /// `converge_stale`'s own `superseded` list (card `20261102-b-0d8b17`).
    pub superseded: Vec<SupersedeResult>,
    /// Every [`expire_awaiting`] determination this pass made, named per
    /// task with its own free-text reason. Failed appends stay visible here
    /// with `append_error` set; callers must not print them as successes.
    pub expired_tasks: Vec<LeaseExpiry>,
    /// Still-AWAITING tasks with no `result.md` on disk — Python's
    /// `awaiting_gone` (`cli.py:12704-12710`), card `20261105-b-421801`
    /// gap 2. A task [`expire_awaiting`] just recorded `failed` this same
    /// pass is excluded (it is named under `expired_tasks` instead, never
    /// both), matching Python's in-place `found` mutation taking it out of
    /// `TaskState.AWAITING` the moment `apply` actually writes it.
    pub awaiting_gone: Vec<AwaitingNamed>,
    /// Still-AWAITING tasks whose `result.md` was already written before
    /// the pane vanished — Python's `awaiting_partial`, same exclusion
    /// rule as [`Self::awaiting_gone`].
    pub awaiting_partial: Vec<AwaitingNamed>,
    /// Every unrecorded, writing-role, `done`-status task whose lane still
    /// holds uncommitted work, keyed by `task_id` — [`dirty_done_detail`]'s
    /// own text, computed once per task off this pass's own
    /// [`LaneProbeCache`] (the same one `is_reconcile_candidate`'s own
    /// `lane_is_dirty` check already built) rather than left for a caller
    /// to recompute with a fresh cache of its own. `commands::sweep`'s
    /// `dirty_done_notes` used to call [`dirty_done_detail`] again for
    /// exactly these tasks after this pass had already probed their lane,
    /// spawning `git status --porcelain` twice per lane each pass (card
    /// `20261115-b-1ba758`); it now reads this field instead.
    pub dirty_details: BTreeMap<String, String>,
    /// Set when this pass had no Herdr listing (`live` was `None`), so
    /// reconcile, reclaim, supersede and lease expiry were all skipped for
    /// this project. Lets the summary say the pass was degraded instead of
    /// printing what reads as a quiet, healthy pass (card
    /// `20261218-b-79595e`).
    pub herdr_unavailable: bool,
    /// Task ids whose reconcile, supersede or lease-expiry append failed
    /// this pass, sorted. Their prior routing state is preserved, so the
    /// next pass retries the same convergence leg. Always empty under
    /// `--dry-run`, which appends nothing.
    pub append_failed: Vec<String>,
    /// The first append error's text behind [`Self::append_failed`], for
    /// the durable retry marker; `None` when nothing failed.
    pub append_error: Option<String>,
}

/// One AWAITING task named in [`SweepReport::awaiting_gone`] or
/// [`SweepReport::awaiting_partial`] — `task_id` plus age since dispatch,
/// pre-formatted the way Python's own `_named` helper renders it
/// (`cli.py:12707-12712`: `format_elapsed` of `elapsed_since(dispatched_at,
/// now)`, or the literal `"unknown age"` when `dispatched_at` itself is
/// unreadable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwaitingNamed {
    /// The still-AWAITING task's own id.
    pub task_id: String,
    /// Elapsed time since dispatch, pre-formatted for display (see the
    /// struct doc above) — `"unknown age"` when `dispatched_at` itself
    /// could not be read.
    pub age: String,
}

/// Reconciles every settled-but-unrecorded task, then reclaims a clean
/// recorded task's still-open pane. Mirrors `cmd_sweep`/
/// `_reconcile_and_reclaim`: reclaim only ever considers tasks already
/// recorded *before* this pass ran — one just reconciled in the same
/// pass is left for the next sweep, never reclaimed in the same breath
/// it was recorded in.
///
/// Finding 2 (critic-sweep-board.md): a failed probe is never "no panes
/// live" — [`AgentPanes::list_checked`] distinguishes the two, and a
/// failure here fails the *whole* pass open (no reconcile, no reclaim),
/// mirroring `_reconcile_and_reclaim`'s own `live is None` cascade.
///
/// Finding 3/7: reclaim's own clean-lane check now reuses
/// `lane_clean_for_reclaim` (already correct for a writer's own
/// `multiverse/<id>` branch) rather than the narrow
/// `worktrees::dispatched_lane_is_clean`, which only ever answered true
/// for a non-lane (`branch == "main"`) dispatch. A candidate closes only
/// once a *second*, fresh listing confirms the same pane still holds
/// *this task's own dispatched agent* (`SweepTask::agent`, never merely
/// whatever name the first listing happened to show), in the same
/// idle/done status the first listing saw — never a bare "pane id still
/// appears somewhere" — mirroring `_confirm_reclaim_candidates`'s own
/// two-listing, same-agent-name, same-status gate. A dry run previews the
/// reconcile count without
/// writing, and previews the reclaim *candidate* count (before the
/// idle/done confirmation, which only ever gates an actual close) without
/// closing anything — mirroring `_reconcile_and_reclaim`'s own
/// `apply=False` return of `reclaimable_panes`'s raw candidate list.
///
/// `agents.list_checked()` is always called once, even with zero tasks,
/// as a stale/pane-liveness probe; it is called again, only for a real
/// (non-dry-run) pass with at least one reclaim candidate, immediately
/// before closing — a pane closed here must be reconfirmed right before
/// the close, not merely at the start of the pass. That second probe
/// failing fails the reclaim leg closed (no partial reclaim), the same
/// posture `_confirm_reclaim_candidates` takes for an unreadable re-list.
///
/// Also runs [`expire_awaiting`] (finding 4) over the same task snapshot
/// and the same first listing — part of `_reconcile_and_reclaim`'s own
/// always-run per-project pass on the Python side, not gated by `--tick`
/// or fleet halt, matching `sweep.rs`'s own halt posture: halt only ever
/// skips `--tick`'s maintenance pass, never this one. `lease_minutes`/
/// `lease_overrides` are the caller's `Config.awaiting_lease_minutes`/
/// per-account `awaiting_lease_minutes_override`s; `now` is the one clock
/// reading the whole pass shares.
pub fn sweep_project(
    root: &Path,
    dry_run: bool,
    lease_minutes: u32,
    lease_overrides: &HashMap<String, u32>,
    now: OffsetDateTime,
    agents: &mut impl AgentPanes,
) -> SweepReport {
    // No host-sleep tally of its own to offer — only `sweep_project_with_tasks`'s
    // own caller in `commands::sweep` has one (critic-codex-areas.md H1).
    sweep_project_with_tasks(
        root,
        dry_run,
        lease_minutes,
        lease_overrides,
        now,
        0,
        agents,
    )
    .0
}

/// [`sweep_project`] plus the task snapshot it already built, so a
/// caller that also needs [`sweep_tasks`] (nudges, reviewer-timeout,
/// merged-backlog) does not re-parse `routing.log` two or three more
/// times in the same pass.
///
/// `sleep_minutes` (critic-codex-areas.md H1) is this pass's own
/// host-sleep total, forwarded to [`expire_awaiting`] so a host suspension
/// never by itself expires a lane still well within its lease.
///
/// Fetches its own first listing via [`AgentPanes::list_checked`] — the
/// shape every direct caller of this function (every unit test below,
/// plus [`sweep_project`]) already relies on for its own `agents.
/// list_calls` bookkeeping. `mv-cli`'s own `commands::sweep` multi-project
/// loop does not call this: card `20261105-b-421801` gap 1 (Python
/// fetches "one Herdr listing for the reconcile/reclaim pass, never one
/// per project", `cli.py:12661`) needs that single listing fetched once,
/// ahead of the loop, and threaded into every project — see
/// [`sweep_project_with_live`], which this now forwards to.
pub fn sweep_project_with_tasks(
    root: &Path,
    dry_run: bool,
    lease_minutes: u32,
    lease_overrides: &HashMap<String, u32>,
    now: OffsetDateTime,
    sleep_minutes: i64,
    agents: &mut impl AgentPanes,
) -> (SweepReport, Vec<SweepTask>) {
    let live = agents.list_checked();
    sweep_project_with_live(
        root,
        dry_run,
        lease_minutes,
        lease_overrides,
        now,
        sleep_minutes,
        live.as_deref(),
        agents,
    )
}

/// [`sweep_project_with_tasks`], given the pass's own first listing
/// already fetched by the caller — card `20261105-b-421801` gap 1. `None`
/// is a failed/unreachable probe, the same "fails every leg open" meaning
/// [`AgentPanes::list_checked`] already carries (finding 2): every project
/// sharing this one `live` value sees the identical Herdr-unreachable
/// cascade Python's own single `live` variable gives every project in its
/// per-project loop. `agents` is still threaded through for the *second*
/// listing [`AgentPanes::list_checked`] takes immediately before a
/// non-dry-run reclaim close, and for [`AgentPanes::close`] itself — both
/// per-project, matching Python's own `_confirm_reclaim_candidates` (one
/// second listing per project with real candidates, never shared across
/// projects, since a close can invalidate it for the next one).
#[allow(clippy::too_many_arguments)]
pub fn sweep_project_with_live(
    root: &Path,
    dry_run: bool,
    lease_minutes: u32,
    lease_overrides: &HashMap<String, u32>,
    now: OffsetDateTime,
    sleep_minutes: i64,
    live: Option<&[LiveAgentStatus]>,
    agents: &mut impl AgentPanes,
) -> (SweepReport, Vec<SweepTask>) {
    sweep_project_from_tasks(
        root,
        sweep_tasks(root),
        dry_run,
        lease_minutes,
        lease_overrides,
        now,
        sleep_minutes,
        live,
        agents,
        |task, _| !task.brief_held,
    )
}

/// [`sweep_project_with_live`] using tasks folded from the caller's checked
/// routing-history snapshot. Fresh write-time concurrency checks still run.
///
/// `input_line_is_free` is asked right before any candidate pane is reclaimed:
/// may it be closed, or is there text in its input line? The reader of input lines is in
/// `mv-engine`, above this crate. [`sweep_project_with_live`] has none, and
/// leaves every pane open whose brief was held back
/// ([`SweepTask::brief_held`]).
#[allow(clippy::too_many_arguments)]
pub fn sweep_project_from_tasks<A: AgentPanes>(
    root: &Path,
    mut tasks: Vec<SweepTask>,
    dry_run: bool,
    lease_minutes: u32,
    lease_overrides: &HashMap<String, u32>,
    now: OffsetDateTime,
    sleep_minutes: i64,
    live: Option<&[LiveAgentStatus]>,
    agents: &mut A,
    mut input_line_is_free: impl FnMut(&SweepTask, &mut A) -> bool,
) -> (SweepReport, Vec<SweepTask>) {
    let adopted = live.map_or_else(Vec::new, |live| {
        adopt_failed_starts(root, &mut tasks, live, None, !dry_run, agents)
    });
    let in_progress_before = tasks.iter().filter(|task| !task.recorded).count();
    // Snapshot of which ids `in_progress_before` actually counted, taken
    // before `auto_supersede` mutates `tasks` in place below — a task
    // `auto_supersede` corrects can already be `recorded` (see
    // `sweep_project_supersedes_a_landed_blocked_task_and_never_also_expires_it`:
    // an already-recorded BLOCKED outcome auto-supersede rewrites), and
    // that one was never part of this tally to begin with.
    let in_progress_ids: HashSet<String> = tasks
        .iter()
        .filter(|task| !task.recorded)
        .map(|task| task.task_id.clone())
        .collect();

    let Some(live) = live else {
        // Herdr unreachable or itself reported failure: fail every leg
        // open for this project this pass, never promoting a failed
        // probe into "every pane is gone" (finding 2). The dirty-done scan
        // is pure git, not Herdr, so it still runs here, same as every
        // other branch below.
        let mut lane_probe_cache = LaneProbeCache::new();
        let dirty_details = collect_dirty_details(root, &tasks, &mut lane_probe_cache);
        return (
            SweepReport {
                adopted,
                in_progress_before,
                in_progress_after: in_progress_before,
                recorded: 0,
                reclaimed: 0,
                expired: 0,
                superseded: Vec::new(),
                expired_tasks: Vec::new(),
                awaiting_gone: Vec::new(),
                awaiting_partial: Vec::new(),
                dirty_details,
                herdr_unavailable: true,
                append_failed: Vec::new(),
                append_error: None,
            },
            tasks,
        );
    };
    let is_live = |pane: &str| live.iter().any(|agent| agent.pane_id == pane);
    // Feeds `auto_supersede`/`expire_awaiting`/`is_awaiting`'s own gate
    // below, not a same-occupant check by itself: `None` when the pane id
    // is gone from the listing, `Some(name)` (possibly empty) when it is
    // still listed. Card 20261108-b-152b33 keeps the reused-pane half (a
    // confirmed *different* name reads as gone); card 20261106-b-2c3d2f
    // Decision 1 keeps a merely unconfirmed (missing/empty) name from
    // reading as gone too. Only `is_awaiting`'s own callers below need
    // this; `reclaim_lane_checks` keeps the pane-only `is_live` above,
    // matching its own existing occupant guard.
    let pane_live_name = |pane: &str| {
        live.iter()
            .find(|current| current.pane_id == pane)
            .map(|current| current.name.clone().unwrap_or_default())
    };

    // `is_reconcile_candidate` only shells out to `git status --porcelain`
    // for a "done but unrecorded" writing-role task (`lane_is_dirty`). A
    // thread per historical dispatch — the same pattern that dominated a
    // warm `board --all` before the task-event index — costs more than it
    // saves: at fleet scale that is thousands of spawns for checks that
    // return false on `task.recorded` without touching git. Filter
    // sequentially; git round-trips stay rare. `lane_probe_cache` keeps
    // those remaining round-trips to one spawn per distinct lane: a later
    // `--into` dispatch naming the same worktree, or reclaim's own
    // porcelain check after this pass just recorded the occupant, must
    // not re-ask git for a directory this pass already read (card
    // `20261115-b-ca59eb`, mirroring `board_data`'s `LaneProbeCache`).
    let mut lane_probe_cache = LaneProbeCache::new();
    let stale_indices: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, task)| is_reconcile_candidate(root, task, live, &mut lane_probe_cache))
        .map(|(i, _)| i)
        .collect();
    let mut recorded = stale_indices.len();

    // Mirrors Python's `_reconcile_and_reclaim`: `tasklog.reconcile` mutates
    // `found`'s own Task objects in place, so the reclaim pass right below,
    // which reads this same `tasks` list, already sees a task this pass
    // just recorded as RECORDED rather than waiting a whole extra sweep
    // pass to notice (card `20261106-b-6b0385`) — the same in-place update
    // `auto_supersede` below already performs for its own writes.
    //
    // A failed append (card `20261218-b-79595e`) leaves the task unrecorded
    // for the next pass to retry, is named in `append_failed`, and is not
    // counted as recorded — so the summary never claims an outcome this
    // pass did not write.
    let mut append_failed = Vec::new();
    let mut append_error = None;
    if !dry_run {
        for i in stale_indices {
            let status = tasks[i].file_status.expect("filtered to Some above");
            match record_reconciled(root, &tasks[i].task_id, status, tasks[i].pane.as_deref()) {
                Ok(true) => {
                    tasks[i].recorded = true;
                    tasks[i].status = Some(status);
                    tasks[i].outcome_state = Some("reconciled".to_string());
                }
                Ok(false) => {}
                Err(error) => {
                    append_failed.push(tasks[i].task_id.clone());
                    append_error.get_or_insert_with(|| error.to_string());
                }
            }
        }
        append_failed.sort();
        recorded -= append_failed.len();
    }
    // Reuse the first pane listing and one status verdict per distinct
    // lane. A porcelain-clean lane still needs the live occupant guard:
    // adopted tasks can leave all their state under gitignored paths.
    let pane_matched: Vec<(&SweepTask, &LiveAgentStatus)> = tasks
        .iter()
        .filter(|task| task.recorded)
        .filter_map(|task| Some((task, task.own_agent(live)?)))
        .collect();
    let lane_checks = reclaim_lane_checks(root, &tasks, &is_live, &mut lane_probe_cache);
    let candidates: Vec<(&SweepTask, &LiveAgentStatus)> = pane_matched
        .into_iter()
        .filter(|(task, _)| reclaim_lane_is_safe(task, &lane_checks))
        .collect();

    let mut reclaimed = 0;
    if dry_run {
        for (task, agent) in &candidates {
            // Preserve the raw preview count for non-idle candidates without
            // reading an input line whose pane this pass could not close.
            reclaimed += if agent.status.is_some_and(AgentState::is_ready_for_input) {
                usize::from(input_line_is_free(task, agents))
            } else {
                1
            };
        }
    } else {
        // `_confirm_reclaim_candidates`: the first listing must already
        // show idle/done; no eligible candidate skips the second listing
        // entirely (no sleep, no re-probe, matching
        // `a_lane_this_helper_cannot_prove_clean_is_never_reclaimed`'s own
        // "no clean candidate means no re-probe").
        let eligible: Vec<(&SweepTask, &LiveAgentStatus)> = candidates
            .into_iter()
            .filter(|(_, agent)| agent.status.is_some_and(AgentState::is_ready_for_input))
            .collect();
        if !eligible.is_empty() {
            if let Some(fresh) = agents.list_checked() {
                for (task, first) in eligible {
                    let pane = task.pane.as_deref().expect("filtered to Some above");
                    let Some(current) = fresh.iter().find(|agent| agent.pane_id == pane) else {
                        continue;
                    };
                    // Same-agent-name check: the pane must still host
                    // *this task's own* dispatched agent, never merely
                    // "whatever the first listing happened to see" — a
                    // pane that already drifted before the first listing
                    // is not reclaimable either. Missing on either side
                    // reads as `""`, mirroring a `Task.agent` field that
                    // defaults to empty rather than `None`.
                    if current.name.as_deref().unwrap_or("") != task.agent.as_deref().unwrap_or("")
                    {
                        continue;
                    }
                    let Some(second) = current.status else {
                        continue;
                    };
                    if Some(second) != first.status || !second.is_ready_for_input() {
                        continue;
                    }
                    if input_line_is_free(task, agents) && agents.close(pane) {
                        reclaimed += 1;
                    }
                }
            }
            // An unreadable re-list fails every candidate closed this
            // pass, never a partial reclaim from the stale first listing.
        }
    }

    // Card `20260929-b-fbd213` part B / `20261102-b-0d8b17`: auto-supersede
    // a stale BLOCKED/AWAITING record a later `--into` dispatch or a
    // landed merge has already settled, ahead of `expire_awaiting` —
    // mirrors `converge_stale`'s own fixed order. Mutates `tasks` in
    // place for anything it actually records (`apply=true`); either way,
    // every task this returns is excluded from `expire_awaiting`'s own
    // candidate list below by id, not merely by the mutation, so a
    // `--dry-run` preview — which records nothing — still never lists the
    // same task under both `superseded` and `expired` (mirrors
    // `converge_stale`'s own `handled` filter, which holds "even with
    // `apply=False`, where nothing actually mutates").
    let superseded = auto_supersede(root, &mut tasks, !dry_run, &pane_live_name);
    let handled: HashSet<&str> = superseded.iter().map(|r| r.task_id.as_str()).collect();
    let expire_candidates: Vec<SweepTask> = tasks
        .iter()
        .filter(|t| !handled.contains(t.task_id.as_str()))
        .cloned()
        .collect();

    let expiries = expire_awaiting(
        root,
        &expire_candidates,
        lease_minutes,
        lease_overrides,
        now,
        sleep_minutes,
        !dry_run,
        &pane_live_name,
    );
    for (task_id, error) in superseded
        .iter()
        .map(|item| (&item.task_id, &item.append_error))
        .chain(
            expiries
                .iter()
                .map(|item| (&item.task_id, &item.append_error)),
        )
    {
        if let Some(error) = error {
            append_failed.push(task_id.clone());
            append_error.get_or_insert_with(|| error.clone());
        }
    }
    append_failed.sort();
    append_failed.dedup();
    let expired = if dry_run {
        expiries.len()
    } else {
        expiries.iter().filter(|expiry| expiry.recorded).count()
    };

    // Card `20261105-b-421801` gap 2: every still-AWAITING task, split by
    // whether it left a `result.md` behind, named with its own age since
    // dispatch — Python's `awaiting_gone`/`awaiting_partial` `_named`
    // suffixes (`cli.py:12704-12716`). A task `expire_awaiting` just
    // recorded `failed` this same pass is excluded, mirroring Python's
    // in-place `found` mutation taking it out of `TaskState.AWAITING` the
    // instant `apply` actually writes it; a `--dry-run` preview, which
    // writes nothing, leaves every one of them visible here too, same as
    // Python's own unmutated `found` under `apply=False`.
    let just_expired: HashSet<&str> = expiries
        .iter()
        .filter(|expiry| expiry.recorded)
        .map(|expiry| expiry.task_id.as_str())
        .collect();
    let mut awaiting_gone = Vec::new();
    let mut awaiting_partial = Vec::new();
    for task in tasks
        .iter()
        .filter(|task| is_awaiting(task, &pane_live_name))
    {
        if just_expired.contains(task.task_id.as_str()) {
            continue;
        }
        let age = task
            .dispatched_at
            .map(|dispatched| format_elapsed(now - dispatched))
            .unwrap_or_else(|| "unknown age".to_string());
        let named = AwaitingNamed {
            task_id: task.task_id.clone(),
            age,
        };
        if awaiting_result_path(root, &task.task_id, lane_task_id(task)).is_some() {
            awaiting_partial.push(named);
        } else {
            awaiting_gone.push(named);
        }
    }
    awaiting_gone.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    awaiting_partial.sort_by(|a, b| a.task_id.cmp(&b.task_id));

    // Python's `after = sum(1 for t in found if t.state in in_progress_states)`
    // is read once `_reconcile_and_reclaim` (reconcile, auto-supersede, and
    // lease expiry together) has actually run, so a task this same apply
    // pass just superseded or lease-expired no longer counts. A `--dry-run`
    // pass applies none of that — `superseded`/`expired` above are preview
    // counts, not mutations — so it stays pinned to `in_progress_before`,
    // matching Python's own preview, which never advances `found`'s state
    // either.
    let in_progress_after = if dry_run {
        in_progress_before
    } else {
        let superseded_in_progress = superseded
            .iter()
            .filter(|result| result.recorded && in_progress_ids.contains(&result.task_id))
            .count();
        in_progress_before - recorded - superseded_in_progress - expired
    };

    // Reuses `lane_probe_cache` as it stands after reconcile and reclaim
    // have both already read it — a lane either of those already probed
    // this pass is a cache hit here, never a second `git status
    // --porcelain` spawn for the same worktree (card `20261115-b-1ba758`).
    let dirty_details = collect_dirty_details(root, &tasks, &mut lane_probe_cache);

    (
        SweepReport {
            adopted,
            in_progress_before,
            in_progress_after,
            recorded,
            reclaimed,
            expired,
            superseded,
            expired_tasks: expiries,
            awaiting_gone,
            awaiting_partial,
            dirty_details,
            herdr_unavailable: false,
            append_failed,
            append_error,
        },
        tasks,
    )
}

/// Builds [`SweepReport::dirty_details`]: every task in `tasks` whose
/// [`dirty_done_detail_cached`] is `Some`, keyed by `task_id`. Shares one
/// [`LaneProbeCache`] across every task, so two historical task ids naming
/// the same lane (a task dispatched `--into` another's worktree) probe
/// that lane at most once between them, same as every other cache user in
/// this file.
fn collect_dirty_details(
    root: &Path,
    tasks: &[SweepTask],
    cache: &mut LaneProbeCache,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for task in tasks {
        if let Some(detail) = dirty_done_detail_cached(root, task, cache) {
            out.insert(task.task_id.clone(), detail);
        }
    }
    out
}

// ---------------------------------------------------------------------
// Degraded-state signals (card `20261218-b-79595e`): a durable retry marker
// for a sweep whose routing-log append failed, and a count of damaged
// routing lines readers skip, so sweep, board and status can label an
// incomplete view instead of rendering it as healthy.
// ---------------------------------------------------------------------

/// Directory under the fleet state dir holding one [`RoutingRetryMarker`]
/// per project whose last sweep could not append owed outcomes.
pub const ROUTING_RETRY_DIR: &str = "routing-retry";

/// `<state_dir>/routing-retry/<project>.json`.
pub fn routing_retry_path(state_dir: &Path, project: &str) -> PathBuf {
    state_dir
        .join(ROUTING_RETRY_DIR)
        .join(format!("{project}.json"))
}

/// The durable retry signal sweep leaves when a routing-log append fails:
/// which tasks still owe a reconcile, supersede or lease-expiry record,
/// since when, and why. A failed append preserves the prior routing state:
/// unrecorded tasks remain reconcile/expiry candidates, and recorded-blocked
/// tasks remain supersede candidates. Each sweep re-evaluates those gates
/// without replaying the marker, so task ids suffice for every record kind
/// and old markers remain valid. The marker keeps that debt visible to
/// `status` and `board` until a pass appends cleanly and clears it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoutingRetryMarker {
    /// The project whose routing log refused the append.
    pub project: String,
    /// When the first still-unresolved failure was seen (UTC, seconds).
    pub since: String,
    /// When the latest failing pass rewrote this marker (UTC, seconds).
    pub updated_at: String,
    /// Task ids whose convergence record is still owed, sorted.
    pub tasks: Vec<String>,
    /// The latest append error's text, for an operator reading the file.
    /// Never copied into `status` output (it can carry a path).
    pub error: String,
}

/// The project's retry marker, or `None` when there is none or it cannot
/// be read as one. An unreadable marker reads as absent: it is a signal,
/// not a record, and the tasks it named are still unrecorded in the log.
pub fn read_routing_retry(state_dir: &Path, project: &str) -> Option<RoutingRetryMarker> {
    let bytes = std::fs::read(routing_retry_path(state_dir, project)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Write (or refresh) `project`'s retry marker through the atomic writer,
/// keeping an existing marker's `since`.
pub fn write_routing_retry(
    state_dir: &Path,
    project: &str,
    tasks: &[String],
    error: &str,
    now: OffsetDateTime,
) -> std::io::Result<()> {
    let path = routing_retry_path(state_dir, project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stamp = format_seconds_utc(now);
    let since = read_routing_retry(state_dir, project)
        .map(|marker| marker.since)
        .unwrap_or_else(|| stamp.clone());
    let marker = RoutingRetryMarker {
        project: project.to_string(),
        since,
        updated_at: stamp,
        tasks: tasks.to_vec(),
        error: error.to_string(),
    };
    let mut bytes = serde_json::to_vec(&marker).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    mv_core::atomic::write_atomic(&path, &bytes)
}

/// Remove `project`'s retry marker after a pass whose appends all landed.
/// `Ok(true)` when a marker was there and is now gone; `Ok(false)` when
/// there was none.
pub fn clear_routing_retry(state_dir: &Path, project: &str) -> std::io::Result<bool> {
    match std::fs::remove_file(routing_retry_path(state_dir, project)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// How many of `records` fail to parse — the lines every board/status
/// reader drops with `filter_map(|r| r.parse().ok())`. A legacy line only
/// fails on invalid UTF-8; a versioned one also on a bad envelope or
/// checksum, or a newer schema version (also counted on its own by
/// [`count_future_version_records`]). Zero for a healthy log.
pub fn count_damaged_records(records: &[IndexedRecord]) -> usize {
    records
        .iter()
        .filter(|record| record.parse().is_err())
        .count()
}

/// How many of `records` are versioned records from a newer schema
/// (`v=2` and above): skipped by every fold here like damage, but history
/// this build cannot read rather than history that was lost.
pub fn count_future_version_records(records: &[IndexedRecord]) -> usize {
    records
        .iter()
        .filter(|record| record.parse().is_err_and(|damaged| damaged.future_version))
        .count()
}

// ---------------------------------------------------------------------
// Fleet-wide sweep lock (finding 7, critic-sweep-board.md): mirrors
// `cli._sweep_lock` — a single non-blocking flock under
// `<state_dir>/sweep.lock`, so two overlapping hub ticks never both
// record/reclaim the same pass. `--dry-run` never acquires it, the same
// posture `cmd_sweep` takes (a preview needs no mutual exclusion);
// `sweep.rs` is responsible for only calling this for a real pass.
// ---------------------------------------------------------------------

/// Held for the lifetime of one real sweep pass; releases the flock on
/// drop so a crash never leaves the fleet permanently locked out.
pub struct SweepLockGuard {
    file: std::fs::File,
}

impl Drop for SweepLockGuard {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.file, rustix::fs::FlockOperation::Unlock);
    }
}

/// Whether [`try_acquire_sweep_lock`] got the lock, or found another
/// process already holding it. `pid`/`since` are read back from the
/// lock file's own JSON marker on a best-effort basis — unreadable or
/// malformed reads as `0`/`"unknown"` rather than failing the whole
/// probe, since the only thing this fact is for is one printed line.
pub enum SweepLock {
    Acquired(SweepLockGuard),
    Held { pid: u64, since: String },
}

/// Tries, without blocking, to take the fleet-wide sweep lock at
/// `<state_dir>/sweep.lock`. Returns [`SweepLock::Acquired`] with a guard
/// that releases the flock on drop, or [`SweepLock::Held`] (never an error)
/// when another process already holds it — only a genuine I/O failure
/// opening or locking the file is an `Err`.
pub fn try_acquire_sweep_lock(state_dir: &Path) -> std::io::Result<SweepLock> {
    let path = state_dir.join("sweep.lock");
    let mut file = crate::activity::support::open_lock_file(&path)?;
    // Non-blocking: a second sweep must find out immediately that another
    // one is running, never queue up and wait its turn.
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            use std::io::{Seek, SeekFrom, Write};
            let payload = format!(
                "{{\"pid\": {}, \"since\": \"{}\"}}\n",
                std::process::id(),
                mv_core::time::now_stamp(),
            );
            // Stamp the lock file with who holds it and since when, purely
            // for a human reading `SweepLock::Held`'s message — truncate
            // first since a previous holder's marker may be longer.
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = file.write_all(payload.as_bytes());
            let _ = file.flush();
            Ok(SweepLock::Acquired(SweepLockGuard { file }))
        }
        Err(e) if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {
            // Already held elsewhere. Read back the other holder's marker
            // on a best-effort basis (see `SweepLock::Held`'s own doc) —
            // this is purely informational, so a bad read never fails here.
            let (pid, since) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .map(|value| {
                    (
                        value["pid"].as_u64().unwrap_or(0),
                        value["since"].as_str().unwrap_or("unknown").to_string(),
                    )
                })
                .unwrap_or((0, "unknown".to_string()));
            Ok(SweepLock::Held { pid, since })
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------
// `tasks --close-stranded`/`tasks --reclaimable`: the human-in-the-loop
// twin of `sweep`'s own reconcile/reclaim passes above. Mirrors
// `tasks.close_stranded`/`runner.reclaimable_panes` (Part A of
// `multiverse/tasks.py`'s stranded-task machinery). Part B is implemented
// by `auto_supersede` and `expire_awaiting`, called in that order by
// `sweep_project_with_tasks` above.
// ---------------------------------------------------------------------

/// `close_stranded` records `done` for a branch proven to have landed —
/// mirrors `tasks.RECONCILED_BY_MERGE`.
pub const RECONCILED_BY_MERGE: &str = "reconciled-by-merge";
/// A branch that exists, has its own commits, and none of them has landed
/// — mirrors `tasks.ABANDONED_UNMERGED`.
pub const ABANDONED_UNMERGED: &str = "abandoned-unmerged";
/// A branch that exists but has no commits of its own since its cut point
/// — mirrors `tasks.ABANDONED_EMPTY_LANE`.
pub const ABANDONED_EMPTY_LANE: &str = "abandoned-empty-lane";
/// An empty branch whose working tree is not — mirrors
/// `tasks.STRANDED_UNCOMMITTED_WORK`.
pub const STRANDED_UNCOMMITTED_WORK: &str = "stranded-uncommitted-work";
/// A lane whose branch/history lookup or `git status` failed or did not
/// finish. Never written to the routing log: the task stays
/// AWAITING, so a later pass can decide it.
pub const LANE_UNREADABLE: &str = "lane-unreadable";
/// A read-only role's stranded dispatch, which never gets a branch at all
/// — mirrors `tasks.NO_BRANCH_EXPECTED`.
pub const NO_BRANCH_EXPECTED: &str = "no-branch-expected";
/// A writer's branch that is simply gone, with no durable main-history
/// evidence either way — mirrors `tasks.UNKNOWN_NEEDS_HUMAN`.
pub const UNKNOWN_NEEDS_HUMAN: &str = "unknown-needs-human";
/// A `result.md` left behind with no status file — mirrors
/// `tasks.ABANDONED_PARTIAL_RESULT`.
pub const ABANDONED_PARTIAL_RESULT: &str = "abandoned-partial-result";
/// A status file written, but holding a value outside `done`/`blocked`/
/// `failed` — a garbled (e.g. truncated) write, not silence. Card
/// `20261117-b-437eeb`: this is new, not a Python-reference constant, since
/// Python's own reader has the same `read_status` collapse this one works
/// around.
pub const UNRECOGNIZED_STATUS_TOKEN: &str = "unrecognized-status-token";

/// How much of an unrecognized status token [`describe_unrecognized_token`]
/// keeps before truncating — a label for a one-line evidence string, not a
/// document.
const UNRECOGNIZED_TOKEN_DISPLAY_LIMIT: usize = 80;

/// Caps and escapes an unrecognized status token before it goes into
/// `close_stranded`'s evidence text, which `close_stranded_and_report`
/// prints to the operator's terminal unsanitized. A garbled status write is
/// exactly the case where its raw bytes cannot be trusted — a control byte
/// (including an ANSI escape) is replaced with `.` rather than reaching the
/// terminal, and anything past [`UNRECOGNIZED_TOKEN_DISPLAY_LIMIT`] is
/// dropped behind a trailing `…`.
fn describe_unrecognized_token(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.chars().count() >= UNRECOGNIZED_TOKEN_DISPLAY_LIMIT {
            out.push('…');
            break;
        }
        out.push(if ch.is_control() { '.' } else { ch });
    }
    out
}

/// One stranded task's determination, and whether `close_stranded` actually
/// recorded it. Mirrors `tasks.StrandedClosure`: returned whether or not
/// `apply` was true, so a dry run and a real run share one shape.
#[derive(Debug, Clone)]
pub struct StrandedClosure {
    /// The stranded task's own id.
    pub task_id: String,
    /// The terminal status `close_stranded` determined for this task —
    /// `Done` only for [`RECONCILED_BY_MERGE`], `Failed`/`Blocked` for
    /// every other outcome constant above. [`LANE_UNREADABLE`] determines
    /// none: its `Blocked` is never recorded.
    pub status: TaskStatus,
    /// Which of the outcome constants above (e.g. [`ABANDONED_UNMERGED`],
    /// [`UNKNOWN_NEEDS_HUMAN`]) this determination landed on.
    pub state: &'static str,
    /// Human-readable evidence backing this determination — what
    /// `close_stranded` actually found on the branch/lane.
    pub evidence: String,
    /// Whether this was actually written to the routing log, as opposed
    /// to only previewed under a dry run.
    pub recorded: bool,
}

/// Whether `task` is a genuine AWAITING candidate for `close_stranded`/
/// `expire_awaiting`/`auto_supersede`: not yet recorded, no status file,
/// and the pane it started in can be *confirmed* gone — not merely
/// unconfirmed. `live_name` answers "what does the live listing say
/// occupies this pane right now": `None` when the pane id is not listed
/// at all, `Some("")` when it is listed but no name could be read back,
/// `Some(name)` when it is listed under `name`. A missing pane id, or a
/// listed pane id under a confirmed *different*, non-empty name (card
/// `20261108-b-152b33`: a reused pane id now hosting a different agent),
/// both read as gone. A listed pane id with a missing/empty live name is
/// neither — it is unconfirmed, and must not read as gone either (card
/// `20261106-b-2c3d2f` Decision 1): recording `failed` for a still-live
/// agent just because its name could not be read back invents a terminal
/// outcome the agent may still be about to settle itself. A pane that a
/// later run was started in ([`SweepTask::pane_reused`]) is gone for this
/// one, whatever name is in it.
fn is_awaiting(task: &SweepTask, live_name: &impl Fn(&str) -> Option<String>) -> bool {
    !task.recorded
        && task.file_status.is_none()
        && match task.pane.as_deref() {
            None => true,
            Some(_) if task.pane_reused => true,
            Some(pane) => match live_name(pane) {
                None => true,
                Some(name) if name.is_empty() => false,
                Some(name) => name != task.agent.as_deref().unwrap_or(""),
            },
        }
}

/// Whether `task` holds a garbled (unrecognized-token) status write
/// `close_stranded` can record a terminal outcome for — card
/// `20261117-b-437eeb`. Deliberately *not* gated on pane liveness the way
/// [`is_awaiting`] is: a status file holding something other than silence
/// is itself the evidence, regardless of what Herdr currently reports for
/// the pane — a corrupted write is exactly the case where that pane may
/// still look "live" (busy or otherwise) while the agent that wrote it is
/// never going to produce a recognizable terminal status on its own.
fn is_garbled_status_candidate(task: &SweepTask) -> bool {
    !task.recorded && task.unrecognized_status.is_some()
}

/// Where `task_id` left its `result.md`, if anywhere — the lane's own copy
/// first (an `--into` writer's lane is named by `lane_task_id`, not
/// necessarily `task_id`), then the main checkout's. Mirrors
/// `tasks._result_path`.
fn awaiting_result_path(root: &Path, task_id: &str, lane_task_id: &str) -> Option<PathBuf> {
    let lane_result = root
        .join(".multiverse/worktrees")
        .join(lane_task_id)
        .join(".multiverse/tasks")
        .join(task_id)
        .join("result.md");
    let lane_result = task_read_path(&lane_result);
    if lane_result.is_file() {
        return Some(lane_result);
    }
    let main_result = root
        .join(".multiverse/tasks")
        .join(task_id)
        .join("result.md");
    let main_result = task_read_path(&main_result);
    if main_result.is_file() {
        return Some(main_result);
    }
    None
}

/// Whether `root` is a git checkout we should bother spawning `git`
/// against. A rehearsal copy of `.multiverse` has no `.git` (file or
/// directory); every probe below already fails closed there, so skipping
/// the spawn is equivalent and avoids tens of `git` processes per sweep.
fn has_git(root: &Path) -> bool {
    root.join(".git").exists()
}

/// One `git -C <root> <args>` call, succeeding stdout only on a clean
/// exit — the same fail-closed posture every other git read in this
/// module already takes for an unreadable repository.
pub(crate) fn git_stdout(root: &Path, args: &[&str]) -> Option<String> {
    if !has_git(root) {
        return None;
    }
    let output = git_output(root, args)?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `git -C <root> <args>` within [`proc::git_timeout`], or `None` when it
/// could not run or did not finish.
fn git_output(root: &Path, args: &[&str]) -> Option<Output> {
    let mut command = proc::git_command();
    command.arg("-C").arg(root).args(args);
    let limits = Limits::git(proc::git_timeout(args));
    proc::run_bounded(&mut command, None, limits)
        .ok()?
        .finished()
}

/// [`has_git`] for a caller that must tell "no repository" from one it could
/// not read: any `.git` entry counts, even a broken link, and a failed lookup
/// is an error.
fn checked_has_git(root: &Path) -> Result<bool, WorktreeError> {
    match std::fs::symlink_metadata(root.join(".git")) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The answer of a yes/no `git` probe (ref existence, ancestry): exit 1 alone
/// means no, and every other failure is unreadable. A `root` that is no git
/// checkout answers no without starting `git`.
fn checked_git_ok(root: &Path, args: &[&str]) -> Result<bool, WorktreeError> {
    if !checked_has_git(root)? {
        return Ok(false);
    }
    let output = checked_git_output(root, args)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(WorktreeError::Git {
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            timed_out: false,
        }),
    }
}

/// A failed or malformed count is unknown, never an empty lane.
fn checked_commit_count(root: &Path, range: &str) -> Result<u64, WorktreeError> {
    let count = checked_git(root, &["rev-list", "--count", range])?;
    count.trim().parse().map_err(|_| {
        WorktreeError::Refused(format!(
            "git rev-list --count {range}: invalid count {count:?}"
        ))
    })
}

/// Whether `text` contains `needle` as a whole token — delimited by
/// anything other than a word character, `.`, `/` or `-` (a branch name's
/// own alphabet). The `regex` crate cannot express Python's
/// `(?<!...)...(?!...)` lookaround directly, so this walks `find` matches
/// by hand instead of pulling in `fancy-regex` for one call site.
fn contains_branch_token(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_token_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-');
    let bytes = text.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = text[start..].find(needle) {
        let idx = start + pos;
        let before_ok = idx == 0 || !is_token_char(bytes[idx - 1]);
        let after = idx + needle.len();
        let after_ok = after >= bytes.len() || !is_token_char(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
        if start > text.len() {
            break;
        }
    }
    false
}

/// Durable trunk-history evidence that a now-missing `branch` landed before
/// it was pruned: the tip `worktrees --merge` recorded at
/// `refs/multiverse/merged/<lane_task_id>`, a merge naming the lane exactly
/// (`Merge lane <lane_task_id>`, or the branch itself in older merges), or a
/// commit descended from its recorded cut point carrying an exact
/// `Task: <lane_task_id>` trailer. All three must be reachable from the
/// project's own `HEAD`, whatever its trunk is named. Answers the full sha of
/// the commit that proved it, then the evidence text. Extends
/// `tasks._pruned_branch_merge_evidence`.
fn pruned_branch_merge_evidence(
    root: &Path,
    lane_task_id: &str,
    branch: &str,
) -> Result<Option<(String, String)>, WorktreeError> {
    if !checked_has_git(root)? {
        return Ok(None);
    }
    let merged_ref = format!("refs/multiverse/merged/{lane_task_id}");
    if checked_git_ok(root, &["rev-parse", "--verify", "--quiet", &merged_ref])? {
        let tip = checked_git(root, &["rev-parse", "--verify", "--quiet", &merged_ref])?;
        let tip = tip.trim();
        if checked_git_ok(root, &["merge-base", "--is-ancestor", tip, "HEAD"])? {
            let short = &tip[..tip.len().min(12)];
            return Ok(Some((
                tip.to_string(),
                format!("branch '{branch}' was pruned after its merged tip {short} was recorded"),
            )));
        }
    }

    let merge_subject = format!("Merge lane {lane_task_id}");
    let merges = checked_git(
        root,
        &[
            "log",
            "HEAD",
            "--merges",
            "--fixed-strings",
            &format!("--grep={branch}"),
            &format!("--grep={merge_subject}"),
            "--format=%H%x1f%B%x1e",
        ],
    )?;
    for record in merges.split('\u{1e}') {
        let record = record.trim_matches('\n');
        if record.is_empty() {
            continue;
        }
        let Some((sha, message)) = record.split_once('\u{1f}') else {
            continue;
        };
        if contains_branch_token(message, branch) || contains_branch_token(message, &merge_subject)
        {
            let short = &sha[..sha.len().min(12)];
            return Ok(Some((
                sha.to_string(),
                format!("branch '{branch}' was pruned after trunk merge {short} named it"),
            )));
        }
    }

    let base_ref = format!("refs/multiverse/base/{lane_task_id}");
    if !checked_git_ok(root, &["rev-parse", "--verify", "--quiet", &base_ref])? {
        return Ok(None);
    }
    let cut_point = checked_git(root, &["rev-parse", "--verify", "--quiet", &base_ref])?;
    let cut_point = cut_point.trim();

    let trailer = format!("Task: {lane_task_id}");
    let commits = checked_git(
        root,
        &[
            "log",
            "HEAD",
            "--fixed-strings",
            &format!("--grep={trailer}"),
            "--format=%H%x1f%B%x1e",
        ],
    )?;
    for record in commits.split('\u{1e}') {
        let record = record.trim_matches('\n');
        if record.is_empty() {
            continue;
        }
        let Some((sha, message)) = record.split_once('\u{1f}') else {
            continue;
        };
        if !message.lines().any(|line| line == trailer) {
            continue;
        }
        if !checked_git_ok(root, &["merge-base", "--is-ancestor", cut_point, sha])? {
            continue;
        }
        let short = &sha[..sha.len().min(12)];
        return Ok(Some((
            sha.to_string(),
            format!("branch '{branch}' was pruned after trunk commit {short} carried '{trailer}'"),
        )));
    }
    Ok(None)
}

/// Whether `sha`'s tree equals its first parent's — nothing to land, the
/// trivial case `landed_by_patch_id` still has to call landed even though
/// `git cherry` prints it `+` (no patch-id to match). Mirrors
/// `worktrees._zero_diff_vs_first_parent`.
fn zero_diff_vs_first_parent(root: &Path, sha: &str) -> Result<bool, WorktreeError> {
    let output = checked_git(
        root,
        &[
            "rev-parse",
            &format!("{sha}^{{tree}}"),
            &format!("{sha}^^{{tree}}"),
        ],
    )?;
    let pair: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    Ok(pair.len() == 2 && pair[0] == pair[1])
}

/// Whether `branch` has landed by patch-id equivalence rather than
/// ancestry — survives a rebase, squash or re-commit that ancestry alone
/// would call unmerged. Mirrors `worktrees.landed_by_patch_id`, called
/// here the same way `tasks.branch_disposition` calls it: against `HEAD`
/// in `root`'s own shared checkout, never a live worktree.
fn landed_by_patch_id(root: &Path, branch: &str) -> Result<bool, WorktreeError> {
    let output = checked_git(root, &["cherry", "HEAD", branch])?;
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('-') {
            continue;
        }
        let Some(rest) = line.strip_prefix('+') else {
            return Ok(false);
        };
        let sha = rest.split_whitespace().next().unwrap_or("");
        if sha.is_empty() || !zero_diff_vs_first_parent(root, sha)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `branch_disposition`'s four verdicts — kept distinct rather than folded
/// into a bool, mirroring `tasks.branch_disposition`'s own reasoning for
/// why they cannot collapse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchVerdict {
    Landed,
    NotLanded,
    Empty,
    Gone,
}

/// Whether `lane_task_id`'s own branch shows its work landed, and the
/// evidence for it — the one fact left, for a stranded task, that is not
/// a guess. Mirrors `tasks.branch_disposition`; only ever called for a
/// writing role (`close_stranded` asks that first). Every Git read has
/// [`proc::git_timeout`]'s deadline, long for `git cherry`; an error supplies
/// no verdict and leaves the lane pending. A `root` that is no git checkout
/// has no branch, so its lanes are [`BranchVerdict::Gone`].
fn branch_disposition(
    root: &Path,
    lane_task_id: &str,
) -> Result<(BranchVerdict, String), WorktreeError> {
    branch_landing(root, lane_task_id).map(|(verdict, evidence, _proof)| (verdict, evidence))
}

/// [`branch_disposition`], plus the full sha of the trunk commit that proved
/// a landing whose branch is gone. `None` for every other verdict, and for a
/// branch still here, whose own tip names its landing.
fn branch_landing(
    root: &Path,
    lane_task_id: &str,
) -> Result<(BranchVerdict, String, Option<String>), WorktreeError> {
    let branch = format!("multiverse/{lane_task_id}");
    let branch_ref = format!("refs/heads/{branch}");
    if !checked_git_ok(root, &["rev-parse", "--verify", "--quiet", &branch_ref])? {
        if let Some((proof, evidence)) = pruned_branch_merge_evidence(root, lane_task_id, &branch)?
        {
            return Ok((BranchVerdict::Landed, evidence, Some(proof)));
        }
        return Ok((
            BranchVerdict::Gone,
            format!(
                "no branch '{branch}' exists in this repository — indistinguishable from one \
                 that landed and was cleaned up afterward; needs a human"
            ),
            None,
        ));
    }

    let base_ref = format!("refs/multiverse/base/{lane_task_id}");
    let cut_point = if checked_git_ok(root, &["rev-parse", "--verify", "--quiet", &base_ref])? {
        base_ref
    } else {
        // No recorded cut point (a lane older than the ref this build
        // writes at `create` time) — falls back to HEAD, same as
        // `worktrees.has_commits`'s own documented fallback.
        "HEAD".to_string()
    };
    let has_commits = checked_commit_count(root, &format!("{cut_point}..{branch}"))? > 0;
    if !has_commits {
        return Ok((
            BranchVerdict::Empty,
            format!(
                "branch '{branch}' has no commits of its own since its cut point — the lane was \
                 created and never written to"
            ),
            None,
        ));
    }

    if landed_by_patch_id(root, &branch)? {
        return Ok((
            BranchVerdict::Landed,
            format!("branch '{branch}' has landed (patch-id equivalent to HEAD)"),
            None,
        ));
    }
    let count = checked_commit_count(root, &format!("HEAD..{branch}"))?;
    Ok((
        BranchVerdict::NotLanded,
        format!("branch '{branch}' has {count} commit(s) not in HEAD"),
        None,
    ))
}

/// What [`landing_sha`] answers for a landed lane whose commit nobody can
/// name. Never today's `HEAD`, which may be an unrelated later commit.
const LANDING_COMMIT_UNKNOWN: &str = "unknown commit";

/// A short sha identifying `lane_task_id`'s own landing — the concrete
/// commit evidence a linked backlog item can carry. Mirrors
/// `tasks.merged_evidence`: `branch_disposition` stays the one authority
/// for *whether* the branch landed; this supplies the commit that proved
/// it, or the lane's landed tip, so a delayed sweep after trunk has moved
/// still names the landing rather than an unrelated later commit. A landing
/// with no known commit reads `unknown commit`. A failed read supplies no
/// evidence; callers leave the linked card for a later pass.
pub fn merged_evidence(root: &Path, lane_task_id: &str) -> Option<String> {
    let (verdict, _evidence, proof) = branch_landing(root, lane_task_id).ok()?;
    if verdict != BranchVerdict::Landed {
        return None;
    }
    landing_sha(root, lane_task_id, proof.as_deref()).ok()
}

/// Short sha of the lane's own landing: `proof`, the commit
/// [`branch_landing`] found for a pruned branch, else the lane's tip
/// (`refs/multiverse/merged/<id>`, else the still-present branch), else
/// [`LANDING_COMMIT_UNKNOWN`]. Independent of the moving trunk: a later commit
/// on `main` must not change this value. A ref is passed over only when it is
/// confirmed missing, never for a read that failed or timed out.
fn landing_sha(
    root: &Path,
    lane_task_id: &str,
    proof: Option<&str>,
) -> Result<String, WorktreeError> {
    let short = |spec: &str| {
        checked_git(root, &["rev-parse", "--verify", "--quiet", "--short", spec])
            .map(|tip| tip.trim().to_string())
    };
    if let Some(proof) = proof {
        return short(proof);
    }
    for spec in [
        format!("refs/multiverse/merged/{lane_task_id}"),
        format!("refs/heads/multiverse/{lane_task_id}"),
    ] {
        if checked_git_ok(root, &["rev-parse", "--verify", "--quiet", &spec])? {
            return short(&spec);
        }
    }
    Ok(LANDING_COMMIT_UNKNOWN.to_string())
}

/// Who writes the merge annotation when a merge leaves a linked card open.
/// A valid routing-log identifier, not a role name.
const MERGED_BACKLOG_ANNOTATOR: &str = "multiverse";

/// Close, or annotate, backlog items whose linked writer is genuinely
/// `done` and whose branch has independently landed.
///
/// A merge **closes** a linked card only when the dispatch recorded
/// `covers_card` (CLI `--covers-card`, or a `covers-card` brief marker).
/// Otherwise it annotates the card with the lane's landed tip, clears
/// the finished `task=`, and leaves the card open so the next lane can
/// pick it up.
///
/// A covered card that gained a note after the lane was linked is not
/// closed either: it is annotated with the merge and that note, and left
/// open ([`backlog::record_covered_merge`]).
///
/// Returns `(item id, evidence sha, recorded)` for every item **closed**
/// (or, under `apply=false`, that would be). Annotations are a side
/// effect and are not in this list.
pub fn close_merged_backlog_links(
    root: &Path,
    tasks: &[SweepTask],
    apply: bool,
) -> Vec<(String, String, bool)> {
    close_merged_backlog_links_from_items(root, tasks, &backlog::read_items(root, false), apply)
}

/// [`close_merged_backlog_links`] using backlog items folded from the
/// caller's checked history snapshot. Applying a close still uses the
/// backlog writer's fresh locked checks.
pub fn close_merged_backlog_links_from_items(
    root: &Path,
    tasks: &[SweepTask],
    items: &[backlog::BacklogItem],
    apply: bool,
) -> Vec<(String, String, bool)> {
    let linked: Vec<_> = items
        .iter()
        .filter(|item| !item.task_id.is_empty() && item.state != "done")
        .collect();
    if linked.is_empty() {
        return Vec::new();
    }
    let by_id: HashMap<&str, &SweepTask> = tasks.iter().map(|t| (t.task_id.as_str(), t)).collect();

    let mut closed = Vec::new();
    for item in &linked {
        let Some(&task) = by_id.get(item.task_id.as_str()) else {
            continue;
        };
        if task.status != Some(TaskStatus::Done) {
            continue;
        }
        let outcome_state = task.outcome_state.as_deref().unwrap_or("");
        if outcome_state == SUPERSEDED_MERGED || outcome_state == SUPERSEDED_REDISPATCHED {
            continue;
        }
        if !is_writing_role(&task.role) {
            continue;
        }
        let Some(evidence) = merged_evidence(root, lane_task_id(task)) else {
            continue;
        };
        if !item.covers_card {
            if apply {
                let _ = backlog::record_uncovered_merge(
                    root,
                    &item.item,
                    MERGED_BACKLOG_ANNOTATOR,
                    &item.task_id,
                    lane_task_id(task),
                    &evidence,
                    None,
                );
            }
            continue;
        }
        let closes = if apply {
            backlog::record_covered_merge(
                root,
                &item.item,
                MERGED_BACKLOG_ANNOTATOR,
                &item.task_id,
                lane_task_id(task),
                &evidence,
                None,
            )
            .unwrap_or(false)
        } else {
            item.notes_since_link().is_empty()
        };
        if closes {
            closed.push((item.item.clone(), evidence, apply));
        }
    }
    closed
}

/// Evidence text for `STRANDED_UNCOMMITTED_WORK`: how many paths are
/// dirty and the first few of them. Mirrors `tasks._stranded_uncommitted_evidence`.
fn stranded_uncommitted_evidence(porcelain: &str) -> String {
    let lines: Vec<&str> = porcelain.lines().collect();
    let total = lines.len();
    let mut shown: Vec<String> = lines.iter().take(3).map(|s| s.to_string()).collect();
    if let Some(first) = shown.first_mut() {
        if first.len() > 2 && first.as_bytes().get(2) != Some(&b' ') {
            first.insert(0, ' ');
        }
    }
    let named: Vec<&str> = shown
        .iter()
        .map(|line| line.get(3..).unwrap_or(""))
        .collect();
    let remaining = total.saturating_sub(shown.len());
    let more = if remaining > 0 {
        format!(", and {remaining} more")
    } else {
        String::new()
    };
    let plural = if total == 1 { "" } else { "s" };
    format!(
        "branch has no commits of its own, but its working tree holds {total} uncommitted \
         change{plural}: {} — a human must decide whether to resume it with --into or discard \
         it{more}",
        named.join(", ")
    )
}

/// Appends the stranded-task result record `close_stranded`/
/// `expire_awaiting`'s own `apply=true` legs write, and the escalation leg
/// `mv_engine::sweep_nudges::resume_stuck_lanes` reuses — the same legacy
/// (unversioned) shape `record_reconciled` above uses. Idempotent, not
/// merely serialized (critic-codex-areas.md M1): routed through this
/// module's own `append_outcome_if_absent`, which holds the project lock
/// across the read, the check, and the append, so two reconcilers racing
/// the same settled AWAITING task — two overlapping sweeps, or a sweep racing
/// `tasks --reconcile`/`board` — can never both append an outcome line for
/// it. Mirrors Python's `accounts.append_outcome_if_absent`, the one
/// primitive every first-time-AWAITING-outcome writer shares on that side.
///
/// `pub` (card `20261102-b-943ed3`) so `mv_engine::sweep_nudges::
/// resume_stuck_lanes` can reuse this exact primitive for its own
/// escalation leg rather than a second copy of this format string.
pub fn record_stranded_closure(
    root: &Path,
    task_id: &str,
    status: TaskStatus,
    state: &str,
    pane: Option<&str>,
) -> bool {
    append_outcome_if_absent(root, task_id, status, state, pane)
}

/// Determine, and optionally record, an honest outcome for every AWAITING
/// task in `root`. Mirrors `tasks.close_stranded`: `apply=false` computes
/// every determination and writes nothing (the dry run a caller should
/// offer before ever passing `true`); `apply=true` records through
/// [`record_stranded_closure`]. A failed branch/history lookup or an empty
/// lane whose `git status` gave no answer is returned as [`LANE_UNREADABLE`]
/// and never recorded.
///
/// A failed live listing is a no-op — no task is examined, nothing is
/// recorded, and this returns empty — never a fallback to treating the
/// listing as empty. An empty listing reads as "every pane is confirmed
/// gone", which `is_awaiting` would then take as license to close every
/// AWAITING task; collapsing a *failed probe* into that same empty shape
/// would fail open exactly when Herdr itself cannot be asked. The sole
/// caller today, `close_stranded_and_report`
/// (`crates/mv-cli/src/commands/tasks.rs`), already pre-checks this before
/// calling in here; the guard now lives with the risk, not only with that
/// one caller, so a future second call site cannot reintroduce it by
/// omitting the same check.
pub fn close_stranded(
    root: &Path,
    apply: bool,
    agents: &mut impl AgentPanes,
) -> Vec<StrandedClosure> {
    // `list_checked`, not `list`: only it carries the agent name a
    // same-occupant check needs (`list`'s own `LiveAgent` has no name
    // field at all).
    let Some(live) = agents.list_checked() else {
        return Vec::new();
    };
    let tasks = sweep_tasks(root);
    // Feeds `is_awaiting`'s own gate below, not a same-occupant check by
    // itself: `None` when the pane id is gone from the listing, `Some(name)`
    // (possibly empty) when it is still listed. Card 20261108-b-152b33
    // keeps the reused-pane half (a confirmed *different* name reads as
    // gone); card 20261106-b-2c3d2f Decision 1 keeps a merely unconfirmed
    // (missing/empty) name from reading as gone too.
    let live_name = |pane: &str| {
        live.iter()
            .find(|current| current.pane_id == pane)
            .map(|current| current.name.clone().unwrap_or_default())
    };
    let mut lane_probe_cache = LaneProbeCache::new();

    let mut closures = Vec::new();
    for task in &tasks {
        if is_garbled_status_candidate(task) {
            let token =
                describe_unrecognized_token(task.unrecognized_status.as_deref().unwrap_or(""));
            let evidence = format!(
                "status file holds an unrecognized value ('{token}') — neither empty (a crash \
                 that wrote nothing) nor one of done/blocked/failed; a human needs to read the \
                 pane and record the real outcome"
            );
            let recorded = apply
                && record_stranded_closure(
                    root,
                    &task.task_id,
                    TaskStatus::Blocked,
                    UNRECOGNIZED_STATUS_TOKEN,
                    task.pane.as_deref(),
                );
            closures.push(StrandedClosure {
                task_id: task.task_id.clone(),
                status: TaskStatus::Blocked,
                state: UNRECOGNIZED_STATUS_TOKEN,
                evidence,
                recorded,
            });
            continue;
        }
        if !is_awaiting(task, &live_name) {
            continue;
        }
        let lane = lane_task_id(task);
        let (status, state, evidence) =
            if let Some(path) = awaiting_result_path(root, &task.task_id, lane) {
                (
                    TaskStatus::Failed,
                    ABANDONED_PARTIAL_RESULT,
                    format!(
                        "result.md exists at {} with no status file; the pane is gone and nothing \
                     further is coming",
                        path.strip_prefix(root).unwrap_or(&path).display()
                    ),
                )
            } else if !is_writing_role(&task.role) {
                (
                    TaskStatus::Failed,
                    NO_BRANCH_EXPECTED,
                    format!(
                    "role '{}' never gets a worktree or a branch; its own result.md/status file \
                     would be reconcile's evidence, not git's, and this task has none",
                    task.role
                ),
                )
            } else {
                match branch_disposition(root, lane) {
                    Err(error) => {
                        closures.push(StrandedClosure {
                            task_id: task.task_id.clone(),
                            status: TaskStatus::Blocked,
                            state: LANE_UNREADABLE,
                            evidence: format!(
                                "branch state could not be read: {error}; run --close-stranded \
                                 again once git can read it"
                            ),
                            recorded: false,
                        });
                        continue;
                    }
                    Ok((BranchVerdict::Gone, evidence)) => {
                        (TaskStatus::Blocked, UNKNOWN_NEEDS_HUMAN, evidence)
                    }
                    Ok((BranchVerdict::Empty, evidence)) => {
                        let porcelain = cached_lane_porcelain(root, lane, &mut lane_probe_cache);
                        if let Some(why) = porcelain.as_deref().and_then(lane_status_unknown) {
                            closures.push(StrandedClosure {
                                task_id: task.task_id.clone(),
                                status: TaskStatus::Blocked,
                                state: LANE_UNREADABLE,
                                evidence: format!(
                                    "{why} in the lane, so uncommitted work cannot be ruled \
                                     out; run --close-stranded again once git can read it"
                                ),
                                recorded: false,
                            });
                            continue;
                        }
                        match porcelain {
                            Some(dirty) if !dirty.is_empty() => (
                                TaskStatus::Blocked,
                                STRANDED_UNCOMMITTED_WORK,
                                stranded_uncommitted_evidence(&dirty),
                            ),
                            _ => (TaskStatus::Failed, ABANDONED_EMPTY_LANE, evidence),
                        }
                    }
                    Ok((BranchVerdict::Landed, evidence)) => {
                        (TaskStatus::Done, RECONCILED_BY_MERGE, evidence)
                    }
                    Ok((BranchVerdict::NotLanded, evidence)) => {
                        (TaskStatus::Failed, ABANDONED_UNMERGED, evidence)
                    }
                }
            };

        let recorded = apply
            && record_stranded_closure(root, &task.task_id, status, state, task.pane.as_deref());
        closures.push(StrandedClosure {
            task_id: task.task_id.clone(),
            status,
            state,
            evidence,
            recorded,
        });
    }
    closures
}

// ---------------------------------------------------------------------
// `converge_stale`'s auto-supersede pass (card `20260929-b-fbd213` part B,
// task `20261102-fixer-c628da`, card `20261102-b-0d8b17`): part 2 of
// Python's unattended stale-convergence pair, ported after part 1
// (`expire_awaiting`, below) already landed. The
// nudge/resume/cap machinery stays out of scope — tracked separately as
// `20261102-b-b4ede0`.
// ---------------------------------------------------------------------

/// A stale BLOCKED/AWAITING record's auto-supersede determination, and
/// whether it was actually recorded. Mirrors `tasks.SupersedeResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupersedeResult {
    /// The stale record's own task id.
    pub task_id: String,
    /// The terminal status this auto-supersede determined.
    pub status: TaskStatus,
    /// Which auto-supersede reason this landed on — e.g.
    /// [`SUPERSEDED_REDISPATCHED`] or [`SUPERSEDED_MERGED`].
    pub state: &'static str,
    /// Human-readable reason text accompanying the correction.
    pub reason: String,
    /// Whether this was actually appended to the routing log, as opposed
    /// to only previewed under a dry run.
    pub recorded: bool,
    /// The lock or append failure that prevented recording; absent for a
    /// dry run or an already-present record.
    pub append_error: Option<String>,
}

/// `tasks.SUPERSEDED_REDISPATCHED`: a stale record whose lane a later
/// `--into` dispatch has already reused.
pub const SUPERSEDED_REDISPATCHED: &str = "superseded-redispatched";

/// `tasks.SUPERSEDED_MERGED`: a stale record whose own branch has already
/// landed on main.
pub const SUPERSEDED_MERGED: &str = "superseded-merged";

/// Map each task id to the newest *later* dispatch that reused its lane —
/// `auto_supersede` asks this same lane-reuse question for every
/// candidate, so the answer is built once here from the log's own
/// append-order (`dispatch_ordinal`), rather than rescanning the full
/// task list per candidate. Mirrors `tasks._lane_reuse_index`.
///
/// Walking newest-to-oldest, the *first* task seen for a branch is the
/// newest one — recorded once per branch and never overwritten — so an
/// older occupant is attributed to the newest later occupant, not merely
/// the next one after it.
fn lane_reuse_index(tasks: &[SweepTask]) -> HashMap<String, usize> {
    let mut by_dispatch_order: Vec<usize> = (0..tasks.len()).collect();
    by_dispatch_order.sort_by_key(|&i| tasks[i].dispatch_ordinal);

    let mut newest_by_branch: HashMap<String, usize> = HashMap::new();
    let mut reused_by: HashMap<String, usize> = HashMap::new();
    for &i in by_dispatch_order.iter().rev() {
        let branch = format!("multiverse/{}", lane_task_id(&tasks[i]));
        if let Some(&newer) = newest_by_branch.get(&branch) {
            if tasks[newer].dispatch_ordinal > tasks[i].dispatch_ordinal {
                reused_by.insert(tasks[i].task_id.clone(), newer);
            }
        }
        newest_by_branch.entry(branch).or_insert(i);
    }
    reused_by
}

/// Converge a stale BLOCKED or AWAITING record that a later event has
/// already settled. Mirrors `tasks.auto_supersede`: card `20260929-b-fbd213`
/// part B.
///
/// Only two triggers, both read straight off the log and git, never
/// inferred: (a) a later dispatch reused this task's own lane (`--into`
/// the same worktree/branch — `lane_reuse_index`), or (b) this task's
/// own branch has already landed on main (`branch_disposition`). Either
/// one means whatever this record currently says is moot.
///
/// Every candidate is recorded `done`, tagged [`SUPERSEDED_REDISPATCHED`]
/// or [`SUPERSEDED_MERGED`] — never evidence of failure, only that the
/// outcome is now known and it is not this stale record.
///
/// Restricted to a task whose log already shows a `blocked` outcome
/// (`task.recorded && task.status == Some(TaskStatus::Blocked)`), or one
/// still genuinely AWAITING (`is_awaiting`, the same gate
/// `expire_awaiting`/`close_stranded` use) — never a task still RUNNING/
/// STALLED or one already `done`/`failed`, which is terminal and not this
/// function's to revisit. A read-only role (`is_writing_role` false) is
/// skipped outright: it has no branch for either trigger to read.
///
/// A task dispatched `--into` another task's lane is only ever superseded
/// by trigger (a) above — its *own* lane is the owner's, and the owner's
/// branch landing is the owner's own outcome to record, never this
/// occupant's.
///
/// A RECORDED-BLOCKED candidate is corrected via
/// [`append_supersede_if_absent`] (mandatory evidence, never a rewrite); a
/// still-AWAITING one has no prior outcome to correct, so it is recorded
/// for the first time through the same idempotent append primitive as
/// [`record_stranded_closure`], preserving errors for the sweep report.
/// Failed appends leave the task unchanged and return a determination with
/// `append_error` set, so the next pass can retry it.
///
/// `apply=false` computes every determination and writes nothing — the
/// same dry-run shape [`close_stranded`]/[`expire_awaiting`] already
/// offer. Every candidate this returns with `recorded=true` has also had
/// `task.recorded`/`status`/`outcome_state` updated in place on the
/// caller's own slice, so a caller that goes on to run [`expire_awaiting`]
/// over the same tasks right after sees this one as recorded, not
/// AWAITING, and never double-records it — mirroring `converge_stale`'s
/// own ordering contract.
pub fn auto_supersede(
    root: &Path,
    tasks: &mut [SweepTask],
    apply: bool,
    live_name: &impl Fn(&str) -> Option<String>,
) -> Vec<SupersedeResult> {
    let reuse_index = lane_reuse_index(tasks);
    let mut results = Vec::new();

    for i in 0..tasks.len() {
        let is_candidate = if tasks[i].recorded {
            tasks[i].status == Some(TaskStatus::Blocked)
        } else {
            is_awaiting(&tasks[i], live_name)
        };
        if !is_candidate || !is_writing_role(&tasks[i].role) {
            continue;
        }

        let lane = lane_task_id(&tasks[i]).to_string();
        let (state, reason) = if let Some(&newer) = reuse_index.get(&tasks[i].task_id) {
            let reused_task_id = tasks[newer].task_id.clone();
            let reused_dispatched_at = tasks[newer]
                .dispatched_at
                .map(mv_core::time::format_seconds_utc)
                .unwrap_or_default();
            (
                SUPERSEDED_REDISPATCHED,
                format!(
                    "lane reused by task {reused_task_id:?}'s dispatch at \
                     {reused_dispatched_at} (--into the same worktree/branch)"
                ),
            )
        } else {
            // A `--into` occupant's lane is its owner's, not its own — only
            // the lane's actual owner can be superseded by its own branch
            // landing.
            if lane != tasks[i].task_id {
                continue;
            }
            match branch_disposition(root, &lane) {
                Ok((BranchVerdict::Landed, evidence)) => (SUPERSEDED_MERGED, evidence),
                _ => continue,
            }
        };

        let status = TaskStatus::Done;
        let mut recorded = false;
        let mut append_error = None;
        if tasks[i].recorded {
            if apply {
                let Some(supersedes) = tasks[i].outcome_ordinal else {
                    // No targetable outcome line (a pre-`revisions=` or
                    // otherwise damaged record) — left exactly as it was;
                    // not a reason to abort every other task's
                    // convergence in the same pass.
                    continue;
                };
                match append_supersede_if_absent(
                    root,
                    &tasks[i].task_id,
                    supersedes,
                    status.as_str(),
                    state,
                    &reason,
                    tasks[i].revisions,
                    None,
                ) {
                    Ok(appended) => recorded = appended,
                    Err(error) => append_error = Some(error.to_string()),
                }
            }
        } else if apply {
            match try_append_outcome_if_absent(
                root,
                &tasks[i].task_id,
                status,
                state,
                tasks[i].pane.as_deref(),
            ) {
                Ok(appended) => recorded = appended,
                Err(error) => append_error = Some(error.to_string()),
            }
        }

        if recorded {
            tasks[i].recorded = true;
            tasks[i].status = Some(status);
            tasks[i].outcome_state = Some(state.to_string());
        }
        results.push(SupersedeResult {
            task_id: tasks[i].task_id.clone(),
            status,
            state,
            reason,
            recorded,
            append_error,
        });
    }
    results
}

// ---------------------------------------------------------------------
// `converge_stale`'s lease-expiry pass (finding 4, critic-sweep-board.md,
// task `20261102-fixer-40e851`): part 1 of Python's unattended
// stale-convergence pair.
// ---------------------------------------------------------------------

/// One AWAITING task's lease-expiry determination, and whether it was
/// actually recorded — the unattended twin of [`StrandedClosure`]. See
/// [`expire_awaiting`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseExpiry {
    /// The AWAITING task's own id.
    pub task_id: String,
    /// Free-text reason this lease was treated as expired, for display.
    pub state: String,
    /// Whether this was actually recorded `failed` in the routing log, as
    /// opposed to only previewed under a dry run.
    pub recorded: bool,
    /// The lock or append failure that prevented recording; absent for a
    /// dry run or an already-present record.
    pub append_error: Option<String>,
}

/// `(tip short sha, has_commits_beyond_head)` for `lane_task_id`'s own
/// branch — mirrors `tasks._branch_evidence`: the narrower two-way
/// question [`expire_awaiting`] needs (are there commits `HEAD` does not
/// have), not `branch_disposition`'s own four-way merged/unmerged/empty/
/// gone verdict for a human. An empty tip means the branch does not
/// exist at all (a read-only role, or a writer whose lane was never
/// created).
fn branch_evidence(root: &Path, lane_task_id: &str) -> (String, bool) {
    let branch = format!("multiverse/{lane_task_id}");
    let branch_ref = format!("refs/heads/{branch}");
    let Some(tip) = git_stdout(
        root,
        &["rev-parse", "--short", "--verify", "--quiet", &branch_ref],
    )
    .map(|text| text.trim().to_string())
    .filter(|text| !text.is_empty()) else {
        return (String::new(), false);
    };
    let has_unmerged = git_stdout(root, &["rev-list", "--count", &format!("HEAD..{branch}")])
        .and_then(|text| text.trim().parse::<u64>().ok())
        .is_some_and(|count| count > 0);
    (tip, has_unmerged)
}

/// Even an unparseable or partial status is unknown, not abandonment —
/// Python's `tasks._has_current_status_file`. Checks the lane worktree
/// first, then the project `.multiverse/tasks/` tree (the same lane-first
/// order `read_writer_status`/`resolve` already use), and is satisfied by
/// bare existence once the file postdates this run's own
/// `started_at`/`dispatched_at`, or sits in the task directory this run's
/// launch id names — content never has to parse as one of
/// the three terminal tokens, unlike every other status reader here,
/// because this gate only ever asks "did something just get written,"
/// never "what does it say" (critic-codex-areas.md H2: a lane that
/// finished in its own worktree, or wrote a status mid-truncate, must
/// never be superseded by a lease-expiry pass that only looked at main).
fn has_current_status_file(root: &Path, task: &SweepTask) -> bool {
    let since = task
        .started_at
        .or(task.dispatched_at)
        .and_then(offset_to_system_time);
    let lane = safe_lane_root(root, lane_task_id(task));
    for parent in [lane.as_deref(), Some(root)].into_iter().flatten() {
        let Some(path) = status_path_under(parent, &task.task_id) else {
            continue;
        };
        match std::fs::metadata(&path).and_then(|meta| meta.modified()) {
            Ok(modified) => {
                let stale = since.is_some_and(|since| predates_run(modified, since))
                    && !in_run_task_dir(&path, task.launch_id.as_deref());
                if !stale {
                    return true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        }
    }
    false
}

/// Record a genuinely stranded AWAITING task `failed`, once it has stayed
/// that way past its lease — mirrors `tasks.expire_awaiting`.
/// `lease_minutes` is the fleet-wide default
/// (`Config.awaiting_lease_minutes`); `lease_overrides` is `{account name:
/// minutes}` (`Account.awaiting_lease_minutes_override`), consulted per
/// task before falling back to the fleet default. A task with no readable
/// `started_at`/`dispatched_at` timestamp, or one not yet past its lease,
/// is left alone — there is nothing conditional about that half of the
/// gate. `apply=false` computes every determination and writes nothing,
/// the same dry-run shape [`close_stranded`] already offers.
///
/// `sleep_minutes` (critic-codex-areas.md H1) is this sweep pass's own
/// host-sleep total — the caller's own tally from
/// `mv_engine::hostsleep::report`, the same one it already prints —
/// subtracted from the raw wall-clock gap before it is ever compared
/// against the lease, floored at zero: a host that slept through most of
/// the gap between `last_seen` and `now` must never, by itself, turn
/// healthy unfinished work into a durable `failed` record. A caller with
/// no sleep total of its own to offer (reconcile's own stale-convergence
/// pass) passes `0`, unchanged from before this parameter existed.
///
/// A task whose `result.md` already exists is still recorded once its
/// lease has passed too (card `20260929-b-fbd213`/`20261013-b-623eb5`,
/// quoted in full on the Python side): recording `failed` over real
/// findings would otherwise leave the task AWAITING forever, since
/// nothing else ever revisits it. The reason names the file instead of
/// the generic lease sentence, and the file itself is left exactly where
/// it was found — this never touches the branch, worktree, or result file.
///
/// `live_name` is the same pane-liveness probe a caller already took for
/// its own reconcile/reclaim pass — this never takes a probe of its own,
/// so a caller folding this into one sweep never pays for (or risks
/// disagreeing across) a second listing. It answers with the live name at
/// a pane id, or `None` when the pane id is gone (see `is_awaiting`): a
/// reused pane id now hosting a different, non-empty name reads as gone,
/// but a listed pane id whose name could not be read back does not.
#[allow(clippy::too_many_arguments)]
pub fn expire_awaiting(
    root: &Path,
    tasks: &[SweepTask],
    lease_minutes: u32,
    lease_overrides: &HashMap<String, u32>,
    now: OffsetDateTime,
    sleep_minutes: i64,
    apply: bool,
    live_name: &impl Fn(&str) -> Option<String>,
) -> Vec<LeaseExpiry> {
    let mut expiries = Vec::new();
    for task in tasks {
        if !is_awaiting(task, live_name) {
            continue;
        }
        let effective_lease = task
            .account
            .as_deref()
            .and_then(|account| lease_overrides.get(account))
            .copied()
            .unwrap_or(lease_minutes);
        let Some(last_seen) = task.started_at.or(task.dispatched_at) else {
            continue;
        };
        let elapsed = now - last_seen;
        let effective_elapsed =
            (elapsed - time::Duration::minutes(sleep_minutes)).max(time::Duration::ZERO);
        if effective_elapsed < time::Duration::minutes(i64::from(effective_lease)) {
            continue;
        }

        let lane = lane_task_id(task);
        let state = if let Some(path) = awaiting_result_path(root, &task.task_id, lane) {
            format!(
                "abandoned: pane gone, partial result kept at {}",
                path.strip_prefix(root).unwrap_or(&path).display()
            )
        } else {
            let (tip, has_unmerged) = branch_evidence(root, lane);
            if has_unmerged {
                format!("has unmerged commits {tip}")
            } else {
                format!(
                    "abandoned: pane gone, no status file, lease expired after {effective_lease}m"
                )
            }
        };

        // The AWAITING classification and branch/result evidence can
        // predate a status write; a status file in the lane worktree or
        // the project tree is a reason to defer, never evidence of
        // failure, even when it does not parse as one of the three
        // terminal tokens (critic-codex-areas.md H2). Re-checked here,
        // together with the append itself, under the project lock when
        // `apply`: the same reentrant `flock` `try_append_outcome_if_absent`
        // re-enters rather than blocks on, so a status landing between this check
        // and that append can never race it (critic-codex-areas.md M1).
        let lock = apply.then(|| with_lock_retry(|| ProjectLog::new(root).lock()));
        if has_current_status_file(root, task) {
            continue;
        }

        let result = match lock {
            Some(Ok(_lock)) => try_append_outcome_if_absent(
                root,
                &task.task_id,
                TaskStatus::Failed,
                &state,
                task.pane.as_deref(),
            ),
            Some(Err(error)) => Err(error),
            None => Ok(false),
        };
        let (recorded, append_error) = match result {
            Ok(recorded) => (recorded, None),
            Err(error) => (false, Some(error.to_string())),
        };
        expiries.push(LeaseExpiry {
            task_id: task.task_id.clone(),
            state,
            recorded,
            append_error,
        });
    }
    expiries
}

/// Render a non-negative elapsed duration the way an operator would say
/// it — Python's `tasks.format_elapsed` (`tasks.py:335-350`): seconds
/// under a minute, minutes under an hour, hours from there, each bucket
/// floored rather than rounded. Used by `sweep.rs`'s reviewer-over-timeout
/// line (critic-sweep-board.md finding 4) to match the Python board's own
/// phrasing.
pub fn format_elapsed(elapsed: time::Duration) -> String {
    let seconds = elapsed.whole_seconds().max(0);
    if seconds < 60 {
        return format!("{seconds} sec");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let hours = minutes / 60;
    format!("{hours} hr")
}

/// One `--reclaimable` candidate: a RECORDED task with a still-open pane,
/// either genuinely reclaimable (its pane is still live) or merely stale
/// bookkeeping (the pane is already gone by some other route).
#[derive(Debug, Clone)]
pub struct ReclaimCandidate {
    /// The recorded task's own id.
    pub task_id: String,
    /// The role this task was dispatched to.
    pub role: String,
    /// The still-open pane this candidate's reclaim would close.
    pub pane: String,
    /// Dispatched agent name (`agent=`), for `--reclaimable --yes`'s
    /// same-occupant confirmation.
    pub agent: Option<String>,
}

/// One pass-local verdict per lane, shared by every recorded occupant.
/// Status is read once per distinct lane rather than once per historical
/// dispatch, matching `runner.reclaimable_panes`'s batched status cache.
fn reclaim_lane_checks(
    root: &Path,
    tasks: &[SweepTask],
    is_live: &impl Fn(&str) -> bool,
    cache: &mut LaneProbeCache,
) -> HashMap<String, Option<bool>> {
    let mut checks = HashMap::new();
    for task in tasks
        .iter()
        .filter(|task| task.recorded && task.pane.is_some())
    {
        if !is_writing_role(&task.role) {
            continue;
        }
        let lane = lane_task_id(task).to_string();
        if checks.contains_key(&lane) {
            continue;
        }
        let verdict = lane_clean_for_reclaim(root, task, tasks, is_live, cache);
        checks.insert(lane, verdict);
    }
    checks
}

/// A clean Git checkout can still contain a live `--into` occupant under
/// gitignored `.multiverse/tasks`. Protect that occupant using the same
/// task and pane snapshots as the caller, including a brief materialized
/// before its dispatch was logged. Unknown filesystem state never grants
/// permission to reclaim a pane.
fn lane_clean_for_reclaim(
    root: &Path,
    task: &SweepTask,
    tasks: &[SweepTask],
    is_live: &impl Fn(&str) -> bool,
    cache: &mut LaneProbeCache,
) -> Option<bool> {
    let lane = lane_task_id(task);
    let lane_root =
        crate::worktrees::guarded_path(root, &Path::new(".multiverse/worktrees").join(lane), true)
            .ok()?;
    if !lane_root.try_exists().ok()? {
        return Some(true);
    }
    if !lane_root.is_dir() || !cached_lane_porcelain(root, lane, cache)?.is_empty() {
        return Some(false);
    }
    let mut occupants = BTreeSet::from([lane.to_string()]);
    occupants.extend(
        tasks
            .iter()
            .filter(|task| lane_task_id(task) == lane)
            .map(|task| task.task_id.clone()),
    );
    let local_tasks =
        crate::worktrees::guarded_path(&lane_root, Path::new(".multiverse/tasks"), true).ok()?;
    if local_tasks.try_exists().ok()? {
        for entry in std::fs::read_dir(local_tasks).ok()? {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                occupants.insert(entry.file_name().into_string().ok()?);
            }
        }
    }
    for occupant in occupants {
        let project_paths = crate::paths::TaskPaths::for_task(root, &occupant).ok()?;
        let local_paths = crate::paths::TaskPaths::for_task(&lane_root, &occupant).ok()?;
        if read_status(&project_paths.status())
            .or_else(|| read_status(&local_paths.status()))
            .is_some()
        {
            continue;
        }
        if let Some(occupant_task) = tasks.iter().find(|task| task.task_id == occupant) {
            if occupant_task.pane.as_deref().is_some_and(is_live) {
                return Some(false);
            }
        } else if local_paths.brief().try_exists().ok()? {
            return Some(false);
        }
    }
    Some(true)
}

/// Non-writers need no lane check, but an unrecognized historical role
/// cannot be assumed to have had no worktree.
fn reclaim_lane_is_safe(task: &SweepTask, checks: &HashMap<String, Option<bool>>) -> bool {
    if mv_config::roles::Role::from_any_config_key(&task.role).is_err() {
        return false;
    }
    !is_writing_role(&task.role) || checks.get(lane_task_id(task)) == Some(&Some(true))
}

/// Lanes whose task output has no identical rescued copy in the project.
/// Used by `stop` before destroying pane evidence, even with `--force`.
/// Lane discovery uses the worktree module; artifact comparison mirrors
/// `worktrees.unrescued_artifacts` without performing rescue writes.
/// Kept here with task-output safety so this bounded port does not change
/// the worktree lifecycle module's API.
///
/// Compare-path failures (a missing, non-regular, or otherwise unreadable
/// artifact on either side) hold that lane and continue. `Err` remains
/// for path-guard refusals, worktree listing failures, directory-walk
/// I/O from `collect_lane_artifacts`, and a `git` stopped at `timeout`,
/// which names its lane. `timeout` bounds each `git` call that reads a
/// lane's tree: a caller that holds `dispatch.lock` passes
/// [`crate::worktrees::quick_git_timeout`], any other
/// [`proc::LONG_GIT_TIMEOUT`].
pub fn lanes_holding_unrescued_output(
    root: &Path,
    timeout: Duration,
) -> Result<Vec<String>, crate::worktrees::WorktreeError> {
    use crate::worktrees::{guarded_path, Worktrees};
    let lanes_root = guarded_path(root, Path::new(".multiverse/worktrees"), true)?;
    if !lanes_root.try_exists()? {
        return Ok(Vec::new());
    }
    let mut held = Vec::new();
    for lane in Worktrees::new(root)?.lanes()? {
        let state = guarded_path(&lane.path, Path::new(".multiverse"), true)?;
        if !state.try_exists()? {
            continue;
        }
        let mut artifacts = Vec::new();
        // A leftover symlink (or other non-regular) is unverifiable: hold
        // this lane and keep scanning the rest, rather than failing the
        // project on one lane's unknown entry.
        if !collect_lane_artifacts(&lane.path, Path::new(".multiverse"), &mut artifacts)? {
            held.push(lane.task.clone());
            continue;
        }
        // The roster is intentionally committed. If present, read the
        // lane's tracked/modified sets once, never once per artifact.
        let mut clean = HashSet::new();
        if artifacts
            .iter()
            .any(|path| path == Path::new(".multiverse/roster.toml"))
        {
            if let (Some(tracked), Some(modified)) = (
                lane_git_stdout(&lane, &["ls-files", "-z", "--", ".multiverse"], timeout)?,
                lane_git_stdout(
                    &lane,
                    &[
                        "diff",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        "HEAD",
                        "--",
                        ".multiverse",
                    ],
                    timeout,
                )?,
            ) {
                let modified: HashSet<&str> = modified.split('\0').collect();
                clean.extend(
                    tracked
                        .split('\0')
                        .filter(|path| !path.is_empty() && !modified.contains(path))
                        .map(PathBuf::from),
                );
            }
        }
        for artifact in artifacts {
            if clean.contains(&artifact) {
                continue;
            }
            // Unknown on either side is unverifiable: hold this lane and
            // keep scanning, rather than failing the project on one
            // artifact's compare error.
            let source = match lane_artifact_bytes(&lane.path, &artifact) {
                Ok(bytes) => bytes,
                Err(_) => {
                    held.push(lane.task.clone());
                    break;
                }
            };
            match lane_artifact_bytes(root, &artifact) {
                Ok(destination) if source == destination => {}
                _ => {
                    held.push(lane.task.clone());
                    break;
                }
            }
        }
    }
    Ok(held)
}

/// [`git_stdout`] in `lane` within `timeout`, except that running out of time
/// is an error naming the lane, never "git could not say".
fn lane_git_stdout(
    lane: &crate::worktrees::Lane,
    args: &[&str],
    timeout: Duration,
) -> Result<Option<String>, crate::worktrees::WorktreeError> {
    use crate::worktrees::WorktreeError;
    if !has_git(&lane.path) {
        return Ok(None);
    }
    match crate::worktrees::git_output_with("git", &lane.path, args, None, timeout) {
        Ok(output) if output.status.success() => {
            Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
        }
        Err(WorktreeError::Git {
            args,
            message,
            timed_out: true,
        }) => Err(WorktreeError::Git {
            args,
            message: format!("lane {}: {message}", lane.task),
            timed_out: true,
        }),
        Ok(_) | Err(_) => Ok(None),
    }
}

/// Walk `relative` under `root`, appending regular files. `Ok(false)`
/// means a non-regular entry remains outside a skipped cache — the
/// caller treats that lane as holding unrescued output instead of
/// aborting the project-wide scan.
fn collect_lane_artifacts(
    root: &Path,
    relative: &Path,
    artifacts: &mut Vec<PathBuf>,
) -> std::io::Result<bool> {
    let directory =
        crate::worktrees::guarded_path(root, relative, false).map_err(std::io::Error::other)?;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_str(), Some(".gitignore" | "worktrees" | "input")) {
            continue;
        }
        let kind = entry.file_type()?;
        // Skip regenerable caches at any depth under `.multiverse/`, not
        // only under `tasks/<id>/` — a top-level `venv` is still cache.
        if crate::worktrees::is_regenerable_cache(&name, kind.is_dir()) {
            continue;
        }
        let path = relative.join(name);
        if kind.is_dir() {
            if !collect_lane_artifacts(root, &path, artifacts)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            artifacts.push(path);
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

fn lane_artifact_bytes(root: &Path, relative: &Path) -> std::io::Result<Vec<u8>> {
    let mut reader = mv_core::secure_open::open_regular(root, relative, "lane artifact")?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes)?;
    Ok(bytes)
}

/// Every task id `root`'s routing log already has an `event=stale-pane`
/// record for — mirrors `accounts.stale_pane_marked_tasks`.
fn stale_pane_marked_tasks(root: &Path) -> HashSet<String> {
    let mut marked = HashSet::new();
    let log_path = ProjectLog::new(root).path().to_path_buf();
    let Ok(recs) = index_records(&log_path, Selector::Tasks) else {
        return marked;
    };
    for rec in &recs {
        let Ok(parsed) = rec.parse() else { continue };
        if parsed.event() != "stale-pane" {
            continue;
        }
        if let Some(task) = parsed.fields.get("task") {
            marked.insert(task.clone());
        }
    }
    marked
}

/// Appends `task`'s stale-pane record, unless one is already there —
/// mirrors `accounts.append_stale_pane_if_absent`. Returns whether it
/// appended.
pub fn append_stale_pane_if_absent(root: &Path, task: &str, pane: &str) -> bool {
    if stale_pane_marked_tasks(root).contains(task) {
        return false;
    }
    let when = mv_core::time::now_stamp();
    let line = format!("{when}\tevent=stale-pane\ttask={task}\tpane={pane}");
    match with_lock_retry(|| ProjectLog::new(root).append(&line)) {
        Ok(_) => true,
        Err(error) => {
            eprintln!("warning: {error}; did not record stale-pane for {task}");
            false
        }
    }
}

/// Which of `root`'s RECORDED tasks hold a pane nobody needs anymore
/// (`reclaimable`), and which merely look like they do (`stale` —
/// terminal, recorded, clean lane, but the pane it names is already gone
/// from `agents.list_checked()` by some other route, or now answers to a
/// different agent). Mirrors `runner.reclaimable_panes`'s four conditions,
/// with one status read per lane and a live-unsettled-occupant guard for
/// adopted lanes.
///
/// A failed live listing is a no-op — no task is examined, nothing is
/// reclaimable, and nothing is marked stale — never a fallback to treating
/// the listing as empty. An empty listing reads as "every pane is
/// confirmed gone", which `occupant_matches` would then take as license to
/// call every live-paned task `stale`; collapsing a *failed probe* into
/// that same empty shape would fail open exactly when Herdr itself cannot
/// be asked. Both callers today, `reclaimable_and_report`
/// (`crates/mv-cli/src/commands/tasks.rs`) and `reclaim_stale_panes`
/// (`crates/mv-cli/src/commands/dispatch.rs`), already guard around this
/// before or after calling in here; the guard now lives with the risk
/// too, not only with those call sites.
pub fn reclaimable_panes(
    root: &Path,
    agents: &mut impl AgentPanes,
) -> (Vec<ReclaimCandidate>, Vec<ReclaimCandidate>) {
    let Some(live) = agents.list_checked() else {
        return (Vec::new(), Vec::new());
    };
    let tasks = sweep_tasks(root);
    let is_live = |pane: &str| live.iter().any(|agent| agent.pane_id == pane);
    // A pane id is reusable — after a Herdr restart, a finished task's old
    // pane id can belong to an unrelated live agent. Matching by pane id
    // alone (the bug behind card 20261108-b-37df85) would hand that
    // agent's live pane to this task's reclaim; a pane only counts as this
    // task's own occupant when the live listing's agent name at that pane
    // id still matches what this task was dispatched under. A differing
    // name, or no name at all, is treated exactly like the pane being
    // gone — the same fallthrough to `stale` bookkeeping below.
    let occupant_matches = |pane: &str, agent: Option<&str>| {
        live.iter()
            .find(|current| current.pane_id == pane)
            .is_some_and(|current| current.name.as_deref().unwrap_or("") == agent.unwrap_or(""))
    };
    let already_marked = stale_pane_marked_tasks(root);
    let mut lane_probe_cache = LaneProbeCache::new();
    let lane_checks = reclaim_lane_checks(root, &tasks, &is_live, &mut lane_probe_cache);

    let mut reclaimable = Vec::new();
    let mut stale = Vec::new();
    for task in &tasks {
        if !task.recorded {
            continue;
        }
        let Some(pane) = task.pane.clone() else {
            continue;
        };
        if !reclaim_lane_is_safe(task, &lane_checks) {
            continue;
        }
        let candidate = ReclaimCandidate {
            task_id: task.task_id.clone(),
            role: task.role.clone(),
            pane: pane.clone(),
            agent: task.agent.clone(),
        };
        if !occupant_matches(&pane, task.agent.as_deref()) {
            if !already_marked.contains(&task.task_id) {
                stale.push(candidate);
            }
            continue;
        }
        // Card 20261106-b-9d70c7: same pane id + same dispatched agent
        // name, even both still live, is not durable identity across a
        // Herdr restart that reissues this exact deterministic name into
        // a recycled pane (`unfinished_agent_names` reserves a name only
        // until its agent has started; after that uniqueness at mint time
        // is only the live `agent list`).
        // The pane's own label (always ending in the dispatching task's
        // id, `runner::pane_rename`) and, for a task with its own
        // worktree, the live cwd (`agent get`) are both dispatch-unique
        // in a way the bare name match above is not — require both
        // before trusting this occupant as the task's own, exactly like
        // `supersede_collision_predecessor`'s close-time gate. A task
        // with no recorded `agent=` at all (a pre-naming-era dispatch
        // line) has no name to reissue in the first place, so there is
        // nothing for this gate to add over the existing nameless match —
        // skip it rather than spend an extra Herdr round trip proving a
        // race that cannot exist for this occupant.
        let (label_ok, cwd_ok) = if task.agent.is_none() {
            (true, true)
        } else {
            let label_ok = label_names_task(agents.pane_label(&pane).as_deref(), &task.task_id);
            let lane_root = root.join(".multiverse/worktrees").join(lane_task_id(task));
            let cwd_ok = !lane_root.is_dir()
                || agents
                    .confirm_live(&pane, task.agent.as_deref().unwrap_or(""))
                    .is_some_and(|confirmed| {
                        cwd_confirms_lane(confirmed.cwd.as_deref(), &lane_root)
                    });
            (label_ok, cwd_ok)
        };
        if label_ok && cwd_ok {
            reclaimable.push(candidate);
        } else if !already_marked.contains(&task.task_id) {
            stale.push(candidate);
        }
    }
    (reclaimable, stale)
}

/// A lane recorded [`FAILED_TO_START`] whose pane is still open.
#[derive(Debug, Clone)]
pub struct FailedStartPane {
    /// The task, its role, pane and agent name.
    pub candidate: ReclaimCandidate,
    /// Whether Herdr lists an agent in the pane.
    pub occupied: bool,
    /// Why the pane must not be closed, or `None` when it can be.
    pub keep: Option<&'static str>,
}

/// Every lane recorded [`FAILED_TO_START`] whose own pane is still open:
/// Herdr's pane listing has it, and its label names the task. A dispatch
/// closes such a pane itself; this finds the ones it left open, and those
/// from before it did. [`reclaimable_panes`] cannot: it takes a pane with no
/// agent in it for a pane that is gone.
///
/// `None` means Herdr could not list its panes or agents. A project with no
/// such lane never asks.
pub fn failed_start_panes(
    root: &Path,
    agents: &mut impl AgentPanes,
) -> Option<Vec<FailedStartPane>> {
    let mut tasks = sweep_tasks(root);
    tasks.retain(|task| {
        task.recorded
            && task.outcome_state.as_deref() == Some(FAILED_TO_START)
            && task.pane.as_deref().is_some_and(|pane| !pane.is_empty())
    });
    if tasks.is_empty() {
        return Some(Vec::new());
    }
    let open = agents.open_panes()?;
    let live = agents.list_checked()?;
    let mut cache = LaneProbeCache::new();
    let mut found = Vec::new();
    for task in &tasks {
        let Some(pane) = task.pane.clone() else {
            continue;
        };
        if !open.iter().any(|current| {
            current.pane_id == pane && label_names_task(current.label.as_deref(), &task.task_id)
        }) {
            continue;
        }
        let occupant = live.iter().find(|current| current.pane_id == pane);
        let keep = failed_start_pane_in_use(
            &live,
            &pane,
            task.agent.as_deref().unwrap_or(""),
            own_status_path(root, task).as_deref(),
        )
        .or_else(|| {
            let occupant = occupant?;
            if !occupant.status.is_some_and(AgentState::is_ready_for_input) {
                return Some("its agent is not idle or done");
            }
            let lane = lane_task_id(task);
            let clean = !root.join(".multiverse/worktrees").join(lane).is_dir()
                || cached_lane_porcelain(root, lane, &mut cache)
                    .is_some_and(|text| without_lane_state(&text).is_empty());
            (!clean).then_some("its lane may hold uncommitted work")
        });
        found.push(FailedStartPane {
            candidate: ReclaimCandidate {
                task_id: task.task_id.clone(),
                role: task.role.clone(),
                pane,
                agent: task.agent.clone(),
            },
            occupied: occupant.is_some(),
            keep,
        });
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// Removed on drop, including on panic (card `20261115-b-3e0fde`: the
    /// plain `PathBuf` this replaced only cleaned up on each test's own
    /// trailing `remove_dir_all` call, so an earlier assertion failure left
    /// it behind in `TMPDIR`). `Deref`s to `Path` so every existing call
    /// site keeps reading `&dir`/`dir.join(...)` unchanged.
    struct TempDir(PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDir {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mv-state-tasks-test-{tag}-{nanos}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn write_status(path: &Path, contents: &str) {
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
    }

    #[test]
    fn task_status_values_match_the_spec() {
        let values: std::collections::BTreeSet<&str> =
            TaskStatus::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            values,
            std::collections::BTreeSet::from(["done", "blocked", "failed"])
        );
    }

    #[test]
    fn absence_reads_as_still_running() {
        let dir = temp_dir("absent");
        assert_eq!(read_status(&dir.join("status")), None);
    }

    #[test]
    fn main_checkout_task_reads_canonical_done_without_a_lane() {
        // Revert mutation: remove task_read_path's canonical-entry early return.
        let root = temp_dir("main-checkout-canonical-status");
        let task = "20250101-builder-a00001";
        let task_dir = root.join(".multiverse/tasks").join(task);
        let canonical = task_dir.join("status");
        let nested = task_dir.join(".multiverse/tasks").join(task).join("status");
        write(&canonical, "done");
        write(&nested, "failed");
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\taccount=seat\tagent=project-buil-ts\n"
            ),
        );

        assert!(!root.join(".multiverse/worktrees").exists());
        assert_eq!(task_read_path(&canonical), canonical);
        assert_eq!(read_status(&canonical), Some(TaskStatus::Done));
        assert_eq!(
            read_status_verbose(&canonical),
            StatusRead::Terminal(TaskStatus::Done)
        );
        assert_eq!(
            read_status_since(&canonical, UNIX_EPOCH),
            Some(TaskStatus::Done)
        );
        assert_eq!(
            read_writer_status_verbose(
                &root,
                TaskRef {
                    task_id: task,
                    lane_task_id: task,
                    launch_id: None,
                },
                Some(OffsetDateTime::UNIX_EPOCH),
            ),
            StatusRead::Terminal(TaskStatus::Done)
        );
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].file_status, Some(TaskStatus::Done));
        assert!(!tasks[0].recorded);
        assert_eq!(std::fs::read_to_string(&canonical).unwrap(), "done");
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "failed");
        assert!(!root.join(".multiverse/worktrees").exists());
    }

    #[test]
    fn nested_status_is_read_by_plain_verbose_and_since_readers() {
        // Revert mutation: return only the canonical path from task_read_path.
        let root = temp_dir("nested-status");
        let canonical = root.join(".multiverse/tasks/task/status");
        let nested = root.join(".multiverse/tasks/task/.multiverse/tasks/task/status");
        write(&nested, "blocked\n");
        let before = SystemTime::now() - std::time::Duration::from_secs(10);
        let after = SystemTime::now() + std::time::Duration::from_secs(10);
        assert_eq!(read_status(&canonical), Some(TaskStatus::Blocked));
        assert_eq!(
            read_status_verbose(&canonical),
            StatusRead::Terminal(TaskStatus::Blocked)
        );
        assert_eq!(
            read_status_since(&canonical, before),
            Some(TaskStatus::Blocked)
        );
        assert_eq!(read_status_since(&canonical, after), None);
        assert_eq!(
            read_status_verbose_maybe_since(&canonical, Some(before)),
            StatusRead::Terminal(TaskStatus::Blocked)
        );
        assert_eq!(
            read_status_verbose_maybe_since(&canonical, Some(after)),
            StatusRead::Absent
        );
        assert!(!canonical.exists());
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "blocked\n");
    }

    #[test]
    fn canonical_status_wins_even_when_invalid_stale_or_unreadable() {
        // Revert mutation: remove task_read_path's canonical-entry early return.
        let root = temp_dir("nested-status-precedence");
        let canonical = root.join(".multiverse/tasks/task/status");
        let nested = root.join(".multiverse/tasks/task/.multiverse/tasks/task/status");
        write(&nested, "done\n");
        write(&canonical, "failed\n");
        assert_eq!(read_status(&canonical), Some(TaskStatus::Failed));
        assert_eq!(
            read_status_verbose(&canonical),
            StatusRead::Terminal(TaskStatus::Failed)
        );
        let since = SystemTime::now() - std::time::Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&canonical)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(since - std::time::Duration::from_secs(10)),
            )
            .unwrap();
        assert_eq!(read_status_since(&canonical, since), None);
        assert_eq!(
            read_status_verbose_maybe_since(&canonical, Some(since)),
            StatusRead::Absent
        );
        write(&canonical, "donedone\n");
        assert_eq!(read_status(&canonical), None);
        assert_eq!(
            read_status_verbose(&canonical),
            StatusRead::Unrecognized("donedone".into())
        );
        std::fs::remove_file(&canonical).unwrap();
        std::fs::create_dir(&canonical).unwrap();
        assert_eq!(read_status(&canonical), None);
        assert_eq!(read_status_verbose(&canonical), StatusRead::Absent);
    }

    #[test]
    fn nested_result_is_used_only_when_the_canonical_file_is_missing() {
        // Revert mutation: read only the canonical result in has_usable_result.
        let root = temp_dir("nested-result");
        let lane = root.join(".multiverse/worktrees/owner");
        let canonical = lane.join(".multiverse/tasks/task/result.md");
        let nested = lane.join(".multiverse/tasks/task/.multiverse/tasks/task/result.md");
        write(&nested, "nested findings\n");
        assert!(has_usable_result(&lane, "task"));
        assert_eq!(
            awaiting_result_path(&root, "task", "owner"),
            Some(nested.clone())
        );
        assert!(!canonical.exists());
        write(&canonical, "");
        assert!(!has_usable_result(&lane, "task"));
        assert_eq!(
            awaiting_result_path(&root, "task", "owner"),
            Some(canonical.clone())
        );
        write(&canonical, "canonical findings\n");
        assert!(has_usable_result(&lane, "task"));
        assert_eq!(
            std::fs::read_to_string(&nested).unwrap(),
            "nested findings\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nested_result_symlinks_are_ignored_in_lane_and_main_checkout() {
        // Revert mutation: replace the nested symlink_metadata regular-file check with is_file.
        let root = temp_dir("nested-result-symlinks");
        let outside = temp_dir("foreign-result");
        let target = outside.join("result.md");
        write(&target, "unrelated findings\n");
        let lane = root.join(".multiverse/worktrees/owner");
        for parent in [lane.as_path(), root.as_ref()] {
            let canonical = parent.join(".multiverse/tasks/task/result.md");
            let nested = parent.join(".multiverse/tasks/task/.multiverse/tasks/task/result.md");
            std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &nested).unwrap();
            assert!(!canonical.exists());
            assert!(!has_usable_result(parent, "task"));
            assert_eq!(awaiting_result_path(&root, "task", "owner"), None);
        }
    }

    #[test]
    fn reads_each_terminal_status_whitespace_and_case_insensitively() {
        let dir = temp_dir("terminal");
        let path = dir.join("status");

        write_status(&path, "Done\n");
        assert_eq!(read_status(&path), Some(TaskStatus::Done));

        write_status(&path, "blocked");
        assert_eq!(read_status(&path), Some(TaskStatus::Blocked));

        write_status(&path, "  FAILED  \n");
        assert_eq!(read_status(&path), Some(TaskStatus::Failed));
    }

    #[test]
    fn anything_outside_the_three_tokens_reads_as_absent() {
        let dir = temp_dir("outside");
        let path = dir.join("status");

        write_status(&path, "complete");
        assert_eq!(read_status(&path), None);

        write_status(&path, "");
        assert_eq!(read_status(&path), None);
    }

    #[test]
    fn status_path_under_rejects_a_traversal_shaped_task_id_with_nothing_written() {
        let dir = temp_dir("status-path-traversal");
        assert_eq!(status_path_under(&dir, "../x"), None);
        assert!(!dir.join("x").join("status").exists());
        assert!(status_path_under(&dir, "20261101-fixer-aaaaaa").is_some());
    }

    #[test]
    fn a_status_file_older_than_the_run_s_start_reads_as_absent_not_terminal() {
        let dir = temp_dir("since-stale");
        let path = dir.join("status");
        write_status(&path, "done\n");

        let run_started_at = SystemTime::now() + std::time::Duration::from_secs(10);
        assert_eq!(
            read_status_since(&path, run_started_at),
            None,
            "a same-id redispatch must not inherit the previous run's done"
        );

        let run_started_before_the_write = SystemTime::now() - std::time::Duration::from_secs(10);
        assert_eq!(
            read_status_since(&path, run_started_before_the_write),
            Some(TaskStatus::Done)
        );
    }

    #[test]
    fn a_status_stamped_just_before_the_run_s_start_is_still_this_run_s() {
        // Revert mutation: compare `modified < since` with no tolerance.
        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join("status");
        let since = SystemTime::now();
        for (age, accepted) in [
            (Duration::from_millis(10), true),
            (Duration::from_secs(1), true),
            (STATUS_MTIME_TOLERANCE + Duration::from_secs(1), false),
            (Duration::from_secs(60), false),
        ] {
            write_status(&path, "done\n");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(since - age)
                .unwrap();
            assert_eq!(
                read_status_since(&path, since),
                accepted.then_some(TaskStatus::Done),
                "status stamped {age:?} before the start"
            );
            assert_eq!(
                read_status_verbose_maybe_since(&path, Some(since)),
                if accepted {
                    StatusRead::Terminal(TaskStatus::Done)
                } else {
                    StatusRead::Absent
                },
                "status stamped {age:?} before the start"
            );
            assert_eq!(status_predates_run(&path, since), !accepted, "{age:?}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(!status_predates_run(&path, since));
    }

    const LAUNCHED_TASK: &str = "20200101-builder-aaaaaa";
    const LAUNCH_A: &str = "0123456789abcdef0123456789abcdef";
    const LAUNCH_B: &str = "fedcba9876543210fedcba9876543210";
    /// `event=started` in [`launched_task`]'s log: 2020-01-01T00:01:00Z.
    const LAUNCHED_AT: u64 = 1_577_836_860;

    fn launched_lane(root: &Path) -> PathBuf {
        root.join(".multiverse/worktrees").join(LAUNCHED_TASK)
    }

    /// The folded task after one `event=dispatch` per `logged` launch id and
    /// a single `event=started`, with a `done` status under `parent` stamped
    /// `age` before that start, beside a launch-id file holding `on_disk`.
    fn launched_task(
        root: &Path,
        parent: &Path,
        logged: &[Option<&str>],
        on_disk: Option<&str>,
        age: Duration,
    ) -> SweepTask {
        let mut log = String::new();
        for launch_id in logged {
            log.push_str(&format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={LAUNCHED_TASK}\t\
                 role=builder\tbranch=multiverse/{LAUNCHED_TASK}"
            ));
            if let Some(id) = launch_id {
                log.push_str(&format!("\tlaunch_id={id}"));
            }
            log.push('\n');
        }
        log.push_str(&format!(
            "2020-01-01T00:01:00+00:00\tevent=started\ttask={LAUNCHED_TASK}\tpane=w1:p1\n"
        ));
        write(&root.join(".multiverse/routing.log"), &log);
        let task_dir = parent.join(".multiverse/tasks").join(LAUNCHED_TASK);
        let status = task_dir.join("status");
        write(&status, "done\n");
        if let Some(id) = on_disk {
            write(&task_dir.join(LAUNCH_ID_FILE), id);
        }
        std::fs::File::options()
            .write(true)
            .open(&status)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(LAUNCHED_AT) - age)
            .unwrap();
        let mut tasks = sweep_tasks(root);
        assert_eq!(tasks.len(), 1);
        tasks.remove(0)
    }

    /// What `read_writer_status_verbose`, `lane_holds_current_status` and
    /// `has_current_status_file` each say about `task`'s status file.
    fn status_is_current(root: &Path, task: &SweepTask) -> [bool; 3] {
        let read = read_writer_status_verbose(
            root,
            TaskRef {
                task_id: &task.task_id,
                lane_task_id: lane_task_id(task),
                launch_id: task.launch_id.as_deref(),
            },
            task.started_at.or(task.dispatched_at),
        );
        [
            read == StatusRead::Terminal(TaskStatus::Done),
            lane_holds_current_status(root, task),
            has_current_status_file(root, task),
        ]
    }

    #[test]
    fn a_matching_launch_id_accepts_a_status_stamped_before_the_start() {
        // Revert mutation: make in_run_task_dir always return false.
        let dir = mv_core::test_support::private_tempdir();
        let task = launched_task(
            dir.path(),
            &launched_lane(dir.path()),
            &[Some(LAUNCH_A)],
            Some(LAUNCH_A),
            Duration::from_secs(10),
        );
        assert_eq!(status_is_current(dir.path(), &task), [true; 3]);
        assert_eq!(task.file_status, Some(TaskStatus::Done));

        // The project's own tasks tree, where a reader's status lives, is
        // matched against its own launch-id file.
        let dir = mv_core::test_support::private_tempdir();
        let task = launched_task(
            dir.path(),
            dir.path(),
            &[Some(LAUNCH_A)],
            Some(LAUNCH_A),
            Duration::from_secs(10),
        );
        assert_eq!(status_is_current(dir.path(), &task), [true, false, true]);
    }

    #[test]
    fn a_mismatched_or_absent_launch_id_falls_back_to_the_mtime_check() {
        // Revert mutation: drop the launch_id.is_some() guard in
        // in_run_task_dir, or make status_cutoff ignore `since`.
        for (logged, on_disk) in [
            (None, None),
            (None, Some(LAUNCH_A)),
            (Some(LAUNCH_A), None),
            (Some(LAUNCH_A), Some(LAUNCH_B)),
            (Some("not-a-launch-id"), Some("not-a-launch-id")),
        ] {
            for (age, current) in [(Duration::from_secs(10), false), (Duration::ZERO, true)] {
                let dir = mv_core::test_support::private_tempdir();
                let lane = launched_lane(dir.path());
                let task = launched_task(dir.path(), &lane, &[logged], on_disk, age);
                assert_eq!(
                    status_is_current(dir.path(), &task),
                    [current; 3],
                    "logged {logged:?}, on disk {on_disk:?}, stamped {age:?} before the start"
                );
            }
        }
    }

    #[test]
    fn a_status_is_current_up_to_exactly_the_mtime_tolerance() {
        // Revert mutation: compare `modified < since` in
        // has_current_status_file, or make predates_run's `>` a `>=`.
        let step = Duration::from_millis(1);
        for (age, current) in [
            (STATUS_MTIME_TOLERANCE - step, true),
            (STATUS_MTIME_TOLERANCE, true),
            (STATUS_MTIME_TOLERANCE + step, false),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let lane = launched_lane(dir.path());
            let task = launched_task(dir.path(), &lane, &[None], None, age);
            assert_eq!(
                status_is_current(dir.path(), &task),
                [current; 3],
                "stamped {age:?} before the start"
            );
        }
    }

    #[test]
    fn an_earlier_run_s_status_in_a_re_dispatched_id_is_rejected() {
        // Revert mutation: keep the first dispatch's launch_id in
        // task_events_from, or make in_run_task_dir always return false. The
        // mtime check alone rejects both statuses, so only the newest run's
        // own id shows that the launch id decided.
        for (on_disk, current) in [(LAUNCH_A, false), (LAUNCH_B, true)] {
            let dir = mv_core::test_support::private_tempdir();
            let task = launched_task(
                dir.path(),
                &launched_lane(dir.path()),
                &[Some(LAUNCH_A), Some(LAUNCH_B)],
                Some(on_disk),
                Duration::from_secs(10),
            );
            assert_eq!(task.launch_id.as_deref(), Some(LAUNCH_B));
            assert_eq!(
                status_is_current(dir.path(), &task),
                [current; 3],
                "launch id on disk {on_disk}"
            );
            assert_eq!(task.file_status, current.then_some(TaskStatus::Done));
        }
    }

    #[test]
    fn expire_awaiting_spares_a_finished_lane_whose_launch_id_matches() {
        // Revert mutation: drop in_run_task_dir from has_current_status_file.
        for (on_disk, expired) in [(LAUNCH_A, 0), (LAUNCH_B, 1)] {
            let dir = mv_core::test_support::private_tempdir();
            let task = launched_task(
                dir.path(),
                &launched_lane(dir.path()),
                &[Some(LAUNCH_A)],
                Some(on_disk),
                Duration::from_secs(10),
            );
            // The view taken just before the agent wrote its status.
            let awaiting = SweepTask {
                file_status: None,
                ..task
            };
            let expiries = expire_awaiting(
                dir.path(),
                std::slice::from_ref(&awaiting),
                60,
                &HashMap::new(),
                now_utc(),
                0,
                true,
                &|_: &str| None,
            );
            assert_eq!(expiries.len(), expired, "launch id on disk {on_disk}");
            let log = std::fs::read_to_string(dir.path().join(".multiverse/routing.log")).unwrap();
            assert_eq!(log.matches("status=failed").count(), expired, "{log}");
        }
    }

    #[test]
    fn a_written_launch_id_is_private_random_and_read_back_strictly() {
        use std::os::unix::fs::PermissionsExt;

        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join(LAUNCH_ID_FILE);
        assert_eq!(read_launch_id(dir.path()), None);
        write_launch_id(dir.path()).unwrap();
        let first = read_launch_id(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        write_launch_id(dir.path()).unwrap();
        assert_ne!(read_launch_id(dir.path()).unwrap(), first);

        let long = format!("{LAUNCH_A}0");
        let upper = LAUNCH_A.to_uppercase();
        for invalid in ["", "0123", long.as_str(), upper.as_str()] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(read_launch_id(dir.path()), None, "{invalid:?}");
        }
        std::fs::remove_file(&path).unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, LAUNCH_A).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(read_launch_id(dir.path()), None);
    }

    #[test]
    fn status_values_markdown_lists_all_three_backticked_in_order() {
        assert_eq!(status_values_markdown(), "`done`, `blocked`, `failed`");
    }

    #[test]
    fn verbose_read_tells_absent_from_unrecognized_from_terminal() {
        let dir = temp_dir("verbose");
        let path = dir.join("status");

        assert_eq!(read_status_verbose(&path), StatusRead::Absent);

        write_status(&path, "donedone");
        assert_eq!(
            read_status_verbose(&path),
            StatusRead::Unrecognized("donedone".to_string())
        );

        write_status(&path, "  Done \n");
        assert_eq!(
            read_status_verbose(&path),
            StatusRead::Terminal(TaskStatus::Done)
        );
    }

    fn write_result(root: &Path, task: &str, status: &str, state: &str) {
        ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=result\ttask={task}\tstatus={status}\t\
                 state={state}\trevisions=0"
            ))
            .unwrap();
    }

    /// Card `20261229-b-2849eb`. Revert: compare tasks only, not lines, and
    /// the outcome recorded after its acknowledgement reads as acknowledged.
    #[test]
    fn only_an_acknowledged_newest_outcome_counts_as_acknowledged() {
        let dir = temp_dir("acknowledged-tasks");
        let task = "20261101-fixer-aaaaaa";
        let log = ProjectLog::new(&dir);
        let read = || acknowledged_tasks(&index_records(log.path(), Selector::Tasks).unwrap());
        let seen = BTreeSet::from([task.to_string()]);

        write_result(&dir, task, "blocked", "blocked");
        assert_eq!(read(), BTreeSet::new());
        assert!(append_acknowledge_if_absent(&dir, task, 1, None).unwrap());
        assert_eq!(read(), seen);
        write_result(&dir, task, "none", "settled");
        assert_eq!(read(), seen, "a status=none result is no outcome");
        write_result(&dir, "20261101-fixer-bbbbbb", "blocked", "blocked");
        assert_eq!(read(), seen, "another task's outcome changes nothing");

        write_result(&dir, task, "blocked", "blocked");
        assert_eq!(read(), BTreeSet::new(), "blocked again is new");
        // Line 3 is the older `status=none` record.
        assert!(append_acknowledge_if_absent(&dir, task, 3, None).unwrap());
        assert_eq!(read(), BTreeSet::new(), "an older line is not the newest");
        assert!(append_acknowledge_if_absent(&dir, task, 5, None).unwrap());
        assert_eq!(read(), seen);
    }

    #[test]
    fn outcome_and_acknowledgement_readers_refuse_unreadable_history() {
        let dir = temp_dir("unreadable-outcomes");
        let root = dir.canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        assert_eq!(outcome_targets(&root, "task").unwrap_err().path, log);
        assert_eq!(acknowledged_targets(&root, "task").unwrap_err().path, log);
        let supersede =
            append_supersede_if_absent(&root, "task", 1, "done", "done", "evidence", 0, None)
                .unwrap_err();
        assert!(matches!(&supersede, SupersedeError::HistoryUnreadable(_)));
        assert!(supersede.to_string().contains(&log.display().to_string()));
        let acknowledge = append_acknowledge_if_absent(&root, "task", 1, None).unwrap_err();
        assert!(matches!(
            &acknowledge,
            AcknowledgeError::HistoryUnreadable(_)
        ));
        assert!(acknowledge.to_string().contains(&log.display().to_string()));
        assert!(log.is_dir());
    }

    #[test]
    fn current_pane_agents_refuses_unreadable_history() {
        let dir = temp_dir("unreadable-pane-agents");
        let root = dir.canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        assert_eq!(current_pane_agents(&root).unwrap_err().path, log);
    }

    #[test]
    fn outcome_targets_finds_a_result_line_by_its_raw_ordinal() {
        let dir = temp_dir("outcome-targets");
        write_result(&dir, "20261101-fixer-aaaaaa", "done", "merged");
        let targets = outcome_targets(&dir, "20261101-fixer-aaaaaa").unwrap();
        assert_eq!(targets.targetable, BTreeSet::from([1]));
        assert!(targets.applied.is_empty());
        assert_eq!(
            targets.when_by_ordinal.get(&1).unwrap(),
            "2026-11-01T00:00:00+00:00"
        );
    }

    #[test]
    fn validate_log_field_rejects_every_injection_shape_and_nothing_else() {
        for bad in [
            "a\tstatus=X",
            "a\rstatus=X",
            "a\nstatus=X",
            "a=b",
            " leading",
            "trailing ",
        ] {
            assert!(
                validate_log_field("--state", bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        for ok in ["merged", "reconciled-by-merge", ""] {
            assert!(
                validate_log_field("--state", ok).is_ok(),
                "{ok:?} should be accepted"
            );
        }
    }

    #[test]
    fn supersede_rejects_a_tab_in_state_before_writing_anything() {
        let dir = temp_dir("supersede-tab-state");
        write_result(&dir, "20261101-fixer-tabstat", "done", "merged");
        let log_path = ProjectLog::new(&dir).path().to_path_buf();
        let before = std::fs::read(&log_path).unwrap();
        let err = append_supersede_if_absent(
            &dir,
            "20261101-fixer-tabstat",
            1,
            "blocked",
            "a\tstatus=X",
            "corrected after review",
            0,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SupersedeError::InvalidField(_)));
        let after = std::fs::read(&log_path).unwrap();
        assert_eq!(
            before, after,
            "a rejected field must leave the log byte-unchanged"
        );
    }

    #[test]
    fn acknowledge_rejects_a_tab_in_task_before_writing_anything() {
        let dir = temp_dir("acknowledge-tab-task");
        write_result(&dir, "20261101-fixer-tabtask", "done", "merged");
        let log_path = ProjectLog::new(&dir).path().to_path_buf();
        let before = std::fs::read(&log_path).unwrap();
        let err = append_acknowledge_if_absent(&dir, "20261101-fixer-tabtask\tstatus=X", 1, None)
            .unwrap_err();
        assert!(matches!(err, AcknowledgeError::InvalidField(_)));
        let after = std::fs::read(&log_path).unwrap();
        assert_eq!(
            before, after,
            "a rejected field must leave the log byte-unchanged"
        );
    }

    #[test]
    fn supersede_requires_a_nonempty_reason() {
        let dir = temp_dir("supersede-reason");
        write_result(&dir, "20261101-fixer-bbbbbb", "done", "merged");
        let err = append_supersede_if_absent(
            &dir,
            "20261101-fixer-bbbbbb",
            1,
            "blocked",
            "reconciled-by-merge",
            "",
            0,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SupersedeError::MissingReason { .. }));
    }

    #[test]
    fn supersede_refuses_an_ordinal_that_names_no_outcome_record() {
        let dir = temp_dir("supersede-unknown");
        write_result(&dir, "20261101-fixer-cccccc", "done", "merged");
        let err = append_supersede_if_absent(
            &dir,
            "20261101-fixer-cccccc",
            99,
            "blocked",
            "reconciled-by-merge",
            "corrected after review",
            0,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SupersedeError::UnknownTarget { .. }));
    }

    #[test]
    fn supersede_appends_once_and_is_idempotent_for_the_same_verdict() {
        let dir = temp_dir("supersede-append");
        write_result(&dir, "20261101-fixer-dddddd", "done", "merged");
        let appended = append_supersede_if_absent(
            &dir,
            "20261101-fixer-dddddd",
            1,
            "blocked",
            "reconciled-by-merge",
            "the merge never happened",
            2,
            None,
        )
        .unwrap();
        assert!(appended);
        let targets = outcome_targets(&dir, "20261101-fixer-dddddd").unwrap();
        assert_eq!(
            targets.applied.get(&1).unwrap(),
            &("blocked".to_string(), "reconciled-by-merge".to_string())
        );

        let appended_again = append_supersede_if_absent(
            &dir,
            "20261101-fixer-dddddd",
            1,
            "blocked",
            "reconciled-by-merge",
            "the merge never happened",
            2,
            None,
        )
        .unwrap();
        assert!(!appended_again, "the same correction twice appends once");
    }

    #[test]
    fn supersede_refuses_a_conflicting_second_verdict_for_the_same_target() {
        let dir = temp_dir("supersede-conflict");
        write_result(&dir, "20261101-fixer-eeeeee", "done", "merged");
        append_supersede_if_absent(
            &dir,
            "20261101-fixer-eeeeee",
            1,
            "blocked",
            "reconciled-by-merge",
            "the merge never happened",
            0,
            None,
        )
        .unwrap();

        let err = append_supersede_if_absent(
            &dir,
            "20261101-fixer-eeeeee",
            1,
            "failed",
            "abandoned-empty-lane",
            "a different verdict",
            0,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SupersedeError::Conflicting(_)));
    }

    #[test]
    fn acknowledge_refuses_an_unknown_ordinal_and_appends_once() {
        let dir = temp_dir("acknowledge");
        write_result(&dir, "20261101-fixer-ffffff", "done", "merged");

        let err =
            append_acknowledge_if_absent(&dir, "20261101-fixer-ffffff", 99, None).unwrap_err();
        assert!(matches!(err, AcknowledgeError::UnknownTarget { .. }));

        let appended =
            append_acknowledge_if_absent(&dir, "20261101-fixer-ffffff", 1, None).unwrap();
        assert!(appended);
        let appended_again =
            append_acknowledge_if_absent(&dir, "20261101-fixer-ffffff", 1, None).unwrap();
        assert!(!appended_again, "acknowledging twice appends once");
    }

    #[test]
    fn current_outcome_fields_reads_the_raw_line_back() {
        let dir = temp_dir("current-outcome");
        write_result(&dir, "20261101-fixer-012345", "done", "merged");
        assert_eq!(
            current_outcome_fields(&dir, 1),
            ("done".to_string(), "merged".to_string())
        );
        assert_eq!(
            current_outcome_fields(&dir, 99),
            ("?".to_string(), "?".to_string())
        );
    }

    /// Scripted in-memory stand-in for [`HerdrAgents`], with the same
    /// strict-call-count posture `conformance/fake_herdr.py` enforces on
    /// the Rust binary end to end — these tests assert `list_calls`
    /// directly so a regression that adds or drops a live-pane probe
    /// fails here, not only in the slower conformance run.
    #[derive(Clone)]
    struct FakeAgent {
        pane_id: String,
        name: Option<String>,
        status: Option<AgentState>,
    }

    struct FakeAgents {
        panes: Vec<FakeAgent>,
        list_calls: usize,
        closed: Vec<String>,
        /// Scripts a probe failure (finding 2): `list_checked` returns
        /// `None` the next `fail_next_probes` times it is called, each
        /// one still counted in `list_calls` (a failed probe is still a
        /// probe), then resumes answering from `panes`.
        fail_next_probes: usize,
        /// `pane get`'s own `label`, by pane id — card `20261106-b-
        /// 9d70c7`'s occupancy gate. Absent (the default) models a fake
        /// that was never told to answer this probe, same posture as the
        /// trait default: `pane_label` returns `None`, not an empty
        /// label.
        labels: HashMap<String, String>,
        /// `agent get`'s own `cwd`, by pane id — the gate's second
        /// witness, read through `confirm_live`.
        cwds: HashMap<String, PathBuf>,
    }

    impl FakeAgents {
        /// Plain pane ids with no known agent name/status — sufficient for
        /// every reconcile-only test, and for a reclaim candidate this
        /// pass means to exclude before idle/done ever matters (unknown
        /// status never confirms a reclaim, by construction).
        fn new(panes: &[&str]) -> Self {
            Self {
                panes: panes
                    .iter()
                    .map(|pane_id| FakeAgent {
                        pane_id: pane_id.to_string(),
                        name: None,
                        status: None,
                    })
                    .collect(),
                list_calls: 0,
                closed: Vec::new(),
                fail_next_probes: 0,
                labels: HashMap::new(),
                cwds: HashMap::new(),
            }
        }

        /// `(pane, agent name)` pairs, each reported idle — the shape a
        /// genuine reclaim confirmation needs from both listings.
        fn new_idle(entries: &[(&str, &str)]) -> Self {
            Self {
                panes: entries
                    .iter()
                    .map(|(pane_id, name)| FakeAgent {
                        pane_id: pane_id.to_string(),
                        name: Some(name.to_string()),
                        status: Some(AgentState::Idle),
                    })
                    .collect(),
                list_calls: 0,
                closed: Vec::new(),
                fail_next_probes: 0,
                labels: HashMap::new(),
                cwds: HashMap::new(),
            }
        }

        fn fail_next(mut self, times: usize) -> Self {
            self.fail_next_probes = times;
            self
        }

        fn with_status(mut self, pane_id: &str, status: AgentState) -> Self {
            if let Some(agent) = self.panes.iter_mut().find(|a| a.pane_id == pane_id) {
                agent.status = Some(status);
            } else {
                self.panes.push(FakeAgent {
                    pane_id: pane_id.to_string(),
                    name: None,
                    status: Some(status),
                });
            }
            self
        }

        fn with_label(mut self, pane_id: &str, label: &str) -> Self {
            self.labels.insert(pane_id.to_string(), label.to_string());
            self
        }

        fn with_cwd(mut self, pane_id: &str, cwd: impl Into<PathBuf>) -> Self {
            self.cwds.insert(pane_id.to_string(), cwd.into());
            self
        }
    }

    impl AgentPanes for FakeAgents {
        fn list(&mut self) -> Vec<LiveAgent> {
            self.list_calls += 1;
            self.panes
                .iter()
                .map(|agent| LiveAgent {
                    pane_id: agent.pane_id.clone(),
                })
                .collect()
        }
        fn close(&mut self, pane_id: &str) -> bool {
            self.closed.push(pane_id.to_string());
            self.panes.retain(|agent| agent.pane_id != pane_id);
            true
        }
        fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
            self.list_calls += 1;
            if self.fail_next_probes > 0 {
                self.fail_next_probes -= 1;
                return None;
            }
            Some(
                self.panes
                    .iter()
                    .map(|agent| LiveAgentStatus {
                        pane_id: agent.pane_id.clone(),
                        name: agent.name.clone(),
                        status: agent.status,
                    })
                    .collect(),
            )
        }
        fn pane_label(&mut self, pane_id: &str) -> Option<String> {
            self.labels.get(pane_id).cloned()
        }
        /// A labelled pane is open, with or without an agent in `panes`.
        fn open_panes(&mut self) -> Option<Vec<OpenPane>> {
            Some(
                self.labels
                    .iter()
                    .map(|(pane_id, label)| OpenPane {
                        pane_id: pane_id.clone(),
                        label: Some(label.clone()),
                    })
                    .collect(),
            )
        }
        fn confirm_live(&mut self, pane_id: &str, name: &str) -> Option<LiveConfirmation> {
            let agent = self.panes.iter().find(|agent| {
                agent.pane_id == pane_id && agent.name.as_deref().unwrap_or("") == name
            })?;
            Some(LiveConfirmation {
                ready: agent.status.is_some_and(AgentState::is_ready_for_input),
                state_change_seq: None,
                cwd: self.cwds.get(pane_id).cloned(),
                terminal_id: None,
            })
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const UNRECORDED_LOG: &str = "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tbranch=main\n\
         2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n";

    const FAILED_START_TASK: &str = "20261220-builder-aaaaaa";
    const FAILED_START_LAUNCH: &str = "0123456789abcdef0123456789abcdef";

    /// Card `20261225-b-d9cf34`: a lane recorded failed-to-start in `w1:p1`
    /// as `demo-buil-gk`, with its launch id in its own task directory.
    fn failed_start_fixture() -> tempfile::TempDir {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "2026-12-20T00:00:00+00:00\tevent=dispatch\ttask={FAILED_START_TASK}\t\
                 role=builder\taccount=seat\tagent=demo-buil-gk\t\
                 branch=multiverse/{FAILED_START_TASK}\tlaunch_id={FAILED_START_LAUNCH}\n\
                 2026-12-20T00:00:01+00:00\tevent=pane\ttask={FAILED_START_TASK}\tpane=w1:p1\n\
                 2026-12-20T00:06:00+00:00\tevent=result\ttask={FAILED_START_TASK}\t\
                 status=failed\tstate=failed-to-start\trevisions=0\tpane=w1:p1\t\
                 reason=not-ready-timeout\n"
            ),
        );
        write(
            &failed_start_task_dir(root).join(LAUNCH_ID_FILE),
            FAILED_START_LAUNCH,
        );
        dir
    }

    fn failed_start_task_dir(root: &Path) -> PathBuf {
        root.join(".multiverse/worktrees")
            .join(FAILED_START_TASK)
            .join(".multiverse/tasks")
            .join(FAILED_START_TASK)
    }

    /// The fixture lane's own agent, in `status`, in its labelled pane.
    fn failed_start_agents(status: AgentState) -> FakeAgents {
        FakeAgents::new_idle(&[("w1:p1", "demo-buil-gk")])
            .with_status("w1:p1", status)
            .with_label("w1:p1", &format!("builder seat {FAILED_START_TASK}"))
    }

    fn routing_log(root: &Path) -> String {
        std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap()
    }

    fn reconcile_all(root: &Path, agents: &mut FakeAgents) -> ReconcileOutcome {
        reconcile_project(
            root,
            ReconcileRequest {
                only_task: None,
                close_panes: false,
                expire_stale: true,
                lease_minutes: 60,
                lease_overrides: &HashMap::new(),
                now: now_utc(),
                require_live: true,
            },
            agents,
            |_, _| true,
        )
    }

    #[test]
    fn reconcile_adopts_a_failed_start_whose_agent_is_working() {
        // Revert mutation: drop `adopt_failed_starts` from
        // `reconcile_project_inner`, or the reopening in `task_events_from`.
        let dir = failed_start_fixture();
        let root = dir.path();
        assert!(sweep_tasks(root)[0].recorded);

        let mut agents = failed_start_agents(AgentState::Working);
        let outcome = reconcile_all(root, &mut agents);
        assert_eq!(outcome.adopted, [FAILED_START_TASK]);
        assert!(outcome.recorded.is_empty());
        assert_eq!(outcome.expired, 0);
        assert!(routing_log(root).ends_with(&format!(
            "2026-12-20T00:00:00+00:00\tevent=started\ttask={FAILED_START_TASK}\tpane=w1:p1\n"
        )));
        let task = sweep_tasks(root).remove(0);
        assert!(!task.recorded, "the lane counts again: {task:?}");
        assert_eq!(task.pane.as_deref(), Some("w1:p1"));
        assert_eq!(task.status, None);

        // Once is enough, and its later result is read as usual.
        assert!(reconcile_all(root, &mut agents).adopted.is_empty());
        let task_dir = failed_start_task_dir(root);
        write(&task_dir.join("status"), "blocked\n");
        write(&task_dir.join("result.md"), "# Result\n");
        let mut agents = failed_start_agents(AgentState::Idle);
        let outcome = reconcile_all(root, &mut agents);
        assert_eq!(outcome.recorded, [FAILED_START_TASK]);
        let task = sweep_tasks(root).remove(0);
        assert_eq!(task.status, Some(TaskStatus::Blocked));
        assert_eq!(task.outcome_state.as_deref(), Some("reconciled"));
        assert!(has_recorded_result(root, FAILED_START_TASK));
    }

    #[test]
    fn a_failed_start_that_already_finished_is_adopted_and_recorded_in_one_pass() {
        let dir = failed_start_fixture();
        let root = dir.path();
        let task_dir = failed_start_task_dir(root);
        write(&task_dir.join("status"), "blocked\n");
        write(&task_dir.join("result.md"), "# Result\n");
        let outcome = reconcile_all(root, &mut failed_start_agents(AgentState::Idle));
        assert_eq!(outcome.adopted, [FAILED_START_TASK]);
        assert_eq!(outcome.recorded, [FAILED_START_TASK]);
        assert_eq!(sweep_tasks(root)[0].status, Some(TaskStatus::Blocked));
    }

    #[test]
    fn a_failed_start_without_proof_that_its_agent_runs_it_stays_failed() {
        let unchanged = |what: &str, root: &Path, mut agents: FakeAgents| {
            let before = routing_log(root);
            let outcome = reconcile_all(root, &mut agents);
            assert!(outcome.adopted.is_empty(), "{what}");
            assert_eq!(routing_log(root), before, "{what}");
            assert!(sweep_tasks(root).iter().any(|task| {
                task.task_id == FAILED_START_TASK && task.status == Some(TaskStatus::Failed)
            }));
        };
        let working = || failed_start_agents(AgentState::Working);

        let dir = failed_start_fixture();
        unchanged("the pane is gone", dir.path(), FakeAgents::new_idle(&[]));
        unchanged(
            "idle, with no status file",
            dir.path(),
            failed_start_agents(AgentState::Idle),
        );
        unchanged(
            "another agent in the pane",
            dir.path(),
            FakeAgents::new_idle(&[("w1:p1", "demo-buil-cx")])
                .with_status("w1:p1", AgentState::Working)
                .with_label("w1:p1", FAILED_START_TASK),
        );
        unchanged(
            "a pane labelled for another task",
            dir.path(),
            working().with_label("w1:p1", "builder seat 20261220-builder-cccccc"),
        );

        let id_file = failed_start_task_dir(dir.path()).join(LAUNCH_ID_FILE);
        write(&id_file, "fedcba9876543210fedcba9876543210");
        unchanged("another run's launch id", dir.path(), working());
        std::fs::remove_file(&id_file).unwrap();
        unchanged("no launch id", dir.path(), working());

        // The agent name was handed to a later dispatch.
        let dir = failed_start_fixture();
        let reissued = format!(
            "{}2026-12-20T01:00:00+00:00\tevent=dispatch\ttask=20261220-builder-bbbbbb\t\
             role=builder\taccount=seat\tagent=demo-buil-gk\t\
             branch=multiverse/20261220-builder-bbbbbb\n\
             2026-12-20T01:00:01+00:00\tevent=started\ttask=20261220-builder-bbbbbb\tpane=w1:p1\n",
            routing_log(dir.path())
        );
        write(&dir.path().join(".multiverse/routing.log"), &reissued);
        unchanged("a reissued agent name", dir.path(), working());
    }

    /// Task `20261225-builder-d41830`: every lane recorded failed-to-start
    /// whose pane is still open is listed, with or without an agent in it.
    #[test]
    fn failed_start_panes_lists_an_open_pane_and_says_which_must_stay() {
        let label = format!("builder seat {FAILED_START_TASK}");
        let keep = |root: &Path, agents: &mut FakeAgents| {
            let found = failed_start_panes(root, agents).expect("both listings answered");
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].candidate.task_id, FAILED_START_TASK);
            assert_eq!(found[0].candidate.pane, "w1:p1");
            (found[0].occupied, found[0].keep)
        };

        // The lane directory is not a git checkout, so its state is unknown:
        // that matters only while an agent is still in the pane.
        let dir = failed_start_fixture();
        let root = dir.path();
        let mut empty = FakeAgents::new_idle(&[]).with_label("w1:p1", &label);
        assert_eq!(keep(root, &mut empty), (false, None));
        assert_eq!(
            keep(root, &mut failed_start_agents(AgentState::Idle)),
            (true, Some("its lane may hold uncommitted work"))
        );
        assert_eq!(
            keep(root, &mut failed_start_agents(AgentState::Blocked)),
            (
                true,
                Some("needs a human: unrecognised dialog (its agent is blocked)")
            )
        );
        let on_brief = (true, Some("its agent is alive and on this task's brief"));
        assert_eq!(
            keep(root, &mut failed_start_agents(AgentState::Working)),
            on_brief
        );
        let mut other =
            FakeAgents::new_idle(&[("w1:p1", "demo-buil-cx")]).with_label("w1:p1", &label);
        assert_eq!(
            keep(root, &mut other),
            (true, Some("another agent is in it"))
        );

        // An idle agent that finished this run is adopted, not closed.
        write(&failed_start_task_dir(root).join("status"), "done\n");
        assert_eq!(
            keep(root, &mut failed_start_agents(AgentState::Idle)),
            on_brief
        );
    }

    #[test]
    fn failed_start_panes_skips_a_gone_reused_or_adopted_pane() {
        let dir = failed_start_fixture();
        let root = dir.path();
        let none = |root: &Path, agents: &mut FakeAgents| {
            assert!(failed_start_panes(root, agents)
                .expect("both listings answered")
                .is_empty());
        };
        none(root, &mut FakeAgents::new_idle(&[]));
        none(
            root,
            &mut FakeAgents::new_idle(&[]).with_label("w1:p1", "builder 20261220-builder-cccccc"),
        );
        assert!(
            failed_start_panes(
                root,
                &mut failed_start_agents(AgentState::Idle).fail_next(1)
            )
            .is_none(),
            "a failed listing is not an empty one"
        );

        // Any other outcome is `reclaimable_panes`' business.
        let log = routing_log(root);
        write(
            &root.join(".multiverse/routing.log"),
            &log.replace("state=failed-to-start", "state=lane-setup-failed"),
        );
        none(root, &mut failed_start_agents(AgentState::Idle));
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{log}2026-12-20T00:07:00+00:00\tevent=started\ttask={FAILED_START_TASK}\tpane=w1:p1\n"
            ),
        );
        none(root, &mut failed_start_agents(AgentState::Working));
    }

    #[test]
    fn only_a_failed_to_start_outcome_is_reopened_by_a_later_started() {
        let dir = failed_start_fixture();
        let root = dir.path();
        let started = format!(
            "2026-12-20T00:00:00+00:00\tevent=started\ttask={FAILED_START_TASK}\tpane=w1:p1\n"
        );
        let failed = routing_log(root);
        let pending = HashSet::from([FAILED_START_TASK]);
        for (state, reopened) in [("failed-to-start", true), ("lane-setup-failed", false)] {
            let log = failed.replace("state=failed-to-start", &format!("state={state}"));
            write(
                &root.join(".multiverse/routing.log"),
                &format!("{log}{started}"),
            );
            assert_eq!(!sweep_tasks(root)[0].recorded, reopened, "{state}");
            assert_eq!(
                !has_recorded_result(root, FAILED_START_TASK),
                reopened,
                "{state}"
            );
            assert_eq!(
                recorded_among(root, &pending).is_empty(),
                reopened,
                "{state}"
            );
        }
    }

    #[test]
    fn sweep_adopts_a_running_failed_start_and_a_dry_run_only_names_it() {
        let dir = failed_start_fixture();
        let root = dir.path();
        let before = routing_log(root);
        let mut agents = failed_start_agents(AgentState::Working);
        let none = HashMap::new();
        let preview = sweep_project(root, true, 60, &none, now_utc(), &mut agents);
        assert_eq!(preview.adopted, [FAILED_START_TASK]);
        assert_eq!(preview.in_progress_before, 0);
        assert_eq!(routing_log(root), before);

        let report = sweep_project(root, false, 60, &none, now_utc(), &mut agents);
        assert_eq!(report.adopted, [FAILED_START_TASK]);
        assert_eq!(report.in_progress_before, 1);
        assert_eq!(report.in_progress_after, 1);
        assert_eq!(report.expired, 0);
        assert!(agents.closed.is_empty());
        assert!(!sweep_tasks(root)[0].recorded);
    }

    /// The agent works on what the person in its pane submitted, not on the
    /// brief it never got. Drop the `brief_held` branch from
    /// `failed_start_is_running` and the task is adopted as running.
    #[test]
    fn a_held_brief_is_not_adopted_because_its_agent_is_working() {
        let dir = failed_start_fixture();
        let root = dir.path();
        let held = routing_log(root).replace(
            "reason=not-ready-timeout",
            &format!("reason={BRIEF_HELD}: someone is typing"),
        );
        write(&root.join(".multiverse/routing.log"), &held);
        assert!(sweep_tasks(root)[0].brief_held);

        let mut agents = failed_start_agents(AgentState::Working);
        assert!(reconcile_all(root, &mut agents).adopted.is_empty());
        assert_eq!(routing_log(root), held);

        // A status file from its own run shows that it got the brief.
        write(&failed_start_task_dir(root).join("status"), "blocked\n");
        let outcome = reconcile_all(root, &mut agents);
        assert_eq!(outcome.adopted, [FAILED_START_TASK]);
    }

    /// Drop the `input_line_is_free` check before `agents.close` in
    /// `sweep_project_from_tasks` and the first pass closes the pane. Make it
    /// ask for `brief_held` alone and the ordinary failed start's closes.
    #[test]
    fn sweep_asks_before_it_reclaims_the_pane_of_a_failed_start() {
        const TASK: &str = "20261220-scout-aaaaaa";
        for (free, reason) in [
            (false, BRIEF_HELD),
            (true, BRIEF_HELD),
            (false, "start-error"),
            (true, "start-error"),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path();
            write(
                &root.join(".multiverse/routing.log"),
                &format!(
                    "2026-12-20T00:00:00+00:00\tevent=dispatch\ttask={TASK}\trole=scout\t\
                     agent=demo-scou-gk\n\
                     2026-12-20T00:06:00+00:00\tevent=result\ttask={TASK}\tstatus=failed\t\
                     state=failed-to-start\trevisions=0\tpane=w1:p1\t\
                     reason={reason}\n"
                ),
            );
            for dry_run in [true, false] {
                let mut agents = FakeAgents::new_idle(&[("w1:p1", "demo-scou-gk")]);
                let live = agents.list_checked();
                let mut asked = 0;
                let (report, _) = sweep_project_from_tasks(
                    root,
                    sweep_tasks(root),
                    dry_run,
                    60,
                    &HashMap::new(),
                    now_utc(),
                    0,
                    live.as_deref(),
                    &mut agents,
                    |task, _| {
                        assert_eq!(task.task_id, TASK);
                        asked += 1;
                        free
                    },
                );
                assert_eq!(asked, 1);
                assert_eq!(report.reclaimed, usize::from(free), "dry run: {dry_run}");
                assert_eq!(agents.closed.len(), usize::from(free && !dry_run));
            }
        }
    }

    #[test]
    fn sweep_project_finds_one_unrecorded_task_among_many_already_recorded() {
        // Sequential last-write-wins filtering must still pick the one
        // settled-but-unrecorded task out of a crowd of already-recorded
        // ones, in log order — the same result a thread-per-task join
        // produced, without the spawn cost.
        let root = temp_dir("sweep-many-recorded");
        let mut log = String::new();
        for i in 0..64u32 {
            let id = format!("20250101-fixer-{i:06x}");
            log.push_str(&format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={id}\trole=fixer\taccount=seat\tbranch=main\n\
                 2020-01-01T00:01:00+00:00\tevent=result\ttask={id}\tstatus=done\tstate=ok\trevisions=0\n"
            ));
        }
        log.push_str(UNRECORDED_LOG);
        write(&root.join(".multiverse/routing.log"), &log);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, true, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.in_progress_before, 1);
        assert_eq!(report.recorded, 1);
        assert_eq!(report.reclaimed, 0);
    }

    #[test]
    fn sweep_records_nested_lane_status_and_result_as_reconciled() {
        // Revert mutation: return only the canonical path from task_read_path.
        let root = temp_dir("sweep-nested-lane");
        let task = "20250101-builder-aaaaaa";
        write(&root.join(".multiverse/routing.log"), &format!(
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=builder\tbranch=multiverse/{task}\n\
             2020-01-01T00:01:00Z\tevent=started\ttask={task}\tpane=w1:p1\n"
        ));
        let canonical = root
            .join(".multiverse/worktrees")
            .join(task)
            .join(".multiverse/tasks")
            .join(task);
        let nested = canonical.join(".multiverse/tasks").join(task);
        init_git_lane(&root.join(".multiverse/worktrees").join(task));
        write(&nested.join("status"), "done");
        write(&nested.join("result.md"), "# Result\nCompleted.\n");
        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 1);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(&format!(
                "event=result\ttask={task}\tstatus=done\tstate=reconciled"
            )),
            "{log}"
        );
        assert!(!canonical.join("status").exists());
        assert!(!canonical.join("result.md").exists());
    }

    #[cfg(unix)]
    fn assert_sweep_ignores_nested_status_symlink(root: &Path, target: &Path) {
        let task = "20250101-builder-aaaaaa";
        let now = now_utc();
        let when = format_seconds_utc(now);
        let log = format!(
            "{when}\tevent=dispatch\ttask={task}\trole=builder\tbranch=multiverse/{task}\n\
             {when}\tevent=started\ttask={task}\tpane=w1:p1\n"
        );
        let log_path = root.join(".multiverse/routing.log");
        write(&log_path, &log);
        let canonical = root
            .join(".multiverse/worktrees")
            .join(task)
            .join(".multiverse/tasks")
            .join(task);
        let nested = canonical.join(".multiverse/tasks").join(task);
        write(&nested.join("result.md"), "# Result\nCompleted.\n");
        write(target, "done\n");
        std::os::unix::fs::symlink(target, nested.join("status")).unwrap();
        let status_path = canonical.join("status");
        assert!(!status_path.exists());
        assert_eq!(read_status(&status_path), None);
        assert_eq!(read_status_verbose(&status_path), StatusRead::Absent);
        assert_eq!(read_status_since(&status_path, UNIX_EPOCH), None);
        assert_eq!(
            read_status_verbose_maybe_since(&status_path, Some(UNIX_EPOCH)),
            StatusRead::Absent
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(root, false, 60, &HashMap::new(), now, &mut agents);
        assert_eq!(report.recorded, 0);
        assert_eq!(report.expired, 0);
        assert_eq!(report.in_progress_after, 1);
        assert_eq!(report.awaiting_partial.len(), 1);
        assert_eq!(report.awaiting_partial[0].task_id, task);
        assert_eq!(std::fs::read_to_string(log_path).unwrap(), log);
        assert_eq!(std::fs::read_to_string(target).unwrap(), "done\n");
    }

    #[cfg(unix)]
    #[test]
    fn sweep_ignores_nested_status_symlink_to_another_tasks_done_status() {
        // Revert mutation: replace the nested symlink_metadata regular-file check with is_file.
        let root = temp_dir("nested-status-other-task");
        let target = root.join(".multiverse/tasks/20250101-builder-bbbbbb/status");
        assert_sweep_ignores_nested_status_symlink(&root, &target);
    }

    #[cfg(unix)]
    #[test]
    fn sweep_ignores_nested_status_symlink_outside_the_task_directory() {
        // Revert mutation: replace the nested symlink_metadata regular-file check with is_file.
        let root = temp_dir("nested-status-outside-task");
        let outside = temp_dir("foreign-status");
        assert_sweep_ignores_nested_status_symlink(&root, &outside.join("status"));
    }

    #[test]
    fn sweep_project_records_a_done_task_whose_pane_is_still_live_but_idle() {
        // Python's `tasks.reconcile` skips a candidate only when its pane
        // reads exactly `herdr.AgentState.WORKING` — "a `running` task is
        // left alone" — never a merely-live idle/done one Herdr has not
        // yet dropped from its listing. `is_reconcile_candidate` used to
        // skip any live pane at all, so a dispatch whose agent finished
        // but whose pane Herdr still reports (not yet closed) was left
        // UNRECORDED every sweep pass, never reconciled until the pane
        // disappeared entirely.
        let root = temp_dir("sweep-done-but-still-live");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Done);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 1);
    }

    #[test]
    fn sweep_project_reclaims_a_task_it_just_reconciled_in_the_same_pass() {
        // Card `20261106-b-6b0385`: Python's `_reconcile_and_reclaim` calls
        // `reclaimable_panes` on the exact same `found` list `tasklog.
        // reconcile` just mutated `task.state` on, so a task recorded this
        // pass is reclaimed this same pass, not the next one.
        // `sweep_project_with_live` used to build its candidates from the
        // pre-record snapshot, leaving a just-recorded task's pane open for
        // a whole extra sweep pass.
        let root = temp_dir("sweep-reclaims-same-pass");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Done);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 1);
        assert_eq!(
            report.reclaimed, 1,
            "must reclaim the pane in this same pass"
        );
        assert_eq!(agents.closed, vec!["w1:p1".to_string()]);
    }

    #[test]
    fn dry_run_previews_a_stale_unrecorded_task_without_writing_or_reclaiming() {
        let root = temp_dir("sweep-dry-run");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, true, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report,
            SweepReport {
                adopted: Vec::new(),
                in_progress_before: 1,
                in_progress_after: 1,
                recorded: 1,
                reclaimed: 0,
                expired: 0,
                superseded: Vec::new(),
                expired_tasks: Vec::new(),
                awaiting_gone: Vec::new(),
                awaiting_partial: Vec::new(),
                dirty_details: BTreeMap::new(),
                herdr_unavailable: false,
                append_failed: Vec::new(),
                append_error: None,
            }
        );
        assert_eq!(agents.list_calls, 1);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log.lines().count(),
            2,
            "a dry run must leave the routing log exactly as it was"
        );
    }

    #[test]
    fn reconcile_records_a_settled_unrecorded_tasks_outcome() {
        let root = temp_dir("sweep-reconcile");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report,
            SweepReport {
                adopted: Vec::new(),
                in_progress_before: 1,
                in_progress_after: 0,
                recorded: 1,
                reclaimed: 0,
                expired: 0,
                superseded: Vec::new(),
                expired_tasks: Vec::new(),
                awaiting_gone: Vec::new(),
                awaiting_partial: Vec::new(),
                dirty_details: BTreeMap::new(),
                herdr_unavailable: false,
                append_failed: Vec::new(),
                append_error: None,
            }
        );
        assert_eq!(
            agents.list_calls, 1,
            "nothing was recorded yet to reclaim, so reclaim must never re-probe"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let last = log.lines().last().unwrap();
        assert!(last.ends_with(
            "event=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=reconciled\trevisions=0\tpane=w1:p1"
        ));
    }

    #[test]
    fn a_live_pane_still_running_is_left_alone_not_reconciled() {
        let root = temp_dir("sweep-live-pane");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );

        let mut agents = FakeAgents::new(&["w1:p1"]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 0, "a pane still live has not settled yet");
        assert_eq!(report.in_progress_after, 1);
    }

    #[test]
    fn a_loose_file_directly_under_tasks_dir_is_never_counted_as_a_task() {
        // Card 20261102-b-1b2d80: a large real project
        // had 34 stray `<id>-result.md` files sitting directly under
        // `.multiverse/tasks/` rather than inside their own `<id>/`
        // directory. `sweep_tasks` used to list that directory verbatim and
        // treat any entry matching the generic task-id pattern as a task —
        // which a loose file's own name does, since dots and hyphens are
        // both legal — inflating `sweep --dry-run`'s "in progress" count by
        // one for every such file even though no dispatch for it ever
        // existed. The fix sources the task universe from the routing log
        // instead, exactly as Python's `read_log` does, so a loose file
        // with no log entry of its own is invisible to this reader too.
        let root = temp_dir("sweep-loose-file");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
        // The stray file: same directory level as the real task dir above,
        // and its own name alone still matches the generic task-id pattern.
        write(
            &root.join(".multiverse/tasks/20260101-fixer-ffffff-result.md"),
            "leftover content from some earlier mistake\n",
        );

        let tasks = sweep_tasks(&root);
        assert_eq!(
            tasks.len(),
            1,
            "the loose file must never be read back as a second task"
        );
        assert_eq!(tasks[0].task_id, "20250101-fixer-aaaaaa");
    }

    #[test]
    fn a_task_directory_predating_the_routing_log_is_never_counted() {
        // Card 20261102-b-1b2d80's second shape (seen on another real project): a task
        // directory whose dispatch predates the routing log's earliest
        // surviving entry (the log was rotated or started fresh at some
        // point; the task directory outlived it). Python's `read_log`
        // only ever learns about a task from the log itself, so this task
        // simply never appears in its `tasks` list — it is not merely
        // excluded, it does not exist from that reader's point of view.
        // `sweep_tasks` must agree: a directory with no log footprint at
        // all is not a task this build can speak to either.
        let root = temp_dir("sweep-pre-log-dir");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-aaaaaa\tbranch=\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-explorer-aaaaaa\tstatus=done\tstate=done\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-explorer-999999/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-explorer-999999/result.md"),
            "# Result\nfrom before this log existed.\n",
        );

        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1, "only the logged task is a task at all");
        assert_eq!(tasks[0].task_id, "20260101-explorer-aaaaaa");
    }

    #[test]
    fn a_result_line_with_status_none_is_never_treated_as_recorded() {
        // `read_log` (tasks.py) skips an `event=result` whose `status=none`
        // entirely — a runner bug once wrote it for a turn that only
        // looked settled, and `TaskStatus` has no such value, so it was
        // never a real outcome. A task with only that line must still read
        // as unrecorded, not quietly marked done.
        let root = temp_dir("sweep-status-none");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-reviewer-aaaaaa\tbranch=\trole=reviewer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-reviewer-aaaaaa\tstatus=none\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert!(
            !tasks[0].recorded,
            "a bogus status=none result must not count as a recorded outcome"
        );
    }

    #[test]
    fn a_redispatch_reusing_a_task_id_does_not_inherit_the_earlier_rounds_pane_or_outcome() {
        // `read_log`'s dispatch handling resets a reused task id's state —
        // a fix round sharing the same id must never read as already
        // RECORDED from the previous round's own result line, nor carry
        // that round's now-closed pane forward.
        let root = temp_dir("sweep-redispatch");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\tpane=w1:p1\n\
             2026-01-01T00:02:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n\
             2026-01-02T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n\
             2026-01-02T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\tpane=w2:p2\n",
        );

        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert!(
            !tasks[0].recorded,
            "the new round has no result of its own yet"
        );
        assert_eq!(tasks[0].pane.as_deref(), Some("w2:p2"));
    }

    #[test]
    fn a_done_writing_role_with_no_usable_result_md_is_left_unrecorded() {
        // `_usable_result`: a `done` outcome needs a readable, non-empty
        // `result.md` before `reconcile` will record it.
        let root = temp_dir("sweep-no-result-md");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        // No result.md written at all.

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report.recorded, 0,
            "a done outcome with no usable result.md must not be recorded"
        );
        assert_eq!(report.in_progress_after, 1);
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = crate::worktrees::test_support::git()
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {dir:?}");
    }

    #[test]
    fn a_done_outcome_from_a_dirty_writing_lane_is_left_unrecorded() {
        // `_dirty_done`/`_dirty_lane_detail`: a writing role's `done`
        // outcome is refused when its own worktree still holds uncommitted
        // work — the status file and the tree disagree, and only the tree
        // can be believed.
        let root = temp_dir("sweep-dirty-lane");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
        let lane = root.join(".multiverse/worktrees/20250101-fixer-aaaaaa");
        std::fs::create_dir_all(&lane).unwrap();
        git(&lane, &["init", "-q", "-b", "main"]);
        git(&lane, &["config", "user.email", "lane@example.invalid"]);
        git(&lane, &["config", "user.name", "Lane Test"]);
        std::fs::write(lane.join("uncommitted.txt"), "dirty\n").unwrap();

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report.recorded, 0,
            "a dirty writing lane must never be recorded done"
        );
        assert_eq!(report.in_progress_after, 1);
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        let detail = dirty_done_detail(&root, &tasks[0]).expect("dirty-done detail");
        assert!(
            detail.contains("uncommitted.txt"),
            "detail should name the dirty path, got {detail}"
        );
    }

    fn init_git_lane(lane: &Path) {
        std::fs::create_dir_all(lane).unwrap();
        git(lane, &["init", "-q", "-b", "main"]);
        git(lane, &["config", "user.email", "lane@example.invalid"]);
        git(lane, &["config", "user.name", "Lane Test"]);
    }

    /// Card `20261115-b-ca59eb`: `dirty_done_detail` used to call
    /// `lane_is_dirty` (one `git status --porcelain`) and then
    /// `lane_porcelain` again for the same worktree, doubling the spawn
    /// for a single public call. The one-shot cache collapses that to one.
    #[test]
    fn dirty_done_detail_probes_a_lane_once() {
        let root = temp_dir("dirty-done-one-probe");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask=20261102-builder-dirtyaa\trole=builder\tbranch=multiverse/20261102-builder-dirtyaa\n",
        );
        write(
            &root.join(".multiverse/tasks/20261102-builder-dirtyaa/status"),
            "done",
        );
        let lane = root.join(".multiverse/worktrees/20261102-builder-dirtyaa");
        init_git_lane(&lane);
        std::fs::write(lane.join("uncommitted.txt"), "dirty\n").unwrap();

        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        reset_lane_git_probe_count();
        let detail = dirty_done_detail(&root, &tasks[0]).expect("dirty-done detail");
        assert!(
            detail.contains("uncommitted.txt"),
            "detail should name the dirty path, got {detail}"
        );
        assert_eq!(
            lane_git_probe_count(),
            1,
            "dirty_done_detail must not re-probe the same lane for the detail text"
        );
    }

    /// Card `20261219-b-1288cd`: the merge gate's `.multiverse` rule,
    /// applied line by line to porcelain v1 — the collapsed directory
    /// entry, a file under it, and a C-quoted path go; a modified tracked
    /// file, an untracked file elsewhere, a look-alike sibling directory
    /// and a rename out of `.multiverse/` stay.
    #[test]
    fn without_lane_state_drops_only_the_lanes_own_multiverse_paths() {
        let porcelain = "?? .multiverse/\n M src/lib.rs\n?? .multiverse/tasks/x/status\n\
                         ?? notes.txt\n?? \".multiverse/tasks/x/a\\tb\"\n?? .multiverse-old/\n\
                         R  .multiverse/a -> src/a\n";
        assert_eq!(
            without_lane_state(porcelain),
            " M src/lib.rs\n?? notes.txt\n?? .multiverse-old/\nR  .multiverse/a -> src/a\n"
        );
        assert_eq!(without_lane_state("?? .multiverse/\n"), "");
        assert_eq!(without_lane_state(""), "");
    }

    /// A done Builder lane in a project that does NOT ignore `.multiverse/`
    /// (no `.gitignore`, no `info/exclude` entry) — its own brief, result
    /// and status under `.multiverse/tasks/<id>/` inside the lane.
    fn done_builder_lane_with_its_own_state(root: &Path, task: &str) -> PathBuf {
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\tbranch=multiverse/{task}\n"
            ),
        );
        write(
            &root.join(".multiverse/tasks").join(task).join("status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks").join(task).join("result.md"),
            "# Result\ndone.\n",
        );
        let lane = root.join(".multiverse/worktrees").join(task);
        init_git_lane(&lane);
        let state = lane.join(".multiverse/tasks").join(task);
        write(&state.join("brief.md"), "# Task\n");
        write(&state.join("result.md"), "# Result\ndone.\n");
        write(&state.join("status"), "done\n");
        lane
    }

    /// Card `20261219-b-1288cd`: a lane whose only untracked entry is its
    /// own `.multiverse/` state is clean to reconcile — no dirty detail,
    /// no skip reason, and `tasks --reconcile` records it.
    #[test]
    fn a_done_lane_holding_only_its_own_multiverse_state_is_recorded() {
        let root = temp_dir("lane-own-state-clean");
        let task = "20261102-builder-5ta7e0";
        let lane = done_builder_lane_with_its_own_state(&root, task);
        let raw = crate::worktrees::test_support::git()
            .arg("-C")
            .arg(&lane)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&raw.stdout).contains(".multiverse"),
            "precondition: git must report the lane's own state as untracked"
        );

        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(dirty_done_detail(&root, &tasks[0]), None);
        assert_eq!(
            tasks_reconcile_skip(&root, &tasks[0], &[], &mut LaneProbeCache::new()),
            None
        );
        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 1, "the lane's own state is not user work");
    }

    /// The same lane plus one untracked `notes.txt` stays dirty, and the
    /// detail names `notes.txt`, never `.multiverse`.
    #[test]
    fn a_done_lane_with_real_work_beside_its_own_state_stays_dirty() {
        let root = temp_dir("lane-own-state-dirty");
        let task = "20261102-builder-5ta7e1";
        let lane = done_builder_lane_with_its_own_state(&root, task);
        std::fs::write(lane.join("notes.txt"), "scratch\n").unwrap();

        let tasks = sweep_tasks(&root);
        let detail = dirty_done_detail(&root, &tasks[0]).expect("dirty-done detail");
        assert_eq!(detail, "0 modified + 1 untracked: notes.txt");
        assert_eq!(
            tasks_reconcile_skip(&root, &tasks[0], &[], &mut LaneProbeCache::new()),
            Some(TasksReconcileSkip::DirtyLane(detail))
        );
    }

    /// Card `20261225-b-e067c8`: a `git status` that never answers is cut
    /// off, and its `done` lane is left unrecorded. Revert: answer `None`
    /// for it and reconcile records a `done` nobody checked.
    #[test]
    fn a_git_status_that_never_finishes_leaves_a_done_lane_unrecorded() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("lane-status-hangs");
        let task = "20261225-builder-5ta7e1";
        done_builder_lane_with_its_own_state(&root, task);
        let git = root.join("hung-git");
        write(&git, "#!/bin/sh\nexec sleep 60\n");
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();

        let started = std::time::Instant::now();
        let probed = lane_porcelain_with(
            git.to_str().unwrap(),
            &root,
            task,
            Duration::from_millis(50),
        );
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(probed.as_deref(), Some(LANE_STATUS_UNFINISHED));

        let mut cache = LaneProbeCache::from([(task.to_string(), probed)]);
        let tasks = sweep_tasks(&root);
        match tasks_reconcile_skip(&root, &tasks[0], &[], &mut cache) {
            Some(TasksReconcileSkip::UnreadableLane(detail)) => {
                assert!(detail.contains("git status did not finish"), "{detail}");
            }
            other => panic!("an unanswered lane must not be recorded: {other:?}"),
        }
    }

    /// Runs `pass` twice over a fresh `project`: with `lane`'s own `git
    /// status` failing, then with it hanging. `check` gets the project, what
    /// `pass` answered, and the words that name the reason.
    fn while_a_lane_is_unreadable<T>(
        fake: &Path,
        lane: &str,
        project: impl Fn() -> TempDir,
        pass: impl Fn(&Path) -> T,
        check: impl Fn(&Path, T, &str),
    ) {
        use crate::worktrees::test_support::{while_git_fails, while_git_hangs_for};

        let status = format!("*{lane} status --porcelain");
        let root = project();
        let failed = while_git_fails(fake, &status, || pass(&root));
        check(&root, failed, "git status could not be read");
        drop(root);
        let root = project();
        // Long enough for the other lanes' `git status`, which do answer.
        let limit = Duration::from_secs(2);
        let hung = while_git_hangs_for(fake, &status, limit, || pass(&root));
        check(&root, hung, "git status did not finish");
    }

    /// Card `20261229-b-b74759`: a `done` lane whose `git status` fails or
    /// hangs is left unrecorded with that reason, the rest of the pass still
    /// records a clean lane and one whose directory is gone, and a later pass
    /// records it. Revert: answer `None` for a failed `git status`.
    #[test]
    fn a_done_lane_git_cannot_read_stays_unrecorded_until_it_can() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::a_done_lane_git_cannot_read_stays_unrecorded_until_it_can",
                dir.path(),
            );
            return;
        };
        let unreadable = "20261102-builder-aaaaaa";
        let clean = "20261102-builder-bbbbbb";
        let gone = "20261102-builder-cccccc";
        let project = || {
            let root = temp_dir("unreadable-done-lane");
            let mut log = String::new();
            for task in [unreadable, clean, gone] {
                let lane = done_builder_lane_with_its_own_state(&root, task);
                if task == gone {
                    std::fs::remove_dir_all(lane).unwrap();
                }
                log.push_str(&dispatch_line(
                    "2026-11-02T00:00:00+00:00",
                    task,
                    "builder",
                    &format!("multiverse/{task}"),
                ));
            }
            write(&root.join(".multiverse/routing.log"), &log);
            root
        };
        let pass = |root: &Path| {
            let tasks = sweep_tasks(root);
            let task = tasks.iter().find(|task| task.task_id == unreadable);
            let skip = tasks_reconcile_skip(root, task.unwrap(), &[], &mut LaneProbeCache::new());
            let mut agents = FakeAgents::new(&[]);
            let report = sweep_project(root, false, 60, &HashMap::new(), now_utc(), &mut agents);
            (skip, report)
        };
        while_a_lane_is_unreadable(&fake, unreadable, project, pass, |root, answer, why| {
            let (skip, report) = answer;
            let detail = format!("{why}, so uncommitted work cannot be ruled out");
            assert_eq!(
                skip,
                Some(TasksReconcileSkip::UnreadableLane(detail.clone()))
            );
            assert_eq!(report.dirty_details.get(unreadable), Some(&detail));
            assert_eq!(report.recorded, 2, "{why}: the other two are recorded");
            let log = routing_log(root);
            for task in [clean, gone] {
                let recorded = format!("event=result\ttask={task}\tstatus=done");
                assert!(log.contains(&recorded), "{why}: {log}");
            }
            let recorded = format!("event=result\ttask={unreadable}");
            assert!(!log.contains(&recorded), "{why}: {log}");

            let later = reconcile_all(root, &mut FakeAgents::new(&[]));
            assert_eq!(later.recorded, [unreadable], "{why}");
        });
    }

    /// Card `20261115-b-1ba758`: `is_reconcile_candidate`'s own `lane_is_dirty`
    /// check already spawns `git status --porcelain` once for a done-but-dirty
    /// writing lane; `commands::sweep::dirty_done_notes` used to call
    /// `dirty_done_detail` again for the exact same task afterward, with a
    /// fresh, empty cache of its own, spawning a second `git status
    /// --porcelain` for the same worktree every pass. `SweepReport::
    /// dirty_details` now carries that detail text straight off the pass's
    /// own `LaneProbeCache`, so the one `git` call above already covers
    /// both — two before this fix, one after.
    #[test]
    fn sweep_report_carries_dirty_detail_from_the_passs_own_probe_not_a_second_one() {
        let root = temp_dir("sweep-dirty-details-one-probe");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask=20261102-builder-dirtyaa\trole=builder\tbranch=multiverse/20261102-builder-dirtyaa\n",
        );
        write(
            &root.join(".multiverse/tasks/20261102-builder-dirtyaa/status"),
            "done",
        );
        let lane = root.join(".multiverse/worktrees/20261102-builder-dirtyaa");
        init_git_lane(&lane);
        std::fs::write(lane.join("uncommitted.txt"), "dirty\n").unwrap();

        reset_lane_git_probe_count();
        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);

        assert_eq!(
            report.recorded, 0,
            "a dirty writing lane must never be recorded done"
        );
        let detail = report
            .dirty_details
            .get("20261102-builder-dirtyaa")
            .expect("dirty_details must carry this task's own detail");
        assert!(
            detail.contains("uncommitted.txt"),
            "detail should name the dirty path, got {detail}"
        );
        assert_eq!(
            lane_git_probe_count(),
            1,
            "one sweep pass must spawn git for this lane once, not once for \
             reconcile's own dirty check and again for the report's detail text"
        );
    }

    /// Card `20261115-b-ca59eb`: a lane revisited by a later `--into`
    /// dispatch (two task ids, one branch) used to cost one
    /// `git status --porcelain` spawn per task id reaching
    /// `is_reconcile_candidate`, even though both ask about the identical
    /// worktree directory in the same sweep pass. `lane_probe_cache`
    /// collapses that to one spawn per pass, mirroring `board_data`.
    #[test]
    fn a_lane_shared_by_two_unrecorded_done_tasks_is_probed_once() {
        let root = temp_dir("shared-lane-one-probe");
        let lane_id = "20261102-builder-shared";
        let first = lane_id.to_string();
        let second = "20261103-builder-followup".to_string();
        init_git_lane(&root.join(".multiverse/worktrees").join(lane_id));
        for task_id in [&first, &second] {
            write(
                &root.join(".multiverse/tasks").join(task_id).join("status"),
                "done",
            );
            write(
                &root
                    .join(".multiverse/tasks")
                    .join(task_id)
                    .join("result.md"),
                "# Result\ndone.\n",
            );
        }
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={first}\trole=builder\tbranch=multiverse/{lane_id}\n\
                 2026-11-03T00:00:00+00:00\tevent=dispatch\ttask={second}\trole=builder\tbranch=multiverse/{lane_id}\n"
            ),
        );

        reset_lane_git_probe_count();
        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 2, "both unrecorded done tasks settle");
        assert_eq!(
            lane_git_probe_count(),
            1,
            "both task ids name the same lane; it should be probed once per pass"
        );
    }

    /// Card `20261115-b-ca59eb`: a writing-role task this pass just
    /// recorded is then considered for reclaim in the same
    /// `sweep_project_with_live` call. Reclaim's porcelain check must
    /// reuse the spawn reconcile already made, not re-ask git for a
    /// directory this pass already read.
    #[test]
    fn a_just_reconciled_lane_is_not_reprobed_for_reclaim() {
        let root = temp_dir("reconcile-reclaim-one-probe");
        let task_id = "20261102-builder-aaaaaa";
        init_git_lane(&root.join(".multiverse/worktrees").join(task_id));
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\tagent=x-buil-cl\tbranch=multiverse/{task_id}\n\
                 2026-11-02T00:01:00+00:00\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        );
        write(
            &root.join(".multiverse/tasks").join(task_id).join("status"),
            "done",
        );
        write(
            &root
                .join(".multiverse/tasks")
                .join(task_id)
                .join("result.md"),
            "# Result\ndone.\n",
        );

        reset_lane_git_probe_count();
        let mut agents = FakeAgents::new_idle(&[("w1:p1", "x-buil-cl")]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.recorded, 1);
        assert_eq!(
            report.reclaimed, 1,
            "must reclaim the pane in this same pass"
        );
        assert_eq!(
            lane_git_probe_count(),
            1,
            "reclaim must reuse reconcile's porcelain, not spawn git again"
        );
    }

    #[test]
    fn reclaim_closes_a_clean_recorded_tasks_still_open_pane() {
        let root = temp_dir("sweep-reclaim");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tagent=mv-fixer-1\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );

        // Idle, same agent name on both listings — exactly what
        // `_confirm_reclaim_candidates` requires before a close.
        let mut agents = FakeAgents::new_idle(&[("w1:p1", "mv-fixer-1")]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report,
            SweepReport {
                adopted: Vec::new(),
                in_progress_before: 0,
                in_progress_after: 0,
                recorded: 0,
                reclaimed: 1,
                expired: 0,
                superseded: Vec::new(),
                expired_tasks: Vec::new(),
                awaiting_gone: Vec::new(),
                awaiting_partial: Vec::new(),
                dirty_details: BTreeMap::new(),
                herdr_unavailable: false,
                append_failed: Vec::new(),
                append_error: None,
            }
        );
        assert_eq!(
            agents.list_calls, 2,
            "reclaim must re-probe liveness immediately before closing"
        );
        assert_eq!(agents.closed, vec!["w1:p1".to_string()]);
    }

    #[test]
    fn a_working_pane_is_never_reclaimed_even_though_its_lane_is_clean() {
        // Finding 3 (critic-sweep-board.md): a recorded reviewer/scout
        // dispatched to `main` used to close as soon as its pane id was
        // still listed at all, including WORKING — idle/done on the
        // *first* listing is now a separate, mandatory gate before a
        // second listing is ever taken.
        let root = temp_dir("sweep-working-pane");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-reviewer-aaaaaa\tproject=sandbox\trole=reviewer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tagent=mv-reviewer-1\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-reviewer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-reviewer-aaaaaa\tstatus=blocked\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents {
            panes: vec![FakeAgent {
                pane_id: "w1:p1".to_string(),
                name: Some("mv-reviewer-1".to_string()),
                status: Some(AgentState::Working),
            }],
            list_calls: 0,
            closed: Vec::new(),
            fail_next_probes: 0,
            labels: HashMap::new(),
            cwds: HashMap::new(),
        };
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.reclaimed, 0);
        assert_eq!(
            agents.list_calls, 1,
            "not idle/done on the first listing already excludes it; no re-probe"
        );
    }

    #[test]
    fn a_pane_reused_by_a_different_agent_by_the_second_listing_is_never_reclaimed() {
        // `_confirm_reclaim_candidates`'s same-agent-name check: the pane
        // id alone proves nothing once a second agent could have taken
        // it between listings.
        let root = temp_dir("sweep-reused-pane");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tagent=mv-fixer-1\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );

        struct Rotating {
            calls: usize,
        }
        impl AgentPanes for Rotating {
            fn list(&mut self) -> Vec<LiveAgent> {
                vec![LiveAgent {
                    pane_id: "w1:p1".to_string(),
                }]
            }
            fn close(&mut self, _pane_id: &str) -> bool {
                true
            }
            fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
                self.calls += 1;
                // First listing: this task's own agent, idle. Second
                // listing: a different agent now occupies the pane id.
                let name = if self.calls == 1 {
                    "mv-fixer-1"
                } else {
                    "mv-fixer-2"
                };
                Some(vec![LiveAgentStatus {
                    pane_id: "w1:p1".to_string(),
                    name: Some(name.to_string()),
                    status: Some(AgentState::Idle),
                }])
            }
        }

        let mut agents = Rotating { calls: 0 };
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.reclaimed, 0, "a different agent now holds the pane");
        assert_eq!(agents.calls, 2);
    }

    /// `older` and then `newer`, both dispatched as `demo-scou-cx` and
    /// started in `w1:p1`, the older one with a `done` status and result.
    fn one_pane_used_twice(older: &str, newer: &str) -> tempfile::TempDir {
        let dir = mv_core::test_support::private_tempdir();
        let mut log = String::new();
        for (day, task) in [(1, older), (2, newer)] {
            log.push_str(&format!(
                "2026-01-0{day}T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\tagent=demo-scou-cx\n\
                 2026-01-0{day}T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n"
            ));
        }
        write(&dir.path().join(".multiverse/routing.log"), &log);
        let task_dir = dir.path().join(".multiverse/tasks").join(older);
        write(&task_dir.join("status"), "done");
        write(&task_dir.join("result.md"), "# Result\ndone.\n");
        dir
    }

    /// Card `20261230-b-f84818`. Revert: let `own_agent_is_working` ask by
    /// pane id alone, and the older run stays unrecorded for as long as the
    /// newer one works in the pane.
    #[test]
    fn a_finished_run_is_recorded_while_a_later_one_works_in_its_old_pane() {
        let (older, newer) = ("20260101-scout-aaaaaa", "20260102-scout-bbbbbb");
        for by_sweep in [true, false] {
            let dir = one_pane_used_twice(older, newer);
            let root = dir.path();
            let mut agents = FakeAgents::new_idle(&[("w1:p1", "demo-scou-cx")])
                .with_status("w1:p1", AgentState::Working);
            if by_sweep {
                let report =
                    sweep_project(root, false, 60, &HashMap::new(), now_utc(), &mut agents);
                assert_eq!(report.recorded, 1);
            } else {
                assert_eq!(reconcile_all(root, &mut agents).recorded, [older]);
            }
            let tasks = sweep_tasks(root);
            assert!(tasks[0].recorded && tasks[0].pane_reused, "{:?}", tasks[0]);
            assert!(!tasks[1].recorded && !tasks[1].pane_reused);
            assert!(agents.closed.is_empty());
        }
    }

    /// Card `20261230-b-f84818`: agent names are issued again too, so the
    /// name in the pane does not prove that it is still the finished run's.
    /// Revert: drop `pane_reused` from `SweepTask::own_agent` and from
    /// `reconcile_project_inner`, and both passes close the newer run's idle
    /// pane.
    #[test]
    fn a_finished_run_never_closes_the_pane_of_a_later_one_with_its_name() {
        let (older, newer) = ("20260101-scout-aaaaaa", "20260102-scout-bbbbbb");
        let idle = || FakeAgents::new_idle(&[("w1:p1", "demo-scou-cx")]);

        let dir = one_pane_used_twice(older, newer);
        let mut agents = idle();
        let report = sweep_project(
            dir.path(),
            false,
            60,
            &HashMap::new(),
            now_utc(),
            &mut agents,
        );
        assert_eq!((report.recorded, report.reclaimed), (1, 0));
        assert!(agents.closed.is_empty(), "{:?}", agents.closed);

        let dir = one_pane_used_twice(older, newer);
        let mut agents = idle();
        let outcome = reconcile_project(
            dir.path(),
            ReconcileRequest {
                only_task: None,
                close_panes: true,
                expire_stale: false,
                lease_minutes: 60,
                lease_overrides: &HashMap::new(),
                now: now_utc(),
                require_live: true,
            },
            &mut agents,
            |_, _| true,
        );
        assert_eq!(outcome.recorded, [older]);
        assert_eq!(outcome.closed_panes, 0);
        assert!(agents.closed.is_empty(), "{:?}", agents.closed);
    }

    /// Card `20261230-b-f84818`. Revert: drop the `pane_reused` arm from
    /// `is_awaiting`, and the older run is never closed while the newer one
    /// has the pane.
    #[test]
    fn a_run_that_left_nothing_is_awaiting_once_a_later_one_has_its_pane() {
        let dir = mv_core::test_support::private_tempdir();
        let (older, newer) = ("20260101-scout-aaaaaa", "20260102-scout-bbbbbb");
        let mut log = String::new();
        for task in [older, newer] {
            log.push_str(&format!(
                "2026-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\tagent=demo-scou-cx\n\
                 2026-01-01T00:00:01Z\tevent=pane\ttask={task}\tpane=w1:p1\n"
            ));
        }
        write(&dir.path().join(".multiverse/routing.log"), &log);
        let tasks = sweep_tasks(dir.path());
        let live_name = |_: &str| Some("demo-scou-cx".to_string());
        assert!(is_awaiting(&tasks[0], &live_name));
        assert!(!is_awaiting(&tasks[1], &live_name));
    }

    #[test]
    fn a_pane_never_held_by_this_tasks_own_dispatched_agent_is_never_reclaimed() {
        // The same-agent-name check compares the live pane's name against
        // the *task's own* dispatched `agent=`, never against whatever
        // the first listing happened to show — a first listing that
        // already disagrees with the dispatch record is not evidence of
        // anything, and two listings merely agreeing with *each other*
        // must not be mistaken for agreeing with the dispatched agent.
        let root = temp_dir("sweep-wrong-agent-both-listings");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tagent=mv-fixer-1\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );

        // Both listings agree with each other, idle, but neither is
        // `mv-fixer-1` — the pane was already someone else's before the
        // first listing ever ran.
        let mut agents = FakeAgents::new_idle(&[("w1:p1", "someone-else")]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report.reclaimed, 0,
            "both listings agreeing with each other is not the same as agreeing with the dispatch record"
        );
    }

    #[test]
    fn a_dry_run_previews_the_reclaim_candidate_count_without_closing_anything() {
        // Finding 3: Python's own `apply=False` still returns
        // `reclaimable_panes`'s raw candidate count (before the idle/done
        // confirmation, which only ever gates a real close) — a dry run
        // must preview it too, not report zero unconditionally.
        let root = temp_dir("sweep-dry-run-reclaim");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tagent=mv-fixer-1\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );

        let mut agents = FakeAgents::new_idle(&[("w1:p1", "mv-fixer-1")]);
        let report = sweep_project(&root, true, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.reclaimed, 1, "dry run still previews the candidate");
        assert!(agents.closed.is_empty(), "a dry run never closes a pane");
        assert_eq!(agents.list_calls, 1, "a preview never re-probes to confirm");
    }

    #[test]
    fn a_failed_probe_skips_reconcile_and_reclaim_for_the_whole_pass() {
        // Finding 2: a failed Herdr listing must never be read as "no
        // panes live" — it fails the whole pass open, recording and
        // reclaiming nothing, even though the task below would otherwise
        // be a clean reconcile candidate.
        let root = temp_dir("sweep-probe-failure");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );

        let mut agents = FakeAgents::new(&[]).fail_next(1);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report,
            SweepReport {
                adopted: Vec::new(),
                in_progress_before: 1,
                in_progress_after: 1,
                recorded: 0,
                reclaimed: 0,
                expired: 0,
                superseded: Vec::new(),
                expired_tasks: Vec::new(),
                awaiting_gone: Vec::new(),
                awaiting_partial: Vec::new(),
                dirty_details: BTreeMap::new(),
                herdr_unavailable: true,
                append_failed: Vec::new(),
                append_error: None,
            }
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log.lines().count(),
            2,
            "a failed probe must never let reconcile write anything this pass"
        );
    }

    // -- card 20261218-b-79595e: degraded-state signals -------------------

    fn seed_settled_unrecorded(root: &Path) {
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
    }

    #[test]
    fn a_failed_listing_marks_the_sweep_report_herdr_unavailable() {
        let root = temp_dir("sweep-degraded-herdr");
        seed_settled_unrecorded(&root);
        let mut agents = FakeAgents::new(&[]).fail_next(1);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert!(report.herdr_unavailable);
        assert!(report.append_failed.is_empty());

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert!(
            !report.herdr_unavailable,
            "a pass with a listing is never degraded"
        );
        assert_eq!(report.recorded, 1);
    }

    #[test]
    fn an_injected_append_failure_is_named_not_counted_and_retried_next_pass() {
        let root = temp_dir("sweep-degraded-append");
        seed_settled_unrecorded(&root);
        let log_path = root.join(".multiverse/routing.log");
        let before = std::fs::read_to_string(&log_path).unwrap();

        let report = crate::log::with_append_write_failure(0, || {
            let mut agents = FakeAgents::new(&[]);
            sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents)
        });
        assert_eq!(
            report.append_failed,
            vec!["20250101-fixer-aaaaaa".to_string()]
        );
        assert!(report.append_error.is_some());
        assert_eq!(report.recorded, 0, "a failed append is never counted");
        assert_eq!(report.in_progress_before, 1);
        assert_eq!(report.in_progress_after, 1);
        assert!(!report.herdr_unavailable);
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            before,
            "the failed append must leave the log as it was"
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert!(report.append_failed.is_empty());
        assert!(report.append_error.is_none());
        assert_eq!(
            report.recorded, 1,
            "the next pass records what the failed one owed"
        );
        assert_eq!(report.in_progress_after, 0);
    }

    #[test]
    fn failed_convergence_appends_preserve_candidates_and_retry_the_correct_record_kind() {
        let task = "20000101-builder-aaaaaa";
        let newer = "20000101-builder-bbbbbb";
        for leg in ["blocked-supersede", "awaiting-supersede", "expiry"] {
            let root = temp_dir(leg);
            let branch = format!("multiverse/{task}");
            let mut log = dispatch_line("2000-01-01T00:00:00Z", task, "builder", &branch);
            if leg == "blocked-supersede" {
                log.push_str(&format!(
                    "2000-01-01T00:01:00Z\tevent=result\ttask={task}\tstatus=blocked\tstate=needs-human\trevisions=0\n"
                ));
            }
            if leg != "expiry" {
                log.push_str(&dispatch_line(
                    "2000-01-01T00:02:00Z",
                    newer,
                    "builder",
                    &branch,
                ));
                log.push_str(&format!(
                    "2000-01-01T00:03:00Z\tevent=result\ttask={newer}\tstatus=done\tstate=finished\n"
                ));
            }
            let log_path = root.join(".multiverse/routing.log");
            write(&log_path, &log);
            let sweep = |dry_run| {
                sweep_project(
                    &root,
                    dry_run,
                    60,
                    &HashMap::new(),
                    now_utc(),
                    &mut FakeAgents::new(&[]),
                )
            };
            let preview = crate::log::with_append_write_failure(0, || sweep(true));
            assert!(preview.append_failed.is_empty(), "{leg}");
            let report = crate::log::with_append_write_failure(0, || sweep(false));
            assert_eq!(report.append_failed, vec![task], "{leg}");
            assert!(report.append_error.is_some(), "{leg}");
            assert_eq!(std::fs::read_to_string(&log_path).unwrap(), log, "{leg}");
            assert_eq!(report.expired, 0, "{leg}");
            assert_eq!(report.in_progress_after, report.in_progress_before, "{leg}");
            if leg == "expiry" {
                assert!(!report.expired_tasks[0].recorded);
                assert!(report.expired_tasks[0].append_error.is_some());
            } else {
                assert!(!report.superseded[0].recorded);
                assert!(report.superseded[0].append_error.is_some());
                assert!(
                    report.expired_tasks.is_empty(),
                    "failed supersedes must not fall through to expiry"
                );
            }
            let recovered = sweep(false);
            assert!(recovered.append_failed.is_empty(), "{leg}");
            assert!(recovered.append_error.is_none(), "{leg}");
            let after = std::fs::read_to_string(&log_path).unwrap();
            assert_eq!(after.lines().count(), log.lines().count() + 1, "{leg}");
            let last = after.lines().last().unwrap();
            if leg == "expiry" {
                assert_eq!(recovered.expired, 1);
                assert!(last.contains(&format!("event=result\ttask={task}\tstatus=failed")));
            } else {
                assert!(recovered.superseded[0].recorded, "{leg}");
                let event = if leg == "blocked-supersede" {
                    "supersede"
                } else {
                    "result"
                };
                assert!(
                    last.contains(&format!("event={event}\ttask={task}")),
                    "{last}"
                );
                assert!(last.contains("status=done"), "{last}");
            }
            let again = sweep(false);
            assert!(again.superseded.is_empty(), "{leg}");
            assert!(again.expired_tasks.is_empty(), "{leg}");
            assert_eq!(std::fs::read_to_string(&log_path).unwrap(), after, "{leg}");
        }
    }

    #[test]
    fn a_dry_run_never_reports_an_append_failure() {
        let root = temp_dir("sweep-degraded-dry");
        seed_settled_unrecorded(&root);
        let report = crate::log::with_append_write_failure(0, || {
            let mut agents = FakeAgents::new(&[]);
            sweep_project(&root, true, 60, &HashMap::new(), now_utc(), &mut agents)
        });
        assert!(report.append_failed.is_empty());
        assert_eq!(report.recorded, 1, "a preview still counts the candidate");
    }

    #[test]
    fn reconcile_project_names_the_tasks_a_failed_batch_left_unrecorded() {
        let root = temp_dir("reconcile-degraded-append");
        seed_settled_unrecorded(&root);
        let empty = HashMap::new();
        let request = || ReconcileRequest {
            only_task: None,
            close_panes: false,
            expire_stale: false,
            lease_minutes: 60,
            lease_overrides: &empty,
            now: now_utc(),
            require_live: false,
        };
        let outcome = crate::log::with_append_write_failure(0, || {
            reconcile_project(&root, request(), &mut FakeAgents::new(&[]), |_, _| true)
        });
        let _ = take_reconcile_write_error();
        assert!(outcome.recorded.is_empty());
        assert_eq!(
            outcome.append_failed,
            vec!["20250101-fixer-aaaaaa".to_string()]
        );

        let outcome = reconcile_project(&root, request(), &mut FakeAgents::new(&[]), |_, _| true);
        assert!(outcome.append_failed.is_empty());
        assert_eq!(outcome.recorded, vec!["20250101-fixer-aaaaaa".to_string()]);
    }

    #[test]
    fn routing_retry_marker_round_trips_keeps_since_and_clears() {
        let state = temp_dir("routing-retry-marker");
        assert_eq!(read_routing_retry(&state, "sandbox"), None);
        assert!(!clear_routing_retry(&state, "sandbox").unwrap());

        let first = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let later = OffsetDateTime::from_unix_timestamp(1_700_000_600).unwrap();
        write_routing_retry(
            &state,
            "sandbox",
            &["task-a".to_string()],
            "disk full",
            first,
        )
        .unwrap();
        write_routing_retry(
            &state,
            "sandbox",
            &["task-a".to_string(), "task-b".to_string()],
            "disk still full",
            later,
        )
        .unwrap();
        let marker = read_routing_retry(&state, "sandbox").unwrap();
        assert_eq!(marker.project, "sandbox");
        assert_eq!(
            marker.since,
            format_seconds_utc(first),
            "since survives a rewrite"
        );
        assert_eq!(marker.updated_at, format_seconds_utc(later));
        assert_eq!(marker.tasks, vec!["task-a", "task-b"]);
        assert_eq!(marker.error, "disk still full");
        assert!(routing_retry_path(&state, "sandbox").starts_with(state.join(ROUTING_RETRY_DIR)));

        assert!(clear_routing_retry(&state, "sandbox").unwrap());
        assert_eq!(read_routing_retry(&state, "sandbox"), None);
        assert!(!routing_retry_path(&state, "sandbox").exists());
    }

    /// Card `20261221-b-75433e`: good records on both sides of a damaged
    /// line, a newer-schema record and a CRLF line all survive the task
    /// fold; the skipped lines are counted apart, and the next sequence
    /// stays above the newer record's.
    #[test]
    fn task_fold_keeps_good_records_around_damaged_future_and_crlf_lines() {
        let project = crate::log::tests::TempProject::in_target();
        let log = project.log();
        let when = crate::log::tests::WHEN;
        let damaged = crate::log::encode_versioned(when, 1, "update", &[("project", "p")])
            .unwrap()
            .replace("project=p", "project=q");
        let text = format!(
            "{when}\tevent=dispatch\ttask=t1\tbranch=main\trole=builder\n\
             {damaged}\n\
             {when}\tv=2\tseq=50\tevent=update\tcrc32=00000000\n\
             {when}\tevent=dispatch\ttask=t2\tbranch=main\trole=builder\r\n"
        );
        std::fs::create_dir_all(log.path().parent().unwrap()).unwrap();
        std::fs::write(log.path(), text).unwrap();

        let mut ids: Vec<_> = sweep_tasks(&project.0)
            .into_iter()
            .map(|task| task.task_id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["t1", "t2"]);
        let all = index_records(log.path(), Selector::All).unwrap();
        assert_eq!(count_damaged_records(&all), 2);
        assert_eq!(count_future_version_records(&all), 1);
        let next = log.append_versioned(when, "update", &[]).unwrap();
        assert_eq!(next.seq, Some(51));
    }

    #[test]
    fn sweep_tasks_checked_refuses_unreadable_history() {
        let root = temp_dir("checked-history");
        assert!(sweep_tasks_checked(&root).unwrap().is_empty());
        let path = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&path).unwrap();
        let error = sweep_tasks_checked(&root).unwrap_err();
        assert_eq!(error.path, path);
        assert!(error.to_string().contains("routing history unreadable"));
    }

    // -- finding 4: `expire_awaiting` (lease expiry) ---------------------

    #[test]
    fn a_stranded_awaiting_task_past_its_lease_is_recorded_failed() {
        let root = temp_dir("sweep-expire-awaiting");
        write(
            &root.join(".multiverse/routing.log"),
            "2000-01-01T00:00:00+00:00\tevent=dispatch\ttask=20000101-fixer-aaaaaa\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tbranch=main\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.expired, 1);
        assert_eq!(report.in_progress_before, 1);
        assert_eq!(
            report.in_progress_after, 0,
            "card 20261105-b-e66235: a task this same apply pass just lease-expired must \
             leave the in-progress tally, not linger in it until the next sweep"
        );

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let last = log.lines().last().unwrap();
        assert!(last.contains("task=20000101-fixer-aaaaaa"));
        assert!(last.contains("status=failed"));
        assert!(
            last.contains("state=abandoned: pane gone, no status file, lease expired after 60m")
        );
    }

    #[test]
    fn an_awaiting_task_not_yet_past_its_lease_is_left_alone() {
        let root = temp_dir("sweep-expire-fresh");
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{now}\tevent=dispatch\ttask=20990101-fixer-aaaaaa\tbranch=main\trole=fixer\n",
                now = mv_core::time::format_seconds_utc(now_utc()),
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.expired, 0);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "a fresh AWAITING task is untouched");
    }

    #[test]
    fn a_per_account_lease_override_shortens_the_window() {
        let root = temp_dir("sweep-expire-override");
        // Only 10 minutes old — past a 5-minute override, not past the
        // 60-minute fleet default.
        let dispatched = now_utc() - time::Duration::minutes(10);
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{when}\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\taccount=tight-seat\n",
                when = mv_core::time::format_seconds_utc(dispatched),
            ),
        );

        let mut overrides = HashMap::new();
        overrides.insert("tight-seat".to_string(), 5u32);
        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &overrides, now_utc(), &mut agents);
        assert_eq!(
            report.expired, 1,
            "the account's own 5-minute override must apply, not the 60-minute fleet default"
        );
    }

    #[test]
    fn host_sleep_is_subtracted_from_elapsed_before_the_lease_gate_critic_h1() {
        // 65 minutes of raw wall clock past a 60-minute lease would expire
        // this task on its own; 10 minutes of host sleep brings the
        // *effective* elapsed down to 55 minutes, still under the lease.
        let root = temp_dir("sweep-expire-sleep-saved");
        let dispatched = now_utc() - time::Duration::minutes(65);
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{when}\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n",
                when = mv_core::time::format_seconds_utc(dispatched),
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let (report, _) = sweep_project_with_tasks(
            &root,
            false,
            60,
            &HashMap::new(),
            now_utc(),
            10,
            &mut agents,
        );
        assert_eq!(
            report.expired, 0,
            "10 minutes of host sleep must be subtracted from the 65-minute raw gap, \
             leaving 55 minutes — still under the 60-minute lease"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "nothing must be recorded this pass");
    }

    #[test]
    fn host_sleep_never_saves_a_task_once_truly_past_lease_critic_h1() {
        // 10 minutes of sleep is not enough to save a task 90 minutes past
        // dispatch against a 60-minute lease (80 minutes effective).
        let root = temp_dir("sweep-expire-sleep-not-enough");
        let dispatched = now_utc() - time::Duration::minutes(90);
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{when}\tevent=dispatch\ttask=20260101-fixer-bbbbbb\tbranch=main\trole=fixer\n",
                when = mv_core::time::format_seconds_utc(dispatched),
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let (report, _) = sweep_project_with_tasks(
            &root,
            false,
            60,
            &HashMap::new(),
            now_utc(),
            10,
            &mut agents,
        );
        assert_eq!(
            report.expired, 1,
            "80 effective minutes is still past the 60-minute lease"
        );
    }

    #[test]
    fn a_status_file_in_the_lane_worktree_defers_expiry_even_unparseable_critic_h2() {
        // The lane worktree (not main) holds a status file written after
        // dispatch — garbage content, the shape a truncating `echo` leaves
        // mid-write. Python's `_has_current_status_file` only asks whether
        // something current was written, never what it says; a lease-expiry
        // pass that only looked at main would supersede a lane that
        // actually finished.
        let root = temp_dir("sweep-expire-lane-status");
        let dispatched = now_utc() - time::Duration::minutes(90);
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{when}\tevent=dispatch\ttask=20260101-fixer-cccccc\tbranch=multiverse/20260101-fixer-cccccc\trole=fixer\n",
                when = mv_core::time::format_seconds_utc(dispatched),
            ),
        );
        write(
            &root
                .join(".multiverse/worktrees/20260101-fixer-cccccc/.multiverse/tasks/20260101-fixer-cccccc/status"),
            "don",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report.expired, 0,
            "a current status file in the lane worktree must defer expiry, even one that \
             does not parse as done/blocked/failed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log.lines().count(),
            1,
            "nothing must be recorded while the lane's own status is current"
        );
    }

    #[test]
    fn expire_awaiting_is_idempotent_under_a_duplicate_manual_append_critic_m1() {
        // Simulates two reconcilers racing the same stranded task: by the
        // time `expire_awaiting` goes to record it, something else (another
        // process, in the real race) has already appended a usable result.
        // `append_outcome_if_absent`'s read-check-append must see that and
        // record nothing a second time.
        let root = temp_dir("sweep-expire-idempotent");
        write(
            &root.join(".multiverse/routing.log"),
            "2000-01-01T00:00:00+00:00\tevent=dispatch\ttask=20000101-fixer-dddddd\tbranch=main\trole=fixer\n\
             2000-01-01T00:01:00+00:00\tevent=result\ttask=20000101-fixer-dddddd\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        let tasks = sweep_tasks(&root);
        // `sweep_tasks` already folds the winning result, so synthesize the
        // stale AWAITING view `expire_awaiting` itself would have seen at
        // snapshot time, ahead of the race.
        let stale_task = SweepTask {
            recorded: false,
            file_status: None,
            ..tasks[0].clone()
        };
        let live_name = |_: &str| None;
        let expiries = expire_awaiting(
            &root,
            std::slice::from_ref(&stale_task),
            60,
            &HashMap::new(),
            now_utc(),
            0,
            true,
            &live_name,
        );
        assert_eq!(
            expiries.len(),
            1,
            "the stale snapshot still looks AWAITING and produces a determination"
        );
        assert!(
            !expiries[0].recorded,
            "a usable result already in the log must veto the write, not duplicate it"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log.lines()
                .filter(|line| line.contains("event=result"))
                .count(),
            1,
            "exactly one result line must survive the race, never two"
        );
    }

    #[test]
    fn a_dry_run_previews_expiry_without_writing_anything() {
        let root = temp_dir("sweep-expire-dry-run");
        write(
            &root.join(".multiverse/routing.log"),
            "2000-01-01T00:00:00+00:00\tevent=dispatch\ttask=20000101-fixer-aaaaaa\tbranch=main\trole=fixer\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, true, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.expired, 1, "a dry run still previews the count");
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "a dry run never writes anything");
    }

    #[test]
    fn an_awaiting_task_with_a_partial_result_names_the_file_instead_of_the_generic_lease_reason() {
        let root = temp_dir("sweep-expire-partial-result");
        write(
            &root.join(".multiverse/routing.log"),
            "2000-01-01T00:00:00+00:00\tevent=dispatch\ttask=20000101-fixer-aaaaaa\tbranch=main\trole=fixer\n",
        );
        write(
            &root.join(".multiverse/tasks/20000101-fixer-aaaaaa/result.md"),
            "# Result\nfindings before the pane vanished.\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.expired, 1);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let last = log.lines().last().unwrap();
        assert!(
            last.contains(
                "state=abandoned: pane gone, partial result kept at .multiverse/tasks/20000101-fixer-aaaaaa/result.md"
            ),
            "got: {last}"
        );
    }

    #[test]
    fn a_lane_this_helper_cannot_prove_clean_is_never_reclaimed() {
        // The lane directory exists but is not a git repository, so
        // `lane_porcelain` cannot answer either way — unreadable, not
        // "clean", which must never be read as reclaimable (unlike a
        // lane directory that is simply absent, which trivially is).
        let root = temp_dir("sweep-owned-lane");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-bbbbbb\tproject=sandbox\trole=fixer\taccount=old-seat\tpool=old:test\toutcome=chain-primary\treason=\tagent=mv-fixer-1\tbranch=multiverse/20250101-fixer-bbbbbb\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-bbbbbb\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-bbbbbb\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-bbbbbb/status"),
            "done",
        );
        std::fs::create_dir_all(root.join(".multiverse/worktrees/20250101-fixer-bbbbbb")).unwrap();

        let mut agents = FakeAgents::new_idle(&[("w1:p1", "mv-fixer-1")]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.reclaimed, 0);
        assert_eq!(agents.list_calls, 1, "no clean candidate means no re-probe");
    }

    #[test]
    fn zero_tasks_still_probes_live_panes_once_but_changes_nothing() {
        let root = temp_dir("sweep-empty");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report, SweepReport::default());
        assert_eq!(agents.list_calls, 1);
    }

    #[test]
    fn reconcile_settled_records_a_finished_but_unlogged_task() {
        let root = temp_dir("reconcile-settled");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let written = reconcile_settled(&root, None, &mut agents);
        assert_eq!(written, vec!["20250101-fixer-aaaaaa".to_string()]);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log
            .lines()
            .last()
            .unwrap()
            .contains("event=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=reconciled"));
    }

    #[test]
    fn reconcile_settled_records_a_done_task_with_no_result_md_at_all() {
        // Scout `20261117-scout-9c0832` rank 2: a `done` status file with
        // no `result.md` behind it used to be unrecordable by any command,
        // including `--reconcile` itself, despite the CLI's own message
        // claiming `--reconcile` would fix it. `is_tasks_reconcile_candidate`
        // must now treat this as a candidate and record it as `done`,
        // tagged `done-without-result` rather than the ordinary
        // `reconciled` state.
        let root = temp_dir("reconcile-settled-no-result");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        // Deliberately no result.md written at all.

        let mut agents = FakeAgents::new(&[]);
        let written = reconcile_settled(&root, None, &mut agents);
        assert_eq!(
            written,
            vec!["20250101-fixer-aaaaaa".to_string()],
            "a done task with no result.md must still be recorded, not silently skipped"
        );

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.lines().last().unwrap().contains(
            "event=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=done-without-result"
        ));
    }

    #[test]
    fn reconcile_settled_records_a_done_task_with_an_empty_result_md() {
        // Same gap as the missing-file case above, but for a `result.md`
        // that exists and is empty/whitespace-only — `has_usable_result`
        // treats both the same way, so `--reconcile` must too.
        let root = temp_dir("reconcile-settled-empty-result");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "   \n",
        );

        let mut agents = FakeAgents::new(&[]);
        let written = reconcile_settled(&root, None, &mut agents);
        assert_eq!(written, vec!["20250101-fixer-aaaaaa".to_string()]);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.lines().last().unwrap().contains(
            "event=result\ttask=20250101-fixer-aaaaaa\tstatus=done\tstate=done-without-result"
        ));
    }

    #[test]
    fn sweep_project_still_skips_a_done_task_with_no_usable_result() {
        // `is_reconcile_candidate` (sweep's own automatic reconcile leg,
        // distinct from `tasks --reconcile`'s `is_tasks_reconcile_candidate`)
        // must keep its existing behavior: this fix is scoped to the
        // explicit `--reconcile` path only, never sweep's unattended one.
        let root = temp_dir("sweep-done-without-result-unchanged");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        // Deliberately no result.md written at all.

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(
            report.recorded, 0,
            "sweep's own automatic reconcile must still leave this task unrecorded"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("state=done-without-result") && !log.contains("state=reconciled"),
            "sweep must not have written any outcome for this task: {log:?}"
        );
    }

    #[test]
    fn reconcile_settled_with_a_task_filter_ignores_every_other_candidate() {
        let root = temp_dir("reconcile-settled-filtered");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=dispatch\ttask=20260101-fixer-bbbbbb\tbranch=main\trole=fixer\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-bbbbbb/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-bbbbbb/result.md"),
            "# Result\ndone.\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let written = reconcile_settled(&root, Some("20260101-fixer-bbbbbb"), &mut agents);
        assert_eq!(written, vec!["20260101-fixer-bbbbbb".to_string()]);

        let tasks = sweep_tasks(&root);
        let a = tasks
            .iter()
            .find(|t| t.task_id == "20260101-fixer-aaaaaa")
            .unwrap();
        assert!(!a.recorded, "the unnamed candidate must be left alone");
    }

    // -- `close_stranded`/`reclaimable_panes` ----------------------------

    /// `root` itself as the git repo `branch_disposition`'s reads run
    /// against — the shared checkout, on `main`, never a live worktree.
    fn init_main_repo(root: &Path) {
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.email", "main@example.invalid"]);
        git(root, &["config", "user.name", "Main Test"]);
        write(&root.join("README"), "seed\n");
        git(root, &["add", "README"]);
        git(root, &["commit", "-q", "-m", "seed"]);
    }

    /// Branches `multiverse/<lane>` off `main`'s current tip and records
    /// its cut point under `refs/multiverse/base/<lane>`, the same ref
    /// `Worktrees::create` writes — leaves `main` checked out.
    fn create_lane_branch(root: &Path, lane: &str) {
        let base = git_stdout(root, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        git(root, &["branch", &format!("multiverse/{lane}"), &base]);
        git(
            root,
            &["update-ref", &format!("refs/multiverse/base/{lane}"), &base],
        );
    }

    fn commit_on_branch(root: &Path, branch: &str, file: &str, content: &str) {
        git(root, &["checkout", "-q", branch]);
        write(&root.join(file), content);
        git(root, &["add", file]);
        git(root, &["commit", "-q", "-m", &format!("work on {branch}")]);
        git(root, &["checkout", "-q", "main"]);
    }

    fn dispatch_line(when: &str, task: &str, role: &str, branch: &str) -> String {
        format!("{when}\tevent=dispatch\ttask={task}\tbranch={branch}\trole={role}\n")
    }

    #[test]
    fn close_stranded_records_a_landed_branch_as_done() {
        let root = temp_dir("close-stranded-landed");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-fixer-aaaaaa");
        commit_on_branch(&root, "multiverse/20260101-fixer-aaaaaa", "work.txt", "a\n");
        git(
            &root,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge lane",
                "multiverse/20260101-fixer-aaaaaa",
            ],
        );
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-fixer-aaaaaa",
                "fixer",
                "multiverse/20260101-fixer-aaaaaa",
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Done);
        assert_eq!(closures[0].state, RECONCILED_BY_MERGE);
        assert!(closures[0].recorded);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("event=result\ttask=20260101-fixer-aaaaaa\tstatus=done"));

        // A second pass sees the outcome it just wrote and leaves it alone.
        let again = close_stranded(&root, true, &mut agents);
        assert!(again.is_empty(), "a recorded task is no longer AWAITING");
    }

    #[test]
    fn landed_by_patch_id_recognizes_cherry_picks_and_empty_commits() {
        for empty in [false, true] {
            let root = empty_stranded_branch();
            let branch = "multiverse/20260101-builder-aaaaaa";
            if empty {
                git(&root, &["checkout", "-q", branch]);
                git(
                    &root,
                    &["commit", "--allow-empty", "-q", "-m", "empty lane commit"],
                );
                git(&root, &["checkout", "-q", "main"]);
            } else {
                commit_on_branch(&root, branch, "work.txt", "patch\n");
                commit_on_branch(&root, "main", "other.txt", "moved trunk\n");
                git(&root, &["cherry-pick", branch]);
            }
            assert!(landed_by_patch_id(&root, branch).unwrap());
            assert_eq!(
                branch_disposition(&root, "20260101-builder-aaaaaa")
                    .unwrap()
                    .0,
                BranchVerdict::Landed
            );
        }
    }

    /// A `git cherry` cut off early leaves a lane in a large repository
    /// unreadable for ever, so it needs the same deadline as `worktrees`' own
    /// patch-id check. Every other read keeps the one [`proc::git_timeout`]
    /// gives it. Revert: read any of them within `quick_git_timeout`.
    #[test]
    fn landed_by_patch_id_gives_git_cherry_the_long_deadline() {
        use crate::worktrees::GIT_DEADLINES;
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        let lane = "20260101-builder-cccccc";
        let branch = format!("multiverse/{lane}");
        init_main_repo(root);
        create_lane_branch(root, lane);
        commit_on_branch(root, &branch, "work.txt", "c\n");
        // Moves `main` on first, so the picked commit gets a new sha.
        commit_on_branch(root, "main", "other.txt", "o\n");
        git(root, &["cherry-pick", &branch]);

        let assert_deadlines = |expected: &[(&str, Duration)]| {
            let calls = GIT_DEADLINES.with(std::cell::RefCell::take);
            let calls: Vec<_> = calls.iter().map(|(name, t)| (name.as_str(), *t)).collect();
            assert_eq!(calls, expected);
        };
        let rev_parse = ("rev-parse", proc::GIT_TIMEOUT);
        let rev_list = ("rev-list", proc::GIT_TIMEOUT);
        let log = ("log", proc::GIT_TIMEOUT);
        let ancestry = ("merge-base", proc::GIT_TIMEOUT);
        let cherry = ("cherry", proc::LONG_GIT_TIMEOUT);

        GIT_DEADLINES.with(std::cell::RefCell::take);
        assert!(landed_by_patch_id(root, &branch).unwrap());
        assert_deadlines(&[cherry]);
        let verdict = || branch_disposition(root, lane).unwrap().0;
        assert_eq!(verdict(), BranchVerdict::Landed);
        assert_deadlines(&[rev_parse, rev_parse, rev_list, cherry]);
        assert!(!zero_diff_vs_first_parent(root, &branch).unwrap());
        assert_deadlines(&[rev_parse]);
        landing_sha(root, lane, None).unwrap();
        assert_deadlines(&[rev_parse; 3]);

        // Once the branch is pruned, only the history can say.
        git(root, &["branch", "-D", &branch]);
        assert_eq!(verdict(), BranchVerdict::Gone);
        assert_deadlines(&[rev_parse, rev_parse, log, rev_parse, rev_parse, log]);
        let merged = format!("refs/multiverse/merged/{lane}");
        git(root, &["update-ref", &merged, "main"]);
        assert_eq!(verdict(), BranchVerdict::Landed);
        assert_deadlines(&[rev_parse, rev_parse, rev_parse, ancestry]);
    }

    /// A project directory that is not a git repository has no branches, so
    /// its stranded writer is recorded without starting `git`. One whose
    /// `.git` exists but cannot be read stays unrecorded. Revert: drop either
    /// `checked_has_git` check and the first half fails; skip on any `.git`
    /// that does not resolve and the second does.
    #[test]
    fn close_stranded_reads_no_branch_in_a_project_without_git() {
        use crate::worktrees::GIT_DEADLINES;
        let task = "20260101-builder-aaaaaa";
        let project = |tag: &str| {
            let root = temp_dir(tag);
            let branch = format!("multiverse/{task}");
            let line = dispatch_line("2026-01-01T00:00:00+00:00", task, "builder", &branch);
            write(&root.join(".multiverse/routing.log"), &line);
            root
        };
        let recorded = format!("event=result\ttask={task}");

        let root = project("close-stranded-no-git");
        GIT_DEADLINES.with(std::cell::RefCell::take);
        assert_eq!(merged_evidence(&root, task), None);
        let closures = close_stranded(&root, true, &mut FakeAgents::new(&[]));
        let calls = GIT_DEADLINES.with(std::cell::RefCell::take);
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(closures.len(), 1, "{closures:?}");
        assert_eq!(closures[0].state, UNKNOWN_NEEDS_HUMAN, "{closures:?}");
        assert!(closures[0].recorded, "{closures:?}");
        assert!(routing_log(&root).contains(&recorded));

        for broken_link in [false, true] {
            let root = project("close-stranded-broken-git");
            let dot_git = root.join(".git");
            if broken_link {
                std::os::unix::fs::symlink("missing", &dot_git).unwrap();
            } else {
                write(&dot_git, "gitdir: missing\n");
            }
            let closures = close_stranded(&root, true, &mut FakeAgents::new(&[]));
            assert_eq!(closures.len(), 1, "{closures:?}");
            assert_eq!(closures[0].state, LANE_UNREADABLE, "{closures:?}");
            assert!(!closures[0].recorded, "{closures:?}");
            assert!(!routing_log(&root).contains(&recorded));
        }
    }

    /// Finding A15: a pruned lane's landing is proven by the ref every merge
    /// records, or by our own merge subject, on a trunk of any name.
    #[test]
    fn a_pruned_lane_landing_is_found_by_merged_ref_or_merge_subject_on_any_trunk() {
        for trunk in ["main", "trunk"] {
            for record_ref in [true, false] {
                let dir = mv_core::test_support::private_tempdir();
                let root = dir.path();
                let lane = "20260101-builder-aaaaaa";
                let branch = format!("multiverse/{lane}");
                init_main_repo(root);
                create_lane_branch(root, lane);
                commit_on_branch(root, &branch, "work.txt", "a\n");
                git(root, &["branch", "-m", "main", trunk]);
                let subject = format!("Merge lane {lane}");
                git(root, &["merge", "--no-ff", "-q", "-m", &subject, &branch]);
                let merged = format!("refs/multiverse/merged/{lane}");
                if record_ref {
                    git(root, &["update-ref", &merged, &branch]);
                }
                git(root, &["branch", "-D", &branch]);

                let (verdict, evidence) = branch_disposition(root, lane).unwrap();
                assert_eq!(verdict, BranchVerdict::Landed, "{trunk}: {evidence}");
                assert_eq!(
                    evidence.contains("merged tip"),
                    record_ref,
                    "{trunk}: {evidence}"
                );
                // A longer id that this one is a prefix of never matches.
                assert_eq!(
                    branch_disposition(root, "20260101-builder-aaaaa")
                        .unwrap()
                        .0,
                    BranchVerdict::Gone
                );
            }
        }
    }

    /// Finding A15: a recorded tip the trunk does not contain proves nothing.
    #[test]
    fn a_merged_ref_outside_the_trunk_is_not_landing_evidence() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        let lane = "20260101-builder-bbbbbb";
        let branch = format!("multiverse/{lane}");
        init_main_repo(root);
        create_lane_branch(root, lane);
        commit_on_branch(root, &branch, "work.txt", "b\n");
        let merged = format!("refs/multiverse/merged/{lane}");
        git(root, &["update-ref", &merged, &branch]);
        git(root, &["branch", "-D", &branch]);
        assert_eq!(
            branch_disposition(root, lane).unwrap().0,
            BranchVerdict::Gone
        );
    }

    #[test]
    fn close_stranded_records_an_unmerged_branch_as_abandoned_unmerged() {
        let root = temp_dir("close-stranded-unmerged");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-fixer-bbbbbb");
        commit_on_branch(&root, "multiverse/20260101-fixer-bbbbbb", "work.txt", "b\n");
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-fixer-bbbbbb",
                "fixer",
                "multiverse/20260101-fixer-bbbbbb",
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, false, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Failed);
        assert_eq!(closures[0].state, ABANDONED_UNMERGED);
        assert!(!closures[0].recorded, "a dry run must never write");

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=result"), "a dry run must never write");
    }

    #[test]
    fn close_stranded_records_an_empty_clean_branch_as_abandoned_empty_lane() {
        let root = temp_dir("close-stranded-empty-clean");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-fixer-cccccc");
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-fixer-cccccc",
                "fixer",
                "multiverse/20260101-fixer-cccccc",
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Failed);
        assert_eq!(closures[0].state, ABANDONED_EMPTY_LANE);
    }

    /// Card `20261229-b-b74759`: an empty branch whose lane `git` could not
    /// read is not known to be empty, so it is never recorded as abandoned.
    /// The lanes after it still are, one of them with its directory gone, and
    /// a later pass decides it. Revert: drop the `lane_status_unknown` check
    /// from `close_stranded`.
    #[test]
    fn close_stranded_leaves_an_empty_lane_git_cannot_read_unrecorded() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::close_stranded_leaves_an_empty_lane_git_cannot_read_unrecorded",
                dir.path(),
            );
            return;
        };
        let unreadable = "20260101-fixer-aaaaaa";
        let clean = "20260101-fixer-bbbbbb";
        let gone = "20260101-fixer-cccccc";
        let project = || {
            let root = temp_dir("close-stranded-unreadable");
            init_main_repo(&root);
            let mut log = String::new();
            for task in [unreadable, clean, gone] {
                create_lane_branch(&root, task);
                if task != gone {
                    init_git_lane(&root.join(".multiverse/worktrees").join(task));
                }
                log.push_str(&dispatch_line(
                    "2026-01-01T00:00:00+00:00",
                    task,
                    "fixer",
                    &format!("multiverse/{task}"),
                ));
            }
            write(&root.join(".multiverse/routing.log"), &log);
            root
        };
        let pass = |root: &Path| close_stranded(root, true, &mut FakeAgents::new(&[]));
        while_a_lane_is_unreadable(&fake, unreadable, project, pass, |root, closures, why| {
            assert_eq!(closures.len(), 3, "{why}: {closures:?}");
            for closure in &closures {
                if closure.task_id == unreadable {
                    assert_eq!(closure.state, LANE_UNREADABLE, "{why}");
                    assert!(!closure.recorded, "{why}");
                    assert!(closure.evidence.starts_with(why), "{}", closure.evidence);
                } else {
                    assert_eq!(closure.state, ABANDONED_EMPTY_LANE, "{why}");
                    assert!(closure.recorded, "{why}: {closure:?}");
                }
            }
            let recorded = format!("event=result\ttask={unreadable}");
            assert!(!routing_log(root).contains(&recorded), "{why}");

            let later = pass(root);
            assert_eq!(later.len(), 1, "{why}: {later:?}");
            assert_eq!(later[0].task_id, unreadable);
            assert_eq!(later[0].state, ABANDONED_EMPTY_LANE);
            assert!(later[0].recorded, "{why}");
        });
    }

    /// A project-repository read can fail independently of a clean lane's
    /// status. The bad lane stays AWAITING, another lane closes in this same
    /// pass, and a later pass records the bad lane once Git answers again.
    fn check_stranded_branch_read(
        fake: &Path,
        query: &str,
        project: impl Fn() -> TempDir,
        expected_state: &str,
    ) {
        use crate::worktrees::test_support;
        let unreadable = "20260101-builder-aaaaaa";
        let readable = "20260101-builder-bbbbbb";
        for hang in [false, true] {
            let root = project();
            create_lane_branch(&root, readable);
            init_git_lane(&root.join(".multiverse/worktrees").join(readable));
            let log = [unreadable, readable]
                .map(|task| {
                    dispatch_line(
                        "2026-01-01T00:00:00+00:00",
                        task,
                        "builder",
                        &format!("multiverse/{task}"),
                    )
                })
                .concat();
            write(&root.join(".multiverse/routing.log"), &log);
            let pass = || {
                let error = branch_disposition(&root, unreadable).unwrap_err();
                assert_eq!(error.timed_out(), hang, "{query}: {error}");
                assert_eq!(merged_evidence(&root, unreadable), None, "{query}");
                let mut tasks = sweep_tasks(&root);
                assert!(auto_supersede(&root, &mut tasks, true, &|_| None).is_empty());
                close_stranded(&root, true, &mut FakeAgents::new(&[]))
            };
            let closures = if hang {
                test_support::while_git_hangs_for(fake, query, Duration::from_secs(2), pass)
            } else {
                test_support::while_git_fails(fake, query, pass)
            };
            assert_eq!(closures.len(), 2, "{query}: {closures:?}");
            let bad = closures.iter().find(|c| c.task_id == unreadable).unwrap();
            assert_eq!(bad.state, LANE_UNREADABLE, "{query}: {bad:?}");
            assert_eq!(bad.status, TaskStatus::Blocked);
            assert!(!bad.recorded, "{query}");
            assert!(bad.evidence.contains("branch state could not be read"));
            assert!(bad.evidence.contains("--close-stranded again"));
            assert!(
                bad.evidence.contains(if hang {
                    "did not finish"
                } else {
                    "fake git failure"
                }),
                "{query}: {}",
                bad.evidence
            );
            let good = closures.iter().find(|c| c.task_id == readable).unwrap();
            assert_eq!(good.state, ABANDONED_EMPTY_LANE, "{query}: {good:?}");
            assert!(good.recorded, "{query}");
            let recorded = format!("event=result\ttask={unreadable}");
            assert!(!routing_log(&root).contains(&recorded), "{query}");

            let later = close_stranded(&root, true, &mut FakeAgents::new(&[]));
            assert_eq!(later.len(), 1, "{query}: {later:?}");
            assert_eq!(later[0].task_id, unreadable);
            assert_eq!(later[0].state, expected_state, "{query}: {later:?}");
            assert!(later[0].recorded, "{query}");
            assert!(routing_log(&root).contains(&recorded), "{query}");
        }
    }

    fn empty_stranded_branch() -> TempDir {
        let root = temp_dir("stranded-branch-read");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-builder-aaaaaa");
        init_git_lane(&root.join(".multiverse/worktrees/20260101-builder-aaaaaa"));
        root
    }

    /// Revert: collapse the branch ref error to false and this records Gone.
    #[test]
    fn close_stranded_keeps_failed_or_hung_branch_ref_reads_unrecorded() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::close_stranded_keeps_failed_or_hung_branch_ref_reads_unrecorded",
                dir.path(),
            );
            return;
        };
        check_stranded_branch_read(
            &fake,
            "*rev-parse --verify --quiet refs/heads/multiverse/20260101-builder-aaaaaa",
            empty_stranded_branch,
            ABANDONED_EMPTY_LANE,
        );
    }

    /// Revert: fall back to HEAD on a base-ref error and this records Empty.
    #[test]
    fn close_stranded_keeps_failed_or_hung_base_ref_reads_unrecorded() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::close_stranded_keeps_failed_or_hung_base_ref_reads_unrecorded",
                dir.path(),
            );
            return;
        };
        check_stranded_branch_read(
            &fake,
            "*rev-parse --verify --quiet refs/multiverse/base/20260101-builder-aaaaaa",
            empty_stranded_branch,
            ABANDONED_EMPTY_LANE,
        );
    }

    /// Revert: read a failed rev-list as zero and this records Empty.
    #[test]
    fn close_stranded_keeps_failed_or_hung_rev_list_reads_unrecorded() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::close_stranded_keeps_failed_or_hung_rev_list_reads_unrecorded",
                dir.path(),
            );
            return;
        };
        check_stranded_branch_read(
            &fake,
            "*rev-list --count refs/multiverse/base/20260101-builder-aaaaaa..multiverse/20260101-builder-aaaaaa",
            empty_stranded_branch,
            ABANDONED_EMPTY_LANE,
        );
    }

    /// Every remaining read behind disposition propagates failure rather than
    /// letting a later read invent a verdict.
    #[test]
    fn close_stranded_keeps_other_failed_or_hung_history_reads_unrecorded() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::close_stranded_keeps_other_failed_or_hung_history_reads_unrecorded",
                dir.path(),
            );
            return;
        };
        let lane = "20260101-builder-aaaaaa";
        let branch = format!("multiverse/{lane}");
        for query in [
            "*cherry HEAD multiverse/20260101-builder-aaaaaa",
            "*rev-parse *^{tree}*",
            "*rev-list --count HEAD..multiverse/20260101-builder-aaaaaa",
        ] {
            check_stranded_branch_read(
                &fake,
                query,
                || {
                    let root = empty_stranded_branch();
                    commit_on_branch(&root, &branch, "work.txt", "unique work\n");
                    root
                },
                ABANDONED_UNMERGED,
            );
        }
        for query in [
            "*rev-parse --verify --quiet refs/multiverse/merged/20260101-builder-aaaaaa",
            "*log HEAD --merges *",
            "*rev-parse --verify --quiet refs/multiverse/base/20260101-builder-aaaaaa",
            "*log HEAD --fixed-strings --grep=Task: 20260101-builder-aaaaaa *",
        ] {
            check_stranded_branch_read(
                &fake,
                query,
                || {
                    let root = empty_stranded_branch();
                    git(&root, &["branch", "-d", &branch]);
                    root
                },
                UNKNOWN_NEEDS_HUMAN,
            );
        }
        // A failed ancestry read must not fall through to the matching
        // merge subject, which would otherwise still prove this lane landed.
        check_stranded_branch_read(
            &fake,
            "*merge-base --is-ancestor *",
            || {
                let root = empty_stranded_branch();
                commit_on_branch(&root, &branch, "work.txt", "landed work\n");
                git(
                    &root,
                    &[
                        "merge",
                        "--no-ff",
                        "-q",
                        "-m",
                        &format!("Merge lane {lane}"),
                        &branch,
                    ],
                );
                git(
                    &root,
                    &[
                        "update-ref",
                        &format!("refs/multiverse/merged/{lane}"),
                        &branch,
                    ],
                );
                git(&root, &["branch", "-d", &branch]);
                root
            },
            RECONCILED_BY_MERGE,
        );
    }

    /// The trailer path's ancestry check must propagate failures too,
    /// even when the exact Task trailer otherwise names a landed lane.
    #[test]
    fn close_stranded_keeps_failed_or_hung_trailer_ancestry_unrecorded() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::close_stranded_keeps_failed_or_hung_trailer_ancestry_unrecorded",
                dir.path(),
            );
            return;
        };
        check_stranded_branch_read(
            &fake,
            "*merge-base --is-ancestor *",
            || {
                let root = empty_stranded_branch();
                git(
                    &root,
                    &["branch", "-d", "multiverse/20260101-builder-aaaaaa"],
                );
                git(
                    &root,
                    &[
                        "commit",
                        "--allow-empty",
                        "-q",
                        "-m",
                        "landed work\n\nTask: 20260101-builder-aaaaaa",
                    ],
                );
                root
            },
            RECONCILED_BY_MERGE,
        );
    }

    #[test]
    fn branch_disposition_keeps_the_head_fallback_for_lanes_without_a_base_ref() {
        let root = empty_stranded_branch();
        let lane = "20260101-builder-aaaaaa";
        let branch = format!("multiverse/{lane}");
        git(
            &root,
            &["update-ref", "-d", &format!("refs/multiverse/base/{lane}")],
        );
        assert_eq!(
            branch_disposition(&root, lane).unwrap().0,
            BranchVerdict::Empty
        );
        commit_on_branch(&root, &branch, "work.txt", "legacy lane\n");
        assert_eq!(
            branch_disposition(&root, lane).unwrap().0,
            BranchVerdict::NotLanded
        );
    }

    #[test]
    fn close_stranded_records_an_empty_dirty_branch_as_stranded_uncommitted_work() {
        let root = temp_dir("close-stranded-empty-dirty");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-fixer-dddddd");
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-fixer-dddddd",
                "fixer",
                "multiverse/20260101-fixer-dddddd",
            ),
        );
        let lane = root.join(".multiverse/worktrees/20260101-fixer-dddddd");
        std::fs::create_dir_all(&lane).unwrap();
        git(&lane, &["init", "-q", "-b", "main"]);
        git(&lane, &["config", "user.email", "lane@example.invalid"]);
        git(&lane, &["config", "user.name", "Lane Test"]);
        std::fs::write(lane.join("uncommitted.txt"), "dirty\n").unwrap();

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Blocked);
        assert_eq!(closures[0].state, STRANDED_UNCOMMITTED_WORK);
        assert!(closures[0].evidence.contains("uncommitted.txt"));
    }

    #[test]
    fn close_stranded_records_a_missing_branch_as_unknown_needs_human() {
        let root = temp_dir("close-stranded-gone");
        init_main_repo(&root);
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-fixer-eeeeee",
                "fixer",
                "multiverse/20260101-fixer-eeeeee",
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Blocked);
        assert_eq!(closures[0].state, UNKNOWN_NEEDS_HUMAN);
    }

    #[test]
    fn close_stranded_records_a_non_writing_role_as_no_branch_expected() {
        let root = temp_dir("close-stranded-read-only-role");
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-explorer-ffffff",
                "explorer",
                "",
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Failed);
        assert_eq!(closures[0].state, NO_BRANCH_EXPECTED);
    }

    #[test]
    fn close_stranded_records_a_leftover_result_md_as_abandoned_partial_result() {
        let root = temp_dir("close-stranded-partial-result");
        write(
            &root.join(".multiverse/routing.log"),
            &dispatch_line(
                "2026-01-01T00:00:00+00:00",
                "20260101-fixer-aabbcc",
                "fixer",
                "multiverse/20260101-fixer-aabbcc",
            ),
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-aabbcc/result.md"),
            "# Findings\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].status, TaskStatus::Failed);
        assert_eq!(closures[0].state, ABANDONED_PARTIAL_RESULT);
        assert!(closures[0].evidence.contains("result.md"));
    }

    #[test]
    fn close_stranded_never_touches_a_running_or_recorded_task() {
        let root = temp_dir("close-stranded-leaves-others-alone");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=live\tbranch=multiverse/live\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=live\tpane=w1:p1\n\
             2026-01-01T00:02:00+00:00\tevent=dispatch\ttask=done-already\tbranch=multiverse/done-already\trole=fixer\n\
             2026-01-01T00:03:00+00:00\tevent=result\ttask=done-already\tstatus=done\tstate=done\trevisions=0\tpane=w2:p2\n",
        );

        let mut agents = FakeAgents::new(&["w1:p1"]);
        let closures = close_stranded(&root, true, &mut agents);
        assert!(
            closures.is_empty(),
            "a live-paned task and an already-recorded one are never stranded: {closures:?}"
        );
    }

    #[test]
    fn close_stranded_leaves_a_live_pane_alone_when_only_event_pane_was_recorded() {
        // Scout 67a619 finding 1's own kill point: the host dies after the
        // pane is created but before `record_started` ever appends
        // `event=started` — `runner.rs::start_dispatch`'s `record_pane`
        // call (right after the pane exists, before rename/start/prompt)
        // is the fix, appending `event=pane` durably enough that this
        // task's `.pane` is never `None` through that window. Revert
        // `record_pane`'s call, or drop the `"pane"` match arm in
        // `task_events`, and `tasks[0].pane` reads back `None` here;
        // `is_awaiting` then treats a `None` pane as unconditionally gone,
        // and `close_stranded --apply` would fabricate a terminal status
        // onto a pane Herdr still reports live under this task's own
        // agent.
        let root = temp_dir("close-stranded-pane-event-only");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-paneonl\t\
             branch=multiverse/20260101-fixer-paneonl\trole=fixer\tagent=agent-a\n\
             2026-01-01T00:00:30+00:00\tevent=pane\ttask=20260101-fixer-paneonl\tpane=w1:p1\n",
        );

        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].pane.as_deref(),
            Some("w1:p1"),
            "the durable pane event must populate .pane with no started/result event at all"
        );

        let mut agents = FakeAgents::new_idle(&[("w1:p1", "agent-a")]);
        let closures = close_stranded(&root, true, &mut agents);
        assert!(
            closures.is_empty(),
            "a pane Herdr still reports live under this task's own agent must never be closed: {closures:?}"
        );
    }

    #[test]
    fn close_stranded_records_a_garbled_status_even_with_a_live_same_agent_pane() {
        // Card 20261117-b-437eeb (Scout 9c0832 rank 5): a truncated or
        // otherwise corrupted status write ("donedone") collapses through
        // `read_status` to the exact same `None` a never-written file
        // reads as. Before this fix, a task whose pane Herdr still
        // reports live under its own dispatched agent name was excluded
        // from `--reconcile` (`file_status.is_none()`) *and* from
        // `close_stranded`'s own `is_awaiting` gate (the pane reads as
        // still occupied by this task's own agent, same as
        // `close_stranded_never_touches_a_running_or_recorded_task`
        // above) — nothing could ever force a terminal recording for it.
        let root = temp_dir("close-stranded-garbled");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-garbld\t\
             branch=multiverse/20260101-fixer-garbld\trole=fixer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-fixer-garbld\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-garbld/status"),
            "donedone",
        );

        // Confirm the premise: the live listing says this task's own
        // agent still occupies the pane, so `is_awaiting` alone would
        // refuse it exactly as it refuses a genuinely running task.
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].unrecognized_status.as_deref(), Some("donedone"));
        assert!(tasks[0].file_status.is_none());
        let live_name = |pane: &str| (pane == "w1:p1").then(|| "agent-a".to_string());
        assert!(
            !is_awaiting(&tasks[0], &live_name),
            "the pane still reads as this task's own agent, so is_awaiting alone must refuse it"
        );

        let mut agents =
            FakeAgents::new_idle(&[("w1:p1", "agent-a")]).with_status("w1:p1", AgentState::Working);
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].task_id, "20260101-fixer-garbld");
        assert_eq!(closures[0].status, TaskStatus::Blocked);
        assert_eq!(closures[0].state, UNRECOGNIZED_STATUS_TOKEN);
        assert!(
            closures[0].evidence.contains("donedone"),
            "evidence was: {}",
            closures[0].evidence
        );
        assert!(closures[0].recorded);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("status=blocked"), "log was:\n{log}");
    }

    #[test]
    fn close_stranded_records_nothing_when_the_live_listing_fails() {
        // A failed live probe must never collapse to "no panes are live" —
        // that would make `is_awaiting` read every pane as gone and close
        // every AWAITING task sight unseen. `w1:p1` below has no live
        // agent name on file (reused-pane probe never ran), so the
        // pre-fix `unwrap_or_default()` would have read it as gone too
        // and recorded it `no-branch-expected` (a non-writing role).
        let root = temp_dir("close-stranded-listing-failed");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-ffffff\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-ffffff\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents::new(&[]).fail_next(1);
        let closures = close_stranded(&root, true, &mut agents);
        assert!(
            closures.is_empty(),
            "a failed live listing must be a no-op, not a reason to close everything: {closures:?}"
        );

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=result"),
            "a failed live listing must record nothing"
        );

        // The very next call, with the probe succeeding, still finds and
        // closes the same task — the earlier failure didn't eat it.
        let closures = close_stranded(&root, true, &mut agents);
        assert_eq!(closures.len(), 1);
        assert_eq!(closures[0].state, NO_BRANCH_EXPECTED);
        assert!(closures[0].recorded);
    }

    #[test]
    fn close_stranded_treats_a_pane_reused_by_a_different_agent_as_stranded() {
        // Card 20261108-b-152b33: `w1:p1` is this task's own recorded pane
        // id, dispatched under agent `agent-a`, but the live listing now
        // shows a different agent, `agent-b`, answering there — the id was
        // handed to someone else's session after a Herdr restart. Matching
        // by pane id alone (pre-fix) reads this task as still running
        // forever; it must instead read as gone, same as
        // `close_stranded_never_touches_a_running_or_recorded_task`'s own
        // pane does when the *same* agent still occupies it.
        let root = temp_dir("close-stranded-reused-pane");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-aaaaaa\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-aaaaaa\tpane=w1:p1\n",
        );

        let mut reused = FakeAgents::new_idle(&[("w1:p1", "agent-b")]);
        let closures = close_stranded(&root, true, &mut reused);
        assert_eq!(
            closures.len(),
            1,
            "a pane now owned by a different agent must read as gone, not still running"
        );
        assert_eq!(closures[0].status, TaskStatus::Failed);
        assert_eq!(closures[0].state, NO_BRANCH_EXPECTED);

        let root2 = temp_dir("close-stranded-same-agent-still-live");
        write(
            &root2.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-bbbbbb\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-bbbbbb\tpane=w1:p1\n",
        );
        let mut same_agent = FakeAgents::new_idle(&[("w1:p1", "agent-a")]);
        let closures = close_stranded(&root2, true, &mut same_agent);
        assert!(
            closures.is_empty(),
            "the task's own dispatched agent still occupying the pane must still read as live: \
             {closures:?}"
        );
    }

    #[test]
    fn close_stranded_leaves_a_live_idle_same_name_task_with_no_status_file_unrecorded() {
        // Card 20261106-b-2c3d2f Decision 1, the baseline this decision
        // must not regress: a pane still listed, idle, under the task's
        // own dispatched name, with no status file, is not stranded.
        let root = temp_dir("close-stranded-live-idle-same-name");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-gggggg\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-gggggg\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents::new_idle(&[("w1:p1", "agent-a")]);
        let closures = close_stranded(&root, true, &mut agents);
        assert!(
            closures.is_empty(),
            "a live idle pane under the task's own agent name must not be recorded: {closures:?}"
        );
    }

    #[test]
    fn close_stranded_leaves_a_live_task_with_no_confirmed_name_unrecorded() {
        // Card 20261106-b-2c3d2f Decision 1: `w1:p1` is still listed as
        // live, but the listing carries no name for it — the gap this
        // decision exists to close. A missing/empty live name is not
        // confirmation the pane is gone the way a *different* name is
        // (`close_stranded_treats_a_pane_reused_by_a_different_agent_as_stranded`
        // above); recording `failed` here would invent a terminal outcome
        // for an agent that may still be about to write its own status.
        let root = temp_dir("close-stranded-live-no-name");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-hhhhhh\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-hhhhhh\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents::new(&["w1:p1"]);
        let closures = close_stranded(&root, true, &mut agents);
        assert!(
            closures.is_empty(),
            "a pane still listed with no confirmed name must not read as confirmed gone: \
             {closures:?}"
        );
    }

    #[test]
    fn reclaimable_panes_lists_a_live_recorded_clean_pane() {
        let root = temp_dir("reclaimable-live");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        let mut agents =
            FakeAgents::new(&["w1:p1"]).with_label("w1:p1", "fixer · 20260101-fixer-aaaaaa");
        let (reclaimable, stale) = reclaimable_panes(&root, &mut agents);
        assert_eq!(reclaimable.len(), 1);
        assert_eq!(reclaimable[0].task_id, "20260101-fixer-aaaaaa");
        assert!(stale.is_empty());
    }

    #[test]
    fn reclaimable_panes_treats_a_pane_reused_by_a_different_agent_as_gone() {
        // Card 20261108-b-37df85: pane ids are reused after a Herdr
        // restart, so a recorded task's old pane id can now belong to a
        // different, unrelated live agent. That must never be offered as
        // this task's own reclaimable pane — it is treated exactly like
        // the pane being gone, falling to `stale` instead.
        let root = temp_dir("reclaimable-reused-agent");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-111111\tbranch=main\t\
             role=fixer\tagent=x-fix-cl\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-111111\tstatus=done\t\
             state=done\trevisions=0\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents::new_idle(&[("w1:p1", "y-buil-cl")]);
        let (reclaimable, stale) = reclaimable_panes(&root, &mut agents);
        assert!(
            reclaimable.is_empty(),
            "a pane now owned by a different agent must never be reclaimable"
        );
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].task_id, "20260101-fixer-111111");

        // The agent matching the task's own recorded dispatch still
        // reclaims normally, once its pane label also names this task.
        let mut same_agent = FakeAgents::new_idle(&[("w1:p1", "x-fix-cl")])
            .with_label("w1:p1", "builder · 20260101-fixer-111111");
        let (reclaimable, stale) = reclaimable_panes(&root, &mut same_agent);
        assert_eq!(reclaimable.len(), 1);
        assert!(stale.is_empty());

        // Card 20261106-b-9d70c7's own static race: the same name, in the
        // same pane, both idle — but the pane's own label now names a
        // *different* task, the shape a Herdr restart that reissues this
        // deterministic name into a recycled pane would produce. The
        // label gate must still refuse it, falling to `stale` exactly
        // like the differently-named case above.
        let mut same_name_wrong_label = FakeAgents::new_idle(&[("w1:p1", "x-fix-cl")])
            .with_label("w1:p1", "builder · 20260101-builder-999999");
        let (reclaimable, stale) = reclaimable_panes(&root, &mut same_name_wrong_label);
        assert!(
            reclaimable.is_empty(),
            "a pane label naming a different task must never confirm reclaim"
        );
        assert_eq!(stale.len(), 1);
    }

    #[test]
    fn reclaimable_panes_marks_a_dead_pane_stale_once() {
        let root = temp_dir("reclaimable-stale");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-bbbbbb\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-bbbbbb\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents::new(&[]);
        let (reclaimable, stale) = reclaimable_panes(&root, &mut agents);
        assert!(reclaimable.is_empty());
        assert_eq!(stale.len(), 1);
        assert!(append_stale_pane_if_absent(
            &root,
            &stale[0].task_id,
            &stale[0].pane
        ));

        // A second pass sees the bookkeeping record it just wrote and
        // leaves the task off `stale` entirely — no longer unreported
        // noise every call.
        let (reclaimable_again, stale_again) = reclaimable_panes(&root, &mut agents);
        assert!(reclaimable_again.is_empty());
        assert!(stale_again.is_empty());
    }

    #[test]
    fn reclaimable_panes_reports_nothing_when_the_live_listing_fails() {
        // A failed live probe must never collapse to "no panes are live" —
        // that would make `occupant_matches` read this task's pane as gone
        // and call it `stale` sight unseen, same risk `close_stranded`
        // guards against. The pre-fix `unwrap_or_default()` would have
        // read `w1:p1` below as gone and recorded it stale.
        let root = temp_dir("reclaimable-listing-failed");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_label("w1:p1", "fixer · 20260101-fixer-aaaaaa")
            .fail_next(1);
        let (reclaimable, stale) = reclaimable_panes(&root, &mut agents);
        assert!(
            reclaimable.is_empty(),
            "a failed live listing must never report a pane reclaimable: {reclaimable:?}"
        );
        assert!(
            stale.is_empty(),
            "a failed live listing must never report a pane stale either: {stale:?}"
        );

        // The very next call, with the probe succeeding, still finds and
        // reclaims the same pane — the earlier failure didn't eat it or
        // mark it stale.
        let (reclaimable, stale) = reclaimable_panes(&root, &mut agents);
        assert_eq!(reclaimable.len(), 1);
        assert_eq!(reclaimable[0].task_id, "20260101-fixer-aaaaaa");
        assert!(stale.is_empty());
    }

    fn reclaim_lane_fixture(root: &Path) -> PathBuf {
        init_main_repo(root);
        write(&root.join(".git/info/exclude"), ".multiverse/\n");
        let owner = "20260101-builder-aaaaaa";
        create_lane_branch(root, owner);
        let lane = root.join(".multiverse/worktrees").join(owner);
        git(
            root,
            &[
                "worktree",
                "add",
                "-q",
                lane.to_str().unwrap(),
                &format!("multiverse/{owner}"),
            ],
        );
        write(&root.join(".multiverse/routing.log"), &format!(
            "2026-01-01T00:00:00Z\tevent=dispatch\ttask={owner}\trole=builder\tbranch=multiverse/{owner}\n\
             2026-01-01T00:01:00Z\tevent=result\ttask={owner}\tstatus=done\tpane=w1:p1\n\
             2026-01-01T00:02:00Z\tevent=dispatch\ttask=20260101-builder-bbbbbb\trole=builder\tbranch=multiverse/{owner}\n\
             2026-01-01T00:03:00Z\tevent=started\ttask=20260101-builder-bbbbbb\tpane=w1:p2\n"));
        write(
            &lane.join(".multiverse/tasks/20260101-builder-bbbbbb/brief.md"),
            "adopted\n",
        );
        write(
            &root.join(".multiverse/tasks").join(owner).join("status"),
            "done",
        );
        lane
    }

    #[test]
    fn reclaim_protects_a_clean_lane_with_a_live_unsettled_occupant() {
        let root = temp_dir("reclaim-live-occupant");
        let lane = reclaim_lane_fixture(&root);
        assert_eq!(
            lane_porcelain(&root, "20260101-builder-aaaaaa"),
            Some(String::new())
        );
        for panes in [&["w1:p1", "w1:p2"][..], &["w1:p2"][..]] {
            let (reclaimable, stale) = reclaimable_panes(&root, &mut FakeAgents::new(panes));
            assert!(reclaimable.is_empty(), "must protect the owner's live pane");
            assert!(stale.is_empty(), "must protect stale bookkeeping too");
        }
        let mut agents = FakeAgents::new_idle(&[("w1:p1", ""), ("w1:p2", "")]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.reclaimed, 0);
        assert!(agents.closed.is_empty());

        write(
            &lane.join(".multiverse/tasks/20260101-builder-bbbbbb/status"),
            "done",
        );
        let mut agents = FakeAgents::new(&["w1:p1", "w1:p2"])
            .with_label("w1:p1", "builder · 20260101-builder-aaaaaa")
            .with_cwd("w1:p1", lane.clone());
        let (reclaimable, _) = reclaimable_panes(&root, &mut agents);
        assert_eq!(
            reclaimable.len(),
            1,
            "terminal local status releases the guard"
        );
    }

    #[test]
    fn reclaim_protects_an_occupant_brief_before_its_dispatch_was_logged() {
        let root = temp_dir("reclaim-orphan-brief");
        let lane = reclaim_lane_fixture(&root);
        let log = root.join(".multiverse/routing.log");
        let text = std::fs::read_to_string(&log).unwrap();
        write(&log, &text.lines().take(2).collect::<Vec<_>>().join("\n"));
        let (reclaimable, stale) = reclaimable_panes(&root, &mut FakeAgents::new(&["w1:p1"]));
        assert!(reclaimable.is_empty());
        assert!(stale.is_empty());
        write(
            &root.join(".multiverse/tasks/20260101-builder-bbbbbb/status"),
            "failed",
        );
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_label("w1:p1", "builder · 20260101-builder-aaaaaa")
            .with_cwd("w1:p1", lane.clone());
        let (reclaimable, _) = reclaimable_panes(&root, &mut agents);
        assert_eq!(
            reclaimable.len(),
            1,
            "rescued terminal status releases the guard"
        );
    }

    fn add_artifact_lane(root: &Path, owner: &str) -> PathBuf {
        create_lane_branch(root, owner);
        let lane = root.join(".multiverse/worktrees").join(owner);
        git(
            root,
            &[
                "worktree",
                "add",
                "-q",
                lane.to_str().unwrap(),
                &format!("multiverse/{owner}"),
            ],
        );
        lane
    }

    fn artifact_lane_fixture(root: &Path) -> PathBuf {
        init_main_repo(root);
        write(
            &root.join(".git/info/exclude"),
            ".multiverse/*\n!.multiverse/roster.toml\n",
        );
        add_artifact_lane(root, "20260101-builder-aaaaaa")
    }

    #[test]
    fn stop_artifact_gate_requires_identical_rescued_bytes() {
        let root = temp_dir("stop-artifacts");
        let lane = artifact_lane_fixture(&root);
        let relative = Path::new(".multiverse/tasks/20260101-builder-bbbbbb/result.md");
        write(&lane.join(relative), "unique output\n");
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap(),
            ["20260101-builder-aaaaaa"]
        );
        write(&root.join(relative), "different output\n");
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .len(),
            1
        );
        write(&root.join(relative), "unique output\n");
        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty()
        );
        // Inputs and nested lanes are copies/scaffolding, not this lane's output.
        write(&lane.join(".multiverse/input/result.md"), "input\n");
        write(
            &lane.join(".multiverse/worktrees/nested/result.md"),
            "nested\n",
        );
        write(&lane.join(".multiverse/.gitignore"), "*\n");
        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stop_artifact_gate_exempts_the_committed_clean_roster_only_while_clean() {
        let root = temp_dir("stop-roster");
        let lane = artifact_lane_fixture(&root);
        let roster = ".multiverse/roster.toml";
        write(&lane.join(roster), "# committed lane roster\n");
        git(&lane, &["add", roster]);
        git(&lane, &["commit", "-q", "-m", "lane roster"]);
        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty()
        );
        write(&lane.join(roster), "# uncommitted lane roster\n");
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .len(),
            1
        );
    }

    /// Card `20261225-b-fcf91a`: the caller's limit ends a `git` that never
    /// answers, and the lane it was asked about is an error, not an answer.
    #[test]
    fn a_hung_git_fails_the_unrescued_output_check_naming_its_lane() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::a_hung_git_fails_the_unrescued_output_check_naming_its_lane",
                dir.path(),
            );
            return;
        };
        let root = fake.join("project");
        std::fs::create_dir(&root).unwrap();
        let lane = artifact_lane_fixture(&root);
        let roster = ".multiverse/roster.toml";
        write(&lane.join(roster), "# committed lane roster\n");
        git(&lane, &["add", roster]);
        git(&lane, &["commit", "-q", "-m", "lane roster"]);
        let check = || lanes_holding_unrescued_output(&root, Duration::from_millis(500));
        for pattern in ["*ls-files *", "*diff *"] {
            let error = test_support::while_git_hangs(&fake, pattern, check).unwrap_err();
            assert!(error.timed_out(), "{pattern}: {error}");
            assert!(
                error.to_string().contains("lane 20260101-builder-aaaaaa"),
                "{pattern}: {error}"
            );
        }
        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stop_artifact_gate_refuses_unsafe_source_and_rescued_paths() {
        let root = temp_dir("stop-artifact-links");
        let lane = artifact_lane_fixture(&root);
        let relative = Path::new(".multiverse/tasks/20260101-builder-bbbbbb/result.md");
        write(&lane.join(relative), "output\n");
        std::fs::create_dir_all(root.join(relative).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(lane.join(relative), root.join(relative)).unwrap();
        // A non-regular rescued copy is unverifiable for this lane, not a
        // project-wide refusal — hold it and return Ok.
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap(),
            ["20260101-builder-aaaaaa"]
        );
        std::fs::remove_file(root.join(relative)).unwrap();
        std::fs::remove_file(lane.join(relative)).unwrap();
        std::os::unix::fs::symlink(root.join("README"), lane.join(relative)).unwrap();
        // A non-regular source is unverifiable for this lane, not a
        // project-wide refusal — hold it and return Ok.
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap(),
            ["20260101-builder-aaaaaa"]
        );
    }

    #[test]
    fn stop_artifact_gate_skips_task_regenerable_caches_including_symlinks() {
        let root = temp_dir("stop-artifact-caches");
        let lane = artifact_lane_fixture(&root);
        let task_rel = Path::new(".multiverse/tasks/20260101-builder-bbbbbb");
        let result_rel = task_rel.join("result.md");
        write(&lane.join(&result_rel), "rescued output\n");
        write(&root.join(&result_rel), "rescued output\n");

        // Plant regenerable caches (venv with a symlink + __pycache__ + *.egg-info)
        // inside the task dir in the lane only — rescue skips these, so the
        // unrescued-output guard must skip them too.
        let venv_bin = lane.join(task_rel.join("venv/bin"));
        std::fs::create_dir_all(&venv_bin).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/usr/bin/python3", venv_bin.join("python")).unwrap();
        write(&lane.join(task_rel.join("__pycache__/mod.pyc")), "pyc");
        write(&lane.join(task_rel.join("demo.egg-info/PKG-INFO")), "pkg");

        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty(),
            "regenerable caches inside .multiverse/tasks/<task>/ must not block close"
        );
    }

    #[test]
    fn stop_artifact_gate_skips_top_level_venv_in_one_lane() {
        let root = temp_dir("stop-artifact-top-venv");
        let lane_a = artifact_lane_fixture(&root);
        let lane_b = add_artifact_lane(&root, "20260101-builder-cccccc");
        let result_rel = Path::new(".multiverse/tasks/20260101-builder-bbbbbb/result.md");
        write(&lane_a.join(result_rel), "rescued output\n");
        write(&root.join(result_rel), "rescued output\n");
        write(&lane_b.join(".multiverse/.gitignore"), "*\n");

        let without_venv = lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap();
        assert!(
            without_venv.is_empty(),
            "rescued A and clean B hold nothing before the venv exists"
        );

        let venv_bin = lane_a.join(".multiverse/venv/bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::os::unix::fs::symlink("python3", venv_bin.join("python")).unwrap();

        let with_venv = lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap();
        assert_eq!(
            with_venv, without_venv,
            "a top-level venv must not change A's held status"
        );
        assert!(
            !with_venv.iter().any(|id| id == "20260101-builder-cccccc"),
            "clean B must not be held"
        );

        write(&lane_a.join(result_rel), "unrescued output\n");
        let held = lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap();
        assert_eq!(held, ["20260101-builder-aaaaaa"]);
    }

    #[test]
    fn stop_artifact_gate_holds_a_non_regular_task_entry_per_lane() {
        let root = temp_dir("stop-artifact-output-link");
        let lane_a = artifact_lane_fixture(&root);
        let lane_b = add_artifact_lane(&root, "20260101-builder-cccccc");
        let task_dir = lane_a.join(".multiverse/tasks/20260101-builder-bbbbbb");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::os::unix::fs::symlink("somewhere", task_dir.join("output-link")).unwrap();
        write(&lane_b.join(".multiverse/.gitignore"), "*\n");

        let held = lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
            .expect("a non-regular task entry must not fail the project-wide scan");
        assert_eq!(held, ["20260101-builder-aaaaaa"]);
    }

    #[test]
    fn stop_artifact_gate_holds_a_symlink_destination_per_lane() {
        let root = temp_dir("stop-artifact-dest-link");
        let lane_a = artifact_lane_fixture(&root);
        let lane_b = add_artifact_lane(&root, "20260101-builder-cccccc");
        let relative = Path::new(".multiverse/tasks/20260101-builder-bbbbbb/result.md");
        write(&lane_a.join(relative), "output\n");
        std::fs::create_dir_all(root.join(relative).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(lane_a.join(relative), root.join(relative)).unwrap();
        write(&lane_b.join(".multiverse/.gitignore"), "*\n");

        let held = lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
            .expect("a non-regular rescued copy must not fail the project-wide scan");
        assert_eq!(held, ["20260101-builder-aaaaaa"]);
    }

    #[test]
    fn stop_artifact_gate_holds_an_unreadable_source_per_lane() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("stop-artifact-unreadable-source");
        let lane_a = artifact_lane_fixture(&root);
        let lane_b = add_artifact_lane(&root, "20260101-builder-cccccc");
        let relative = Path::new(".multiverse/tasks/20260101-builder-bbbbbb/result.md");
        let source = lane_a.join(relative);
        write(&source, "output\n");
        write(&root.join(relative), "output\n");
        write(&lane_b.join(".multiverse/.gitignore"), "*\n");

        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&source).is_ok() {
            let _ = std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600));
            eprintln!("skipping: running as root, mode 000 does not stop the read");
            return;
        }

        let held = lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
            .expect("an unreadable source artifact must not fail the project-wide scan");
        assert_eq!(held, ["20260101-builder-aaaaaa"]);
        let _ = std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600));
    }

    #[test]
    fn stop_artifact_gate_skips_top_level_pycache_and_node_modules() {
        let root = temp_dir("stop-artifact-top-caches");
        let lane = artifact_lane_fixture(&root);
        write(&lane.join(".multiverse/__pycache__/x.pyc"), "pyc");
        write(
            &lane.join(".multiverse/node_modules/pkg/index.js"),
            "module\n",
        );

        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty(),
            "top-level __pycache__ and node_modules must not count as unrescued output"
        );
    }

    /// Rescue copies a regular file with a cache's name and refuses a
    /// symlink with one, so the gate must hold the lane for both.
    #[test]
    fn stop_artifact_gate_holds_a_file_or_symlink_with_a_cache_name() {
        let temp = mv_core::test_support::private_tempdir();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let lane = artifact_lane_fixture(&root);
        let relative = Path::new(".multiverse/tasks/20260101-builder-bbbbbb/target");
        write(&lane.join(relative), "a plain file\n");
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap(),
            ["20260101-builder-aaaaaa"]
        );
        write(&root.join(relative), "a plain file\n");
        assert!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty()
        );

        std::fs::remove_file(lane.join(relative)).unwrap();
        std::os::unix::fs::symlink("somewhere", lane.join(relative)).unwrap();
        assert_eq!(
            lanes_holding_unrescued_output(&root, proc::LONG_GIT_TIMEOUT).unwrap(),
            ["20260101-builder-aaaaaa"]
        );
    }

    // -- `auto_supersede` / `lane_reuse_index` (card `20261102-b-0d8b17`) --

    fn bare_task(task_id: &str, branch: &str, dispatch_ordinal: u64) -> SweepTask {
        SweepTask {
            task_id: task_id.to_string(),
            branch: branch.to_string(),
            role: "fixer".to_string(),
            pane: None,
            file_status: None,
            unrecognized_status: None,
            recorded: false,
            agent: None,
            account: None,
            launch_id: None,
            dispatched_at: None,
            started_at: None,
            dispatch_ordinal,
            status: None,
            outcome_state: None,
            outcome_ordinal: None,
            revisions: 0,
            brief_held: false,
            pane_reused: false,
        }
    }

    #[test]
    fn lane_reuse_index_attributes_an_older_occupant_to_the_newest_later_occupant() {
        // Three dispatches into the same lane, oldest first: the owner's
        // own first dispatch, a `--into` redispatch, and a second
        // `--into` redispatch newer still. The owner (and the first
        // redispatch) must both resolve to the *newest* occupant, not
        // merely the next-later one — the bug Python's own
        // `_lane_reuse_index` docstring calls out by name.
        let tasks = vec![
            bare_task("owner", "multiverse/owner", 0),
            bare_task("second", "multiverse/owner", 1),
            bare_task("newest", "multiverse/owner", 2),
        ];
        let index = lane_reuse_index(&tasks);
        assert_eq!(index.get("owner"), Some(&2));
        assert_eq!(index.get("second"), Some(&2));
        assert!(!index.contains_key("newest"));
    }

    #[test]
    fn auto_supersede_corrects_a_recorded_blocked_task_whose_branch_has_landed() {
        let root = temp_dir("auto-supersede-merged");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-fixer-aaaaaa");
        commit_on_branch(&root, "multiverse/20260101-fixer-aaaaaa", "work.txt", "a\n");
        git(
            &root,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge lane",
                "multiverse/20260101-fixer-aaaaaa",
            ],
        );
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{dispatch}2026-01-01T00:05:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=blocked\tstate=needs-human\trevisions=0\tpane=w1:p1\n",
                dispatch = dispatch_line(
                    "2026-01-01T00:00:00+00:00",
                    "20260101-fixer-aaaaaa",
                    "fixer",
                    "multiverse/20260101-fixer-aaaaaa",
                ),
            ),
        );

        let mut tasks = sweep_tasks(&root);
        let results = auto_supersede(&root, &mut tasks, true, &|_: &str| None);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].task_id, "20260101-fixer-aaaaaa");
        assert_eq!(results[0].status, TaskStatus::Done);
        assert_eq!(results[0].state, SUPERSEDED_MERGED);
        assert!(results[0].recorded);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let last = log.lines().last().unwrap();
        assert!(last.contains("event=supersede\ttask=20260101-fixer-aaaaaa"));
        assert!(last.contains("supersedes=2"));
        assert!(last.contains("status=done"));
        assert!(last.contains("state=superseded-merged"));

        // The in-memory snapshot is updated too, so a caller folding this
        // into `expire_awaiting` over the same tasks never double-records
        // it.
        let task = tasks
            .iter()
            .find(|t| t.task_id == "20260101-fixer-aaaaaa")
            .unwrap();
        assert!(task.recorded);
        assert_eq!(task.status, Some(TaskStatus::Done));
    }

    #[test]
    fn auto_supersede_records_an_awaiting_tasks_reused_lane_as_superseded_redispatched() {
        let root = temp_dir("auto-supersede-redispatched");
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{owner}{occupant}",
                owner = dispatch_line(
                    "2026-01-01T00:00:00+00:00",
                    "20260101-fixer-aaaaaa",
                    "fixer",
                    "multiverse/20260101-fixer-aaaaaa",
                ),
                occupant = dispatch_line(
                    "2026-01-02T00:00:00+00:00",
                    "20260102-fixer-bbbbbb",
                    "fixer",
                    "multiverse/20260101-fixer-aaaaaa",
                ),
            ),
        );

        let mut tasks = sweep_tasks(&root);
        let results = auto_supersede(&root, &mut tasks, true, &|_: &str| None);
        // Only the superseded owner is reported — the later occupant
        // holding the lane now is not itself a candidate: its own lane
        // name resolves to the owner's id, not its own, so it is never
        // superseded by its own (nonexistent) branch landing either.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].task_id, "20260101-fixer-aaaaaa");
        assert_eq!(results[0].status, TaskStatus::Done);
        assert_eq!(results[0].state, SUPERSEDED_REDISPATCHED);
        assert!(results[0].reason.contains("20260102-fixer-bbbbbb"));
        assert!(results[0].recorded);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let last = log.lines().last().unwrap();
        assert!(last.contains("event=result\ttask=20260101-fixer-aaaaaa"));
        assert!(last.contains("status=done"));
        assert!(last.contains("state=superseded-redispatched"));
    }

    #[test]
    fn auto_supersede_dry_run_previews_without_writing_or_mutating() {
        let root = temp_dir("auto-supersede-dry-run");
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{owner}{occupant}",
                owner = dispatch_line(
                    "2026-01-01T00:00:00+00:00",
                    "20260101-fixer-aaaaaa",
                    "fixer",
                    "multiverse/20260101-fixer-aaaaaa",
                ),
                occupant = dispatch_line(
                    "2026-01-02T00:00:00+00:00",
                    "20260102-fixer-bbbbbb",
                    "fixer",
                    "multiverse/20260101-fixer-aaaaaa",
                ),
            ),
        );

        let mut tasks = sweep_tasks(&root);
        let results = auto_supersede(&root, &mut tasks, false, &|_: &str| None);
        assert_eq!(results.len(), 1);
        assert!(!results[0].recorded, "a dry run must never write");

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(log.lines().count(), 2, "a dry run must never write");
        let task = tasks
            .iter()
            .find(|t| t.task_id == "20260101-fixer-aaaaaa")
            .unwrap();
        assert!(!task.recorded, "a dry run must never mutate the snapshot");
    }

    #[test]
    fn auto_supersede_skips_a_non_writing_role_even_with_a_reused_lane() {
        let root = temp_dir("auto-supersede-non-writing-role");
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{owner}{occupant}",
                owner = dispatch_line(
                    "2026-01-01T00:00:00+00:00",
                    "20260101-explorer-aaaaaa",
                    "explorer",
                    "multiverse/20260101-explorer-aaaaaa",
                ),
                occupant = dispatch_line(
                    "2026-01-02T00:00:00+00:00",
                    "20260102-fixer-bbbbbb",
                    "fixer",
                    "multiverse/20260101-explorer-aaaaaa",
                ),
            ),
        );

        let mut tasks = sweep_tasks(&root);
        let results = auto_supersede(&root, &mut tasks, true, &|_: &str| None);
        assert!(
            results.is_empty(),
            "a read-only role is skipped outright, even though its lane was reused"
        );
    }

    #[test]
    fn sweep_project_supersedes_a_landed_blocked_task_and_never_also_expires_it() {
        let root = temp_dir("auto-supersede-sweep-integration");
        init_main_repo(&root);
        create_lane_branch(&root, "20260101-fixer-aaaaaa");
        commit_on_branch(&root, "multiverse/20260101-fixer-aaaaaa", "work.txt", "a\n");
        git(
            &root,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge lane",
                "multiverse/20260101-fixer-aaaaaa",
            ],
        );
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{dispatch}2026-01-01T00:05:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=blocked\tstate=needs-human\trevisions=0\tpane=w1:p1\n",
                dispatch = dispatch_line(
                    "2026-01-01T00:00:00+00:00",
                    "20260101-fixer-aaaaaa",
                    "fixer",
                    "multiverse/20260101-fixer-aaaaaa",
                ),
            ),
        );

        let mut agents = FakeAgents::new(&[]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut agents);
        assert_eq!(report.superseded.len(), 1);
        assert_eq!(report.superseded[0].task_id, "20260101-fixer-aaaaaa");
        assert_eq!(report.superseded[0].state, SUPERSEDED_MERGED);
        assert_eq!(
            report.expired, 0,
            "a task `auto_supersede` just claimed must never also be lease-expired in the same pass"
        );
    }

    #[test]
    fn sweep_project_expires_an_awaiting_task_whose_pane_was_reused_by_a_different_agent() {
        // Card 20261108-b-152b33: `w1:p1` is this task's own recorded pane
        // id, dispatched under agent `agent-a`, long past any reasonable
        // lease. The live listing now shows a different agent, `agent-b`,
        // answering there. Matching by pane id alone (pre-fix) reads this
        // task as still running forever, so `expire_awaiting` never gets a
        // chance to lease-expire it; it must instead read as gone, same as
        // `close_stranded_treats_a_pane_reused_by_a_different_agent_as_stranded`.
        let root = temp_dir("sweep-expire-reused-pane");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-aaaaaa\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-aaaaaa\tpane=w1:p1\n",
        );

        let mut reused = FakeAgents::new_idle(&[("w1:p1", "agent-b")]);
        let report = sweep_project(&root, false, 60, &HashMap::new(), now_utc(), &mut reused);
        assert_eq!(
            report.expired, 1,
            "a pane now owned by a different agent must not keep this task AWAITING forever"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("event=result\ttask=20260101-explorer-aaaaaa\tstatus=failed"));

        let root2 = temp_dir("sweep-expire-same-agent-still-live");
        write(
            &root2.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-bbbbbb\t\
             branch=\trole=explorer\tagent=agent-a\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-bbbbbb\tpane=w1:p1\n",
        );
        let mut same_agent = FakeAgents::new_idle(&[("w1:p1", "agent-a")]);
        let report = sweep_project(
            &root2,
            false,
            60,
            &HashMap::new(),
            now_utc(),
            &mut same_agent,
        );
        assert_eq!(
            report.expired, 0,
            "the task's own dispatched agent still occupying the pane must still read as live"
        );
    }

    #[test]
    fn writer_status_prefers_the_lane_worktree_over_the_main_checkout() {
        let root = temp_dir("writer-status-lane-wins");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\t\
             branch=multiverse/20260101-fixer-aaaaaa\trole=fixer\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-aaaaaa/status"),
            "blocked",
        );
        write(
            &root
                .join(".multiverse/worktrees/20260101-fixer-aaaaaa")
                .join(".multiverse/tasks/20260101-fixer-aaaaaa/status"),
            "done",
        );
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].file_status,
            Some(TaskStatus::Done),
            "the worktree status must win over a leftover main-checkout copy"
        );
    }

    #[test]
    fn current_pane_agents_drops_a_redispatched_tasks_abandoned_pane() {
        // `task_events`'s own fold resets a task id's fields on every
        // `dispatch` line — the first round's pane must drop out of
        // `current_pane_agents` the moment a second dispatch reuses the
        // id, unlike the old `known_panes` forever-union this replaced
        // (card `20261118-b-c328a3` M1): that union kept an abandoned
        // first-round pane "known" forever, so a live, unrecorded agent
        // that Herdr later put on it never read as an orphan.
        let root = temp_dir("current-pane-agents-drops-redispatched-pane");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\t\
             branch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\t\
             pane=w1:p1\n\
             2026-01-01T00:02:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\t\
             status=done\tstate=done\trevisions=0\tpane=w1:p1\n\
             2026-01-02T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\t\
             branch=main\trole=fixer\n\
             2026-01-02T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\t\
             pane=w2:p2\n",
        );
        let panes = current_pane_agents(&root).unwrap();
        assert!(!panes.contains_key("w1:p1"), "{panes:?}");
        assert!(panes.contains_key("w2:p2"), "{panes:?}");
    }

    #[test]
    fn current_pane_agents_is_empty_for_a_project_with_no_routing_log() {
        let root = temp_dir("current-pane-agents-no-log");
        assert!(current_pane_agents(&root).unwrap().is_empty());
    }

    #[test]
    fn sweep_tasks_surfaces_an_unrecognized_status_token_distinct_from_absence() {
        // Card 20261117-b-437eeb: `file_status` alone cannot tell a
        // never-written status file from a garbled one — both read as
        // `None`. `unrecognized_status` is what keeps them apart.
        let root = temp_dir("sweep-unrecognized-status");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-garbld\t\
             branch=multiverse/20260101-fixer-garbld\trole=fixer\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-garbld/status"),
            "donedone",
        );
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].file_status, None);
        assert_eq!(tasks[0].unrecognized_status.as_deref(), Some("donedone"));
    }

    #[test]
    fn sweep_tasks_surfaces_the_lanes_unrecognized_token_when_root_has_nothing() {
        let root = temp_dir("sweep-unrecognized-lane-only");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-bbbbbb\t\
             branch=multiverse/20260101-fixer-bbbbbb\trole=fixer\n",
        );
        write(
            &root
                .join(".multiverse/worktrees/20260101-fixer-bbbbbb")
                .join(".multiverse/tasks/20260101-fixer-bbbbbb/status"),
            "doneblocked",
        );
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].file_status, None);
        assert_eq!(
            tasks[0].unrecognized_status.as_deref(),
            Some("doneblocked"),
            "the lane's own garbled status must surface even when the main checkout has none"
        );
    }

    #[test]
    fn sweep_tasks_prefers_a_terminal_status_over_an_unrecognized_one_at_either_location() {
        let root = temp_dir("sweep-terminal-over-unrecognized");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\t\
             branch=multiverse/20260101-fixer-aaaaaa\trole=fixer\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root
                .join(".multiverse/worktrees/20260101-fixer-aaaaaa")
                .join(".multiverse/tasks/20260101-fixer-aaaaaa/status"),
            "donedone",
        );
        let tasks = sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].file_status,
            Some(TaskStatus::Done),
            "a root-side terminal value must win over a garbled lane-side one"
        );
        assert_eq!(tasks[0].unrecognized_status, None);
    }

    #[test]
    fn sweep_tasks_matches_sweep_tasks_from_on_the_same_records() {
        let root = temp_dir("sweep-from-records");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\t\
             project=p\trole=fixer\taccount=seat\tbranch=main\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\tpane=w1:p1\n\
             2026-01-01T00:02:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\t\
             status=done\tstate=done\trevisions=0\n\
             2026-01-01T00:03:00+00:00\tevent=message\tid=skip\n",
        );
        let from_disk = sweep_tasks(&root);
        let log_path = crate::log::routing_log_path_for_root(&root).unwrap();
        let recs = crate::index::records(&log_path, crate::index::Selector::Tasks).unwrap();
        let from_records = sweep_tasks_from(&root, &recs);
        assert_eq!(from_disk.len(), 1);
        assert_eq!(from_disk[0].task_id, from_records[0].task_id);
        assert_eq!(from_disk[0].recorded, from_records[0].recorded);
        assert_eq!(
            from_disk[0].dispatch_ordinal,
            from_records[0].dispatch_ordinal
        );
        assert_eq!(
            from_disk[0].outcome_ordinal,
            from_records[0].outcome_ordinal
        );
        assert_eq!(from_disk[0].status, from_records[0].status);
        assert_eq!(from_disk[0].pane, from_records[0].pane);
        assert_eq!(from_disk[0].dispatch_ordinal, 0);
        assert_eq!(from_disk[0].outcome_ordinal, Some(3));
    }

    #[test]
    fn reconcile_project_closes_an_idle_settled_pane_and_leaves_a_working_one_open() {
        let root = temp_dir("reconcile-close-idle");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-aaaaaa\t\
             branch=\trole=explorer\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-aaaaaa\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-explorer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20260101-explorer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );

        let empty = HashMap::new();
        let mut idle = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Idle);
        let outcome = reconcile_project(
            &root,
            ReconcileRequest {
                only_task: None,
                close_panes: true,
                expire_stale: false,
                lease_minutes: 60,
                lease_overrides: &empty,
                now: now_utc(),
                require_live: true,
            },
            &mut idle,
            |_, _| true,
        );
        assert_eq!(
            outcome.recorded,
            vec!["20260101-explorer-aaaaaa".to_string()]
        );
        assert_eq!(outcome.closed_panes, 1);
        assert!(idle.closed.contains(&"w1:p1".to_string()));

        let root2 = temp_dir("reconcile-leave-working");
        write(
            &root2.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-bbbbbb\t\
             branch=\trole=explorer\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-bbbbbb\tpane=w1:p2\n",
        );
        write(
            &root2.join(".multiverse/tasks/20260101-explorer-bbbbbb/status"),
            "done",
        );
        write(
            &root2.join(".multiverse/tasks/20260101-explorer-bbbbbb/result.md"),
            "# Result\ndone.\n",
        );
        let mut working = FakeAgents::new(&["w1:p2"]).with_status("w1:p2", AgentState::Working);
        let outcome = reconcile_project(
            &root2,
            ReconcileRequest {
                only_task: None,
                close_panes: true,
                expire_stale: false,
                lease_minutes: 60,
                lease_overrides: &empty,
                now: now_utc(),
                require_live: true,
            },
            &mut working,
            |_, _| true,
        );
        assert!(
            outcome.recorded.is_empty(),
            "a WORKING pane is a live fix round, not a lingering finish"
        );
        assert_eq!(outcome.closed_panes, 0);
        assert!(working.closed.is_empty());
    }

    #[test]
    fn reconcile_project_never_closes_a_pane_reused_by_a_different_agent() {
        // Card 20261108-b-37df85: `w1:p1` is this task's own recorded
        // pane id, but Herdr now reports a different agent answering
        // there — the id was handed to someone else's session. Reconcile
        // still records this task's own terminal status (that read is
        // off the local status file, not the live listing), but must
        // never close a pane it does not actually own.
        let root = temp_dir("reconcile-reused-pane");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-dddddd\t\
             branch=\trole=explorer\tagent=x-fix-cl\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-explorer-dddddd\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-explorer-dddddd/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20260101-explorer-dddddd/result.md"),
            "# Result\ndone.\n",
        );

        let empty = HashMap::new();
        let mut reused = FakeAgents::new_idle(&[("w1:p1", "y-buil-cl")]);
        let outcome = reconcile_project(
            &root,
            ReconcileRequest {
                only_task: None,
                close_panes: true,
                expire_stale: false,
                lease_minutes: 60,
                lease_overrides: &empty,
                now: now_utc(),
                require_live: true,
            },
            &mut reused,
            |_, _| true,
        );
        assert_eq!(
            outcome.recorded,
            vec!["20260101-explorer-dddddd".to_string()]
        );
        assert_eq!(
            outcome.closed_panes, 0,
            "a pane id reused by a different live agent must never be closed"
        );
        assert!(reused.closed.is_empty());
    }

    #[test]
    fn reconcile_project_skips_when_herdr_is_down_and_live_is_required() {
        let root = temp_dir("reconcile-herdr-down");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-explorer-cccccc\t\
             branch=\trole=explorer\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-explorer-cccccc/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20260101-explorer-cccccc/result.md"),
            "# Result\ndone.\n",
        );
        let empty = HashMap::new();
        let mut agents = FakeAgents::new(&[]).fail_next(1);
        let outcome = reconcile_project(
            &root,
            ReconcileRequest {
                only_task: None,
                close_panes: true,
                expire_stale: true,
                lease_minutes: 60,
                lease_overrides: &empty,
                now: now_utc(),
                require_live: true,
            },
            &mut agents,
            |_, _| true,
        );
        assert!(outcome.herdr_down);
        assert!(outcome.recorded.is_empty());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("state=reconciled"));
    }

    // -- Batched reconcile write leg (Slice 2) ----------------------------

    fn reset_locked_record_folds() {
        LOCKED_RECORD_FOLDS.with(|count| count.set(0));
    }

    fn locked_record_folds() -> usize {
        LOCKED_RECORD_FOLDS.with(std::cell::Cell::get)
    }

    fn seed_unrecorded_candidates(root: &Path, count: usize) -> Vec<String> {
        let mut log = String::new();
        let mut ids = Vec::with_capacity(count);
        for i in 0..count {
            let task_id = format!("20260101-scout-{i:06x}");
            let pane = if i % 3 == 0 {
                format!("w1:p{i}")
            } else {
                String::new()
            };
            log.push_str(&format!(
                "2026-01-01T00:{:02}:00+00:00\tevent=dispatch\ttask={task_id}\tbranch=\trole=scout\tagent=lane-{i}\n",
                i % 60
            ));
            if !pane.is_empty() {
                log.push_str(&format!(
                    "2026-01-01T00:{:02}:01+00:00\tevent=started\ttask={task_id}\tpane={pane}\n",
                    i % 60
                ));
            }
            let (status, has_result) = match i % 4 {
                0 => ("done", true),
                1 => ("done", false),
                2 => ("failed", false),
                _ => ("blocked", true),
            };
            write(
                &root.join(format!(".multiverse/tasks/{task_id}/status")),
                status,
            );
            if has_result {
                write(
                    &root.join(format!(".multiverse/tasks/{task_id}/result.md")),
                    "# Result\ncompleted.\n",
                );
            }
            ids.push(task_id);
        }
        write(&root.join(".multiverse/routing.log"), &log);
        ids
    }

    #[test]
    fn recorded_among_matches_has_recorded_result_over_generated_histories() {
        let root = temp_dir("recorded-among-prop");
        let log_path = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();

        let task_ids = [
            "20260101-scout-000001",
            "20260101-scout-000002",
            "20260101-scout-000003",
            "20260101-scout-000004",
            "20260101-scout-000005",
            "20260101-scout-000006",
        ];

        // Deterministic xorshift64 over 300 generated histories.
        let mut rng: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for case in 0..300 {
            let mut bytes = Vec::new();
            let line_count = (next_u64() % 40) as usize;
            for step in 0..line_count {
                let id = task_ids[(next_u64() as usize) % task_ids.len()];
                let when = format!("2026-01-01T00:{:02}:{:02}+00:00", step / 60, step % 60);
                match next_u64() % 12 {
                    0 | 1 => {
                        bytes.extend_from_slice(
                            format!("{when}\tevent=dispatch\ttask={id}\tbranch=\trole=scout\n")
                                .as_bytes(),
                        );
                    }
                    2 | 3 => {
                        let status = ["done", "blocked", "failed"][(next_u64() as usize) % 3];
                        let state = ["reconciled", DONE_WITHOUT_RESULT][(next_u64() as usize) % 2];
                        bytes.extend_from_slice(
                            format!(
                                "{when}\tevent=result\ttask={id}\tstatus={status}\tstate={state}\trevisions=0\tpane=\n"
                            )
                            .as_bytes(),
                        );
                    }
                    4 => {
                        bytes.extend_from_slice(
                            format!(
                                "{when}\tevent=result\ttask={id}\tstatus=none\tstate=reconciled\trevisions=0\n"
                            )
                            .as_bytes(),
                        );
                    }
                    5 => {
                        // Missing `revisions`.
                        bytes.extend_from_slice(
                            format!(
                                "{when}\tevent=result\ttask={id}\tstatus=done\tstate=reconciled\n"
                            )
                            .as_bytes(),
                        );
                    }
                    6 => {
                        // Missing `state`.
                        bytes.extend_from_slice(
                            format!("{when}\tevent=result\ttask={id}\tstatus=done\trevisions=0\n")
                                .as_bytes(),
                        );
                    }
                    7 => {
                        // Missing `status`.
                        bytes.extend_from_slice(
                            format!(
                                "{when}\tevent=result\ttask={id}\tstate=reconciled\trevisions=0\n"
                            )
                            .as_bytes(),
                        );
                    }
                    8 => {
                        // Non-dispatch/non-result task event.
                        bytes.extend_from_slice(
                            format!("{when}\tevent=started\ttask={id}\tpane=w1:p1\n").as_bytes(),
                        );
                    }
                    9 => {
                        // Supersede does not count as event=result in has_recorded_result.
                        bytes.extend_from_slice(
                            format!(
                                "{when}\tevent=supersede\ttask={id}\tstatus=done\tstate=landed\trevisions=0\n"
                            )
                            .as_bytes(),
                        );
                    }
                    10 => {
                        // Damaged line (bare tokens / invalid envelope).
                        bytes.extend_from_slice(
                            format!("corrupted\tgarbage\ttask={id}\tv=99\n").as_bytes(),
                        );
                    }
                    _ => {
                        // Invalid UTF-8 bytes in a line referencing a task id.
                        bytes.extend_from_slice(when.as_bytes());
                        bytes.extend_from_slice(b"\tevent=result\ttask=");
                        bytes.extend_from_slice(id.as_bytes());
                        bytes.extend_from_slice(b"\tstatus=done\tstate=\xff\xfe\trevisions=0\n");
                    }
                }
            }
            std::fs::write(&log_path, &bytes).unwrap();

            // Check both the full id set and a random subset.
            let all_ids: HashSet<&str> = task_ids.iter().copied().collect();
            let got_all = recorded_among(&root, &all_ids);
            for &id in &task_ids {
                assert_eq!(
                    got_all.contains(id),
                    has_recorded_result(&root, id),
                    "case {case}: mismatch on task {id} for full set"
                );
            }

            let subset: HashSet<&str> = task_ids
                .iter()
                .copied()
                .filter(|_| next_u64().is_multiple_of(2))
                .collect();
            let got_subset = recorded_among(&root, &subset);
            for &id in &subset {
                assert_eq!(
                    got_subset.contains(id),
                    has_recorded_result(&root, id),
                    "case {case}: mismatch on task {id} for subset"
                );
            }
            for id in &got_subset {
                assert!(
                    subset.contains(id.as_str()),
                    "case {case}: recorded_among returned unexpected id {id}"
                );
            }
        }
    }

    #[test]
    fn batched_reconcile_uses_one_locked_fold_and_one_append_and_matches_per_candidate_output() {
        let batched_root = temp_dir("reconcile-batched-20");
        let baseline_root = temp_dir("reconcile-baseline-20");
        let expected_ids = seed_unrecorded_candidates(&batched_root, 20);
        let baseline_ids = seed_unrecorded_candidates(&baseline_root, 20);
        assert_eq!(expected_ids, baseline_ids);

        // Baseline: run the single-shot per-candidate path on the identical fixture.
        let baseline_tasks = sweep_tasks(&baseline_root);
        for task in &baseline_tasks {
            let status = task.file_status.unwrap();
            let state =
                if status == TaskStatus::Done && !has_usable_result_for(&baseline_root, task) {
                    DONE_WITHOUT_RESULT
                } else {
                    "reconciled"
                };
            assert!(append_outcome_if_absent(
                &baseline_root,
                &task.task_id,
                status,
                state,
                task.pane.as_deref(),
            ));
        }

        // Batched path: count locked index::records folds and append_lines calls.
        reset_locked_record_folds();
        crate::log::reset_append_lines_calls();
        let mut agents = FakeAgents::new(&[]);
        let written = reconcile_settled(&batched_root, None, &mut agents);
        let folds = locked_record_folds();
        let appends = crate::log::append_lines_calls();

        assert_eq!(written, expected_ids);
        assert_eq!(
            folds, 1,
            "20 candidates must fold routing.log exactly once under the lock, got {folds}"
        );
        assert_eq!(
            appends, 1,
            "20 candidates must call append_lines exactly once under the lock, got {appends}"
        );

        // Compare result lines modulo the leading timestamp column.
        let strip_timestamp = |log: &str| -> Vec<String> {
            log.lines()
                .filter(|line| line.contains("\tevent=result\t"))
                .map(|line| {
                    line.split_once('\t')
                        .map_or("", |(_, rest)| rest)
                        .to_string()
                })
                .collect()
        };
        let batched_log =
            std::fs::read_to_string(batched_root.join(".multiverse/routing.log")).unwrap();
        let baseline_log =
            std::fs::read_to_string(baseline_root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            strip_timestamp(&batched_log),
            strip_timestamp(&baseline_log),
            "batched result lines must match per-candidate path apart from timestamps"
        );

        // Idempotence: a second reconcile appends nothing and takes no locked fold/append.
        reset_locked_record_folds();
        crate::log::reset_append_lines_calls();
        let second = reconcile_settled(&batched_root, None, &mut agents);
        assert!(second.is_empty());
        assert_eq!(locked_record_folds(), 0);
        assert_eq!(crate::log::append_lines_calls(), 0);
        assert_eq!(
            std::fs::read_to_string(batched_root.join(".multiverse/routing.log")).unwrap(),
            batched_log
        );

        // Stale in-memory snapshot idempotence: even if a caller passes stale
        // unrecorded tasks into reconcile_project_with_tasks, Phase B folds once,
        // sees all 20 already recorded, and makes 0 append_lines calls.
        let mut stale_tasks = baseline_tasks;
        reset_locked_record_folds();
        crate::log::reset_append_lines_calls();
        let empty = HashMap::new();
        let stale_outcome = reconcile_project_with_tasks(
            &batched_root,
            ReconcileRequest {
                only_task: None,
                close_panes: false,
                expire_stale: false,
                lease_minutes: 60,
                lease_overrides: &empty,
                now: now_utc(),
                require_live: false,
            },
            &mut agents,
            &mut stale_tasks,
            |_, _| true,
        );
        assert!(stale_outcome.recorded.is_empty());
        assert_eq!(locked_record_folds(), 1);
        assert_eq!(crate::log::append_lines_calls(), 0);
        assert_eq!(
            std::fs::read_to_string(batched_root.join(".multiverse/routing.log")).unwrap(),
            batched_log
        );
    }

    fn hold_project_lock(root: &Path) -> (mpsc::Sender<()>, thread::JoinHandle<()>) {
        let root = root.to_path_buf();
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _guard = ProjectLog::new(&root).lock().unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        (release_tx, handle)
    }

    /// The receiving end of a writer's first `LockTimeout`, and the hook
    /// that writer installs with `crate::log::with_lock_retry_hook`: it
    /// reports each timeout, then holds the retry until the lock holder
    /// has let go, so the retry never races the release.
    fn lock_retry_signals() -> (
        mpsc::Receiver<mpsc::Sender<()>>,
        impl FnMut() + Send + 'static,
    ) {
        let (timed_out_tx, timed_out_rx) = mpsc::channel();
        let hook = move || {
            let (released_tx, released_rx) = mpsc::channel();
            if timed_out_tx.send(released_tx).is_ok() {
                let _ = released_rx.recv_timeout(Duration::from_secs(60));
            }
        };
        (timed_out_rx, hook)
    }

    /// Wait for the writer's first `LockTimeout` while `holder` still has
    /// the lock, release it, then let the writer retry. `timed_out` drops
    /// here, so any later timeout's hook returns at once.
    fn release_after_first_lock_timeout(
        timed_out: mpsc::Receiver<mpsc::Sender<()>>,
        release_tx: mpsc::Sender<()>,
        holder: thread::JoinHandle<()>,
    ) {
        let released_tx = timed_out
            .recv_timeout(Duration::from_secs(60))
            .expect("writer never reported a LockTimeout while the lock was held");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        // An error only means the writer stopped waiting; its own result
        // still decides the test.
        let _ = released_tx.send(());
    }

    #[test]
    fn append_outcome_if_absent_retries_a_held_lock_and_records() {
        let root = temp_dir("outcome-lock-retry");
        write(&root.join(".multiverse/routing.log"), UNRECORDED_LOG);
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        );
        let (release_tx, holder) = hold_project_lock(&root);
        let (timed_out, hook) = lock_retry_signals();
        let root_for_writer = root.to_path_buf();
        let writer = thread::spawn(move || {
            crate::log::with_lock_retry_hook(hook, || {
                crate::log::with_test_lock_timeout(Duration::from_secs(1), || {
                    append_outcome_if_absent(
                        &root_for_writer,
                        "20250101-fixer-aaaaaa",
                        TaskStatus::Done,
                        "reconciled",
                        None,
                    )
                })
            })
        });
        release_after_first_lock_timeout(timed_out, release_tx, holder);
        assert!(writer.join().unwrap());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("event=result\ttask=20250101-fixer-aaaaaa\tstatus=done"));
    }

    #[test]
    fn reconcile_batch_retries_a_held_lock_and_records() {
        let root = temp_dir("reconcile-lock-retry");
        let expected = seed_unrecorded_candidates(&root, 3);
        let (release_tx, holder) = hold_project_lock(&root);
        let (timed_out, hook) = lock_retry_signals();
        let root_for_writer = root.to_path_buf();
        let writer = thread::spawn(move || {
            crate::log::with_lock_retry_hook(hook, || {
                crate::log::with_test_lock_timeout(Duration::from_secs(1), || {
                    let mut agents = FakeAgents::new(&[]);
                    reconcile_settled(&root_for_writer, None, &mut agents)
                })
            })
        });
        release_after_first_lock_timeout(timed_out, release_tx, holder);
        let written = writer.join().unwrap();
        assert_eq!(written, expected);
    }

    #[test]
    fn batched_reconcile_recovers_cleanly_after_mid_batch_crash_without_duplicates() {
        let root = temp_dir("reconcile-mid-batch-crash");
        let ids = seed_unrecorded_candidates(&root, 20);
        let initial_tasks = sweep_tasks(&root);

        // Simulate a crash after the first 10 complete lines were written,
        // leaving all 20 status files on disk.
        {
            let log = ProjectLog::new(&root);
            let lock = log.lock().unwrap();
            let partial_lines: Vec<String> = initial_tasks[..10]
                .iter()
                .map(|task| {
                    let status = task.file_status.unwrap();
                    let state = if status == TaskStatus::Done && !has_usable_result_for(&root, task)
                    {
                        DONE_WITHOUT_RESULT
                    } else {
                        "reconciled"
                    };
                    format_outcome_line(
                        "2026-01-01T01:00:00+00:00",
                        &task.task_id,
                        status,
                        state,
                        task.pane.as_deref(),
                    )
                })
                .collect();
            lock.append_lines(&partial_lines).unwrap();
        }

        // Rerun reconcile: must complete only the remaining 10 with no duplicates.
        let mut agents = FakeAgents::new(&[]);
        let recovered = reconcile_settled(&root, None, &mut agents);
        assert_eq!(recovered, ids[10..].to_vec());

        let log_text = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let mut result_counts: HashMap<String, usize> = HashMap::new();
        for line in log_text.lines() {
            let parsed = crate::log::parse(line).unwrap();
            if parsed.event() == "result" {
                let id = parsed.fields.get("task").unwrap().clone();
                *result_counts.entry(id).or_default() += 1;
            }
        }
        assert_eq!(result_counts.len(), 20);
        for id in &ids {
            assert_eq!(
                result_counts.get(id).copied(),
                Some(1),
                "task {id} must have exactly one result line after mid-batch recovery"
            );
        }

        // Another rerun appends nothing.
        assert!(reconcile_settled(&root, None, &mut agents).is_empty());
    }

    #[test]
    fn concurrent_threads_reconcile_each_outcome_once() {
        let root = temp_dir("reconcile-concurrent-threads");
        let ids = seed_unrecorded_candidates(&root, 20);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let path = root.to_path_buf();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut agents = FakeAgents::new(&[]);
                barrier.wait();
                reconcile_settled(&path, None, &mut agents)
            }));
        }
        let mut combined = Vec::new();
        for handle in handles {
            combined.extend(handle.join().unwrap());
        }
        combined.sort();
        assert_eq!(
            combined, ids,
            "the two racing threads together must record every task exactly once"
        );

        let log_text = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let mut result_counts: HashMap<String, usize> = HashMap::new();
        for line in log_text.lines() {
            let parsed = crate::log::parse(line).unwrap();
            if parsed.event() == "result" {
                let id = parsed.fields.get("task").unwrap().clone();
                *result_counts.entry(id).or_default() += 1;
            }
        }
        assert_eq!(result_counts.len(), 20);
        for id in &ids {
            assert_eq!(result_counts.get(id).copied(), Some(1), "task {id}");
        }
    }

    #[test]
    fn reconcile_process_worker() {
        let Some(root) = std::env::var_os("MV_STATE_RECONCILE_TEST_PROJECT") else {
            return;
        };
        let root = PathBuf::from(root);
        let barrier = root.join("start");
        let start = std::time::Instant::now();
        while !barrier.exists() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(120),
                "reconcile worker barrier timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // LockTimeout is the production project-lock budget; two workers on
        // a loaded host can exhaust it on a correct run. Retry only that
        // error: a rerun skips whatever the other worker already recorded.
        let retry_until = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut agents = FakeAgents::new(&[]);
        loop {
            let _ = reconcile_settled(&root, None, &mut agents);
            match take_reconcile_write_error() {
                None => break,
                Some(LogError::LockTimeout(_)) if std::time::Instant::now() < retry_until => {}
                Some(error) => panic!("{error}"),
            }
        }
    }

    fn stderr_tail(bytes: &[u8], n: usize) -> String {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }

    #[test]
    fn concurrent_processes_reconcile_each_outcome_once() {
        let root = temp_dir("reconcile-concurrent-procs");
        let ids = seed_unrecorded_candidates(&root, 20);
        let executable = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for _ in 0..2 {
            children.push(
                std::process::Command::new(&executable)
                    .args([
                        "--exact",
                        "tasks::tests::reconcile_process_worker",
                        "--nocapture",
                    ])
                    .env("MV_STATE_RECONCILE_TEST_PROJECT", root.as_os_str())
                    .env_remove("HERDR_PANE_ID")
                    .env_remove("HERDR_SOCKET_PATH")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
        }
        std::fs::write(root.join("start"), b"go").unwrap();
        let mut failures = Vec::new();
        for child in children {
            let output = child.wait_with_output().unwrap();
            if !output.status.success() {
                failures.push(format!(
                    "reconcile worker exited {}; stderr tail:\n{}",
                    output.status,
                    stderr_tail(&output.stderr, 40)
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n---\n"));

        let log_text = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        let mut result_counts: HashMap<String, usize> = HashMap::new();
        for line in log_text.lines() {
            let parsed = crate::log::parse(line).unwrap();
            if parsed.event() == "result" {
                let id = parsed.fields.get("task").unwrap().clone();
                *result_counts.entry(id).or_default() += 1;
            }
        }
        assert_eq!(result_counts.len(), 20);
        for id in &ids {
            assert_eq!(
                result_counts.get(id).copied(),
                Some(1),
                "concurrent processes must append task {id} exactly once"
            );
        }
        assert!(
            crate::index::high_water_seq(&root.join(".multiverse/routing.log"))
                .unwrap()
                .is_some(),
            "fingerprint must remain trusted after concurrent batched reconcile"
        );
    }

    #[test]
    fn current_pane_agents_from_matches_current_pane_agents_across_reconcile() {
        let root = temp_dir("current-pane-agents-from");
        let _ids = seed_unrecorded_candidates(&root, 6);
        let mut tasks = sweep_tasks(&root);
        let expected_before = current_pane_agents(&root).unwrap();
        assert_eq!(current_pane_agents_from(&tasks), expected_before);

        let empty = HashMap::new();
        let mut agents = FakeAgents::new(&[]);
        let outcome = reconcile_project_with_tasks(
            &root,
            ReconcileRequest {
                only_task: None,
                close_panes: false,
                expire_stale: false,
                lease_minutes: 60,
                lease_overrides: &empty,
                now: now_utc(),
                require_live: false,
            },
            &mut agents,
            &mut tasks,
            |_, _| true,
        );
        assert_eq!(outcome.recorded.len(), 6);
        assert_eq!(
            current_pane_agents_from(&tasks),
            current_pane_agents(&root).unwrap()
        );
        assert_eq!(current_pane_agents_from(&tasks), expected_before);
    }

    // -----------------------------------------------------------------
    // Fleet sweep lock: contention, marker fallback, I/O failure, and
    // release by guard drop, panic, early return, and holder death.
    // -----------------------------------------------------------------

    fn sweep_acquired(lock: SweepLock) -> SweepLockGuard {
        match lock {
            SweepLock::Acquired(guard) => guard,
            SweepLock::Held { pid, since } => {
                panic!("sweep lock unexpectedly held by pid {pid} since {since}")
            }
        }
    }

    fn sweep_held(lock: SweepLock) -> (u64, String) {
        match lock {
            SweepLock::Acquired(_) => panic!("acquired a sweep lock that is already held"),
            SweepLock::Held { pid, since } => (pid, since),
        }
    }

    #[test]
    fn sweep_lock_reports_held_with_the_holders_marker_until_its_guard_drops() {
        let state = temp_dir("sweep-lock-held");
        let first = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
        let marker: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state.join("sweep.lock")).unwrap())
                .unwrap();
        let since = marker["since"].as_str().unwrap().to_string();
        assert_ne!(since, "unknown");

        // `flock` locks an open file description, so a second open from
        // this same process contends exactly as a second process would.
        let (pid, held_since) = sweep_held(try_acquire_sweep_lock(&state).unwrap());
        assert_eq!(pid, u64::from(std::process::id()));
        assert_eq!(held_since, since);

        drop(first);
        let _second = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
    }

    #[test]
    fn sweep_lock_held_marker_falls_back_to_pid_0_and_unknown_when_malformed() {
        let state = temp_dir("sweep-lock-malformed");
        let _first = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
        for marker in ["not json\n", "{\"pid\": \"seven\", \"since\": 12}\n", ""] {
            std::fs::write(state.join("sweep.lock"), marker).unwrap();
            assert_eq!(
                sweep_held(try_acquire_sweep_lock(&state).unwrap()),
                (0, "unknown".to_string()),
                "marker {marker:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn sweep_lock_path_occupied_by_a_directory_is_an_io_error_and_left_untouched() {
        let state = temp_dir("sweep-lock-dir");
        let path = state.join("sweep.lock");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "keep me").unwrap();

        match try_acquire_sweep_lock(&state) {
            Err(err) => assert_eq!(
                err.raw_os_error(),
                Some(rustix::io::Errno::ISDIR.raw_os_error()),
                "{err}"
            ),
            Ok(SweepLock::Acquired(_)) => panic!("took a directory as the sweep lock"),
            Ok(SweepLock::Held { .. }) => panic!("reported a directory as a held sweep lock"),
        }
        assert!(std::fs::symlink_metadata(&path).unwrap().is_dir());
        assert_eq!(
            std::fs::read_to_string(path.join("inside")).unwrap(),
            "keep me"
        );
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&*state).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn sweep_lock_refuses_a_symlinked_lock_path_and_leaves_its_target_untouched() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let state = temp_dir("sweep-lock-symlink");
        let target = state.join("victim");
        std::fs::write(&target, b"keep me\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let path = state.join("sweep.lock");
        symlink(&target, &path).unwrap();

        match try_acquire_sweep_lock(&state) {
            Err(err) => assert_eq!(
                err.raw_os_error(),
                Some(rustix::io::Errno::LOOP.raw_os_error()),
                "{err}"
            ),
            Ok(SweepLock::Acquired(_)) => panic!("took the sweep lock through a symlink"),
            Ok(SweepLock::Held { .. }) => panic!("reported a symlink as a held sweep lock"),
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());

        // With the symlink gone, the same state dir takes the lock normally.
        std::fs::remove_file(&path).unwrap();
        let _guard = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me\n");
    }

    #[cfg(unix)]
    #[test]
    fn sweep_lock_acquire_writes_its_marker_to_a_0600_file_and_releases_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let state = temp_dir("sweep-lock-mode");
        let path = state.join("sweep.lock");
        // A stale, longer marker at a loose mode: acquiring must replace
        // it whole and tighten the file to 0600 through the descriptor.
        std::fs::write(&path, "x".repeat(256)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let guard = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let marker: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(marker["pid"].as_u64(), Some(u64::from(std::process::id())));
        assert_ne!(marker["since"].as_str().unwrap(), "unknown");

        drop(guard);
        let _again = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
    }

    #[test]
    fn sweep_lock_is_released_by_a_panic_or_an_early_return_while_held() {
        let state = temp_dir("sweep-lock-unwind");
        let unwound = std::panic::catch_unwind(|| {
            let _guard = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
            panic!("sweep pass panics while holding the lock");
        });
        assert!(unwound.is_err());
        drop(sweep_acquired(try_acquire_sweep_lock(&state).unwrap()));

        let pass = |state: &Path| -> std::io::Result<()> {
            let _guard = sweep_acquired(try_acquire_sweep_lock(state)?);
            std::fs::read_to_string(state.join("missing-input"))?;
            Ok(())
        };
        assert!(pass(&state).is_err());
        let _reacquired = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
    }

    /// Env var [`sweep_lock_recovers_from_a_killed_holder_process`]'s
    /// re-exec'd child checks: its value is the state dir whose sweep lock
    /// it takes and keeps until killed.
    const SWEEP_HOLD_VAR: &str = "MV_STATE_SWEEP_LOCK_TEST_HOLD_DIR";

    #[test]
    fn sweep_lock_recovers_from_a_killed_holder_process() {
        if let Ok(state) = std::env::var(SWEEP_HOLD_VAR) {
            let state = PathBuf::from(state);
            let _guard = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
            std::fs::write(state.join("ready"), b"").unwrap();
            // Never releases: only the parent's kill ends this child. The
            // deadline only stops an orphan lingering, and exits without
            // running the guard's drop either way.
            thread::sleep(Duration::from_secs(120));
            std::process::exit(3);
        }

        let state = temp_dir("sweep-lock-killed");
        let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("tasks::tests::sweep_lock_recovers_from_a_killed_holder_process")
            .arg("--nocapture")
            .env(SWEEP_HOLD_VAR, &*state)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn helper child process");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !state.join("ready").exists() {
            let exited = holder.try_wait().unwrap();
            if exited.is_none() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let _ = holder.kill();
            let output = holder.wait_with_output().unwrap();
            panic!(
                "holder child never took the sweep lock (exit {}); stderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let (pid, _) = sweep_held(try_acquire_sweep_lock(&state).unwrap());
        assert_eq!(pid, u64::from(holder.id()));

        holder.kill().unwrap();
        assert!(!holder.wait().unwrap().success());

        // The dead holder's marker is still on disk, but a stale marker
        // never blocks: the next pass takes the lock and restamps it.
        let _guard = sweep_acquired(try_acquire_sweep_lock(&state).unwrap());
        let marker: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state.join("sweep.lock")).unwrap())
                .unwrap();
        assert_eq!(marker["pid"].as_u64(), Some(u64::from(std::process::id())));
    }

    fn landed_writer_root(tag: &str) -> (TempDir, String) {
        let root = temp_dir(tag);
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "main@example.invalid"]);
        git(&root, &["config", "user.name", "Main Test"]);
        std::fs::write(root.join("README"), "seed\n").unwrap();
        git(&root, &["add", "README"]);
        git(&root, &["commit", "-q", "-m", "seed"]);
        let base = crate::worktrees::test_support::git()
            .arg("-C")
            .arg(&*root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let base = String::from_utf8_lossy(&base.stdout).trim().to_string();
        git(
            &root,
            &["branch", "multiverse/20260101-fixer-aaaaaa", &base],
        );
        git(
            &root,
            &[
                "update-ref",
                "refs/multiverse/base/20260101-fixer-aaaaaa",
                &base,
            ],
        );
        git(
            &root,
            &["checkout", "-q", "multiverse/20260101-fixer-aaaaaa"],
        );
        std::fs::write(root.join("work.txt"), "a\n").unwrap();
        git(&root, &["add", "work.txt"]);
        git(&root, &["commit", "-q", "-m", "work"]);
        git(&root, &["checkout", "-q", "main"]);
        git(
            &root,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge lane",
                "multiverse/20260101-fixer-aaaaaa",
            ],
        );
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=multiverse/20260101-fixer-aaaaaa\trole=fixer\n\
             2026-01-01T00:05:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();
        (root, "20260101-fixer-aaaaaa".to_string())
    }

    /// Card `20261229-b-137a76`: a pruned lane's card cites the commit that
    /// proved the landing, by merge subject or `Task:` trailer, though trunk
    /// has moved on since and even when the recorded merged tip is not in
    /// trunk. Revert: ignore `proof` in `landing_sha`.
    #[test]
    fn a_pruned_lanes_card_cites_the_commit_that_proved_its_landing() {
        for (by_trailer, stale_ref) in [(false, false), (true, false), (true, true)] {
            let case = format!("by_trailer={by_trailer} stale_ref={stale_ref}");
            let (root, task) = landed_writer_root("pruned-landing-evidence");
            let branch = format!("multiverse/{task}");
            if by_trailer {
                git(&root, &["reset", "-q", "--hard", "HEAD~1"]);
                git(&root, &["merge", "--squash", "-q", &branch]);
                let message = format!("feat: work\n\nTask: {task}");
                git(&root, &["commit", "-q", "-m", &message]);
            } else {
                let subject = format!("Merge lane {task}");
                git(&root, &["commit", "--amend", "-q", "-m", &subject]);
            }
            let landing = git_short(&root, "HEAD");
            if stale_ref {
                let merged = format!("refs/multiverse/merged/{task}");
                git(&root, &["update-ref", &merged, &branch]);
            }
            git(&root, &["branch", "-D", &branch]);
            commit_on_branch(&root, "main", "later.txt", "later\n");
            assert_ne!(git_short(&root, "HEAD"), landing, "{case}");

            let item = crate::backlog::add(
                &root,
                "landed work",
                "nexus",
                "tracked",
                None,
                None,
                None,
                "P2",
                None,
            )
            .unwrap();
            crate::backlog::link_task(&root, &item.item, &task, true, None).unwrap();
            let closed = close_merged_backlog_links(&root, &sweep_tasks(&root), true);
            assert_eq!(closed.len(), 1, "{case}: {closed:?}");
            assert_eq!(closed[0].1, landing, "{case}");
            let items = crate::backlog::read_items(&root, false);
            assert_eq!(items[0].state, "done", "{case}");
            assert_eq!(items[0].evidence, landing, "{case}");
        }
    }

    /// With no proof, no merged ref and no branch there is no commit to cite,
    /// and `HEAD` is not one. Revert: fall back to `HEAD` in `landing_sha`.
    #[test]
    fn a_landing_with_no_known_commit_never_cites_head() {
        let (root, task) = landed_writer_root("unknown-landing-commit");
        git(&root, &["branch", "-D", &format!("multiverse/{task}")]);
        assert_eq!(
            landing_sha(&root, &task, None).unwrap(),
            LANDING_COMMIT_UNKNOWN
        );
    }

    /// A failed landing-SHA read must not silently fall back to a different
    /// ref or to HEAD. Backlog closure keeps the task linked and can retry.
    #[test]
    fn merged_evidence_never_falls_back_after_a_failed_or_hung_read() {
        use crate::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "tasks::tests::merged_evidence_never_falls_back_after_a_failed_or_hung_read",
                dir.path(),
            );
            return;
        };
        let branch_ref = "refs/heads/multiverse/20260101-fixer-aaaaaa";
        let merged_ref = "refs/multiverse/merged/20260101-fixer-aaaaaa";
        for hang in [false, true] {
            for (spec, short, record_ref, prune) in [
                (branch_ref, true, false, false),
                (merged_ref, false, true, false),
                (merged_ref, true, true, false),
                // The landing commit, whose sha is known once it is made.
                ("", true, false, true),
            ] {
                let (root, task) = landed_writer_root("unreadable-landing-sha");
                let branch = format!("multiverse/{task}");
                if record_ref {
                    git(
                        &root,
                        &[
                            "update-ref",
                            &format!("refs/multiverse/merged/{task}"),
                            &branch,
                        ],
                    );
                }
                if prune {
                    // This subject is the durable landing evidence once the
                    // branch is gone, and the commit landing_sha shortens.
                    git(
                        &root,
                        &[
                            "commit",
                            "--amend",
                            "-q",
                            "-m",
                            &format!("Merge lane {task}"),
                        ],
                    );
                    git(&root, &["branch", "-d", &branch]);
                }
                let option = if short { "--short " } else { "" };
                let spec = if prune {
                    git_stdout(&root, &["rev-parse", "HEAD"]).unwrap()
                } else {
                    spec.to_string()
                };
                let query = format!("*rev-parse --verify --quiet {option}{}", spec.trim());
                let item = crate::backlog::add(
                    &root,
                    "landed work",
                    "nexus",
                    "tracked",
                    None,
                    None,
                    None,
                    "P2",
                    None,
                )
                .unwrap();
                crate::backlog::link_task(&root, &item.item, &task, true, None).unwrap();
                let pass = || {
                    assert_eq!(merged_evidence(&root, &task), None, "{query}");
                    assert!(close_merged_backlog_links(&root, &sweep_tasks(&root), true).is_empty());
                };
                if hang {
                    test_support::while_git_hangs_for(&fake, &query, Duration::from_secs(2), pass);
                } else {
                    test_support::while_git_fails(&fake, &query, pass);
                }
                let items = crate::backlog::read_items(&root, false);
                let pending = items.iter().find(|i| i.item == item.item).unwrap();
                assert_ne!(pending.state, "done", "{query}");
                assert_eq!(pending.task_id, task, "{query}");
                let later = close_merged_backlog_links(&root, &sweep_tasks(&root), true);
                assert_eq!(later.len(), 1, "{query}");
                assert!(later[0].2, "{query}");
            }
        }
    }

    #[test]
    fn close_merged_backlog_links_closes_only_when_the_lane_covers_the_card() {
        let (root, task) = landed_writer_root("covers-card-close");
        let item = crate::backlog::add(
            &root,
            "port auto_supersede",
            "nexus",
            "tracked",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        crate::backlog::link_task(&root, &item.item, &task, true, None).unwrap();

        let tasks = sweep_tasks(&root);
        let closed = close_merged_backlog_links(&root, &tasks, true);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].0, item.item);
        assert!(closed[0].2);

        let items = crate::backlog::read_items(&root, false);
        let reread = items.iter().find(|i| i.item == item.item).unwrap();
        assert_eq!(reread.state, "done");
        assert_eq!(reread.evidence, closed[0].1);
    }

    /// The two merge cases of the `--covers-card` guard, side by side: a
    /// note already on the card at link time does not hold it open, a note
    /// added later does.
    #[test]
    fn close_merged_backlog_links_keeps_a_covered_card_open_only_for_a_note_added_after_the_link() {
        for late in [false, true] {
            let (root, task) = landed_writer_root("covers-card-late-note");
            let add = |title: &str| {
                crate::backlog::add(&root, title, "example", "", None, None, None, "P2", None)
                    .unwrap()
                    .item
            };
            let note = |item: &str, text: &str| {
                // The project's own name, as a lane and its Nexus both sign.
                assert!(crate::backlog::append_annotation_if_absent(
                    &root, item, "example", text, None
                )
                .unwrap());
            };
            let card = add("ship the fix");
            note(&card, "seen before dispatch");
            crate::backlog::link_task(&root, &card, &task, true, None).unwrap();
            if late {
                note(&card, "the same bug is in the drain path");
                note(&card, "and in the retry path");
            }

            let tasks = sweep_tasks(&root);
            let preview = close_merged_backlog_links(&root, &tasks, false);
            assert_eq!(preview.len(), usize::from(!late), "dry run must agree");
            let closed = close_merged_backlog_links(&root, &tasks, true);
            assert_eq!(closed.len(), usize::from(!late));

            let read = || crate::backlog::read_items(&root, false).remove(0);
            let after = read();
            if !late {
                assert_eq!(after.state, "done");
                assert_eq!(after.evidence, closed[0].1);
                assert_eq!(after.annotations.len(), 1);
                continue;
            }
            assert_eq!(after.state, "open");
            assert!(after.task_id.is_empty(), "ready for the next lane");
            assert_eq!(after.annotations.len(), 4);
            let merged = &after.annotations[3];
            assert_eq!(merged.by, "multiverse");
            let landed = merged_evidence(&root, &task).unwrap();
            assert!(
                merged
                    .note
                    .starts_with(&format!("merged {landed} ({task}); left open")),
                "{}",
                merged.note
            );
            assert!(
                merged.note.contains(&after.annotations[1].when)
                    && merged
                        .note
                        .ends_with("example: the same bug is in the drain path (and 1 more)"),
                "must name the note: {}",
                merged.note
            );

            // A later pass has nothing left to say.
            assert!(close_merged_backlog_links(&root, &tasks, true).is_empty());
            assert_eq!(read(), after);
        }
    }

    #[test]
    fn close_merged_backlog_links_annotates_when_the_lane_does_not_cover_the_card() {
        let (root, task) = landed_writer_root("covers-card-annotate");
        let item = crate::backlog::add(
            &root,
            "port auto_supersede",
            "nexus",
            "tracked",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        crate::backlog::link_task(&root, &item.item, &task, false, None).unwrap();

        let tasks = sweep_tasks(&root);
        let closed = close_merged_backlog_links(&root, &tasks, true);
        assert!(
            closed.is_empty(),
            "without covers_card a merge must not close"
        );

        let items = crate::backlog::read_items(&root, false);
        let reread = items.iter().find(|i| i.item == item.item).unwrap();
        assert_eq!(reread.state, "open");
        assert!(
            reread.task_id.is_empty(),
            "partial merge must clear the finished task_id so grant can select the card"
        );
        assert_eq!(reread.annotations.len(), 1);
        assert_eq!(reread.annotations[0].by, "multiverse");
        assert!(
            reread.annotations[0].note.starts_with("merged ")
                && reread.annotations[0].note.contains(&format!("({task})"))
                && reread.annotations[0]
                    .note
                    .ends_with("; lane did not cover the whole card"),
            "{}",
            reread.annotations[0].note
        );
    }

    #[test]
    fn close_merged_backlog_links_unlinks_the_round_without_unlinking_a_newer_task() {
        let (root, owner) = landed_writer_root("covers-card-round");
        let mut round = sweep_tasks(&root).remove(0);
        round.task_id = "20261226-builder-aaaaaa".to_string();
        assert_ne!(round.task_id, owner);
        let item = crate::backlog::add(
            &root,
            "ship the rest",
            "example",
            "",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        crate::backlog::link_task(&root, &item.item, &round.task_id, false, None).unwrap();
        let snapshot = crate::backlog::read_items(&root, false);
        let tasks = [round];
        assert!(close_merged_backlog_links_from_items(&root, &tasks, &snapshot, true).is_empty());
        let items = crate::backlog::read_items(&root, false);
        assert!(
            items[0].task_id.is_empty(),
            "unlink the round, not the lane owner"
        );
        assert_eq!(items[0].annotations.len(), 1);
        assert!(items[0].annotations[0].note.contains(&format!("({owner})")));

        let newer = "20261226-builder-bbbbbb";
        crate::backlog::link_task(&root, &item.item, newer, true, None).unwrap();
        assert!(close_merged_backlog_links_from_items(&root, &tasks, &snapshot, true).is_empty());
        let items = crate::backlog::read_items(&root, false);
        assert_eq!(items[0].task_id, newer);
        assert!(items[0].covers_card);
        assert_eq!(items[0].annotations.len(), 1);
    }

    fn git_short(root: &Path, spec: &str) -> String {
        let output = crate::worktrees::test_support::git()
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--verify", "--quiet", "--short", spec])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git rev-parse --short {spec} failed"
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn close_merged_backlog_links_leaves_an_uncovered_card_ready_for_the_next_lane() {
        let (root, task) = landed_writer_root("covers-card-ready");
        let item = crate::backlog::add(
            &root,
            "port auto_supersede",
            "nexus",
            "tracked",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        crate::backlog::link_task(&root, &item.item, &task, false, None).unwrap();
        let before = crate::backlog::read_items(&root, false)
            .into_iter()
            .find(|i| i.item == item.item)
            .unwrap();
        assert!(before.is_open());
        assert_eq!(before.task_id, task);

        let closed = close_merged_backlog_links(&root, &sweep_tasks(&root), true);
        assert!(closed.is_empty());

        let after = crate::backlog::read_items(&root, false)
            .into_iter()
            .find(|i| i.item == item.item)
            .unwrap();
        assert!(after.is_open());
        assert!(
            after.task_id.is_empty(),
            "grant top_ready_card selects open cards with an empty task_id"
        );
        assert_eq!(after.annotations.len(), 1);
    }

    #[test]
    fn close_merged_backlog_links_does_not_reannotate_after_another_commit_reaches_main() {
        let (root, task) = landed_writer_root("covers-card-resweep");
        let item = crate::backlog::add(
            &root,
            "port auto_supersede",
            "nexus",
            "tracked",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        crate::backlog::link_task(&root, &item.item, &task, false, None).unwrap();

        let merge_head = git_short(&root, "HEAD");
        let landing = git_short(&root, &format!("refs/heads/multiverse/{task}"));
        std::fs::write(root.join("later.txt"), "later\n").unwrap();
        git(&root, &["add", "later.txt"]);
        git(&root, &["commit", "-q", "-m", "later on main"]);
        let delayed_head = git_short(&root, "HEAD");
        assert_ne!(delayed_head, landing);
        assert_ne!(delayed_head, merge_head);

        let closed = close_merged_backlog_links(&root, &sweep_tasks(&root), true);
        assert!(closed.is_empty());
        let first = crate::backlog::read_items(&root, false)
            .into_iter()
            .find(|i| i.item == item.item)
            .unwrap();
        assert_eq!(first.annotations.len(), 1);
        let expected = format!("merged {landing} ({task}); lane did not cover the whole card");
        assert_eq!(first.annotations[0].note, expected);
        assert_ne!(landing, delayed_head);

        std::fs::write(root.join("later2.txt"), "again\n").unwrap();
        git(&root, &["add", "later2.txt"]);
        git(&root, &["commit", "-q", "-m", "another on main"]);
        let closed = close_merged_backlog_links(&root, &sweep_tasks(&root), true);
        assert!(closed.is_empty());
        let second = crate::backlog::read_items(&root, false)
            .into_iter()
            .find(|i| i.item == item.item)
            .unwrap();
        assert_eq!(second.annotations.len(), 1);
        assert_eq!(second.annotations[0].note, first.annotations[0].note);
        assert!(second.task_id.is_empty());
    }
}
