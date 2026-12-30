//! The fleet dispatch queue: a durable FIFO in `<fleet state>/dispatch-queue/`.
//!
//! A ticket is a parked dispatch: the task id is already minted and the
//! brief and request are frozen beside it, so a later drain starts from
//! those bytes and never re-reads the operator's argv. Unlike
//! [`crate::heavy_store`], a ticket is *not* owned by a live process: it
//! persists after the enqueuing process exits, and only [`QueueStore::cancel`]
//! (or a drain, through [`QueueStore::with_lock`]) removes it.
//!
//! Layout (directories are created `0700`, every file `0600`):
//!
//! ```text
//! dispatch-queue/queue.lock                       short mutex: enqueue, cancel, drain pick
//! dispatch-queue/tickets/<seq:012>-<task_id>.json one per queued dispatch
//! dispatch-queue/briefs/<task_id>.md              frozen rendered brief
//! dispatch-queue/requests/<task_id>.json          frozen request fields
//! dispatch-queue/telemetry.jsonl                  current events, never brief text
//! dispatch-queue/telemetry.jsonl.1                one rotated generation
//! ```
//!
//! Tickets are pretty JSON plus a trailing newline, `schema_version` 1,
//! `deny_unknown_fields`. A field added later must be optional with
//! `#[serde(default)]`. `seq` is 1 + the highest queued `seq`, taken under
//! `queue.lock`, the same rule as `heavy_store::enqueue`.
//!
//! [`QueueStore::enqueue`] writes and fsyncs the brief and the request
//! before the ticket, so a ticket never names a missing brief; a crash in
//! between leaves only unreferenced frozen inputs, which never appear in a
//! [`QueueStore::snapshot`] and are overwritten by the next enqueue of that
//! task id.
//!
//! [`QueueStore::snapshot`] takes no lock and creates nothing. A missing
//! directory is an empty queue; a corrupt ticket is an error naming the
//! file, never an empty queue. The result may be stale at once; never admit
//! on it.
//!
//! Lock order: `sweep.lock` → `dispatch.lock` → `queue.lock` → project lock
//! → `routing.log.lock`. Never reverse an arrow, and never hold `queue.lock`
//! together with `heavy.lock`. Callers that cancel or drain take the fleet
//! `dispatch.lock` first; this module only ever takes `queue.lock`.
//!
//! Under `MULTIVERSE_READ_ONLY=1` (read when the handle is created) the
//! store writes nothing: enqueue, cancel and [`QueueStore::with_lock`] refuse
//! with [`StoreError::ReadOnly`], and telemetry appends are dropped.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use mv_config::roles::Role;
use serde::{Deserialize, Serialize};

/// Current on-disk schema of tickets.
pub const SCHEMA_VERSION: u32 = 1;

const SEQ_WIDTH: usize = 12;
const LOCK_NAME: &str = "dispatch-queue";
const TELEMETRY_ROTATE_BYTES: u64 = 4 * 1024 * 1024;

/// Filesystem, lock, schema, and validation failures.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
    #[error("invalid dispatch-queue JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// A file under `tickets/` that cannot be read as a ticket.
    #[error("corrupt dispatch-queue ticket {}: {reason}", path.display())]
    CorruptTicket { path: PathBuf, reason: String },
    /// A dispatch-queue path that exists but cannot be read: a directory
    /// where a file belongs, a symlink (never followed), or a permission
    /// failure. Names the path; never read as an empty queue.
    #[error("cannot read dispatch-queue path {}: {source}", path.display())]
    Unreadable { path: PathBuf, source: io::Error },
    #[error("unsupported dispatch-queue schema version {0}")]
    UnsupportedSchema(u32),
    #[error("invalid dispatch-queue state: {0}")]
    Invalid(String),
    #[error("task {0} is already queued")]
    AlreadyQueued(String),
    #[error("MULTIVERSE_READ_ONLY=1: the dispatch queue is not written")]
    ReadOnly,
}

/// One ticket file. No argv, pane text, or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub schema_version: u32,
    pub task_id: String,
    pub project: String,
    /// Backlog id, or empty.
    pub card: String,
    /// A current role config key; readers also accept legacy keys.
    pub role: String,
    /// Backlog P-level, or 0.
    pub priority: u32,
    /// RFC 3339.
    pub enqueued_at: String,
    /// Frozen seat names, in chain order.
    pub seat_chain: Vec<String>,
    /// Dispatch `--prefer` seats, in order.
    pub prefer: Vec<String>,
    /// `unpinned`, `pinned:<seat>`, or `borrowed_critic:<seat>`.
    pub pin: String,
    /// `fleet` or `own:<project>`.
    pub pool: String,
    pub reviewing: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    pub exclude_vendor: Vec<String>,
    pub commits: Vec<String>,
    pub scope: Vec<String>,
    pub input: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub full: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_revise: Option<String>,
}

/// One queued ticket in a [`QueueSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTicket {
    /// 1-based position in queue order.
    pub position: usize,
    /// Position key; lower is earlier.
    pub seq: u64,
    pub ticket: Ticket,
}

/// One [`QueueStore::read_telemetry_checked`] pass: the events that parsed,
/// plus the 1-based numbers of lines that did not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelemetryRead {
    /// The current or rotated telemetry path that was read.
    pub path: PathBuf,
    /// Every line that parsed, in file order.
    pub events: Vec<TelemetryEvent>,
    /// 1-based line numbers skipped as unparseable: torn, corrupt, not
    /// UTF-8, or an event kind this build does not know.
    pub skipped_lines: Vec<usize>,
}

impl TelemetryRead {
    /// One-line stderr warning naming the file and skipped lines, or `None`
    /// when every line parsed.
    pub fn warning(&self) -> Option<String> {
        if self.skipped_lines.is_empty() {
            return None;
        }
        let lines: Vec<String> = self.skipped_lines.iter().map(usize::to_string).collect();
        Some(format!(
            "warning: dispatch-queue telemetry {}: skipped {} unreadable line(s) ({}); wait and ETA figures may be incomplete",
            self.path.display(),
            self.skipped_lines.len(),
            format_line_list(&lines),
        ))
    }
}

/// `line 3` or `lines 3, 7, 9`, capped at five numbers.
fn format_line_list(lines: &[String]) -> String {
    const SHOWN: usize = 5;
    let label = if lines.len() == 1 { "line" } else { "lines" };
    let mut text = lines[..lines.len().min(SHOWN)].join(", ");
    if lines.len() > SHOWN {
        text.push_str(&format!(", +{} more", lines.len() - SHOWN));
    }
    format!("{label} {text}")
}

/// Every queued ticket, in `seq` order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub waiting: Vec<QueuedTicket>,
}

/// What [`QueueStore::cancel`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The ticket, brief, and request were removed.
    Removed,
    /// No ticket is queued under that task id; nothing was touched.
    NotFound,
}

/// A `telemetry.jsonl` event kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryKind {
    Enqueue,
    Skip,
    Start,
    Cancel,
    Drop,
}

/// One `telemetry.jsonl` line. Never carries brief text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryEvent {
    /// RFC 3339.
    pub at: String,
    pub task_id: String,
    pub project: String,
    pub event: TelemetryKind,
    pub wait_seconds: u64,
    pub reason: Option<String>,
}

/// `<state>/dispatch-queue`.
pub fn queue_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("dispatch-queue")
}

/// The short mutex for enqueue, cancel, and a drain's pick.
pub fn lock_path(state_dir: &Path) -> PathBuf {
    queue_dir(state_dir).join("queue.lock")
}

/// The ticket directory.
pub fn tickets_dir(state_dir: &Path) -> PathBuf {
    queue_dir(state_dir).join("tickets")
}

/// A task's frozen brief.
pub fn brief_path(state_dir: &Path, task_id: &str) -> PathBuf {
    queue_dir(state_dir)
        .join("briefs")
        .join(format!("{task_id}.md"))
}

/// A task's frozen request.
pub fn request_path(state_dir: &Path, task_id: &str) -> PathBuf {
    queue_dir(state_dir)
        .join("requests")
        .join(format!("{task_id}.json"))
}

/// The current telemetry log, rotated before an append when over 4 MiB.
pub fn telemetry_path(state_dir: &Path) -> PathBuf {
    queue_dir(state_dir).join("telemetry.jsonl")
}

/// The single previous generation of telemetry.
pub fn telemetry_previous_path(state_dir: &Path) -> PathBuf {
    queue_dir(state_dir).join("telemetry.jsonl.1")
}

/// A handle on one fleet state directory's queue. Creating or dropping it
/// touches nothing on disk.
#[derive(Debug, Clone)]
pub struct QueueStore {
    state_dir: PathBuf,
    read_only: bool,
}

impl QueueStore {
    /// The queue under `state_dir` (the resolved fleet state directory,
    /// the same one that holds `dispatch.lock` and `heavy/`). Reads
    /// `MULTIVERSE_READ_ONLY` once, here.
    pub fn new(state_dir: &Path) -> QueueStore {
        QueueStore {
            state_dir: state_dir.to_path_buf(),
            read_only: std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1"),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Queue `ticket` at the back, with its frozen brief and request.
    /// Returns its 1-based position. Under `queue.lock`: refuses a task id
    /// that is already queued, writes and fsyncs the brief and request,
    /// then the ticket with `seq` = 1 + the highest queued `seq`.
    pub fn enqueue(
        &self,
        ticket: &Ticket,
        brief_md: &str,
        request_json: &serde_json::Value,
    ) -> Result<usize, StoreError> {
        self.refuse_if_read_only()?;
        validate_ticket(ticket, RoleKeys::Current)?;
        let mut ticket_bytes = serde_json::to_vec_pretty(ticket)?;
        ticket_bytes.push(b'\n');
        let mut request_bytes = serde_json::to_vec_pretty(request_json)?;
        request_bytes.push(b'\n');

        let _lock = self.lock()?;
        let tickets = tickets_dir(&self.state_dir);
        let brief = brief_path(&self.state_dir, &ticket.task_id);
        let request = request_path(&self.state_dir, &ticket.task_id);
        for dir in [tickets.as_path(), parent(&brief), parent(&request)] {
            mv_core::private::ensure_dir(dir)?;
        }
        let queued = list_ticket_names(&tickets)?;
        // By file name: ids that differ only in case share a brief on Windows.
        if queued
            .iter()
            .any(|name| crate::names::same_file(&name.task_id, &ticket.task_id))
        {
            return Err(StoreError::AlreadyQueued(ticket.task_id.clone()));
        }
        let seq = queued.last().map_or(1, |name| name.seq + 1);

        // Frozen inputs first, each fsynced with its directory entry, so the
        // ticket that makes the entry visible never names a missing file.
        mv_core::atomic::write_atomic(&brief, brief_md.as_bytes())?;
        mv_core::atomic::write_atomic(&request, &request_bytes)?;
        mv_core::atomic::write_atomic(
            &tickets.join(ticket_name(seq, &ticket.task_id)),
            &ticket_bytes,
        )?;
        Ok(queued.len() + 1)
    }

    /// Remove `task_id`'s ticket, brief, and request under `queue.lock`.
    /// [`CancelOutcome::NotFound`] when no ticket is queued under it, in
    /// which case nothing is touched. A caller that may race a drain takes
    /// `dispatch.lock` first.
    pub fn cancel(&self, task_id: &str) -> Result<CancelOutcome, StoreError> {
        self.refuse_if_read_only()?;
        if !mv_core::id::is_valid_identifier(task_id) {
            return Err(invalid(&format!("invalid task id {task_id:?}")));
        }
        if !exists(&queue_dir(&self.state_dir))? {
            return Ok(CancelOutcome::NotFound);
        }
        let _lock = self.lock()?;
        let tickets = tickets_dir(&self.state_dir);
        let matching: Vec<_> = list_ticket_names(&tickets)?
            .into_iter()
            .filter(|name| name.task_id == task_id)
            .collect();
        if matching.is_empty() {
            return Ok(CancelOutcome::NotFound);
        }
        // Ticket first: once it is gone the entry is no longer queued, even
        // if removing a frozen input then fails.
        for name in &matching {
            remove_if_present(&name.path)?;
        }
        mv_core::atomic::flush_entries(&tickets)?;
        for path in [
            brief_path(&self.state_dir, task_id),
            request_path(&self.state_dir, task_id),
        ] {
            remove_if_present(&path)?;
            if let Some(dir) = path.parent().filter(|dir| dir.is_dir()) {
                mv_core::atomic::flush_entries(dir)?;
            }
        }
        Ok(CancelOutcome::Removed)
    }

    /// Lock-free read for `queue`, the board, and `status --json`. Creates
    /// nothing and never waits on `queue.lock`. A missing directory is an
    /// empty queue. Fails closed, naming the file: a ticket that does not
    /// parse (empty, truncated, corrupt, or a future `schema_version`),
    /// whose contents disagree with its name, or that is a symlink (never
    /// followed), a directory, or unreadable is
    /// [`StoreError::CorruptTicket`]; an unreadable `tickets/` directory is
    /// [`StoreError::Unreadable`]. One bad ticket never drops silently.
    pub fn snapshot(&self) -> Result<QueueSnapshot, StoreError> {
        let mut waiting = Vec::new();
        for name in list_ticket_names(&tickets_dir(&self.state_dir))? {
            // `None`: cancelled or picked since the listing.
            let Some(bytes) = read_ticket_bytes(&name.path)? else {
                continue;
            };
            let ticket = parse_ticket(&bytes).map_err(|error| corrupt(&name.path, error))?;
            if ticket.task_id != name.task_id {
                return Err(corrupt(&name.path, "task_id does not match the file name"));
            }
            waiting.push(QueuedTicket {
                position: waiting.len() + 1,
                seq: name.seq,
                ticket,
            });
        }
        Ok(QueueSnapshot { waiting })
    }

    /// Lock-free read of `telemetry.jsonl`: [`QueueStore::read_telemetry_checked`]'s
    /// events alone.
    pub fn read_telemetry(&self) -> Result<Vec<TelemetryEvent>, StoreError> {
        Ok(self.read_telemetry_checked()?.events)
    }

    /// Lock-free read of `telemetry.jsonl`, display-only and failing open.
    /// Creates nothing and never waits on `queue.lock`. A missing or empty
    /// file is empty; a final line without a newline is read normally. A
    /// line that does not parse (torn, corrupt, not UTF-8, or an unknown
    /// future event kind — there is no per-line schema version) is skipped
    /// and its number recorded, so a display reader cannot turn one bad
    /// line into an empty queue and can still say a line was lost. A
    /// symlink (never followed), a directory, or an unreadable file is
    /// [`StoreError::Unreadable`] naming it; callers render that as
    /// degraded, not as a failed command. Never rewrites the file.
    pub fn read_telemetry_checked(&self) -> Result<TelemetryRead, StoreError> {
        Self::read_telemetry_file_checked(telemetry_path(&self.state_dir))
    }

    /// Archived skips for waiting tickets with no event in `current`.
    /// Reads `telemetry.jsonl.1` only when such tickets exist, with the same
    /// damaged-line diagnostics as the current file. Only skips are returned:
    /// merging them into current events must not extend the ETA/start window.
    pub fn read_waiting_skips_checked(
        &self,
        snapshot: &QueueSnapshot,
        current: &[TelemetryEvent],
    ) -> Result<TelemetryRead, StoreError> {
        let seen: HashSet<&str> = current.iter().map(|event| event.task_id.as_str()).collect();
        let missing: HashSet<&str> = snapshot
            .waiting
            .iter()
            .map(|entry| entry.ticket.task_id.as_str())
            .filter(|task_id| !seen.contains(task_id))
            .collect();
        let path = telemetry_previous_path(&self.state_dir);
        if missing.is_empty() {
            return Ok(TelemetryRead {
                path,
                ..TelemetryRead::default()
            });
        }
        let mut read = Self::read_telemetry_file_checked(path)?;
        read.events.retain(|event| {
            event.event == TelemetryKind::Skip && missing.contains(event.task_id.as_str())
        });
        Ok(read)
    }

    fn read_telemetry_file_checked(path: PathBuf) -> Result<TelemetryRead, StoreError> {
        let bytes = match crate::gauge::read_nofollow(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(TelemetryRead {
                    path,
                    ..TelemetryRead::default()
                })
            }
            Err(source) => return Err(StoreError::Unreadable { path, source }),
        };
        let mut events = Vec::new();
        let mut skipped_lines = Vec::new();
        for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
            let parsed = std::str::from_utf8(line).map(str::trim);
            if parsed.is_ok_and(str::is_empty) {
                continue;
            }
            match parsed.ok().and_then(|line| serde_json::from_str(line).ok()) {
                Some(event) => events.push(event),
                None => skipped_lines.push(index + 1),
            }
        }
        Ok(TelemetryRead {
            path,
            events,
            skipped_lines,
        })
    }

    /// Append one line to `telemetry.jsonl` under `queue.lock`. Dropped
    /// without error under `MULTIVERSE_READ_ONLY=1`. Recovers a torn tail
    /// to a private sidecar first; failed writes or syncs roll back.
    /// Before appending, a file over 4 MiB replaces `telemetry.jsonl.1`;
    /// the rename and fresh current file are synced to the directory.
    /// A non-regular archive is left alone with a warning; the current
    /// file keeps growing until the archive is moved aside.
    pub fn append_telemetry(&self, event: &TelemetryEvent) -> Result<(), StoreError> {
        self.append_telemetry_with_limit(event, TELEMETRY_ROTATE_BYTES)
    }

    fn append_telemetry_with_limit(
        &self,
        event: &TelemetryEvent,
        rotate_bytes: u64,
    ) -> Result<(), StoreError> {
        if self.read_only {
            return Ok(());
        }
        validate_telemetry(event)?;
        let line = serde_json::to_string(event)?;
        let _lock = self.lock()?;
        let path = telemetry_path(&self.state_dir);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.len() > rotate_bytes => {
                let previous = telemetry_previous_path(&self.state_dir);
                let rotate = match fs::symlink_metadata(&previous) {
                    Ok(metadata) if !metadata.is_file() => {
                        eprintln!(
                            "queue telemetry: cannot rotate: {} is not a regular file; move it aside",
                            previous.display()
                        );
                        false
                    }
                    Ok(_) => true,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                    Err(error) => return Err(error.into()),
                };
                if rotate {
                    let mut file = open_telemetry(&path, false)?;
                    crate::log::recover_unterminated_tail(
                        &mut file,
                        &path,
                        metadata.len(),
                        crate::log::AppendKind::QueueTelemetry,
                    )
                    .map_err(|error| match error {
                        crate::log::LogError::Io(error) => error,
                        error => io::Error::other(error),
                    })?;
                    // Recovery may have completed a JSON object by adding
                    // its newline; sync that before publishing the archive.
                    file.sync_data()?;
                    drop(file);
                    fs::rename(&path, &previous)?;
                    mv_core::atomic::flush_entries(parent(&path))?;
                    mv_core::atomic::write_atomic(&path, b"")?;
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut file = open_telemetry(&path, true)?;
        crate::log::append_complete_lines_for(
            &mut file,
            &path,
            &[&line],
            crate::log::AppendKind::QueueTelemetry,
        )
        .map_err(|error| match error {
            crate::log::LogError::Io(error) => error,
            error => io::Error::other(error),
        })?;
        Ok(())
    }

    /// [`QueueStore::snapshot`] while holding `queue.lock`. A missing
    /// directory is empty and creates nothing.
    pub fn snapshot_locked(&self) -> Result<QueueSnapshot, StoreError> {
        if !exists(&queue_dir(&self.state_dir))? {
            return Ok(QueueSnapshot::default());
        }
        let _lock = mv_core::lock::acquire_default(&lock_path(&self.state_dir), LOCK_NAME)?;
        self.snapshot()
    }

    /// Waiting tickets whose `project` is `old`, rewritten to `new` (as is
    /// the project's own pool, `own:<old>`) as pretty JSON plus a trailing
    /// newline. A missing directory is empty
    /// and creates nothing. Does not take `queue.lock`; the caller holds it
    /// (or is a lock-free dry-run).
    pub fn planned_project_rewrites(
        &self,
        old: &str,
        new: &str,
    ) -> Result<Vec<(PathBuf, Vec<u8>)>, StoreError> {
        let mut out = Vec::new();
        for name in list_ticket_names(&tickets_dir(&self.state_dir))? {
            let Some(bytes) = read_ticket_bytes(&name.path)? else {
                continue;
            };
            let mut ticket = parse_ticket(&bytes).map_err(|error| corrupt(&name.path, error))?;
            if ticket.project != old {
                continue;
            }
            ticket.project = new.to_string();
            if ticket.pool.strip_prefix("own:") == Some(old) {
                ticket.pool = format!("own:{new}");
            }
            let mut ticket_bytes = serde_json::to_vec_pretty(&ticket)?;
            ticket_bytes.push(b'\n');
            out.push((name.path, ticket_bytes));
        }
        Ok(out)
    }

    /// Rewrite `project` (and an `own:<old>` pool) from `old` to `new` on
    /// every waiting ticket under
    /// `queue.lock`. A missing directory returns 0 and creates nothing.
    pub fn rename_project(&self, old: &str, new: &str) -> Result<usize, StoreError> {
        self.refuse_if_read_only()?;
        if !exists(&queue_dir(&self.state_dir))? {
            return Ok(0);
        }
        let _lock = mv_core::lock::acquire_default(&lock_path(&self.state_dir), LOCK_NAME)?;
        let planned = self.planned_project_rewrites(old, new)?;
        let count = planned.len();
        for (path, bytes) in planned {
            mv_core::atomic::write_atomic(&path, &bytes)?;
        }
        Ok(count)
    }

    /// Run `f` holding `queue.lock`, for a drain's pick. Reentrant on this
    /// thread, so `f` may call [`QueueStore::cancel`] or
    /// [`QueueStore::snapshot`]. The caller already holds `dispatch.lock`.
    pub fn with_lock<T, E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E>
    where
        E: From<StoreError>,
    {
        self.refuse_if_read_only()?;
        let _lock = self.lock()?;
        f()
    }

    fn lock(&self) -> Result<mv_core::lock::LockGuard, StoreError> {
        mv_core::private::ensure_dir(&queue_dir(&self.state_dir))?;
        Ok(mv_core::lock::acquire_default(
            &lock_path(&self.state_dir),
            LOCK_NAME,
        )?)
    }

    fn refuse_if_read_only(&self) -> Result<(), StoreError> {
        if self.read_only {
            return Err(StoreError::ReadOnly);
        }
        Ok(())
    }
}

/// A well-named ticket path.
struct TicketName {
    seq: u64,
    task_id: String,
    path: PathBuf,
}

fn ticket_name(seq: u64, task_id: &str) -> String {
    format!("{seq:0SEQ_WIDTH$}-{task_id}.json")
}

fn parse_ticket_name(name: &str) -> Option<(u64, String)> {
    let stem = name.strip_suffix(".json")?;
    let (seq, task_id) = stem.split_at_checked(SEQ_WIDTH)?;
    let task_id = task_id.strip_prefix('-')?;
    if !seq.bytes().all(|b| b.is_ascii_digit()) || !mv_core::id::is_valid_identifier(task_id) {
        return None;
    }
    Some((seq.parse().ok()?, task_id.to_string()))
}

/// One ticket's bytes, never following a symlink. `None` when it vanished
/// since the listing; a symlink, directory, or unreadable file is
/// [`StoreError::CorruptTicket`] naming it, so it can never drop silently.
fn read_ticket_bytes(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    match crate::gauge::read_nofollow(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(corrupt(path, error)),
    }
}

/// Ticket names in `dir`, sorted by `seq`. Dot-names are staging files and
/// skipped; any other unrecognized entry is a corrupt ticket. Missing `dir`
/// is empty; an unreadable one is [`StoreError::Unreadable`] naming it.
fn list_ticket_names(dir: &Path) -> Result<Vec<TicketName>, StoreError> {
    let unreadable = |source| StoreError::Unreadable {
        path: dir.to_path_buf(),
        source,
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(unreadable(error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let (seq, task_id) = parse_ticket_name(&name)
            .ok_or_else(|| corrupt(&entry.path(), "not a <seq>-<task_id>.json name"))?;
        names.push(TicketName {
            seq,
            task_id,
            path: entry.path(),
        });
    }
    names.sort_by(|a, b| (a.seq, &a.task_id).cmp(&(b.seq, &b.task_id)));
    Ok(names)
}

/// Which role keys a ticket may carry: writes use current keys only,
/// readers also accept legacy ones.
#[derive(Clone, Copy)]
enum RoleKeys {
    Current,
    Any,
}

fn parse_ticket(bytes: &[u8]) -> Result<Ticket, StoreError> {
    let ticket: Ticket = serde_json::from_slice(bytes)?;
    validate_ticket(&ticket, RoleKeys::Any)?;
    Ok(ticket)
}

fn validate_ticket(ticket: &Ticket, roles: RoleKeys) -> Result<(), StoreError> {
    if ticket.schema_version != SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(ticket.schema_version));
    }
    let identifier = mv_core::id::is_valid_identifier;
    if !identifier(&ticket.task_id)
        || bad_text(&ticket.project)
        || !(ticket.card.is_empty() || identifier(&ticket.card))
        || ticket
            .from_revise
            .as_deref()
            .is_some_and(|id| !identifier(id))
        || !ticket.reviewing.iter().all(|id| identifier(id.as_str()))
    {
        return Err(invalid("invalid ticket task, project, card, or lane id"));
    }
    let role = match roles {
        RoleKeys::Current => Role::from_config_key(&ticket.role),
        RoleKeys::Any => Role::from_any_config_key(&ticket.role),
    };
    role.map_err(|_| invalid("unknown ticket role"))?;
    if !valid_pin(&ticket.pin) || !valid_pool(&ticket.pool) {
        return Err(invalid("invalid ticket pin or pool"));
    }
    let lists = [
        &ticket.seat_chain,
        &ticket.prefer,
        &ticket.exclude_vendor,
        &ticket.commits,
        &ticket.scope,
        &ticket.input,
    ];
    if lists
        .iter()
        .any(|list| list.iter().any(|item| bad_text(item.as_str())))
        || [&ticket.into, &ticket.column]
            .iter()
            .any(|field| field.as_deref().is_some_and(bad_text))
        || ticket
            .title
            .as_deref()
            .is_some_and(|title| title.chars().any(char::is_control))
    {
        return Err(invalid("invalid ticket text field"));
    }
    if mv_core::time::parse_flexible(&ticket.enqueued_at).is_err() {
        return Err(invalid("invalid ticket timestamp"));
    }
    Ok(())
}

fn validate_telemetry(event: &TelemetryEvent) -> Result<(), StoreError> {
    if mv_core::time::parse_flexible(&event.at).is_err()
        || !mv_core::id::is_valid_identifier(&event.task_id)
        || bad_text(&event.project)
    {
        return Err(invalid("invalid telemetry event"));
    }
    Ok(())
}

/// `unpinned`, `pinned:<seat>`, or `borrowed_critic:<seat>`.
fn valid_pin(pin: &str) -> bool {
    pin == "unpinned"
        || pin
            .strip_prefix("pinned:")
            .or_else(|| pin.strip_prefix("borrowed_critic:"))
            .is_some_and(mv_core::id::is_valid_identifier)
}

/// `fleet` or `own:<project>`.
fn valid_pool(pool: &str) -> bool {
    pool == "fleet" || pool.strip_prefix("own:").is_some_and(|p| !bad_text(p))
}

fn bad_text(text: &str) -> bool {
    text.trim().is_empty() || text.chars().any(char::is_control)
}

fn parent(path: &Path) -> &Path {
    path.parent().expect("store paths have a parent")
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Open the telemetry file for reading and appending, created at `0600` when
/// `create` is set. On Windows the handle writes at its position, a link is
/// refused, and an existing file is made private.
fn open_telemetry(path: &Path, create: bool) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .create(create)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        if !create {
            fs::symlink_metadata(path)?;
        }
        mv_core::private::open_file(path, true)
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn corrupt(path: &Path, reason: impl std::fmt::Display) -> StoreError {
    StoreError::CorruptTicket {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

fn invalid(message: &str) -> StoreError {
    StoreError::Invalid(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::assert_mode;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn store(dir: &Path) -> QueueStore {
        QueueStore {
            state_dir: dir.to_path_buf(),
            read_only: false,
        }
    }

    fn ticket(task_id: &str) -> Ticket {
        Ticket {
            schema_version: SCHEMA_VERSION,
            task_id: task_id.to_string(),
            project: "alpha".to_string(),
            card: String::new(),
            role: "builder".to_string(),
            priority: 0,
            enqueued_at: "2026-12-09T10:00:00+00:00".to_string(),
            seat_chain: vec!["claude-a".to_string()],
            prefer: Vec::new(),
            pin: "unpinned".to_string(),
            pool: "fleet".to_string(),
            reviewing: Vec::new(),
            into: None,
            exclude_vendor: Vec::new(),
            commits: Vec::new(),
            scope: Vec::new(),
            input: Vec::new(),
            title: None,
            column: None,
            full: false,
            from_revise: None,
        }
    }

    fn queue(store: &QueueStore, task_id: &str) -> usize {
        store
            .enqueue(
                &ticket(task_id),
                &format!("# Task {task_id}\n"),
                &serde_json::json!({ "task": task_id }),
            )
            .unwrap()
    }

    fn task_ids(snapshot: &QueueSnapshot) -> Vec<&str> {
        snapshot
            .waiting
            .iter()
            .map(|entry| entry.ticket.task_id.as_str())
            .collect()
    }

    /// Every path under `root`, for "creates nothing" assertions.
    fn tree(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.push(path);
            }
        }
        out.sort();
        out
    }

    // Revert that fails it: assign seq from the wall clock or a counter
    // instead of 1 + the highest queued seq.
    #[test]
    fn seq_is_fifo_and_follows_the_highest_queued_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert_eq!(queue(&store, "task-a"), 1);
        assert_eq!(queue(&store, "task-b"), 2);
        let snap = store.snapshot().unwrap();
        assert_eq!(task_ids(&snap), ["task-a", "task-b"]);
        let seqs: Vec<_> = snap.waiting.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [1, 2]);
        assert!(tickets_dir(dir.path())
            .join("000000000001-task-a.json")
            .is_file());

        assert_eq!(store.cancel("task-a").unwrap(), CancelOutcome::Removed);
        assert_eq!(queue(&store, "task-c"), 2);
        let snap = store.snapshot().unwrap();
        assert_eq!(task_ids(&snap), ["task-b", "task-c"]);
        assert_eq!(snap.waiting[1].seq, 3);
        assert_eq!(snap.waiting[1].position, 2);

        assert!(matches!(
            store.enqueue(&ticket("task-b"), "", &serde_json::json!({})),
            Err(StoreError::AlreadyQueued(_))
        ));
    }

    // Revert that fails it: give QueueStore (or a returned ticket) a Drop
    // that unlinks, as heavy_store's `unlink_on_drop = true` does.
    #[test]
    fn a_ticket_persists_after_the_store_handle_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = store(dir.path());
        queue(&first, "task-a");
        drop(first);
        let snap = store(dir.path()).snapshot().unwrap();
        assert_eq!(task_ids(&snap), ["task-a"]);
        assert!(brief_path(dir.path(), "task-a").is_file());
        assert!(request_path(dir.path(), "task-a").is_file());
    }

    const HELPER_STATE: &str = "MV_STATE_QUEUE_TEST_STATE";

    /// Re-exec'd helper entry point; a no-op in a normal test run.
    #[test]
    fn queue_helper_process() {
        let Ok(state) = std::env::var(HELPER_STATE) else {
            return;
        };
        queue(&store(Path::new(&state)), "task-from-child");
    }

    // Revert that fails it: tie the ticket to the enqueuing process (a
    // flock-liveness reap or unlink on exit, as heavy_store does).
    #[test]
    fn a_ticket_persists_after_the_enqueuing_process_exits() {
        let dir = tempfile::tempdir().unwrap();
        // Card `20261212-b-dd1ba7`: capture the helper's output so a failed
        // enqueue reports its own panic, not a bare status. The helper
        // spawns no descendants, so its pipes close when it exits.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "queue_store::tests::queue_helper_process",
                "--nocapture",
            ])
            .env(HELPER_STATE, dir.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "helper exited {}; stderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let snap = store(dir.path()).snapshot().unwrap();
        assert_eq!(task_ids(&snap), ["task-from-child"]);
    }

    // Revert that fails it: make snapshot take queue.lock.
    #[test]
    fn snapshot_does_not_wait_for_queue_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        queue(&store, "task-a");
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let lock = lock_path(dir.path());
        let holder = thread::spawn(move || {
            let _guard = mv_core::lock::acquire_default(&lock, LOCK_NAME).unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .unwrap();
        let started = Instant::now();
        let snap = store.snapshot();
        let waited = started.elapsed();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(task_ids(&snap.unwrap()), ["task-a"]);
        // Half of `LOCK_ACQUIRE_TIMEOUT`: a snapshot that took the held lock
        // would wait the full timeout, while a lock-free read slowed by a
        // loaded host still finishes well inside this.
        assert!(
            waited < mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 2,
            "waited {waited:?}"
        );
    }

    // Revert that fails it: skip (or treat as empty) a ticket that does not
    // parse, or drop the path from the error.
    #[test]
    fn a_corrupt_ticket_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        queue(&store, "task-a");
        let path = tickets_dir(dir.path()).join("000000000001-task-a.json");
        let good: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut wrong_schema = good.clone();
        wrong_schema["schema_version"] = serde_json::json!(2);
        let mut extra = good.clone();
        extra["argv"] = serde_json::json!(["dispatch"]);
        let mut renamed = good.clone();
        renamed["task_id"] = serde_json::json!("task-z");
        for text in [
            "{".to_string(),
            String::new(),
            "null".into(),
            "{}".into(),
            wrong_schema.to_string(),
            extra.to_string(),
            renamed.to_string(),
        ] {
            fs::write(&path, &text).unwrap();
            let error = store.snapshot().unwrap_err();
            assert!(
                matches!(&error, StoreError::CorruptTicket { path: named, .. } if named == &path),
                "{text:?}: {error:?}"
            );
            assert!(
                error.to_string().contains("000000000001-task-a.json"),
                "{error}"
            );
        }
        fs::remove_file(&path).unwrap();
        let garbage = tickets_dir(dir.path()).join("garbage");
        fs::write(&garbage, "").unwrap();
        assert!(matches!(
            store.snapshot(),
            Err(StoreError::CorruptTicket { path, .. }) if path == garbage
        ));
    }

    // Fail-closed policy for the remaining file states. Revert that fails
    // it: follow a symlinked ticket, or let a directory/unreadable ticket
    // surface as an unnamed I/O error (or an empty queue).
    #[test]
    fn ticket_file_states_fail_closed_naming_the_file() {
        let dir = crate::gauge::target_tempdir();
        let store = store(dir.path());
        queue(&store, "task-a");
        queue(&store, "task-b");
        let path = tickets_dir(dir.path()).join("000000000002-task-b.json");
        let good = fs::read(&path).unwrap();

        // No final newline: a complete ticket still parses.
        fs::write(&path, good.strip_suffix(b"\n").unwrap()).unwrap();
        assert_eq!(store.snapshot().unwrap().waiting.len(), 2);

        let expect_named = |case: &str| {
            let error = store.snapshot().unwrap_err();
            assert!(
                matches!(&error, StoreError::CorruptTicket { path: named, .. } if named == &path),
                "{case}: {error:?}"
            );
            assert!(
                error.to_string().contains("000000000002-task-b.json"),
                "{case}: {error}"
            );
        };

        // Symlink to a valid ticket: never followed.
        let target = dir.path().join("elsewhere.json");
        fs::write(&target, &good).unwrap();
        fs::remove_file(&path).unwrap();
        crate::testing::link(&target, &path);
        expect_named("symlink");
        crate::testing::unlink(&path);

        // Directory where a ticket belongs.
        fs::create_dir(&path).unwrap();
        expect_named("directory");
        fs::remove_dir(&path).unwrap();

        // An unreadable tickets/ directory names that directory.
        let tickets = tickets_dir(dir.path());
        fs::write(&path, &good).unwrap();
        let Some(unreadable) = crate::testing::Unreadable::new(&path) else {
            eprintln!(
                "note: skipping dispatch-queue mode-000 cases; this process reads mode-000 files"
            );
            return;
        };
        expect_named("mode 000");
        drop(unreadable);

        #[cfg(unix)]
        let error = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tickets, fs::Permissions::from_mode(0o000)).unwrap();
            let error = store.snapshot().unwrap_err();
            fs::set_permissions(&tickets, fs::Permissions::from_mode(0o700)).unwrap();
            error
        };
        // Windows has no such mode; a file in its place cannot be listed either.
        #[cfg(windows)]
        let error = {
            let aside = dir.path().join("aside");
            fs::rename(&tickets, &aside).unwrap();
            fs::write(&tickets, "not a folder").unwrap();
            let error = store.snapshot().unwrap_err();
            fs::remove_file(&tickets).unwrap();
            fs::rename(&aside, &tickets).unwrap();
            error
        };
        assert!(
            matches!(&error, StoreError::Unreadable { path: named, .. } if named == &tickets),
            "{error:?}"
        );
        assert!(error.to_string().contains("tickets"), "{error}");
        assert_eq!(store.snapshot().unwrap().waiting.len(), 2);
    }

    // Revert that fails it: remove only the ticket on cancel, or report
    // Removed for an id that was never queued.
    #[test]
    fn cancel_removes_all_three_files_and_unknown_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        queue(&store, "task-a");
        queue(&store, "task-b");
        let files = [
            tickets_dir(dir.path()).join("000000000001-task-a.json"),
            brief_path(dir.path(), "task-a"),
            request_path(dir.path(), "task-a"),
        ];
        assert!(files.iter().all(|path| path.is_file()));
        assert_eq!(store.cancel("task-a").unwrap(), CancelOutcome::Removed);
        for path in &files {
            assert!(!path.exists(), "{} survived cancel", path.display());
        }
        assert_eq!(task_ids(&store.snapshot().unwrap()), ["task-b"]);
        assert!(brief_path(dir.path(), "task-b").is_file());

        let before = tree(dir.path());
        assert_eq!(store.cancel("task-a").unwrap(), CancelOutcome::NotFound);
        assert_eq!(store.cancel("task-q").unwrap(), CancelOutcome::NotFound);
        assert_eq!(tree(dir.path()), before);
        assert!(matches!(
            store.cancel("../task-b"),
            Err(StoreError::Invalid(_))
        ));
    }

    // Revert that fails it: write the ticket before the brief and request.
    #[test]
    fn a_partial_enqueue_never_appears_in_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        // A directory where the request file belongs makes the request
        // write fail after the brief is already on disk.
        let blocker = request_path(dir.path(), "task-a");
        fs::create_dir_all(&blocker).unwrap();
        assert!(store
            .enqueue(&ticket("task-a"), "# brief\n", &serde_json::json!({}))
            .is_err());
        assert!(brief_path(dir.path(), "task-a").is_file());
        assert_eq!(store.snapshot().unwrap(), QueueSnapshot::default());
        // A staging leftover in tickets/ is not a ticket either.
        fs::write(tickets_dir(dir.path()).join(".tmpXYZ"), "{").unwrap();
        assert_eq!(store.snapshot().unwrap(), QueueSnapshot::default());

        fs::remove_dir(&blocker).unwrap();
        assert_eq!(queue(&store, "task-a"), 1);
        assert_eq!(
            fs::read_to_string(brief_path(dir.path(), "task-a")).unwrap(),
            "# Task task-a\n"
        );
    }

    // Revert that fails it: reorder, rename, or drop a ticket field, change
    // the pretty format, or drop the trailing newline.
    #[test]
    fn ticket_bytes_are_stable() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let ticket = Ticket {
            card: "20261208-b-b9ced6".into(),
            role: "critic".into(),
            priority: 1,
            seat_chain: vec!["claude-a".into(), "codex-b".into()],
            reviewing: vec!["20261208-builder-bbbbbb".into()],
            into: Some("20261208-builder-bbbbbb".into()),
            exclude_vendor: vec!["claude".into()],
            scope: vec!["crates/mv-state".into()],
            title: Some("Review the queue store".into()),
            column: Some("review".into()),
            ..ticket("20261209-critic-aaaaaa")
        };
        store
            .enqueue(&ticket, "# brief\n", &serde_json::json!({"task": "t"}))
            .unwrap();
        let bytes = fs::read_to_string(
            tickets_dir(dir.path()).join("000000000001-20261209-critic-aaaaaa.json"),
        )
        .unwrap();
        let golden = r#"{
  "schema_version": 1,
  "task_id": "20261209-critic-aaaaaa",
  "project": "alpha",
  "card": "20261208-b-b9ced6",
  "role": "critic",
  "priority": 1,
  "enqueued_at": "2026-12-09T10:00:00+00:00",
  "seat_chain": [
    "claude-a",
    "codex-b"
  ],
  "prefer": [],
  "pin": "unpinned",
  "pool": "fleet",
  "reviewing": [
    "20261208-builder-bbbbbb"
  ],
  "into": "20261208-builder-bbbbbb",
  "exclude_vendor": [
    "claude"
  ],
  "commits": [],
  "scope": [
    "crates/mv-state"
  ],
  "input": [],
  "title": "Review the queue store",
  "column": "review",
  "full": false
}
"#;
        assert_eq!(bytes, golden);
        assert_eq!(
            fs::read_to_string(request_path(dir.path(), "20261209-critic-aaaaaa")).unwrap(),
            "{\n  \"task\": \"t\"\n}\n"
        );
        assert_eq!(store.snapshot().unwrap().waiting[0].ticket, ticket);
    }

    fn telemetry_event() -> TelemetryEvent {
        TelemetryEvent {
            at: "2026-12-09T10:05:00+00:00".into(),
            task_id: "task-a".into(),
            project: "alpha".into(),
            event: TelemetryKind::Enqueue,
            wait_seconds: 0,
            reason: None,
        }
    }

    #[test]
    fn telemetry_rotates_only_when_current_file_exceeds_limit() {
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        let path = telemetry_path(dir.path());
        let previous = telemetry_previous_path(dir.path());
        let event = telemetry_event();
        let limit = serde_json::to_vec(&event).unwrap().len() as u64 + 1;
        store.append_telemetry_with_limit(&event, limit).unwrap();
        // At the limit, the next event still appends to the current file.
        store.append_telemetry_with_limit(&event, limit).unwrap();
        assert!(!previous.exists());
        let old_bytes = fs::read(&path).unwrap();
        assert!(old_bytes.len() as u64 > limit);
        let mut next = event.clone();
        next.event = TelemetryKind::Start;
        store.append_telemetry_with_limit(&next, limit).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), old_bytes);
        assert_eq!(store.read_telemetry().unwrap(), std::slice::from_ref(&next));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{}\n", serde_json::to_string(&next).unwrap())
        );
        for file in [&path, &previous] {
            assert_mode(file, 0o600);
        }
    }

    #[test]
    fn telemetry_rotation_quarantines_torn_tail_before_archiving() {
        let _ = crate::log::take_torn_warnings();
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        let path = telemetry_path(dir.path());
        let previous = telemetry_previous_path(dir.path());
        let event = telemetry_event();
        store.append_telemetry(&event).unwrap();
        let complete = fs::read(&path).unwrap();
        let fragment = b"{\"at\":\"torn-\xff";
        let mut bytes = complete.clone();
        bytes.extend_from_slice(fragment);
        fs::write(&path, &bytes).unwrap();

        store.append_telemetry_with_limit(&event, 0).unwrap();

        assert_eq!(fs::read(&previous).unwrap(), complete);
        let archived = QueueStore::read_telemetry_file_checked(previous).unwrap();
        assert_eq!(archived.events, std::slice::from_ref(&event));
        assert!(archived.warning().is_none());
        assert_eq!(
            store.read_telemetry().unwrap(),
            std::slice::from_ref(&event)
        );
        let sidecars: Vec<_> = fs::read_dir(queue_dir(dir.path()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("telemetry.jsonl.torn-")
            })
            .collect();
        assert_eq!(sidecars.len(), 1);
        assert_eq!(fs::read(&sidecars[0]).unwrap(), fragment);
        assert_mode(&sidecars[0], 0o600);
        let warnings = crate::log::take_torn_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(&sidecars[0].display().to_string()));
    }

    const ROTATION_HELPER_STATE: &str = "MV_STATE_QUEUE_ROTATION_TEST_STATE";

    /// Re-exec'd to capture the rotation warning; a no-op in a normal run.
    #[test]
    fn telemetry_rotation_helper_process() {
        let Ok(state) = std::env::var(ROTATION_HELPER_STATE) else {
            return;
        };
        store(Path::new(&state))
            .append_telemetry_with_limit(&telemetry_event(), 0)
            .unwrap();
    }

    /// The Windows form of the test below. Fails if a folder or a junction in
    /// the place of the archive is replaced or followed.
    #[cfg(windows)]
    #[test]
    fn telemetry_archive_that_is_a_folder_or_a_junction_stays() {
        for junction in [false, true] {
            let dir = mv_core::test_support::private_tempdir();
            let store = store(dir.path());
            let event = telemetry_event();
            store.append_telemetry(&event).unwrap();
            let previous = telemetry_previous_path(dir.path());
            let kept = if junction {
                let target = dir.path().join("archive-target");
                fs::create_dir(&target).unwrap();
                crate::testing::link(&target, &previous);
                target
            } else {
                fs::create_dir(&previous).unwrap();
                previous.clone()
            };
            fs::write(kept.join("canary"), b"untouched").unwrap();
            store.append_telemetry_with_limit(&event, 0).unwrap();
            assert_eq!(store.read_telemetry().unwrap(), [event.clone(), event]);
            assert_eq!(fs::read(kept.join("canary")).unwrap(), b"untouched");
            assert_eq!(fs::read_dir(&kept).unwrap().count(), 1);
            let now = fs::symlink_metadata(&previous).unwrap().file_type();
            assert_eq!(now.is_symlink(), junction);
        }
    }

    #[cfg(unix)]
    #[test]
    fn telemetry_non_regular_archive_warns_and_keeps_appending() {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        for kind in ["directory", "symlink", "dangling symlink", "fifo"] {
            let dir = mv_core::test_support::private_tempdir();
            let store = store(dir.path());
            let event = telemetry_event();
            store.append_telemetry(&event).unwrap();
            let path = telemetry_path(dir.path());
            let previous = telemetry_previous_path(dir.path());
            let before = fs::read(&path).unwrap();
            let target = dir.path().join("archive-target");
            match kind {
                "directory" => {
                    fs::create_dir(&previous).unwrap();
                    fs::write(previous.join("canary"), b"untouched").unwrap();
                }
                "symlink" => {
                    fs::write(&target, b"untouched").unwrap();
                    std::os::unix::fs::symlink(&target, &previous).unwrap();
                }
                "dangling symlink" => {
                    std::os::unix::fs::symlink(&target, &previous).unwrap();
                }
                "fifo" => assert!(Command::new("mkfifo")
                    .arg(&previous)
                    .status()
                    .unwrap()
                    .success()),
                _ => unreachable!(),
            }
            let metadata = fs::symlink_metadata(&previous).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "queue_store::tests::telemetry_rotation_helper_process",
                    "--nocapture",
                ])
                .env(ROTATION_HELPER_STATE, dir.path())
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{kind}: {stderr}");
            assert_eq!(
                stderr,
                format!(
                    "queue telemetry: cannot rotate: {} is not a regular file; move it aside\n",
                    previous.display()
                ),
                "{kind}"
            );
            let mut expected = before.clone();
            expected.extend_from_slice(&before);
            assert_eq!(fs::read(&path).unwrap(), expected, "{kind}");
            assert_eq!(store.read_telemetry().unwrap(), [event.clone(), event]);
            let after = fs::symlink_metadata(&previous).unwrap();
            assert_eq!(after.ino(), metadata.ino(), "{kind}");
            assert_eq!(after.file_type(), metadata.file_type(), "{kind}");
            match kind {
                "directory" => {
                    assert_eq!(fs::read(previous.join("canary")).unwrap(), b"untouched");
                    assert_eq!(fs::read_dir(&previous).unwrap().count(), 1);
                }
                "symlink" => {
                    assert_eq!(fs::read_link(&previous).unwrap(), target);
                    assert_eq!(fs::read(&target).unwrap(), b"untouched");
                }
                "dangling symlink" => {
                    assert_eq!(fs::read_link(&previous).unwrap(), target);
                    assert!(!target.exists());
                }
                "fifo" => assert!(after.file_type().is_fifo()),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn telemetry_second_rotation_replaces_the_previous_generation() {
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        let path = telemetry_path(dir.path());
        let previous = telemetry_previous_path(dir.path());
        let mut event = telemetry_event();
        store.append_telemetry_with_limit(&event, 0).unwrap();
        let first = fs::read(&path).unwrap();
        event.event = TelemetryKind::Skip;
        event.reason = Some("workers full".into());
        store.append_telemetry_with_limit(&event, 0).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), first);
        let second = fs::read(&path).unwrap();
        event.event = TelemetryKind::Start;
        event.reason = None;
        store.append_telemetry_with_limit(&event, 0).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), second);
        assert_eq!(store.read_telemetry().unwrap(), [event]);
        assert!(!queue_dir(dir.path()).join("telemetry.jsonl.2").exists());
    }

    #[test]
    fn waiting_skip_fallback_is_scoped_to_tickets_without_current_events() {
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        queue(&store, "task-a");
        queue(&store, "task-b");
        let mut event = telemetry_event();
        event.event = TelemetryKind::Skip;
        event.reason = Some("workers full".into());
        let first = event.clone();
        event.reason = Some("seat full".into());
        let last = event.clone();
        for archived in [
            first.clone(),
            last.clone(),
            TelemetryEvent {
                task_id: "task-b".into(),
                ..event.clone()
            },
            TelemetryEvent {
                task_id: "task-gone".into(),
                ..event.clone()
            },
            TelemetryEvent {
                event: TelemetryKind::Start,
                reason: None,
                ..event
            },
        ] {
            store.append_telemetry(&archived).unwrap();
        }
        fs::rename(
            telemetry_path(dir.path()),
            telemetry_previous_path(dir.path()),
        )
        .unwrap();
        // Even a non-Skip current event for task-b rules out its archive.
        let current = TelemetryEvent {
            task_id: "task-b".into(),
            ..telemetry_event()
        };
        store.append_telemetry(&current).unwrap();
        let snapshot = store.snapshot().unwrap();
        let current = store.read_telemetry_checked().unwrap();
        let fallback = store
            .read_waiting_skips_checked(&snapshot, &current.events)
            .unwrap();
        assert_eq!(fallback.events, [first, last]);
        assert_eq!(fallback.warning(), None);
        assert_eq!(current.events.len(), 1);
    }

    #[test]
    fn waiting_skip_fallback_reports_damaged_lines_after_rotation() {
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        queue(&store, "task-a");
        let event = TelemetryEvent {
            event: TelemetryKind::Skip,
            reason: Some("workers full".into()),
            ..telemetry_event()
        };
        let good = serde_json::to_string(&event).unwrap();
        let future = good.replace("\"skip\"", "\"future\"");
        let mut bytes = format!("{good}\n{{bad json}}\n{future}\n").into_bytes();
        bytes.extend_from_slice(b"\xff\xfe\n{\"at\":\"torn");
        let path = telemetry_path(dir.path());
        store.append_telemetry(&event).unwrap();
        fs::write(&path, &bytes).unwrap();
        let current = TelemetryEvent {
            task_id: "task-b".into(),
            ..telemetry_event()
        };
        store.append_telemetry_with_limit(&current, 0).unwrap();
        let previous = telemetry_previous_path(dir.path());
        assert_eq!(
            store.read_telemetry().unwrap(),
            std::slice::from_ref(&current)
        );
        let read = store
            .read_waiting_skips_checked(&store.snapshot().unwrap(), &[current])
            .unwrap();
        assert_eq!(read.events, [event]);
        assert_eq!(read.skipped_lines, [2, 3, 4]);
        let warning = read.warning().unwrap();
        assert!(
            warning.contains(&previous.display().to_string()),
            "{warning}"
        );
        assert!(warning.contains("lines 2, 3, 4"), "{warning}");
        assert_eq!(
            fs::read(&previous).unwrap(),
            bytes.strip_suffix(b"{\"at\":\"torn").unwrap()
        );
    }

    #[test]
    fn waiting_skip_fallback_reads_archive_only_when_needed_and_refuses_symlinks() {
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        queue(&store, "task-a");
        let previous = telemetry_previous_path(dir.path());
        let target = dir.path().join("archive-target");
        fs::write(&target, b"do not read").unwrap();
        crate::testing::link(&target, &previous);
        let snapshot = store.snapshot().unwrap();
        let read = store
            .read_waiting_skips_checked(&snapshot, &[telemetry_event()])
            .unwrap();
        assert!(read.events.is_empty() && read.warning().is_none());
        let read = store
            .read_waiting_skips_checked(&QueueSnapshot::default(), &[])
            .unwrap();
        assert!(read.events.is_empty() && read.warning().is_none());
        let error = store
            .read_waiting_skips_checked(&snapshot, &[])
            .unwrap_err();
        assert!(matches!(error, StoreError::Unreadable { path, .. } if path == previous));
        assert_eq!(fs::read(&target).unwrap(), b"do not read");
    }

    #[test]
    fn telemetry_rolls_back_write_and_sync_failures() {
        for sync_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            let path = telemetry_path(dir.path());
            let event = telemetry_event();
            store.append_telemetry(&event).unwrap();
            let before = fs::read(&path).unwrap();
            let append = || store.append_telemetry(&event);
            let error = if sync_failure {
                crate::log::with_append_sync_failure(append)
            } else {
                crate::log::with_append_write_failure(0, append)
            }
            .unwrap_err();
            assert!(
                matches!(error, StoreError::Io(ref error)
                if error.kind() == io::ErrorKind::StorageFull),
                "{error:?}"
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(
                store.read_telemetry().unwrap(),
                std::slice::from_ref(&event)
            );
            store.append_telemetry(&event).unwrap();
            assert_eq!(store.read_telemetry().unwrap(), [event.clone(), event]);
        }
    }

    #[test]
    fn telemetry_recovers_torn_tails_once_into_private_sidecars() {
        for has_complete in [false, true] {
            let _ = crate::log::take_torn_warnings();
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            let event = telemetry_event();
            store.append_telemetry(&event).unwrap();
            let path = telemetry_path(dir.path());
            let complete = if has_complete {
                fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            let fragment = b"{partial-telemetry-\xff";
            let mut before = complete.clone();
            before.extend_from_slice(fragment);
            fs::write(&path, before).unwrap();
            // These files belong to no routing log. Recovery must not
            // remove an unrelated fingerprint, even when it is past EOF.
            crate::index::rebuild(&path).unwrap();
            let fingerprint_path = crate::index::fingerprint_path(&path);
            let fingerprint = fs::read(&fingerprint_path).unwrap();
            store.append_telemetry(&event).unwrap();
            store.append_telemetry(&event).unwrap();
            let sidecars: Vec<_> = fs::read_dir(queue_dir(dir.path()))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("telemetry.jsonl.torn-")
                })
                .collect();
            assert_eq!(sidecars.len(), 1);
            assert_eq!(fs::read(&sidecars[0]).unwrap(), fragment);
            assert_mode(&sidecars[0], 0o600);
            assert_eq!(fs::read(&fingerprint_path).unwrap(), fingerprint);
            assert!(fs::read(&path).unwrap().starts_with(&complete));
            assert_eq!(
                store.read_telemetry().unwrap(),
                vec![event; if has_complete { 3 } else { 2 }]
            );
            let warnings = crate::log::take_torn_warnings();
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("queue telemetry"));
            assert!(warnings[0].contains(&sidecars[0].display().to_string()));
        }
    }

    #[test]
    fn telemetry_refuses_when_torn_sidecar_write_fails() {
        let _ = crate::log::take_torn_warnings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let event = telemetry_event();
        store.append_telemetry(&event).unwrap();
        let path = telemetry_path(dir.path());
        let mut before = fs::read(&path).unwrap();
        before.extend_from_slice(b"{partial-telemetry");
        fs::write(&path, &before).unwrap();
        let error = crate::log::with_torn_sidecar_write_failure(|| store.append_telemetry(&event))
            .unwrap_err();
        assert!(error.to_string().contains("unterminated tail"));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(crate::log::take_torn_warnings().is_empty());
        assert!(fs::read_dir(queue_dir(dir.path())).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("telemetry.jsonl.torn-")
        }));
    }

    // Revert that fails it: write telemetry with extra fields, out of
    // order, or across more than one line.
    #[test]
    fn telemetry_is_one_json_line_per_event() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let event = TelemetryEvent {
            at: "2026-12-09T10:05:00+00:00".into(),
            task_id: "task-a".into(),
            project: "alpha".into(),
            event: TelemetryKind::Skip,
            wait_seconds: 300,
            reason: Some("critic-quota-floor".into()),
        };
        store.append_telemetry(&event).unwrap();
        let started = TelemetryEvent {
            event: TelemetryKind::Start,
            reason: None,
            ..event.clone()
        };
        store.append_telemetry(&started).unwrap();
        assert_eq!(
            fs::read_to_string(telemetry_path(dir.path())).unwrap(),
            concat!(
                r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"task-a","project":"alpha","event":"skip","wait_seconds":300,"reason":"critic-quota-floor"}"#,
                "\n",
                r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"task-a","project":"alpha","event":"start","wait_seconds":300,"reason":null}"#,
                "\n",
            )
        );
        assert_eq!(store.read_telemetry().unwrap(), [event, started]);
    }

    // Revert that fails it: create the queue directory (or telemetry.jsonl)
    // on a missing-file read, or treat a corrupt line as an error.
    #[test]
    fn read_telemetry_is_empty_when_missing_and_skips_a_bad_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert!(store.read_telemetry().unwrap().is_empty());
        assert!(tree(dir.path()).is_empty());

        fs::create_dir_all(queue_dir(dir.path())).unwrap();
        fs::write(
            telemetry_path(dir.path()),
            concat!(
                "{not json}\n",
                r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"task-a","project":"alpha","event":"start","wait_seconds":12,"reason":null}"#,
                "\n",
            ),
        )
        .unwrap();
        let read = store.read_telemetry().unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].task_id, "task-a");
        assert_eq!(read[0].wait_seconds, 12);
    }

    // Display policy: fail open, but say which lines were lost. Revert that
    // fails it: drop the skipped line numbers, follow a symlink, or turn a
    // directory/unreadable file into an empty success.
    #[test]
    fn telemetry_file_states_fail_open_visibly_and_never_rewrite() {
        let dir = crate::gauge::target_tempdir();
        let store = store(dir.path());
        let path = telemetry_path(dir.path());
        fs::create_dir_all(queue_dir(dir.path())).unwrap();
        let good = r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"task-a","project":"alpha","event":"start","wait_seconds":12,"reason":null}"#;

        // Empty: no events, no warning.
        fs::write(&path, "").unwrap();
        let read = store.read_telemetry_checked().unwrap();
        assert!(read.events.is_empty() && read.warning().is_none());

        // No final newline: the last complete line is read.
        fs::write(&path, good).unwrap();
        let read = store.read_telemetry_checked().unwrap();
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.warning(), None);

        // Corrupt, torn, non-UTF-8, and future-kind lines among good ones.
        let future = good.replace("\"start\"", "\"pause\"");
        let mut bytes = format!("{good}\n{{not json}}\n{future}\n").into_bytes();
        bytes.extend_from_slice(b"\xff\xfe\n");
        bytes.extend_from_slice(format!("{good}\n{{\"at\":\"2026").as_bytes());
        fs::write(&path, &bytes).unwrap();
        let read = store.read_telemetry_checked().unwrap();
        assert_eq!(read.events.len(), 2, "good lines stay readable");
        assert_eq!(read.skipped_lines, [2, 3, 4, 6]);
        let warning = read.warning().unwrap();
        assert!(warning.contains(&path.display().to_string()), "{warning}");
        assert!(warning.contains("lines 2, 3, 4, 6"), "{warning}");
        assert_eq!(fs::read(&path).unwrap(), bytes, "a read never rewrites");

        let expect_unreadable = |case: &str| {
            let error = store.read_telemetry_checked().unwrap_err();
            assert!(
                matches!(&error, StoreError::Unreadable { path: named, .. } if named == &path),
                "{case}: {error:?}"
            );
            assert!(
                error.to_string().contains("telemetry.jsonl"),
                "{case}: {error}"
            );
        };

        // Symlink: never followed.
        let target = dir.path().join("elsewhere.jsonl");
        fs::write(&target, good).unwrap();
        fs::remove_file(&path).unwrap();
        crate::testing::link(&target, &path);
        expect_unreadable("symlink");
        crate::testing::unlink(&path);

        fs::create_dir(&path).unwrap();
        expect_unreadable("directory");
        fs::remove_dir(&path).unwrap();

        fs::write(&path, good).unwrap();
        let Some(_unreadable) = crate::testing::Unreadable::new(&path) else {
            eprintln!("note: skipping telemetry mode-000 case; this process reads mode-000 files");
            return;
        };
        expect_unreadable("mode 000");
    }

    // Revert that fails it: drop the 0700/0600 modes from directory or
    // file creation.
    #[test]
    fn store_files_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        queue(&store, "task-a");
        store
            .append_telemetry(&TelemetryEvent {
                at: "2026-12-09T10:05:00+00:00".into(),
                task_id: "task-a".into(),
                project: "alpha".into(),
                event: TelemetryKind::Enqueue,
                wait_seconds: 0,
                reason: None,
            })
            .unwrap();
        let queue = queue_dir(dir.path());
        for path in [
            queue.clone(),
            tickets_dir(dir.path()),
            queue.join("briefs"),
            queue.join("requests"),
        ] {
            crate::testing::assert_mode(&path, 0o700);
        }
        for path in [
            lock_path(dir.path()),
            tickets_dir(dir.path()).join("000000000001-task-a.json"),
            brief_path(dir.path(), "task-a"),
            request_path(dir.path(), "task-a"),
            telemetry_path(dir.path()),
        ] {
            crate::testing::assert_mode(&path, 0o600);
        }
    }

    // Revert that fails it: create the queue directory (or queue.lock) on
    // read, or treat a missing directory as an error.
    #[test]
    fn a_missing_dir_is_empty_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert_eq!(store.snapshot().unwrap(), QueueSnapshot::default());
        assert_eq!(store.cancel("task-a").unwrap(), CancelOutcome::NotFound);
        assert!(tree(dir.path()).is_empty());
        let absent = dir.path().join("never-used");
        let absent_store = QueueStore::new(&absent);
        assert_eq!(absent_store.snapshot().unwrap(), QueueSnapshot::default());
        drop(absent_store);
        assert!(!absent.exists());
    }

    // Revert that fails it: ignore the read-only flag on any write path.
    #[test]
    fn read_only_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore {
            state_dir: dir.path().to_path_buf(),
            read_only: true,
        };
        assert!(matches!(
            store.enqueue(&ticket("task-a"), "", &serde_json::json!({})),
            Err(StoreError::ReadOnly)
        ));
        assert!(matches!(store.cancel("task-a"), Err(StoreError::ReadOnly)));
        assert!(matches!(
            store.with_lock(|| Ok::<_, StoreError>(())),
            Err(StoreError::ReadOnly)
        ));
        store
            .append_telemetry(&TelemetryEvent {
                at: "2026-12-09T10:05:00+00:00".into(),
                task_id: "task-a".into(),
                project: "alpha".into(),
                event: TelemetryKind::Enqueue,
                wait_seconds: 0,
                reason: None,
            })
            .unwrap();
        assert!(tree(dir.path()).is_empty());
    }

    // Revert that fails it: accept a legacy role key or a malformed pin,
    // pool, or id on the write path.
    #[test]
    fn invalid_tickets_are_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let bad = [
            Ticket {
                task_id: "../escape".into(),
                ..ticket("task-a")
            },
            Ticket {
                role: "wizard".into(),
                ..ticket("task-a")
            },
            Ticket {
                pin: "pinned:".into(),
                ..ticket("task-a")
            },
            Ticket {
                pool: "own:".into(),
                ..ticket("task-a")
            },
            Ticket {
                project: " ".into(),
                ..ticket("task-a")
            },
            Ticket {
                enqueued_at: "yesterday".into(),
                ..ticket("task-a")
            },
            Ticket {
                schema_version: 2,
                ..ticket("task-a")
            },
        ];
        for ticket in bad {
            assert!(
                store.enqueue(&ticket, "", &serde_json::json!({})).is_err(),
                "{ticket:?}"
            );
        }
        assert!(tree(dir.path()).is_empty());
    }

    // Revert that fails it: drop deny_unknown_fields, or require a field
    // added after v1 without serde(default).
    #[test]
    fn a_v1_ticket_parses_and_an_unknown_field_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        queue(&store, "task-a");
        let path = tickets_dir(dir.path()).join("000000000001-task-a.json");
        let v1 = r#"{
  "schema_version": 1,
  "task_id": "task-a",
  "project": "alpha",
  "card": "",
  "role": "builder",
  "priority": 0,
  "enqueued_at": "2026-12-09T10:00:00+00:00",
  "seat_chain": ["claude-a"],
  "prefer": [],
  "pin": "unpinned",
  "pool": "fleet",
  "reviewing": [],
  "exclude_vendor": [],
  "commits": [],
  "scope": [],
  "input": [],
  "full": false
}
"#;
        fs::write(&path, v1).unwrap();
        let snap = store.snapshot().unwrap();
        assert_eq!(snap.waiting.len(), 1);
        assert_eq!(snap.waiting[0].ticket.task_id, "task-a");
        assert!(snap.waiting[0].ticket.into.is_none());
        assert!(snap.waiting[0].ticket.title.is_none());
        assert!(snap.waiting[0].ticket.column.is_none());
        assert!(snap.waiting[0].ticket.from_revise.is_none());

        let mut extra: serde_json::Value = serde_json::from_str(v1).unwrap();
        extra["argv"] = serde_json::json!(["dispatch"]);
        fs::write(&path, extra.to_string()).unwrap();
        let error = store.snapshot().unwrap_err();
        assert!(
            matches!(&error, StoreError::CorruptTicket { path: named, .. } if named == &path),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("000000000001-task-a.json"),
            "{error}"
        );
    }

    // Revert that fails it: skip tickets whose project is old, or create
    // dispatch-queue/ when the directory is missing.
    #[test]
    fn rename_project_rewrites_matching_tickets_and_missing_dir_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert_eq!(store.rename_project("local", "renamed").unwrap(), 0);
        assert!(tree(dir.path()).is_empty());

        let mut local = ticket("task-local");
        local.project = "local".into();
        store
            .enqueue(&local, "# brief local\n", &serde_json::json!({}))
            .unwrap();
        let mut shared = ticket("task-shared");
        shared.project = "shared".into();
        store
            .enqueue(&shared, "# brief shared\n", &serde_json::json!({}))
            .unwrap();
        assert_eq!(store.rename_project("local", "renamed").unwrap(), 1);
        let snap = store.snapshot().unwrap();
        let by_id: std::collections::BTreeMap<_, _> = snap
            .waiting
            .iter()
            .map(|entry| (entry.ticket.task_id.as_str(), entry.ticket.project.as_str()))
            .collect();
        assert_eq!(by_id["task-local"], "renamed");
        assert_eq!(by_id["task-shared"], "shared");
    }

    // Finding A26. Revert that fails it: rewrite only `ticket.project`.
    #[test]
    fn rename_project_rewrites_the_projects_own_pool_and_leaves_fleet_alone() {
        let dir = mv_core::test_support::private_tempdir();
        let store = store(dir.path());
        for (id, pool) in [("task-own", "own:local"), ("task-fleet", "fleet")] {
            let mut ticket = ticket(id);
            ticket.project = "local".into();
            ticket.pool = pool.into();
            store
                .enqueue(&ticket, "# brief\n", &serde_json::json!({}))
                .unwrap();
        }
        assert_eq!(store.rename_project("local", "renamed").unwrap(), 2);
        let snap = store.snapshot().unwrap();
        let pools: std::collections::BTreeMap<_, _> = snap
            .waiting
            .iter()
            .map(|entry| (entry.ticket.task_id.as_str(), entry.ticket.pool.as_str()))
            .collect();
        assert_eq!(pools["task-own"], "own:renamed");
        assert_eq!(pools["task-fleet"], "fleet");
    }

    // Revert that fails it: have with_lock skip the lock, or make its
    // closure deadlock on a reentrant cancel.
    #[test]
    fn with_lock_holds_queue_lock_and_reenters() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        queue(&store, "task-a");
        let outcome = store
            .with_lock(|| {
                let lock = lock_path(dir.path());
                let contended = thread::spawn(move || {
                    mv_core::lock::acquire(&lock, LOCK_NAME, Duration::from_millis(100)).is_err()
                })
                .join()
                .unwrap();
                assert!(contended, "queue.lock was not held");
                store.cancel("task-a")
            })
            .unwrap();
        assert_eq!(outcome, CancelOutcome::Removed);
    }
}
