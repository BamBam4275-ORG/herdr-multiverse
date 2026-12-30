//! Notify outbox and the sweep that drains it, rate-limited at the
//! sender rather than at each call site.
//!
//! Ports the **state** half of `multiverse/notify.py`'s rate limiter and
//! outbox, documented in `.multiverse/input/spec-mail.md` §5 and
//! `.multiverse/input/spec-on-disk-contract.md` §A (`notify-state.json`,
//! `notify-outbox.jsonl`). This file owns the *decisions* a send makes
//! against persisted rate/dedup state and the outbox's queue/claim/collapse
//! bookkeeping. [`send`] and [`flush`] accept an injected transport: a
//! push that cannot reach the network still queues durably, but the
//! dedup/rate credit for that attempt is recorded at decide time
//! regardless and never reverted, matching Python's own `notify.send`
//! (`notify.py:871-918`) rather than the prior Rust behavior of restoring
//! the pre-decision state on an unreachable push (hub decision
//! 2026-11-03 09:5xZ, card `20261103-b-50a389`). [`flush`] replays a
//! queued record straight through the transport without re-running
//! [`decide_and_record`] on it, since that credit was already spent when
//! it first queued. Two bounds do apply to a replay (card
//! `20261225-b-ec4911`): records older than [`EXPIRE_AFTER`] are never
//! pushed but recorded and mailed to the hub once (`expire_old`), and every
//! delivery counts against [`FLEET_HOURLY_CAP`].
//! This module does not own the `curl -K -` push itself or `sweep`'s
//! five-plus-three alert conditions (`.multiverse/input/
//! audit-mail-backlog-board-disk.md`'s P0 finding — those need `board`/
//! `hostsleep`/`seatstate` equivalents this crate's other files own, not
//! this one). See this task's `result.md` for exactly where that boundary
//! was drawn.
//!
//! Reuses `crate::activity::support` for timestamp formatting/parsing and
//! the atomic-write primitive rather than duplicating them.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::activity::{self, support};
use mv_core::redact::redact_text;

/// `notify.py`'s `TITLE_MAX_CHARS` — ntfy's own title limit.
pub const TITLE_MAX_CHARS: usize = 250;

/// `notify.py`'s `BODY_MAX_BYTES` — ntfy's own body limit, counted in UTF-8
/// bytes rather than characters.
pub const BODY_MAX_BYTES: usize = 4096;

const TRUNCATION_MARKER: &str = "…[truncated]";

/// `_truncate(value, limit)` (`notify.py:331-343`): cap a `char`-counted
/// field, appending `"…[truncated]"` in place of whatever was cut.
pub fn truncate_title(value: &str) -> String {
    if value.chars().count() <= TITLE_MAX_CHARS {
        return value.to_string();
    }
    let marker_chars = TRUNCATION_MARKER.chars().count();
    let keep = TITLE_MAX_CHARS.saturating_sub(marker_chars);
    let prefix: String = value.chars().take(keep).collect();
    format!("{prefix}{TRUNCATION_MARKER}")
}

/// `_truncate(value, limit, byte_limit=True)` (`notify.py:331-343`): cap a
/// field by UTF-8 byte length, dropping a trailing byte sequence left
/// incomplete by the cut rather than emitting invalid UTF-8 (Python's own
/// `.decode("utf-8", "ignore")`).
pub fn truncate_body(value: &str) -> String {
    if value.len() <= BODY_MAX_BYTES {
        return value.to_string();
    }
    let marker_bytes = TRUNCATION_MARKER.len();
    let keep = BODY_MAX_BYTES.saturating_sub(marker_bytes).min(value.len());
    let mut end = keep;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATION_MARKER}", &value[..end])
}

/// `notify.py`'s own `send` (`notify.py:832-838`): `redact_text` on
/// project/title/message/tags/dedup_key, before any disk write or push —
/// applied once, here, so every caller of [`send`] gets it for free rather
/// than redacting at each call site.
/// Unknown fields are already redacted by the newer writer that knows
/// their meaning; the clone carries those values through unchanged.
fn redact_record(record: &QueuedNotification) -> QueuedNotification {
    QueuedNotification {
        project: redact_text(&record.project),
        title: redact_text(&record.title),
        message: redact_text(&record.message),
        dedup_key: record.dedup_key.as_deref().map(redact_text),
        tags: record.tags.iter().map(|tag| redact_text(tag)).collect(),
        ..record.clone()
    }
}

/// `notify.py` — a repeat of the same `(project, dedup_key)` inside this
/// window is suppressed rather than resent.
pub const DEDUP_WINDOW: Duration = Duration::from_secs(30 * 60);

/// `PER_PROJECT_HOURLY_CAP` — bypassed by `Priority::Urgent`.
pub const PER_PROJECT_HOURLY_CAP: usize = 6;

/// `FLEET_HOURLY_CAP` — never bypassed, urgent or not.
pub const FLEET_HOURLY_CAP: usize = 20;

/// `OUTBOX_MAX_LINES` — once the outbox is this long, [`enqueue`] drops the
/// oldest first and records each one in [`SEND_LOG_FILENAME`].
pub const OUTBOX_MAX_LINES: usize = 200;

/// `STALE_CLAIM_AFTER` — a `flush` claim file older than this is assumed
/// to belong to a crashed flush and is reclaimed rather than left to leak
/// forever (`a4ca6fa`, `cca0c1e`).
pub const STALE_CLAIM_AFTER: Duration = Duration::from_secs(10 * 60);

/// A queued record older than this is never pushed: [`flush_bounded`] takes
/// it out of the queue and tells the hub instead.
pub const EXPIRE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Where [`flush_bounded`] keeps expired records in full, beside the outbox
/// and in the same line format. Append-only and never trimmed.
pub const DIGEST_LOG_FILENAME: &str = "notify-digested.jsonl";

/// Where [`record_sent`] keeps the proof of each push the server accepted,
/// [`flush_bounded`] one line per record that expired unsent, and [`enqueue`]
/// one per record it dropped for [`OUTBOX_MAX_LINES`].
pub const SEND_LOG_FILENAME: &str = "notify-sent.jsonl";

/// [`SEND_LOG_FILENAME`] keeps this many lines, dropping the oldest first. A
/// larger batch of expired records is kept whole until the next line is added.
pub const SEND_LOG_MAX_LINES: usize = 200;

/// Most sending projects the hub's mail about expired records names.
const EXPIRED_PROJECTS_NAMED: usize = 10;

/// Longest project name in that mail, in characters.
const EXPIRED_PROJECT_CHARS: usize = 64;

const HOURLY_WINDOW: Duration = Duration::from_secs(60 * 60);

/// How long after its `queued_at` a record's own [`send`] can have recorded
/// its credit: the rate lock's whole wait, plus a second of rounding.
const CREDIT_LAG: Duration = Duration::from_secs(mv_core::lock::LOCK_ACQUIRE_TIMEOUT.as_secs() + 1);

/// Everything this module's own disk I/O (state file, outbox, locks) can
/// fail with, folded into one type so callers handle a single error rather
/// than threading `io::Error` and `serde_json::Error` separately through
/// every load/save/lock call.
#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("notify state file is not valid JSON: {0}")]
    MalformedState(#[source] serde_json::Error),
}

/// `notify.py`'s `LOCK_FILENAME` (`notify.py:197`) — the `.lock` sibling
/// `_rate_lock`/`_sweep_lock` serialize on.
const RATE_LOCK_FILENAME: &str = "notify-state.json.lock";

fn rate_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(RATE_LOCK_FILENAME)
}

/// `mv_core::lock`'s own timeout carries no `io::Error`, so it is folded
/// into [`NotifyError::Io`] here rather than growing `NotifyError` a
/// variant for a failure mode this module otherwise never produces.
fn lock_err(error: mv_core::lock::LockError) -> NotifyError {
    match error {
        mv_core::lock::LockError::Timeout(timeout) => {
            NotifyError::Io(io::Error::other(timeout.to_string()))
        }
        mv_core::lock::LockError::Io(io) => NotifyError::Io(io),
    }
}

/// `notify.py`'s `_rate_lock` (`notify.py:481-516`): one bounded, reentrant
/// exclusive lock on `notify-state.json`'s `.lock` sibling, held across
/// each decide -> save span and each outbox mutation, but never across a
/// push: unlike Python, [`send`] releases it for the network call.
/// Reentrant per thread (`mv_core::lock::acquire`), so a caller already
/// holding this lock (e.g. [`send`] calling [`enqueue`]) can acquire it
/// again without self-deadlocking. Fixes `critic-engine-state.md` finding
/// 2: `send` and `enqueue` previously ran their read-decide-write spans
/// with no lock at all.
fn acquire_rate_lock(state_dir: &Path) -> Result<mv_core::lock::LockGuard, NotifyError> {
    mv_core::lock::acquire(
        &rate_lock_path(state_dir),
        "notify-rate",
        mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
    )
    .map_err(lock_err)
}

/// Acquire the fleet rate lock (`notify-state.json.lock` in `state_dir`)
/// for a caller that reads and rewrites `notify-state.json` or
/// `notify-outbox.jsonl` itself — `projects rename` holds it from the read
/// through the write and any rollback, the same span [`enqueue`] covers.
pub fn lock_rate_state(state_dir: &Path) -> Result<mv_core::lock::LockGuard, NotifyError> {
    acquire_rate_lock(state_dir)
}

/// Whether a priority bypasses the per-project cap. The fleet-wide cap is
/// never bypassed by either value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Normal,
    Urgent,
}

/// The outcomes a replayed send can report. `Sent`/`Suppressed`/`Queued`
/// come from `send` itself (the rate-limiter decision, not the push); `Stale`
/// is `flush`'s own — an episode-backed record whose episode has since
/// closed, dropped rather than delivered as if current (`notify.py`'s own
/// `"stale"` outcome, `notify.py:1089-1094`). `Expired` is also `flush`'s own:
/// older than [`EXPIRE_AFTER`], recorded and mailed to the hub instead of
/// pushed. `flush` also returns `Queued`
/// without calling `send` when an episode-backed record's table is
/// unreadable (`notify.py:1108-1122`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    Suppressed,
    Queued,
    Stale,
    Expired,
}

/// `suppressed_count`/`suppressed_since` as a pair: Python's own
/// `project_entry` dict never gains either key until `_record_suppressed`
/// first runs (`notify.py:574-578`) — before that, a project that has only
/// ever sent successfully has neither key at all, not `0`/`null`. Flattened
/// into [`ProjectState`] so the two fields still sit at that struct's own
/// JSON level, present together or absent together.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Suppression {
    #[serde(default)]
    suppressed_count: u64,
    #[serde(default)]
    suppressed_since: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProjectState {
    #[serde(default)]
    sends: Vec<String>,
    #[serde(default)]
    titles: BTreeMap<String, String>,
    #[serde(flatten, default)]
    suppression: Option<Suppression>,
}

impl ProjectState {
    fn suppressed_count(&self) -> u64 {
        self.suppression.as_ref().map_or(0, |s| s.suppressed_count)
    }

    fn suppressed_since(&self) -> Option<&str> {
        self.suppression
            .as_ref()
            .and_then(|s| s.suppressed_since.as_deref())
    }

    /// `_record_suppressed` (`notify.py:574-578`): count one held-back
    /// send, stamping `suppressed_since` on the first of a streak.
    fn record_suppressed(&mut self, when: String) {
        let suppression = self.suppression.get_or_insert_with(Suppression::default);
        suppression.suppressed_count += 1;
        if suppression.suppressed_since.is_none() {
            suppression.suppressed_since = Some(when);
        }
    }

    /// End the suppression streak, handing it to the one send that will
    /// report it. [`send`] gives it back through
    /// [`Self::restore_suppression`] when its push does not reach the
    /// network, so only a delivered push really ends a streak
    /// (`notify.py:915-916`).
    fn take_suppression(&mut self) -> Option<Suppression> {
        self.suppression.replace(Suppression::default())
    }

    /// Put back a streak whose push never arrived, joined with any sends
    /// held back while that push was running.
    fn restore_suppression(&mut self, taken: Option<Suppression>) {
        let later = self
            .suppression
            .take()
            .filter(|streak| streak.suppressed_count > 0);
        self.suppression = match (taken, later) {
            (Some(mut taken), Some(later)) => {
                taken.suppressed_count = taken
                    .suppressed_count
                    .saturating_add(later.suppressed_count);
                taken.suppressed_since = taken.suppressed_since.or(later.suppressed_since);
                Some(taken)
            }
            (taken, later) => taken.or(later),
        };
    }
}

/// `notify-state.json` (`.multiverse/input/spec-on-disk-contract.md` §A):
/// `{"fleet_sends":[iso,...], "projects":{name:{"sends":[iso],
/// "suppressed_count":int,"suppressed_since":iso|null,
/// "titles":{dedup_key: iso}}}}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotifyState {
    #[serde(default)]
    fleet_sends: Vec<String>,
    #[serde(default)]
    projects: BTreeMap<String, ProjectState>,
}

impl NotifyState {
    /// Missing file reads as a fresh, empty state — the same posture every
    /// other derived/first-run state file in this fleet takes.
    pub fn load(path: &Path) -> Result<Self, NotifyError> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(NotifyError::MalformedState),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(NotifyError::from(e)),
        }
    }

    /// [`Self::load`] for a writer holding the rate lock. A file that is not
    /// valid JSON is renamed to `<path>.corrupt-<stamp>` (bytes kept, never
    /// deleted) with a warning on stderr, and reads as empty: this is only a
    /// rate-limit cache, so losing it must not silence an alert. An
    /// unreadable file is still an error.
    fn load_or_quarantine(path: &Path) -> Result<Self, NotifyError> {
        let reason = match Self::load(path) {
            Err(NotifyError::MalformedState(error)) => error.to_string(),
            // `read_to_string` reports bytes that are not UTF-8 this way.
            Err(NotifyError::Io(error)) if error.kind() == io::ErrorKind::InvalidData => {
                error.to_string()
            }
            loaded => return loaded,
        };
        let quarantined = crate::gauge::quarantine_path(path, mv_core::time::now_utc());
        fs::rename(path, &quarantined)?;
        eprintln!(
            "warning: notify-state.json did not parse ({reason}); moved it to {} and started \
             with empty rate-limit state",
            quarantined.display()
        );
        Ok(Self::default())
    }

    /// `tmp+replace, sort_keys=True, indent=2`
    /// (`.multiverse/input/spec-on-disk-contract.md` §A). Converting
    /// through [`serde_json::Value`] rather than serializing the struct
    /// directly is what gets the sorted-keys behavior `sort_keys=True`
    /// promises: this crate does not enable serde_json's `preserve_order`
    /// feature, so `Value::Object` is backed by a `BTreeMap` and always
    /// serializes in key order.
    pub fn save(&self, path: &Path) -> Result<(), NotifyError> {
        let bytes = serialize_state(self);
        support::atomic_write(path, &bytes, 0o600)?;
        Ok(())
    }

    fn project_mut(&mut self, project: &str) -> &mut ProjectState {
        self.projects.entry(project.to_string()).or_default()
    }

    /// `_trim_rate_state` (`cca0c1e`): drop every send/title timestamp past
    /// its own window so both grow bounded instead of forever. Titles use
    /// [`DEDUP_WINDOW`] (the only window a dedup check needs); sends use
    /// the one-hour cap window, since nothing in this module reads a send
    /// older than that.
    fn trim(&mut self, now: OffsetDateTime) {
        self.fleet_sends.retain(|ts| within(ts, now, HOURLY_WINDOW));
        for project in self.projects.values_mut() {
            project.sends.retain(|ts| within(ts, now, HOURLY_WINDOW));
            project.titles.retain(|_, ts| within(ts, now, DEDUP_WINDOW));
        }
    }

    /// Count one replayed delivery against [`FLEET_HOURLY_CAP`], or return
    /// `false` when the fleet is already at it. A record whose own [`send`]
    /// is still inside the window has a credit there already; that one moves
    /// to `now` instead of being counted twice, so an outage's own backlog
    /// is not held back by the attempts that queued it.
    fn spend_replay_credit(&mut self, record: &QueuedNotification, now: OffsetDateTime) -> bool {
        self.trim(now);
        if let Some(own) = self.own_credit(record) {
            self.fleet_sends.remove(own);
        } else if self.fleet_sends.len() >= FLEET_HOURLY_CAP {
            return false;
        }
        self.fleet_sends.push(support::format_seconds_utc(now));
        true
    }

    /// The `fleet_sends` entry `record`'s own [`send`] left, if it is still
    /// there. `send` stamps the project's `sends` with the same value, and a
    /// replay never does, so a replay's credit is not mistaken for one.
    fn own_credit(&self, record: &QueuedNotification) -> Option<usize> {
        let queued = support::parse_flexible(&record.queued_at)?;
        let project = self.projects.get(&record.project)?;
        self.fleet_sends.iter().position(|sent| {
            project.sends.contains(sent)
                && support::parse_flexible(sent).is_some_and(|at| {
                    let lag = at - queued;
                    lag >= time::Duration::seconds(-1) && lag <= CREDIT_LAG
                })
        })
    }
}

fn within(timestamp: &str, now: OffsetDateTime, window: Duration) -> bool {
    match support::parse_flexible(timestamp) {
        Some(parsed) => now - parsed < window,
        // A record this module cannot parse is treated as expired rather
        // than kept forever or rejected outright — tolerant-reader posture
        // consistent with the marker/last-ack files in `activity.rs`.
        None => false,
    }
}

/// `send`'s rate-limiter decision (`notify.py`, wired at `cli.cmd_notify`):
/// checked in order — (1) `(project, dedup_key)` dedup within
/// [`DEDUP_WINDOW`]; (2) [`PER_PROJECT_HOURLY_CAP`], bypassed by
/// `Priority::Urgent`; (3) [`FLEET_HOURLY_CAP`], never bypassed. A cap hit
/// is treated exactly like the dedup-window hit above it — suppressed and
/// counted, never queued to the outbox (`notify.py:852-863`: all three
/// checks call `_record_suppressed` and return `"suppressed"`; only an
/// unreachable push past this point ever returns `"queued"`). On
/// `Outcome::Sent`, the send is recorded in `state` **before** the caller
/// pushes anything (`a4ca6fa`: persisting after a push lost the record on
/// a crash in between and caused a duplicate re-delivery on retry) — the
/// caller must call [`NotifyState::save`] with the mutated state and only
/// then attempt the actual push.
pub fn decide_and_record(
    state: &mut NotifyState,
    project: &str,
    dedup_key: &str,
    priority: Priority,
    now: OffsetDateTime,
) -> Outcome {
    state.trim(now);
    let when = support::format_seconds_utc(now);

    let already_sent_recently = state
        .projects
        .get(project)
        .and_then(|p| p.titles.get(dedup_key))
        .is_some_and(|ts| within(ts, now, DEDUP_WINDOW));
    if already_sent_recently {
        state.project_mut(project).record_suppressed(when);
        return Outcome::Suppressed;
    }

    let project_sends = state
        .projects
        .get(project)
        .map(|p| p.sends.len())
        .unwrap_or(0);
    let project_capped = priority != Priority::Urgent && project_sends >= PER_PROJECT_HOURLY_CAP;
    let fleet_capped = state.fleet_sends.len() >= FLEET_HOURLY_CAP;
    if project_capped || fleet_capped {
        state.project_mut(project).record_suppressed(when);
        return Outcome::Suppressed;
    }

    state.fleet_sends.push(when.clone());
    let project_state = state.project_mut(project);
    project_state.sends.push(when.clone());
    project_state.titles.insert(dedup_key.to_string(), when);
    Outcome::Sent
}

/// One notification waiting in the outbox (`notify-outbox.jsonl`): a
/// capped-length, full-rewrite-on-write JSONL file — **not** true POSIX
/// append despite the `.jsonl` name
/// (`.multiverse/input/spec-on-disk-contract.md` §A). Field names/shape
/// match Python's own `_append_outbox` record (`notify.py:607-621`) —
/// `message`/`priority`/`project`/`queued_at`/`tags`/`title` always
/// present, the rest only when set — rather than the previously
/// Rust-only `body`/always-present `dedup_key` shape (hub decision
/// 2026-11-03 09:5xZ, card `20261103-b-50a389`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedNotification {
    /// The project this notification is about — what [`decide_and_record`]'s
    /// per-project dedup window and hourly cap are scoped by.
    pub project: String,
    /// The notification title — already [`truncate_title`]'d and redacted
    /// by the time a record reaches the outbox or a push.
    pub title: String,
    /// The notification body — already [`truncate_body`]'d and redacted by
    /// the time a record reaches the outbox or a push.
    pub message: String,
    /// The ntfy priority string this send was made with, e.g. `"default"`
    /// or `"urgent"` (`notify.py`'s own `args.priority`) — distinct from
    /// [`Priority`], which only ever carries whether the per-project cap
    /// is bypassed.
    pub priority: String,
    /// `notify.py`'s own `dedup_key` kwarg: `None` when the dedup identity
    /// is just `title` (the common case, which Python's `_append_outbox`
    /// omits from the record entirely, `notify.py:616-617`) — `Some` only
    /// when a caller's dedup key differs from its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_key: Option<String>,
    /// When this record was queued (`notify.py`'s own `queued_at`). A
    /// replay reads it to tell an old record from a fresh one
    /// ([`EXPIRE_AFTER`]); one it cannot parse counts as fresh.
    pub queued_at: String,
    /// The episode this notification belongs to, e.g. `"down"` /
    /// `"recovered"` — used only by [`collapse_down_recovered_pairs`].
    /// Absent for ordinary (non-episodic) queued sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The identity a `"down"` and `"recovered"` pair for the same thing
    /// share, e.g. a project or host name — what
    /// [`collapse_down_recovered_pairs`] matches a pair on. `None` for a
    /// record with no `kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// `notify --tag`, replayed at `--flush` (`notify.py`'s outbox `tags`).
    /// Always serialized, even empty, matching Python's own
    /// `"tags": list(tags)` (`notify.py:612`).
    #[serde(default)]
    pub tags: Vec<String>,
    /// The key of the [`crate::notify_episodes`] episode this send is
    /// *for*, e.g. the picker-alert key `push_picker_ntfy` builds with
    /// [`crate::notify_episodes::picker_key`], or `notify --episode-key`.
    /// `episode_state` is the path to that episode table (`notify.py`'s own
    /// `episode_key`/`episode_state`, `notify.py:1601-1611`). Both `None`
    /// for an ordinary (non-episodic) send — `flush` never gates those on
    /// anything beyond the rate limiter. Distinct from `kind`/`subject`
    /// above: those name a down/recovered *pair* for collapsing two queued
    /// records into one; these name a single episode's own open/closed
    /// state for dropping a stale replay (card `20261103-b-a2215b`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_key: Option<String>,
    /// `notify --episode-state PATH` — JSON file `flush` re-reads to drop a
    /// queued alert whose episode has closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_state: Option<String>,
    /// Fields from newer writers, kept unchanged across outbox rewrites.
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// One [`load_outbox_checked`] pass over an outbox or claim file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxRead {
    /// The file that was read.
    pub path: PathBuf,
    /// Every line that parsed, in file order.
    pub records: Vec<QueuedNotification>,
    /// 1-based numbers of non-blank lines skipped as unparseable.
    pub skipped_lines: Vec<usize>,
}

impl OutboxRead {
    /// One-line warning naming the file and its skipped lines, or `None`
    /// when every line parsed.
    pub fn warning(&self) -> Option<String> {
        if self.skipped_lines.is_empty() {
            return None;
        }
        let lines: Vec<String> = self.skipped_lines.iter().map(usize::to_string).collect();
        Some(format!(
            "warning: notify outbox {}: skipped {} unreadable line(s) ({} {})",
            self.path.display(),
            lines.len(),
            if lines.len() == 1 { "line" } else { "lines" },
            lines.join(", "),
        ))
    }
}

/// Read every line of `path` as a [`QueuedNotification`], skipping (not
/// failing on) a line that does not parse — `cca0c1e`: an unparsable
/// outbox line must not corrupt or abort loading the rest — but recording
/// its number. A missing or empty file is empty; a final line without a
/// newline is read normally. There is no per-line schema version: a
/// record with unknown extra fields keeps their values across rewrites,
/// and a record whose known fields do not fit is skipped. A
/// symlink is followed, like the writers' own open; a directory or an
/// unreadable file is an error naming the file.
pub fn load_outbox_checked(path: &Path) -> io::Result<OutboxRead> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(OutboxRead {
                path: path.to_path_buf(),
                ..OutboxRead::default()
            })
        }
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("notify outbox {}: {e}", path.display()),
            ))
        }
    };
    let mut records = Vec::new();
    let mut skipped_lines = Vec::new();
    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match std::str::from_utf8(line)
            .ok()
            .and_then(|line| serde_json::from_str::<QueuedNotification>(line).ok())
        {
            Some(record) => records.push(record),
            None => skipped_lines.push(index + 1),
        }
    }
    Ok(OutboxRead {
        path: path.to_path_buf(),
        records,
        skipped_lines,
    })
}

/// [`load_outbox_checked`]'s records alone.
pub fn load_outbox(path: &Path) -> io::Result<Vec<QueuedNotification>> {
    Ok(load_outbox_checked(path)?.records)
}

/// Before a writer rewrites or removes an outbox or claim file whose read
/// skipped lines, keep its exact bytes at `<path>.corrupt-<stamp>` (`0600`,
/// never replacing an earlier copy) and print [`OutboxRead::warning`]
/// naming that copy, so a damaged line is never silently dropped. An error
/// here refuses the rewrite.
fn preserve_damaged_outbox(read: &OutboxRead) -> io::Result<()> {
    let Some(warning) = read.warning() else {
        return Ok(());
    };
    let copy = crate::gauge::quarantine_path(&read.path, mv_core::time::now_utc());
    support::atomic_write(&copy, &fs::read(&read.path)?, 0o600)?;
    eprintln!("{warning}; kept its bytes at {}", copy.display());
    Ok(())
}

/// `json.dumps(record, sort_keys=True)`'s own default separators when
/// `indent` is not given — `(", ", ": ")`, not serde_json's compact `(",",
/// ":")` — so a line this module writes round-trips byte-for-byte through
/// `conformance/diff_fuzz.py`'s text comparison against the same line
/// Python would have written.
#[derive(Default)]
struct PySeparatorFormatter;

impl serde_json::ser::Formatter for PySeparatorFormatter {
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }
}

fn to_py_json_line(value: &serde_json::Value) -> String {
    let mut buf = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut buf, PySeparatorFormatter);
    serde::Serialize::serialize(value, &mut serializer).expect("Value always serializes");
    String::from_utf8(buf).expect("JSON output is always valid UTF-8")
}

/// Serialize `state` to the exact sorted-keys pretty JSON bytes [`NotifyState::save`] writes.
pub fn serialize_state(state: &NotifyState) -> Vec<u8> {
    let value = serde_json::to_value(state).expect("NotifyState always serializes");
    let mut text = serde_json::to_string_pretty(&value).expect("Value always serializes");
    text.push('\n');
    text.into_bytes()
}

/// Minimal RFC 8259 JSON object-member span scanner and disjoint-span
/// editor, shared with [`crate::notify_episodes`] so project renames rewrite
/// only the affected key/value spans and keep every other byte (whitespace,
/// key order, number spelling, escape spelling, unknown records) verbatim.
pub(crate) mod json_span {
    use std::ops::Range;

    const MAX_DEPTH: usize = 128;

    #[derive(Debug, Clone)]
    pub(crate) struct ObjectMember {
        pub key: String,
        pub key_span: Range<usize>,
        pub value_span: Range<usize>,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct SpanEdit {
        pub range: Range<usize>,
        pub replacement: String,
    }

    struct Scanner<'a> {
        text: &'a str,
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> Scanner<'a> {
        fn new(text: &'a str) -> Self {
            Self {
                text,
                bytes: text.as_bytes(),
                pos: 0,
            }
        }

        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn skip_ws(&mut self) {
            while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
                self.pos += 1;
            }
        }

        fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), String> {
            if self.bytes[self.pos..].starts_with(expected) {
                self.pos += expected.len();
                Ok(())
            } else {
                Err(format!(
                    "expected {:?} at byte {}",
                    String::from_utf8_lossy(expected),
                    self.pos
                ))
            }
        }

        fn scan_string(&mut self) -> Result<Range<usize>, String> {
            let start = self.pos;
            if self.peek() != Some(b'"') {
                return Err(format!("expected JSON string at byte {}", self.pos));
            }
            self.pos += 1;
            while let Some(byte) = self.peek() {
                match byte {
                    b'"' => {
                        self.pos += 1;
                        return Ok(start..self.pos);
                    }
                    b'\\' => {
                        self.pos += 1;
                        let Some(escaped) = self.peek() else {
                            return Err("unterminated escape in JSON string".into());
                        };
                        match escaped {
                            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                                self.pos += 1;
                            }
                            b'u' => {
                                self.pos += 1;
                                if self.pos + 4 > self.bytes.len()
                                    || !self.bytes[self.pos..self.pos + 4]
                                        .iter()
                                        .all(u8::is_ascii_hexdigit)
                                {
                                    return Err(format!(
                                        "invalid unicode escape at byte {}",
                                        self.pos
                                    ));
                                }
                                self.pos += 4;
                            }
                            _ => {
                                return Err(format!("invalid string escape at byte {}", self.pos));
                            }
                        }
                    }
                    0x00..=0x1F => {
                        return Err(format!(
                            "unescaped control byte 0x{byte:02x} in JSON string"
                        ));
                    }
                    _ => self.pos += 1,
                }
            }
            Err("unterminated JSON string".into())
        }

        fn scan_number(&mut self) -> Result<(), String> {
            if self.peek() == Some(b'-') {
                self.pos += 1;
            }
            match self.peek() {
                Some(b'0') => self.pos += 1,
                Some(b'1'..=b'9') => {
                    self.pos += 1;
                    while matches!(self.peek(), Some(b'0'..=b'9')) {
                        self.pos += 1;
                    }
                }
                _ => return Err(format!("invalid JSON number at byte {}", self.pos)),
            }
            if self.peek() == Some(b'.') {
                self.pos += 1;
                if !matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!("invalid JSON fraction at byte {}", self.pos));
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                if !matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!("invalid JSON exponent at byte {}", self.pos));
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            Ok(())
        }

        fn scan_array(&mut self, depth: usize) -> Result<(), String> {
            if depth > MAX_DEPTH {
                return Err("JSON nesting depth exceeded".into());
            }
            if self.peek() != Some(b'[') {
                return Err(format!("expected '[' at byte {}", self.pos));
            }
            self.pos += 1;
            self.skip_ws();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(());
            }
            loop {
                self.scan_value(depth + 1)?;
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(());
                    }
                    _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
                }
            }
        }

        fn scan_object(
            &mut self,
            depth: usize,
            collect_members: bool,
        ) -> Result<(Range<usize>, Vec<ObjectMember>), String> {
            if depth > MAX_DEPTH {
                return Err("JSON nesting depth exceeded".into());
            }
            self.skip_ws();
            let start = self.pos;
            if self.peek() != Some(b'{') {
                return Err(format!("expected '{{' at byte {}", self.pos));
            }
            self.pos += 1;
            self.skip_ws();
            let mut members = Vec::new();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok((start..self.pos, members));
            }
            loop {
                self.skip_ws();
                let key_span = self.scan_string()?;
                let key = if collect_members {
                    serde_json::from_str::<String>(&self.text[key_span.clone()])
                        .map_err(|e| format!("cannot decode JSON key string: {e}"))?
                } else {
                    String::new()
                };
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return Err(format!("expected ':' at byte {}", self.pos));
                }
                self.pos += 1;
                let value_span = self.scan_value(depth + 1)?;
                if collect_members {
                    members.push(ObjectMember {
                        key,
                        key_span,
                        value_span,
                    });
                }
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok((start..self.pos, members));
                    }
                    _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
                }
            }
        }

        fn scan_value(&mut self, depth: usize) -> Result<Range<usize>, String> {
            if depth > MAX_DEPTH {
                return Err("JSON nesting depth exceeded".into());
            }
            self.skip_ws();
            let start = self.pos;
            match self.peek() {
                Some(b'"') => {
                    self.scan_string()?;
                }
                Some(b'{') => {
                    self.scan_object(depth, false)?;
                }
                Some(b'[') => {
                    self.scan_array(depth)?;
                }
                Some(b't') => self.expect_bytes(b"true")?,
                Some(b'f') => self.expect_bytes(b"false")?,
                Some(b'n') => self.expect_bytes(b"null")?,
                Some(b'-' | b'0'..=b'9') => self.scan_number()?,
                _ => return Err(format!("unexpected JSON token at byte {}", self.pos)),
            }
            Ok(start..self.pos)
        }
    }

    /// Scan a root JSON object and return its exact span plus every direct
    /// member's decoded key, raw key span, and raw value span.
    pub(crate) fn scan_root_object(
        text: &str,
    ) -> Result<(Range<usize>, Vec<ObjectMember>), String> {
        let mut scanner = Scanner::new(text);
        let (obj_span, members) = scanner.scan_object(0, true)?;
        scanner.skip_ws();
        if scanner.pos != text.len() {
            return Err(format!(
                "trailing content after JSON object at byte {}",
                scanner.pos
            ));
        }
        Ok((obj_span, members))
    }

    /// Scan a JSON object located at `range` inside `text`, returning direct
    /// members with byte spans expressed relative to `text`.
    pub(crate) fn scan_object_at(
        text: &str,
        range: Range<usize>,
    ) -> Result<Vec<ObjectMember>, String> {
        let slice = text
            .get(range.clone())
            .ok_or_else(|| "JSON object span out of bounds".to_string())?;
        let (local_span, mut members) = scan_root_object(slice)?;
        if local_span != (0..slice.len()) {
            return Err("JSON object span did not match exact object bounds".into());
        }
        let base = range.start;
        for member in &mut members {
            member.key_span.start += base;
            member.key_span.end += base;
            member.value_span.start += base;
            member.value_span.end += base;
        }
        Ok(members)
    }

    /// Apply non-overlapping byte-range edits to `text`, verifying edit
    /// bounds, non-overlap, and that the resulting document is valid JSON.
    pub(crate) fn apply_edits(text: &str, mut edits: Vec<SpanEdit>) -> Result<String, String> {
        edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
        let mut prev_end = 0usize;
        for edit in &edits {
            if edit.range.start > edit.range.end || edit.range.end > text.len() {
                return Err("span edit out of bounds".into());
            }
            if !text.is_char_boundary(edit.range.start) || !text.is_char_boundary(edit.range.end) {
                return Err("span edit does not align with UTF-8 char boundaries".into());
            }
            if edit.range.start < prev_end {
                return Err("overlapping span edits".into());
            }
            prev_end = edit.range.end;
        }
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for edit in edits {
            out.push_str(&text[cursor..edit.range.start]);
            out.push_str(&edit.replacement);
            cursor = edit.range.end;
        }
        out.push_str(&text[cursor..]);
        serde_json::from_str::<serde_json::Value>(&out)
            .map_err(|e| format!("post-edit JSON validation failed: {e}"))?;
        Ok(out)
    }
}

/// Rename project `old`'s per-project rate-limit/dedup entry in raw
/// `notify-state.json` text to `new`, for `projects rename`.
///
/// Rewrites only the affected key/value spans inside `text` so every
/// untouched span — unknown top-level keys, `fleet_sends`, unrelated project
/// entries, and untouched per-project fields — survives byte-for-byte
/// (whitespace, key order, number spelling, and string escapes intact).
///
/// - When `new` does not already exist under `projects`, only `old`'s key
///   string literal is replaced; `old`'s own value bytes also remain
///   unchanged.
/// - When `new` already exists under `projects`, `old` is removed and merged
///   into `new` in place: overlapping known fields (`sends` concatenated and
///   sorted, `titles` keeping the later timestamp, `suppressed_count`
///   summed, `suppressed_since` keeping the earlier timestamp) update only
///   their own value spans, `new`'s unknown/unmerged fields keep their exact
///   bytes, and fields present only on `old` are spliced in verbatim.
///
/// Refuses without modification if the document is malformed or if an
/// affected span cannot be located safely (for example, duplicate `projects`,
/// `old`, `new`, or merged-entry keys). Returns `Ok(None)` when `old` has no
/// entry (nothing to write), else the surgically rewritten UTF-8 bytes.
/// Callers must hold [`lock_rate_state`] from the read through the write.
pub fn rename_project_in_state_text(
    text: &str,
    old: &str,
    new: &str,
) -> Result<Option<Vec<u8>>, NotifyError> {
    let invalid_data =
        |msg: String| NotifyError::Io(io::Error::new(io::ErrorKind::InvalidData, msg));

    let root: serde_json::Value =
        serde_json::from_str(text).map_err(NotifyError::MalformedState)?;
    if !root.is_object() {
        return Ok(None);
    }

    let (_, root_members) = json_span::scan_root_object(text).map_err(invalid_data)?;
    let projects_matches: Vec<&json_span::ObjectMember> = root_members
        .iter()
        .filter(|member| member.key == "projects")
        .collect();
    let projects_member = match projects_matches.as_slice() {
        [] => return Ok(None),
        [member] => *member,
        _ => {
            return Err(invalid_data(
                "notify state has duplicate `projects` keys; refusing to rewrite".into(),
            ));
        }
    };

    let projects_slice = text
        .get(projects_member.value_span.clone())
        .ok_or_else(|| invalid_data("notify state `projects` span out of bounds".into()))?;
    if !projects_slice.starts_with('{') {
        return Err(invalid_data(
            "notify state `projects` is not a JSON object".into(),
        ));
    }
    let project_members = json_span::scan_object_at(text, projects_member.value_span.clone())
        .map_err(invalid_data)?;

    let old_indices: Vec<usize> = project_members
        .iter()
        .enumerate()
        .filter_map(|(idx, member)| (member.key == old).then_some(idx))
        .collect();
    let old_idx = match old_indices.as_slice() {
        [] => return Ok(None),
        [idx] => *idx,
        _ => {
            return Err(invalid_data(format!(
                "notify state `projects` has duplicate {old:?} keys; refusing to rewrite"
            )));
        }
    };
    if old == new {
        return Ok(None);
    }

    let new_indices: Vec<usize> = project_members
        .iter()
        .enumerate()
        .filter_map(|(idx, member)| (member.key == new).then_some(idx))
        .collect();
    let new_idx = match new_indices.as_slice() {
        [] => None,
        [idx] => Some(*idx),
        _ => {
            return Err(invalid_data(format!(
                "notify state `projects` has duplicate {new:?} keys; refusing to rewrite"
            )));
        }
    };

    let mut edits = Vec::new();
    match new_idx {
        None => {
            edits.push(json_span::SpanEdit {
                range: project_members[old_idx].key_span.clone(),
                replacement: serde_json::to_string(new).expect("string always serializes"),
            });
        }
        Some(target_idx) => {
            // Remove `old`'s member span (including its separator comma)
            // without touching neighboring entries' own spans.
            let removal_range = if old_idx + 1 < project_members.len() {
                project_members[old_idx].key_span.start..project_members[old_idx + 1].key_span.start
            } else {
                // `old` is the last member; since `new` also exists, `old_idx >= 1`.
                project_members[old_idx - 1].value_span.end..project_members[old_idx].value_span.end
            };
            edits.push(json_span::SpanEdit {
                range: removal_range,
                replacement: String::new(),
            });

            let source_span = project_members[old_idx].value_span.clone();
            let target_span = project_members[target_idx].value_span.clone();
            let merge_edits = plan_merge_project_entry_edits(text, target_span, source_span)
                .map_err(invalid_data)?;
            edits.extend(merge_edits);
        }
    }

    let out = json_span::apply_edits(text, edits).map_err(invalid_data)?;
    Ok(Some(out.into_bytes()))
}

fn plan_merge_project_entry_edits(
    text: &str,
    target_span: std::ops::Range<usize>,
    source_span: std::ops::Range<usize>,
) -> Result<Vec<json_span::SpanEdit>, String> {
    use serde_json::Value;

    let is_object =
        |span: &std::ops::Range<usize>| text.get(span.clone()).is_some_and(|s| s.starts_with('{'));
    if !is_object(&target_span) || !is_object(&source_span) {
        return Err("notify state project entry is not a JSON object".into());
    }

    let target_members = json_span::scan_object_at(text, target_span.clone())?;
    let source_members = json_span::scan_object_at(text, source_span)?;

    let mut target_by_key = std::collections::HashMap::with_capacity(target_members.len());
    for member in &target_members {
        if target_by_key.insert(member.key.as_str(), member).is_some() {
            return Err(format!(
                "notify state target project entry has duplicate {:?} key; refusing to merge",
                member.key
            ));
        }
    }
    let mut seen_source = std::collections::HashSet::with_capacity(source_members.len());
    for member in &source_members {
        if !seen_source.insert(member.key.as_str()) {
            return Err(format!(
                "notify state source project entry has duplicate {:?} key; refusing to merge",
                member.key
            ));
        }
    }

    let mut edits = Vec::new();
    let mut appended_raw = Vec::new();

    for source_field in &source_members {
        let Some(target_field) = target_by_key.get(source_field.key.as_str()).copied() else {
            // Field exists only on `old`: copy its exact raw `"key": value` slice.
            appended_raw.push(&text[source_field.key_span.start..source_field.value_span.end]);
            continue;
        };

        let replacement = match source_field.key.as_str() {
            "sends" => {
                let mine: Value = serde_json::from_str(&text[target_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse target `sends`: {e}"))?;
                let theirs: Value = serde_json::from_str(&text[source_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse source `sends`: {e}"))?;
                match (mine, theirs) {
                    (Value::Array(mut mine), Value::Array(theirs)) => {
                        mine.extend(theirs);
                        mine.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                        Some(serde_json::to_string(&Value::Array(mine)).expect("always serializes"))
                    }
                    _ => None,
                }
            }
            "titles" => {
                let mine: Value = serde_json::from_str(&text[target_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse target `titles`: {e}"))?;
                let theirs: Value = serde_json::from_str(&text[source_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse source `titles`: {e}"))?;
                match (mine, theirs) {
                    (Value::Object(mut mine), Value::Object(theirs)) => {
                        let mut changed = false;
                        for (title, stamp) in theirs {
                            let later = match mine.get(&title) {
                                Some(existing) => existing.as_str() < stamp.as_str(),
                                None => true,
                            };
                            if later {
                                mine.insert(title, stamp);
                                changed = true;
                            }
                        }
                        changed.then(|| {
                            serde_json::to_string(&Value::Object(mine)).expect("always serializes")
                        })
                    }
                    _ => None,
                }
            }
            "suppressed_count" => {
                let mine: Value = serde_json::from_str(&text[target_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse target `suppressed_count`: {e}"))?;
                let theirs: Value = serde_json::from_str(&text[source_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse source `suppressed_count`: {e}"))?;
                match (mine.as_u64(), theirs.as_u64()) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b).to_string()),
                    _ => None,
                }
            }
            "suppressed_since" => {
                let mine: Value = serde_json::from_str(&text[target_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse target `suppressed_since`: {e}"))?;
                let theirs: Value = serde_json::from_str(&text[source_field.value_span.clone()])
                    .map_err(|e| format!("cannot parse source `suppressed_since`: {e}"))?;
                let take_source = match (mine.as_str(), theirs.as_str()) {
                    (Some(a), Some(b)) => b < a,
                    (None, Some(_)) => true,
                    _ => false,
                };
                take_source.then(|| text[source_field.value_span.clone()].to_string())
            }
            // Any other key keeps `new`'s exact raw bytes untouched.
            _ => None,
        };

        if let Some(replacement) = replacement {
            edits.push(json_span::SpanEdit {
                range: target_field.value_span.clone(),
                replacement,
            });
        }
    }

    if !appended_raw.is_empty() {
        let joined = appended_raw.join(", ");
        if let Some(last) = target_members.last() {
            let insert_at = last.value_span.end;
            edits.push(json_span::SpanEdit {
                range: insert_at..insert_at,
                replacement: format!(", {joined}"),
            });
        } else {
            let insert_at = target_span.end - 1;
            edits.push(json_span::SpanEdit {
                range: insert_at..insert_at,
                replacement: joined,
            });
        }
    }

    Ok(edits)
}

/// Why [`rename_project_in_outbox_text`] refused to produce a rewrite.
#[derive(Debug, thiserror::Error)]
pub enum OutboxRenameError {
    /// A non-blank line is not a JSON object yet mentions the project being
    /// renamed, so it may be a row that must change and cannot be safely.
    #[error("notify outbox line {line} is not a parseable JSON object but mentions {needle:?}; refusing to rewrite the outbox")]
    UnparseableRow { line: usize, needle: String },
}

/// Rename queued notifications targeting `old` (and, when the repo moves,
/// `episode_state` paths under `old_path`) in raw `notify-outbox.jsonl`
/// text, line by line. Every line that needs no change — including blank
/// lines and lines this port cannot parse — is kept byte-for-byte; only a
/// changed row is re-serialized, in [`save_outbox`]'s own sorted-keys line
/// format. Never applies [`OUTBOX_MAX_LINES`]: a rename drops nothing.
///
/// Refuses (no bytes returned) when a line that cannot be parsed as a JSON
/// object mentions `old` or `old_path`, because such a row might need the
/// rename and cannot be rewritten safely. Returns `Ok(None)` when nothing
/// changes, else the new bytes and the number of rows rewritten. Callers
/// must hold [`lock_rate_state`] from the read through the write.
pub fn rename_project_in_outbox_text(
    text: &str,
    old: &str,
    new: &str,
    old_path: Option<&Path>,
    new_path: Option<&Path>,
) -> Result<Option<(Vec<u8>, usize)>, OutboxRenameError> {
    let old_picker_prefix = format!("picker_blocked|{old}|");
    let new_picker_prefix = format!("picker_blocked|{new}|");
    let old_path_text = old_path.map(|p| p.to_string_lossy().into_owned());
    let names_old_path = |row: &str| {
        old_path.is_some_and(|old_path| {
            if cfg!(windows) {
                // The row is raw JSON, where `\` is doubled.
                let row = row.replace(r"\\", r"\");
                let old_path = mv_core::path::plain(old_path);
                mv_core::path::one_spelling(&row)
                    .contains(&*mv_core::path::one_spelling(&old_path.to_string_lossy()))
            } else {
                row.contains(&*old_path.to_string_lossy())
            }
        })
    };
    let mut out = String::with_capacity(text.len());
    let mut changed = 0usize;
    for (idx, segment) in text.split_inclusive('\n').enumerate() {
        let (content, terminator) = match segment.strip_suffix('\n') {
            Some(content) => (content, "\n"),
            None => (segment, ""),
        };
        if content.trim().is_empty() {
            out.push_str(segment);
            continue;
        }
        let mut object = match serde_json::from_str::<serde_json::Value>(content) {
            Ok(serde_json::Value::Object(object)) => object,
            _ => {
                let needle = if content.contains(old) {
                    Some(old.to_string())
                } else {
                    old_path_text.clone().filter(|_| names_old_path(content))
                };
                if let Some(needle) = needle {
                    return Err(OutboxRenameError::UnparseableRow {
                        line: idx + 1,
                        needle,
                    });
                }
                out.push_str(segment);
                continue;
            }
        };
        let mut touched = false;
        for field in ["project", "subject"] {
            if object.get(field).and_then(|v| v.as_str()) == Some(old) {
                object.insert(field.to_string(), serde_json::Value::from(new));
                touched = true;
            }
        }
        if let Some(rest) = object
            .get("episode_key")
            .and_then(|v| v.as_str())
            .and_then(|key| key.strip_prefix(&old_picker_prefix))
        {
            let renamed = format!("{new_picker_prefix}{rest}");
            object.insert("episode_key".into(), serde_json::Value::from(renamed));
            touched = true;
        }
        if let (Some(old_p), Some(new_p)) = (old_path, new_path) {
            let moved = object
                .get("episode_state")
                .and_then(|v| v.as_str())
                .and_then(|state| crate::names::below(Path::new(state), old_p))
                .map(|rel| new_p.join(rel).to_string_lossy().into_owned());
            if let Some(moved) = moved {
                object.insert("episode_state".into(), serde_json::Value::from(moved));
                touched = true;
            }
        }
        if touched {
            changed += 1;
            out.push_str(&to_py_json_line(&serde_json::Value::Object(object)));
            out.push_str(terminator);
        } else {
            out.push_str(segment);
        }
    }
    Ok((changed > 0).then(|| (out.into_bytes(), changed)))
}

/// Serialize outbox records to the exact sorted-keys JSONL bytes [`save_outbox`] writes.
pub fn serialize_outbox(records: &[QueuedNotification]) -> Vec<u8> {
    let mut text = String::new();
    for record in records {
        let value = serde_json::to_value(record).expect("QueuedNotification always serializes");
        text.push_str(&to_py_json_line(&value));
        text.push('\n');
    }
    text.into_bytes()
}

/// Full rewrite, `json.dumps(record, sort_keys=True)` per line (same `Value`
/// round-trip as [`NotifyState::save`], for the same sorted-keys reason).
/// Writes every record: only [`enqueue`] applies [`OUTBOX_MAX_LINES`],
/// because it records what it drops.
pub fn save_outbox(path: &Path, records: &[QueuedNotification]) -> io::Result<()> {
    let bytes = serialize_outbox(records);
    support::atomic_write(path, &bytes, 0o600)
}

/// Load, append, cap, and rewrite in one call — the shape every caller
/// actually wants (`_append_outbox`). Held under the same rate lock as
/// [`send`]'s decision span (`critic-engine-state.md` finding 2): without
/// it, two concurrent appends — or a concurrent [`claim_outbox`] rename —
/// can race this load-then-save and silently drop or duplicate a queued
/// record.
///
/// Past [`OUTBOX_MAX_LINES`] the oldest records leave the queue, each with a
/// `dropped` line in [`SEND_LOG_FILENAME`] (card `20261230-b-af83a3`). The log
/// is written first, so a crash in between can repeat a line but never drops a
/// record without one. If it cannot be written, nothing is dropped: the queue
/// grows past the limit, with a warning on stderr, until the log works again.
pub fn enqueue(path: &Path, record: QueuedNotification) -> Result<(), NotifyError> {
    let state_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let _guard = acquire_rate_lock(state_dir)?;
    let read = load_outbox_checked(path)?;
    preserve_damaged_outbox(&read)?;
    let mut records = read.records;
    records.push(record);
    let excess = records.len().saturating_sub(OUTBOX_MAX_LINES);
    if excess > 0 {
        match record_dropped(state_dir, &records[..excess]) {
            Ok(()) => {
                records.drain(..excess);
            }
            Err(error) => eprintln!(
                "warning: the notify queue holds {}, more than its limit of {OUTBOX_MAX_LINES}; \
                 none was dropped, because {SEND_LOG_FILENAME} could not be written: {error}",
                counted(records.len(), "alert"),
            ),
        }
    }
    save_outbox(path, &records)?;
    Ok(())
}

/// Add a `dropped` line to [`SEND_LOG_FILENAME`] for each of `records`.
fn record_dropped(state_dir: &Path, records: &[QueuedNotification]) -> Result<(), NotifyError> {
    let dropped_at = support::now_stamp();
    let lines: Vec<String> = records
        .iter()
        .map(|record| {
            let record = redact_record(record);
            unsent_line(&record, &unsent_id(&record), "dropped", &dropped_at)
        })
        .collect();
    append_send_log(state_dir, &lines)
}

/// Put `records` a replay may not send yet back at the end of the outbox, in
/// order. Like [`reclaim_stale_claims`], not capped at [`OUTBOX_MAX_LINES`]:
/// holding a record back must not be what drops it.
fn requeue_held(path: &Path, records: &[QueuedNotification]) -> Result<(), NotifyError> {
    let state_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let _guard = acquire_rate_lock(state_dir)?;
    let read = load_outbox_checked(path)?;
    preserve_damaged_outbox(&read)?;
    let mut queued = read.records;
    queued.extend_from_slice(records);
    save_outbox(path, &queued)?;
    Ok(())
}

/// Atomically claim the outbox for a flush: rename it to
/// `<path>.<pid>.claimed` so a concurrent `flush` can't also claim it
/// (`cca0c1e`: unconditional unlink-after-read let a losing concurrent
/// flush crash on an already-removed file). Returns `None` if there was no
/// outbox to claim. An existing claim is preserved by choosing an unused
/// numeric suffix before `.claimed`, under the rate lock.
/// Refresh the claim's mtime before releasing the lock so reclaim measures
/// time since this claim, even when the outbox was already old.
///
/// Held under the same rate lock as [`enqueue`] (`critic-engine-state.md`
/// finding 2): without it, this rename can land between a concurrent
/// `enqueue`'s load and save, so the save recreates the outbox with records
/// this claim already took, and they get replayed twice.
pub fn claim_outbox(path: &Path) -> Result<Option<PathBuf>, NotifyError> {
    let state_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let _guard = acquire_rate_lock(state_dir)?;
    if !path.exists() {
        return Ok(None);
    }
    let pid = std::process::id();
    let mut claimed = claim_path(path, pid);
    let mut suffix = 0_u64;
    loop {
        match fs::symlink_metadata(&claimed) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
            Ok(_) => {
                // A previous flush may have left this claim for the operator.
                // Include dangling symlinks in the names we must preserve.
                suffix += 1;
                let mut name = path.file_name().unwrap_or_default().to_os_string();
                name.push(format!(".{pid}.{suffix}.claimed"));
                claimed = path.with_file_name(name);
            }
        }
    }
    fs::rename(path, &claimed)?;
    // Windows asks for a handle that may write; Unix only for the owner.
    fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(&claimed)?
        .set_modified(std::time::SystemTime::now())?;
    Ok(Some(claimed))
}

fn claim_path(outbox_path: &Path, pid: u32) -> PathBuf {
    let mut name = outbox_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{pid}.claimed"));
    outbox_path.with_file_name(name)
}

/// Find every `*.claimed` sibling of `outbox_path` whose mtime is older
/// than [`STALE_CLAIM_AFTER`] — left behind by a `flush` that crashed
/// mid-replay (`a4ca6fa`) — move their queued records back to the front of
/// the outbox, and only then remove the stale claim files. Returns the
/// records moved; they are already durable in the outbox, so a caller claims
/// them with [`claim_outbox`] like any other. A crash before the removal
/// can deliver a record twice but never loses one. Not capped at
/// [`OUTBOX_MAX_LINES`]: recovery itself drops nothing.
///
/// Held under the same rate lock as [`enqueue`]/[`claim_outbox`]
/// (`rereview-engine.md`: "stale claims remain outside the shared lock"):
/// without it, two concurrent `flush` calls could both `load_outbox` the
/// same aged claim file before either removed it, delivering its records
/// twice. Locked, the loser finds the file already gone once it gets its
/// turn.
pub fn reclaim_stale_claims(
    outbox_path: &Path,
    now: std::time::SystemTime,
) -> Result<Vec<QueuedNotification>, NotifyError> {
    let dir = outbox_path.parent().unwrap_or_else(|| Path::new("."));
    let _guard = acquire_rate_lock(dir)?;
    let stem = outbox_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = format!("{stem}.");
    let mut reclaimed = Vec::new();
    let mut consumed = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(reclaimed);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) || !name.ends_with(".claimed") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < STALE_CLAIM_AFTER {
            continue;
        }
        let claimed_path = entry.path();
        // Remove a stale claim only once its records (and any damaged
        // bytes) are safe; an unreadable claim stays for the operator.
        let read = load_outbox_checked(&claimed_path)
            .and_then(|read| preserve_damaged_outbox(&read).map(|()| read));
        match read {
            Ok(read) => {
                reclaimed.extend(read.records);
                consumed.push(claimed_path);
            }
            Err(error) => {
                eprintln!("warning: {error}; left the stale claim in place");
            }
        }
    }
    if !reclaimed.is_empty() {
        let current = load_outbox_checked(outbox_path)?;
        preserve_damaged_outbox(&current)?;
        let mut records = reclaimed.clone();
        records.extend(current.records);
        save_outbox(outbox_path, &records)?;
    }
    for claimed_path in consumed {
        let _ = fs::remove_file(claimed_path);
    }
    Ok(reclaimed)
}

/// Collapse a queued `"down"` + `"recovered"` pair that share the same
/// `subject` into just the `"recovered"` record — a fleet that flapped
/// once before `flush` ever ran should replay one summary, not two
/// contradictory alerts. Records with no `subject`/`kind`, or whose
/// subject appears only once, pass through unchanged. Input order is
/// preserved for everything that is not collapsed.
pub fn collapse_down_recovered_pairs(records: Vec<QueuedNotification>) -> Vec<QueuedNotification> {
    let subjects_with_recovery: std::collections::HashSet<String> = records
        .iter()
        .filter(|r| r.kind.as_deref() == Some("recovered"))
        .filter_map(|r| r.subject.clone())
        .collect();
    records
        .into_iter()
        .filter(|r| {
            let is_down = r.kind.as_deref() == Some("down");
            let subject_recovered = r
                .subject
                .as_deref()
                .is_some_and(|s| subjects_with_recovery.contains(s));
            !(is_down && subject_recovered)
        })
        .collect()
}

/// A delivery attempt can queue because of a rate cap or an unreachable
/// transport. Only the latter needs the CLI's offline warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendResult {
    /// The rate-limiter/delivery result for this attempt — see [`Outcome`].
    pub outcome: Outcome,
    /// `true` only when this attempt queued because the transport could not
    /// be reached, as opposed to a rate/dedup decision suppressing or
    /// queuing it — the signal callers gate an offline warning on.
    pub unreachable: bool,
}

/// Persist rate decisions before calling the transport, and never revert
/// them on a failed push: a push that cannot reach the network still
/// spent its dedup/rate credit the moment it decided, same as Python's own
/// `notify.send` (`notify.py:871-880` saves the attempt's state before
/// `ntfy_push` and never undoes it when `ntfy_push` returns `False`) —
/// matching this means a retry does not get to decide twice. The original
/// record queues behind the unreachable push either way.
///
/// The decide -> save span runs under the rate lock, so two concurrent
/// sends never decide against the same rate snapshot
/// (`critic-engine-state.md` finding 2). The push itself runs with the lock
/// released: a push can take its transport's whole timeout, and a few slow
/// ones in a row used to hold every other sender past the lock's own
/// timeout, losing their alerts. A suppression streak is taken out of the
/// state with the decision, so a concurrent send cannot report it twice. A
/// push that fails retakes the lock to queue the record and give the streak
/// back.
pub fn send(
    state_dir: &Path,
    record: &QueuedNotification,
    priority: Priority,
    push: &mut impl FnMut(&QueuedNotification) -> bool,
) -> Result<SendResult, NotifyError> {
    // `notify.py:832-838`: redact first, then bound title/message to ntfy's
    // own limits — both before this record is used as a dedup key, written
    // to disk, or pushed anywhere.
    let mut record = redact_record(record);
    record.title = truncate_title(&record.title);
    record.message = truncate_body(&record.message);
    let record = record;

    let state_path = state_dir.join("notify-state.json");
    let (outcome, push_record, streak) = {
        let _guard = acquire_rate_lock(state_dir)?;
        let mut state = NotifyState::load_or_quarantine(&state_path)?;
        let key = record.dedup_key.as_deref().unwrap_or(&record.title);
        let now = OffsetDateTime::now_utc();
        let outcome = decide_and_record(&mut state, &record.project, key, priority, now);
        // `notify.py:862-865`: the pushed body — not the one enqueued on
        // failure or stored anywhere else — gains a "+N suppressed since
        // HH:MMZ" suffix when a prior streak is ending.
        let (push_record, streak) = if outcome == Outcome::Sent {
            let push_record = suppressed_suffixed(&state, &record, now);
            let streak = state.project_mut(&record.project).take_suppression();
            (push_record, streak)
        } else {
            (record.clone(), None)
        };
        state.save(&state_path)?;
        (outcome, push_record, streak)
    };
    if outcome != Outcome::Sent || push(&push_record) {
        return Ok(SendResult {
            outcome,
            unreachable: false,
        });
    }

    let _guard = acquire_rate_lock(state_dir)?;
    // Queue first: the alert matters more than the streak's count.
    enqueue(&state_dir.join("notify-outbox.jsonl"), record.clone())?;
    let mut state = NotifyState::load_or_quarantine(&state_path)?;
    if let Some(project) = state.projects.get_mut(&record.project) {
        project.restore_suppression(streak);
        state.save(&state_path)?;
    }
    Ok(SendResult {
        outcome: Outcome::Queued,
        unreachable: true,
    })
}

/// `notify.py:862-865`: once a held-back streak is ending, the delivered
/// body — not the outbox/disk copy — gains `" (+N suppressed since
/// HH:MMZ)"`. `since` falls back to `now` when the streak has no parseable
/// `suppressed_since` (Python's own `since = _parse_iso(...) or now`).
fn suppressed_suffixed(
    state: &NotifyState,
    record: &QueuedNotification,
    now: OffsetDateTime,
) -> QueuedNotification {
    let Some(project) = state.projects.get(&record.project) else {
        return record.clone();
    };
    let count = project.suppressed_count();
    if count == 0 {
        return record.clone();
    }
    let since = project
        .suppressed_since()
        .and_then(support::parse_flexible)
        .unwrap_or(now)
        .to_offset(time::UtcOffset::UTC);
    let mut suffixed = record.clone();
    suffixed.message = format!(
        "{} (+{count} suppressed since {:02}:{:02}Z)",
        record.message,
        since.hour(),
        since.minute(),
    );
    suffixed
}

/// Add one push the server accepted to [`SEND_LOG_FILENAME`]: `project`,
/// `title`, the server's message `id` (`null` when its reply had none),
/// `time` and HTTP `status`. Never the topic, the token or the body.
pub fn record_sent(
    state_dir: &Path,
    record: &QueuedNotification,
    id: Option<&str>,
    time: &str,
    status: u16,
) -> Result<(), NotifyError> {
    let line = to_py_json_line(&serde_json::json!({
        "id": id,
        "project": redact_text(&record.project),
        "status": status,
        "time": time,
        "title": redact_text(&record.title),
    }));
    append_send_log(state_dir, &[line])
}

/// The lines [`SEND_LOG_FILENAME`] holds now, oldest first.
fn read_send_log(state_dir: &Path) -> io::Result<Vec<String>> {
    let bytes = match fs::read(state_dir.join(SEND_LOG_FILENAME)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect())
}

/// Add `added` to [`SEND_LOG_FILENAME`] in one rewrite. All of `added` is
/// kept, even past [`SEND_LOG_MAX_LINES`].
fn append_send_log(state_dir: &Path, added: &[String]) -> Result<(), NotifyError> {
    let _guard = acquire_rate_lock(state_dir)?;
    let mut lines = read_send_log(state_dir)?;
    lines.extend_from_slice(added);
    let keep = SEND_LOG_MAX_LINES.max(added.len());
    let mut text = lines[lines.len().saturating_sub(keep)..].join("\n");
    text.push('\n');
    support::atomic_write(&state_dir.join(SEND_LOG_FILENAME), text.as_bytes(), 0o600)?;
    Ok(())
}

/// Whether a queued record is too old to push. A time in the future, or one
/// that cannot be read, says nothing about age and counts as young.
fn is_expired(record: &QueuedNotification, now: OffsetDateTime) -> bool {
    support::parse_flexible(&record.queued_at).is_some_and(|queued| now - queued > EXPIRE_AFTER)
}

/// A queued record has no id of its own, so one that leaves the queue unsent
/// gets the hash of its (redacted) outbox line, the same on every retry.
fn unsent_id(record: &QueuedNotification) -> String {
    let value = serde_json::to_value(record).expect("QueuedNotification always serializes");
    crate::nudge_memory::fingerprint(&to_py_json_line(&value))[..16].to_string()
}

/// The [`SEND_LOG_FILENAME`] line for a (redacted) record that left the queue
/// unsent at `time`: `status` says why. Never the message.
fn unsent_line(record: &QueuedNotification, id: &str, status: &str, time: &str) -> String {
    to_py_json_line(&serde_json::json!({
        "id": id,
        "project": record.project,
        "queued_at": record.queued_at,
        "status": status,
        "time": time,
        "title": record.title,
    }))
}

/// The hub's one mail about `old`: how many, from when to when, and which
/// projects sent them. Never a title or a message.
fn expired_mail(old: &[QueuedNotification]) -> String {
    let times = || {
        old.iter()
            .filter_map(|record| support::parse_flexible(&record.queued_at))
    };
    let span = match (times().min(), times().max()) {
        (Some(first), Some(last)) => format!(
            "Oldest: {}. Newest: {}. ",
            support::format_seconds_utc(first),
            support::format_seconds_utc(last)
        ),
        _ => String::new(),
    };
    let projects: std::collections::BTreeSet<String> = old
        .iter()
        .map(|record| {
            record
                .project
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(EXPIRED_PROJECT_CHARS)
                .collect()
        })
        .collect();
    let named: Vec<&str> = projects
        .iter()
        .take(EXPIRED_PROJECTS_NAMED)
        .map(String::as_str)
        .collect();
    let more = match projects.len() - named.len() {
        0 => String::new(),
        count => format!(" and {count} more"),
    };
    format!(
        "Phone alerts: {} waited in the queue for more than {} hours and expired. Nothing was \
         sent to the phone.\n\
         {span}From: {}{more}.\n\
         {SEND_LOG_FILENAME} in the fleet state directory names each one with status expired; \
         {DIGEST_LOG_FILENAME} there keeps their text. This is mailed once.",
        counted(old.len(), "alert"),
        EXPIRE_AFTER.as_secs() / 3600,
        named.join(", "),
    )
}

fn counted(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// Append `records` to an open digest log that is `len` bytes long. A line a
/// crash left unterminated is closed first, so it cannot swallow the next one.
fn append_digest_log(
    log: &mut fs::File,
    len: u64,
    records: &[QueuedNotification],
) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let mut bytes = Vec::new();
    if len > 0 {
        let mut last = [0_u8; 1];
        log.seek(SeekFrom::Start(len - 1))?;
        log.read_exact(&mut last)?;
        if last != *b"\n" {
            bytes.push(b'\n');
        }
    }
    bytes.extend(serialize_outbox(records));
    // Only a Unix handle appends by itself: see `mv_core::private::open_file`.
    log.seek(SeekFrom::Start(len))?;
    log.write_all(&bytes)?;
    log.sync_all()
}

/// Settle `old` without a push: mail the hub, then keep each record in full in
/// [`DIGEST_LOG_FILENAME`] and as an `expired` line in [`SEND_LOG_FILENAME`].
/// On an error neither log has them and the caller must keep them queued.
///
/// The mail goes first, because it alone can be repeated safely: its id is made
/// from the records, so the same set is mailed once however often it is tried.
/// A log that cannot be opened is found before it. The rate lock is not held
/// while the mail waits for the hub's own lock, which would hold up senders.
fn expire_old(
    state_dir: &Path,
    old: &[QueuedNotification],
    now: OffsetDateTime,
    hub_root: &mut dyn FnMut() -> Result<PathBuf, String>,
) -> Result<(), String> {
    read_send_log(state_dir).map_err(|error| format!("{SEND_LOG_FILENAME}: {error}"))?;
    let mut digest = crate::log::private_file(&state_dir.join(DIGEST_LOG_FILENAME), true)
        .map_err(|error| format!("{DIGEST_LOG_FILENAME}: {error}"))?;

    let mut ids: Vec<String> = old.iter().map(unsent_id).collect();
    let expired_at = support::format_seconds_utc(now);
    let lines: Vec<String> = old
        .iter()
        .zip(&ids)
        .map(|(record, id)| unsent_line(record, id, "expired", &expired_at))
        .collect();

    let hub = hub_root().map_err(|error| format!("the hub's mail: {error}"))?;
    if !hub.is_dir() {
        return Err("the hub's mail: the hub's directory is missing".to_string());
    }
    // A requeue can change their order, which must not change the mail's id.
    ids.sort_unstable();
    let mail_id = crate::nudge_memory::fingerprint(&ids.join("\n"));
    activity::send_message(
        &activity::ProjectLog::open(activity::HUB_PROJECT_NAME, &hub),
        &format!("notify-expired-{}", &mail_id[..16]),
        activity::HUB_PROJECT_NAME,
        activity::HUB_PROJECT_NAME,
        &expired_mail(old),
        false,
        None,
        true,
        &redact_text,
    )
    .map_err(|error| format!("the hub's mail: {error}"))?;

    record_expired(state_dir, &mut digest, old, &lines)
        .map_err(|error| format!("the send log: {error}"))
}

/// Write `old` to the open `digest` log and `lines` to the send log, or
/// neither.
fn record_expired(
    state_dir: &Path,
    digest: &mut fs::File,
    old: &[QueuedNotification],
    lines: &[String],
) -> Result<(), NotifyError> {
    let _guard = acquire_rate_lock(state_dir)?;
    let len = digest.metadata()?.len();
    let recorded = append_digest_log(digest, len, old)
        .map_err(NotifyError::from)
        .and_then(|()| append_send_log(state_dir, lines));
    if recorded.is_err() {
        digest.set_len(len)?;
    }
    recorded
}

/// Push one replayed record if [`FLEET_HOURLY_CAP`] has room. `Queued` with
/// `unreachable` false means the cap held it back and nothing was attempted.
/// As in [`send`], the credit is saved before the push and the rate lock is
/// held across both; a failed push gives the credit back, so retrying while
/// offline does not use up the hour.
fn push_within_cap(
    state_dir: &Path,
    record: &QueuedNotification,
    push: &mut impl FnMut(&QueuedNotification) -> bool,
) -> Result<SendResult, NotifyError> {
    let _guard = acquire_rate_lock(state_dir)?;
    let state_path = state_dir.join("notify-state.json");
    let before = NotifyState::load_or_quarantine(&state_path)?;
    let mut state = before.clone();
    if !state.spend_replay_credit(record, OffsetDateTime::now_utc()) {
        return Ok(SendResult {
            outcome: Outcome::Queued,
            unreachable: false,
        });
    }
    state.save(&state_path)?;
    let delivered = push(record);
    if !delivered {
        before.save(&state_path)?;
    }
    Ok(SendResult {
        outcome: if delivered {
            Outcome::Sent
        } else {
            Outcome::Queued
        },
        unreachable: !delivered,
    })
}

/// What a transport made of one record [`flush_bounded`] gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// The server took it.
    Delivered,
    /// Not delivered. The record is queued again and the replay goes on.
    Failed,
    /// Not delivered, for a reason the next record would meet too (a rate
    /// limit, no network). The record is queued again and nothing more is
    /// tried in this replay.
    Stopped,
}

/// Whether a flush has anything to replay: a non-empty outbox, or a claim an
/// earlier flush left. Reads only, so an idle sweep tick writes nothing.
pub fn replay_pending(state_dir: &Path) -> bool {
    fs::metadata(state_dir.join(OUTBOX_FILENAME)).is_ok_and(|outbox| outbox.len() > 0)
        || !left_claims(state_dir).is_empty()
}

/// Whether the queue, or a claim an earlier flush left, holds a record older
/// than [`EXPIRE_AFTER`]. Reads only: a fleet without a topic asks this before
/// it touches a queue it cannot send. A file that cannot be read counts as
/// holding none.
pub fn expiry_pending(state_dir: &Path) -> bool {
    let now = OffsetDateTime::now_utc();
    let mut files = left_claims(state_dir);
    files.push(state_dir.join(OUTBOX_FILENAME));
    files.iter().any(|file| {
        load_outbox(file).is_ok_and(|queue| queue.iter().any(|record| is_expired(record, now)))
    })
}

const OUTBOX_FILENAME: &str = "notify-outbox.jsonl";

/// Every claim file in `state_dir`, whatever its age.
fn left_claims(state_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with(OUTBOX_FILENAME) && name.ends_with(".claimed")
        })
        .map(|entry| entry.path())
        .collect()
}

/// [`flush_bounded`] with no limit on attempts and a transport that never
/// asks it to stop. It names no hub to mail, so expired records stay queued.
pub fn flush(
    state_dir: &Path,
    push: &mut impl FnMut(&QueuedNotification) -> bool,
) -> Result<Vec<(QueuedNotification, SendResult)>, NotifyError> {
    flush_bounded(
        state_dir,
        usize::MAX,
        &mut || Err("this flush was given no hub".to_string()),
        &mut |record: &QueuedNotification| {
            if push(record) {
                Push::Delivered
            } else {
                Push::Failed
            }
        },
    )
}

/// Claim and replay pending records through the same transport. A record
/// that is not stale, not episode-unknown, and not blocked on the sweep's
/// own lock already spent its dedup/rate credit when it first queued
/// (`send`'s own doc comment above), so this does not call `decide_and_record`
/// on it again — it is delivered or re-queued on the transport's own
/// outcome alone (hub decision 2026-11-03 09:5xZ, card `20261103-b-50a389`:
/// "flush delivers queued outbox records without re-running dedup/rate
/// decide ... so a retried flush still delivers"). Two bounds keep a
/// recovered backlog from paging all at once (card `20261225-b-ec4911`):
/// records older than [`EXPIRE_AFTER`] are not pushed at all, and each
/// delivery needs room under [`FLEET_HOURLY_CAP`]; a record without room
/// stays queued, in order, for a later flush. Failed pushes requeue
/// normally; a fresh claim is removed only after the whole replay. An error
/// retains the claim for stale-claim recovery — but the claim is rewritten
/// to drop each record's own copy the moment that record is settled
/// (delivered, re-queued into the outbox, or dropped as stale/unknown), so
/// a mid-batch error after some records already left the claim does not
/// hand a later stale-claim reclaim the already-settled ones to replay a
/// second time (card `20261117-b-25c9d3`). An episode-backed record whose
/// table is missing or unreadable is requeued without a send attempt
/// (`notify.py:1108-1122`, card `20261103-b-51b151`). A sweep that already
/// holds the episode-table lock is the same posture: requeue rather than
/// read the still-readable old table (`notify.py:1103-1108`, card
/// `20261103-b-906b57`).
///
/// At most `max_attempts` pushes are tried, and none after one that returned
/// [`Push::Stopped`]. Every record not tried goes back to the outbox in order
/// and is returned as `Queued` with `unreachable` false (card
/// `20261229-b-d0ff99`). With `max_attempts` 0 `transport` is never called,
/// which is how a fleet without a topic lets old alerts expire (card
/// `20261230-b-af83a3`).
///
/// Expired records are settled first and together (`expire_old`), returned as
/// [`Outcome::Expired`]. `hub_root` is asked for the hub's project directory
/// only when there are some. If their record or the hub's mail cannot be
/// written they all go back to the outbox with a warning on stderr, and the
/// younger records are pushed all the same. The claim holds the expired ones
/// until both are written, so a crash in between can repeat the mail or a log
/// line but loses none.
pub fn flush_bounded(
    state_dir: &Path,
    max_attempts: usize,
    hub_root: &mut dyn FnMut() -> Result<PathBuf, String>,
    transport: &mut impl FnMut(&QueuedNotification) -> Push,
) -> Result<Vec<(QueuedNotification, SendResult)>, NotifyError> {
    let attempts = Cell::new(0_usize);
    let stopped = Cell::new(false);
    let push = &mut |record: &QueuedNotification| {
        attempts.set(attempts.get() + 1);
        let pushed = transport(record);
        stopped.set(pushed == Push::Stopped);
        pushed == Push::Delivered
    };
    let outbox = state_dir.join("notify-outbox.jsonl");
    // Reclaimed records are back in the outbox, so the claim below takes them.
    reclaim_stale_claims(&outbox, std::time::SystemTime::now())?;
    let mut records = Vec::new();
    let claim = claim_outbox(&outbox)?;
    if let Some(path) = &claim {
        let read = load_outbox_checked(path)?;
        preserve_damaged_outbox(&read)?;
        records.extend(read.records);
    }
    let now = OffsetDateTime::now_utc();
    // Before the collapse, which drops records without a trace.
    let (old, fresh): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|record| is_expired(record, now));
    let fresh = collapse_down_recovered_pairs(fresh);
    let mut results = Vec::new();
    if !old.is_empty() {
        // The claim still holds every record here, so an error loses none.
        let old: Vec<QueuedNotification> = old.iter().map(redact_record).collect();
        let outcome = match expire_old(state_dir, &old, now, hub_root) {
            Ok(()) => Outcome::Expired,
            Err(error) => {
                eprintln!(
                    "warning: {} older than {} hours stayed in the notify queue; could not \
                     write {error}",
                    counted(old.len(), "alert"),
                    EXPIRE_AFTER.as_secs() / 3600,
                );
                requeue_held(&outbox, &old)?;
                Outcome::Queued
            }
        };
        results.extend(old.into_iter().map(|record| {
            (
                record,
                SendResult {
                    outcome,
                    unreachable: false,
                },
            )
        }));
    }
    for (idx, record) in fresh.iter().enumerate() {
        // Rewrite the claim to the still-unsettled suffix before this
        // record's own fallible step (push/enqueue below): once this write
        // lands, every record before `idx` has already left the claim, so
        // an error partway through this record (or a later one) leaves a
        // stale-claim reclaim nothing to re-deliver except what is still
        // genuinely outstanding.
        if let Some(path) = &claim {
            save_outbox(path, &fresh[idx..])?;
        }
        if stopped.get() || attempts.get() >= max_attempts {
            let held: Vec<QueuedNotification> = fresh[idx..].iter().map(redact_record).collect();
            requeue_held(&outbox, &held)?;
            results.extend(held.into_iter().map(|record| {
                (
                    record,
                    SendResult {
                        outcome: Outcome::Queued,
                        unreachable: false,
                    },
                )
            }));
            break;
        }
        // Critic finding critic-safety.md#6: redaction lives in `send`
        // (`notify.py:832-838`, ported above as `redact_record`), which
        // this loop deliberately does not call again for its dedup/rate
        // decision (see this function's doc comment) — but redaction is
        // not a dedup/rate decision, and dropping it here left a replayed
        // outbox record (one `send` already redacted before its first
        // enqueue, or an older on-disk record predating this function)
        // pushed to ntfy verbatim. Idempotent on already-redacted text, so
        // this costs nothing on the common path.
        let record = redact_record(record);
        let (acquired, _replay_lock) = episode_replay_lock(record.episode_state.as_deref());
        if !acquired {
            // Sweep holds `notify_episodes::LOCK_FILENAME`. Keep the record
            // queued until a later flush can serialize with that close
            // (`notify.py:1103-1122`, card `20261103-b-906b57`).
            enqueue(&outbox, record.clone())?;
            results.push((
                record,
                SendResult {
                    outcome: Outcome::Queued,
                    unreachable: false,
                },
            ));
            continue;
        }
        if episode_has_closed(&record) {
            // The condition this alert was for has already cleared — drop
            // it rather than page for something no longer true (card
            // `20261103-b-a2215b`, `notify.py`'s own `"stale"` outcome,
            // `notify.py:1089-1094`). Not re-enqueued: an episode that
            // closes once does not reopen by itself, so there is nothing
            // later to replay this against.
            results.push((
                record,
                SendResult {
                    outcome: Outcome::Stale,
                    unreachable: false,
                },
            ));
            continue;
        }
        if episode_is_unknown(&record) {
            // The sweep may be rewriting this table right now. Keep the
            // record queued until a later flush can read a definite
            // open/closed answer (`notify.py:1108-1122`). Not a failed
            // push: the transport is not attempted, so `unreachable` stays
            // false and rate/dedup credit is not consumed.
            enqueue(&outbox, record.clone())?;
            results.push((
                record,
                SendResult {
                    outcome: Outcome::Queued,
                    unreachable: false,
                },
            ));
            continue;
        }
        let result = push_within_cap(state_dir, &record, push)?;
        if result.unreachable {
            enqueue(&outbox, record.clone())?;
        } else if result.outcome == Outcome::Queued {
            requeue_held(&outbox, std::slice::from_ref(&record))?;
        }
        results.push((record, result));
    }
    if let Some(path) = claim {
        fs::remove_file(path)?;
    }
    Ok(results)
}

/// `notify.py`'s `_episode_replay_lock` (`notify.py:1004-1010`): a
/// non-blocking flock on the episode table's [`crate::notify_episodes::LOCK_FILENAME`]
/// sibling, held across this record's still-open check and send so a
/// concurrent sweep cannot be mid-close while flush delivers. `acquired`
/// is `true` when there is no episode table (nothing to serialize against)
/// or when this call got the lock. The guard is `None` in the no-table
/// case; it must stay alive until the record's send or drop finishes.
fn episode_replay_lock(episode_state: Option<&str>) -> (bool, Option<mv_core::lock::LockGuard>) {
    let Some(path) = episode_state.filter(|p| !p.is_empty()) else {
        return (true, None);
    };
    let lock_path = Path::new(path).with_file_name(crate::notify_episodes::LOCK_FILENAME);
    match mv_core::lock::acquire(lock_path.as_path(), "notify-episodes", Duration::ZERO) {
        Ok(guard) => (true, Some(guard)),
        Err(_) => (false, None),
    }
}

/// `notify.py`'s `_episode_still_open`: a missing key in a readable JSON
/// object means the episode closed (drop the queued alert). A missing or
/// unreadable file is unknown — [`flush`] keeps the record queued rather
/// than delivering it (`notify.py:1108-1122`, card `20261103-b-51b151`).
/// An object-shaped entry that is not a valid `{first_seen, alerted}`
/// episode is also unknown (`notify.py:998-1000`, card `20261103-b-5922a1`).
fn episode_has_closed(record: &QueuedNotification) -> bool {
    let (Some(path), Some(key)) = (&record.episode_state, &record.episode_key) else {
        return false;
    };
    episode_still_open(Path::new(path), key) == Some(false)
}

fn episode_is_unknown(record: &QueuedNotification) -> bool {
    let (Some(path), Some(key)) = (&record.episode_state, &record.episode_key) else {
        return false;
    };
    episode_still_open(Path::new(path), key).is_none()
}

fn episode_still_open(path: &Path, key: &str) -> Option<bool> {
    let text = fs::read_to_string(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&text).ok()?;
    let object = parsed.as_object()?;
    match object.get(key) {
        None => Some(false),
        Some(entry) if valid_state_entry(entry) => Some(
            !entry
                .get("stale")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        ),
        Some(_) => None,
    }
}

/// `notify.py`'s `_valid_state_entry` (`notify.py:1263-1270`): a dict with
/// a parseable `first_seen` and a bool `alerted`.
fn valid_state_entry(value: &serde_json::Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(first_seen) = object.get("first_seen").and_then(serde_json::Value::as_str) else {
        return false;
    };
    if support::parse_flexible(first_seen).is_none() {
        return false;
    }
    object
        .get("alerted")
        .and_then(serde_json::Value::as_bool)
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use time::macros::datetime;

    fn t(minutes_from_epoch_start: i64) -> OffsetDateTime {
        datetime!(2026-11-02 00:00:00 UTC)
            + Duration::from_secs((minutes_from_epoch_start * 60) as u64)
    }

    /// `critic-engine-state.md` finding 2: `send` used to load, decide and
    /// save the rate state with no lock at all, so two concurrent senders
    /// could both read the same snapshot and each save their own update,
    /// the second silently discarding the first's (a lost update). Two
    /// threads sending distinct, always-successful notifications at once
    /// must both land in `fleet_sends`, matching Python's `_rate_lock`
    /// (`notify.py:840-918`) holding this whole span exclusive.
    #[test]
    fn concurrent_sends_do_not_lose_a_rate_state_update() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for i in 0..2 {
            let root = root.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let record = sample("fleet", &format!("alert-{i}"));
                barrier.wait();
                send(&root, &record, Priority::Normal, &mut |_| true).unwrap()
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(
            results.iter().all(|r| r.outcome == Outcome::Sent),
            "both distinct, always-successful sends must report Sent: {results:?}"
        );

        let state = NotifyState::load(&root.join("notify-state.json")).unwrap();
        assert_eq!(
            state.fleet_sends.len(),
            2,
            "a lost update under concurrent sends would record only one"
        );
    }

    #[test]
    fn failed_delivery_survives_flush_then_delivers_once() {
        // Matches Python's `notify.send`/`notify.flush`, not the prior Rust
        // invariant this test used to assert: a queued (undelivered) send
        // still commits its dedup/rate credit at decide time
        // (`notify.py:871-880`) rather than reverting it on a failed push,
        // and a retried `flush` redelivers straight through the transport
        // without re-deciding — the credit was already spent when the
        // record first queued (hub decision 2026-11-03 09:5xZ, card
        // `20261103-b-50a389`).
        let dir = tempdir().unwrap();
        let record = sample("sandbox", "disk low");
        let queued = send(dir.path(), &record, Priority::Normal, &mut |_| false).unwrap();
        assert_eq!(queued.outcome, Outcome::Queued);
        assert!(queued.unreachable);
        let state = NotifyState::load(&dir.path().join("notify-state.json")).unwrap();
        assert_eq!(
            state.fleet_sends.len(),
            1,
            "a queued send's dedup/rate credit is recorded at decide time, not reverted"
        );
        let replay = flush(dir.path(), &mut |_| false).unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Queued);
        assert!(replay[0].1.unreachable);
        let outbox = dir.path().join("notify-outbox.jsonl");
        assert_eq!(load_outbox(&outbox).unwrap(), vec![record.clone()]);
        // `notify-state.json`, `notify-outbox.jsonl`, and now the rate
        // lock's own `.lock` sibling (`critic-engine-state.md` finding 2;
        // `notify.py`'s own `_rate_lock` leaves the same file behind).
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);

        let mut pushes = 0;
        let delivered = flush(dir.path(), &mut |_| {
            pushes += 1;
            true
        })
        .unwrap();
        assert_eq!(pushes, 1);
        assert_eq!(delivered[0].1.outcome, Outcome::Sent);
        assert!(load_outbox(&outbox).unwrap().is_empty());
        let suppressed = send(dir.path(), &record, Priority::Normal, &mut |_| {
            panic!("a delivered duplicate must not reach the transport")
        })
        .unwrap();
        assert_eq!(suppressed.outcome, Outcome::Suppressed);
    }

    /// Proves card `20261117-b-25c9d3`: before this fix, the claim file a
    /// `flush` renames the outbox to kept every record of the batch on
    /// disk, not just the ones still outstanding. A record already pushed
    /// earlier in the same batch stayed in that claim's on-disk copy, so
    /// when a later record's own re-enqueue then failed — returning `Err`
    /// before the claim is removed — a subsequent stale-claim reclaim
    /// handed the already-delivered record back to `flush` to push a
    /// second time.
    #[test]
    fn a_mid_batch_enqueue_failure_does_not_redeliver_an_already_pushed_record() {
        let dir = tempdir().unwrap();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let first = sample("demo-app", "first");
        let second = sample("demo-app", "second");
        enqueue(&outbox, first.clone()).unwrap();
        enqueue(&outbox, second.clone()).unwrap();

        let outbox_for_push = outbox.clone();
        let mut call = 0;
        let first_run = flush(dir.path(), &mut |_| {
            call += 1;
            if call == 1 {
                true
            } else {
                // Force the second record's re-enqueue to fail: a
                // directory sitting where the outbox file needs to go
                // makes `load_outbox` inside `enqueue` return an `Err`
                // instead of treating a missing file as empty.
                fs::create_dir(&outbox_for_push).unwrap();
                false
            }
        });
        assert!(
            first_run.is_err(),
            "the second record's enqueue must fail and propagate: {first_run:?}"
        );

        let claimed = claim_path(&outbox, std::process::id());
        assert!(
            claimed.exists(),
            "an error mid-replay must leave the claim behind for stale-claim recovery"
        );
        assert_eq!(
            load_outbox(&claimed).unwrap(),
            vec![second.clone()],
            "the claim must already have dropped the first record, settled before the \
             second record's own fallible step ran"
        );

        // Clear the way for a second flush: drop the directory blocking
        // the outbox path, and backdate the claim past `STALE_CLAIM_AFTER`
        // so this flush's own stale-claim reclaim picks it up.
        fs::remove_dir(&outbox).unwrap();
        let far_past = std::time::SystemTime::now()
            .checked_sub(STALE_CLAIM_AFTER + Duration::from_secs(60))
            .unwrap();
        let claim_file = fs::OpenOptions::new().write(true).open(&claimed).unwrap();
        claim_file
            .set_times(fs::FileTimes::new().set_modified(far_past))
            .unwrap();
        drop(claim_file);

        let mut first_pushes = 0;
        let mut second_pushes = 0;
        let second_run = flush(dir.path(), &mut |r| {
            if r.title == first.title {
                first_pushes += 1;
            }
            if r.title == second.title {
                second_pushes += 1;
            }
            true
        })
        .unwrap();

        assert_eq!(
            first_pushes, 0,
            "a record already pushed before the mid-batch failure must not be pushed again"
        );
        assert_eq!(
            second_pushes, 1,
            "the record that never settled must still be delivered"
        );
        assert_eq!(second_run.len(), 1);
    }

    /// `rereview-engine.md` finding "`flush` bypasses rate caps for
    /// cap-queued records": before `e54bb31`, a cap hit returned
    /// `Outcome::Queued` and `flush` replayed every queued record straight
    /// through the transport without re-deciding, so a `flush` right after
    /// a cap-exceeded send delivered it anyway. `e54bb31` made a cap hit
    /// `Outcome::Suppressed` (never enqueued) instead, matching Python's
    /// `send` (`notify.py:852-863`) — this asserts that fix holds end to
    /// end: a cap-exceeded send never reaches the transport, never reaches
    /// the outbox, and a subsequent `flush` has nothing extra to deliver.
    #[test]
    fn flush_does_not_deliver_a_send_suppressed_by_the_per_project_cap() {
        let dir = tempdir().unwrap();
        let mut pushes = 0;
        for i in 0..PER_PROJECT_HOURLY_CAP {
            let record = sample("demo-app", &format!("key-{i}"));
            let result = send(dir.path(), &record, Priority::Normal, &mut |_| {
                pushes += 1;
                true
            })
            .unwrap();
            assert_eq!(result.outcome, Outcome::Sent);
        }
        assert_eq!(pushes, PER_PROJECT_HOURLY_CAP);

        let seventh = sample("demo-app", "key-7");
        let capped = send(dir.path(), &seventh, Priority::Normal, &mut |_| {
            panic!("a cap-exceeded send must not reach the transport")
        })
        .unwrap();
        assert_eq!(capped.outcome, Outcome::Suppressed);

        let outbox = dir.path().join("notify-outbox.jsonl");
        assert!(
            !outbox.exists() || load_outbox(&outbox).unwrap().is_empty(),
            "a cap-exceeded send must not reach the outbox"
        );

        let replayed = flush(dir.path(), &mut |_| {
            pushes += 1;
            true
        })
        .unwrap();
        assert!(
            replayed.is_empty(),
            "flush must not deliver a record that was never queued: {replayed:?}"
        );
        assert_eq!(
            pushes, PER_PROJECT_HOURLY_CAP,
            "flush must not bypass the cap by replaying a suppressed send"
        );
    }

    #[test]
    fn flush_drops_a_picker_alert_whose_episode_has_closed() {
        let dir = tempdir().unwrap();
        let episode_state = dir.path().join("notify-state.json");
        fs::write(&episode_state, "{}").unwrap(); // closed: deleted, not merely marked
        let mut record = sample("multiverse", "multiverse: sandbox picker waiting");
        record.episode_key = Some("picker_blocked|sandbox|question".to_string());
        record.episode_state = Some(episode_state.to_string_lossy().into_owned());
        enqueue(&dir.path().join("notify-outbox.jsonl"), record).unwrap();

        let mut pushed = false;
        let replay = flush(dir.path(), &mut |_| {
            pushed = true;
            true
        })
        .unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Stale);
        assert!(
            !pushed,
            "a closed episode's alert must never reach the transport"
        );
        assert!(load_outbox(&dir.path().join("notify-outbox.jsonl"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn flush_still_sends_a_picker_alert_whose_episode_is_still_open() {
        let dir = tempdir().unwrap();
        let episode_state = dir.path().join("notify-state.json");
        fs::write(
            &episode_state,
            r#"{"picker_blocked|sandbox|question":{"first_seen":"2026-11-02T00:00:00Z","alerted":false}}"#,
        )
        .unwrap();
        let mut record = sample("multiverse", "multiverse: sandbox picker waiting");
        record.episode_key = Some("picker_blocked|sandbox|question".to_string());
        record.episode_state = Some(episode_state.to_string_lossy().into_owned());
        enqueue(&dir.path().join("notify-outbox.jsonl"), record).unwrap();

        let mut pushed = false;
        let replay = flush(dir.path(), &mut |_| {
            pushed = true;
            true
        })
        .unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Sent);
        assert!(pushed);
    }

    #[test]
    fn flush_requeues_an_episode_backed_record_when_the_table_is_unreadable() {
        // Missing table: `episode_still_open` returns `None` (unknown).
        // Python's flush keeps the record queued (`notify.py:1108-1122`)
        // rather than delivering on a stale guess (card `20261103-b-51b151`).
        let dir = tempdir().unwrap();
        let mut record = sample("multiverse", "multiverse: sandbox picker waiting");
        record.episode_key = Some("picker_blocked|sandbox|question".to_string());
        record.episode_state = Some(
            dir.path()
                .join("no-such-file.json")
                .to_string_lossy()
                .into_owned(),
        );
        enqueue(&dir.path().join("notify-outbox.jsonl"), record.clone()).unwrap();

        let mut pushed = false;
        let replay = flush(dir.path(), &mut |_| {
            pushed = true;
            true
        })
        .unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Queued);
        assert!(
            !replay[0].1.unreachable,
            "an unknown episode must not be treated as a failed push"
        );
        assert!(
            !pushed,
            "an unknown episode's alert must never reach the transport"
        );
        assert_eq!(
            load_outbox(&dir.path().join("notify-outbox.jsonl")).unwrap(),
            vec![record]
        );
        assert!(
            !dir.path().join("notify-state.json").exists(),
            "an unknown episode must not consume rate/dedup credit"
        );
    }

    #[test]
    fn flush_requeues_an_episode_backed_record_when_the_table_is_corrupt() {
        let dir = tempdir().unwrap();
        let episode_state = dir.path().join("episodes.json");
        fs::write(&episode_state, "{").unwrap();
        let mut record = sample("multiverse", "multiverse: sandbox picker waiting");
        record.episode_key = Some("picker_blocked|sandbox|question".to_string());
        record.episode_state = Some(episode_state.to_string_lossy().into_owned());
        enqueue(&dir.path().join("notify-outbox.jsonl"), record.clone()).unwrap();

        let mut pushed = false;
        let replay = flush(dir.path(), &mut |_| {
            pushed = true;
            true
        })
        .unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Queued);
        assert!(!replay[0].1.unreachable);
        assert!(
            !pushed,
            "a corrupt episode table's alert must never reach the transport"
        );
        assert_eq!(
            load_outbox(&dir.path().join("notify-outbox.jsonl")).unwrap(),
            vec![record]
        );
        assert_eq!(fs::read_to_string(&episode_state).unwrap(), "{");
    }

    #[test]
    fn flush_requeues_an_object_shaped_entry_that_is_not_a_valid_state_entry() {
        // Python `_episode_still_open` returns None unless `_valid_state_entry`
        // (dict with parseable `first_seen` and bool `alerted`,
        // `notify.py:998-1000` / `notify.py:1263-1270`). An object-shaped
        // but otherwise invalid entry must not send (card `20261103-b-5922a1`).
        let dir = tempdir().unwrap();
        let episode_state = dir.path().join("episodes.json");
        fs::write(&episode_state, r#"{"picker_blocked|sandbox|question":{}}"#).unwrap();
        let mut record = sample("multiverse", "multiverse: sandbox picker waiting");
        record.episode_key = Some("picker_blocked|sandbox|question".to_string());
        record.episode_state = Some(episode_state.to_string_lossy().into_owned());
        enqueue(&dir.path().join("notify-outbox.jsonl"), record.clone()).unwrap();

        let mut pushed = false;
        let replay = flush(dir.path(), &mut |_| {
            pushed = true;
            true
        })
        .unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Queued);
        assert!(!replay[0].1.unreachable);
        assert!(
            !pushed,
            "an invalid episode entry must never reach the transport"
        );
        assert_eq!(
            load_outbox(&dir.path().join("notify-outbox.jsonl")).unwrap(),
            vec![record]
        );
        assert!(
            !dir.path().join("notify-state.json").exists(),
            "an invalid entry must not consume rate/dedup credit"
        );
        assert_eq!(
            fs::read_to_string(&episode_state).unwrap(),
            r#"{"picker_blocked|sandbox|question":{}}"#
        );
    }

    #[test]
    fn flush_requeues_when_sweep_holds_the_episode_table_lock() {
        // Python flush takes `_episode_replay_lock` (`notify.py:1103-1108`)
        // and requeues when that non-blocking flock is not acquired, so a
        // sweep mid-close cannot have flush deliver from the still-readable
        // old table (card `20261103-b-906b57`). `mv_core::lock::acquire` is
        // reentrant per-thread, so another thread must hold the lock.
        //
        // The episode table lives under its own project's `.multiverse/`,
        // a different directory from the fleet-wide rate-state dir `flush`
        // is given (`notify_episodes`'s own module doc) — a *different*
        // file from the rate lock despite sharing the same filename, so
        // this uses two separate directories rather than one, the way
        // production always does (critic-engine-state.md finding 2's rate
        // lock otherwise collides with this test's own episode lock purely
        // because both sat in the one temp dir).
        let dir = tempdir().unwrap();
        let fleet_dir = dir.path().join("fleet");
        let project_dir = dir.path().join("project");
        fs::create_dir_all(&fleet_dir).unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        let episode_state = project_dir.join("notify-state.json");
        fs::write(
            &episode_state,
            r#"{"picker_blocked|sandbox|question":{"first_seen":"2026-11-02T00:00:00Z","alerted":false}}"#,
        )
        .unwrap();
        let mut record = sample("multiverse", "multiverse: sandbox picker waiting");
        record.episode_key = Some("picker_blocked|sandbox|question".to_string());
        record.episode_state = Some(episode_state.to_string_lossy().into_owned());
        enqueue(&fleet_dir.join("notify-outbox.jsonl"), record.clone()).unwrap();

        let lock_path = episode_state.with_file_name(crate::notify_episodes::LOCK_FILENAME);
        let (tx, rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _held = mv_core::lock::acquire_default(&lock_path, "test").unwrap();
            tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        rx.recv().unwrap();

        let mut pushed = false;
        let replay = flush(&fleet_dir, &mut |_| {
            pushed = true;
            true
        })
        .unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Queued);
        assert!(
            !replay[0].1.unreachable,
            "a lock miss must not be treated as a failed push"
        );
        assert!(
            !pushed,
            "flush must not deliver while sweep holds the episode-table lock"
        );
        assert_eq!(
            load_outbox(&fleet_dir.join("notify-outbox.jsonl")).unwrap(),
            vec![record]
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn a_first_send_succeeds_and_is_recorded() {
        let mut state = NotifyState::default();
        let outcome = decide_and_record(&mut state, "demo-app", "disk-low", Priority::Normal, t(0));
        assert_eq!(outcome, Outcome::Sent);
        assert_eq!(state.fleet_sends.len(), 1);
        assert_eq!(state.projects["demo-app"].sends.len(), 1);
    }

    #[test]
    fn a_repeat_within_the_dedup_window_is_suppressed() {
        let mut state = NotifyState::default();
        decide_and_record(&mut state, "demo-app", "disk-low", Priority::Normal, t(0));
        let outcome =
            decide_and_record(&mut state, "demo-app", "disk-low", Priority::Normal, t(10));
        assert_eq!(outcome, Outcome::Suppressed);
        assert_eq!(state.projects["demo-app"].suppressed_count(), 1);
        assert!(state.projects["demo-app"].suppressed_since().is_some());
    }

    #[test]
    fn a_repeat_after_the_dedup_window_sends_again() {
        let mut state = NotifyState::default();
        decide_and_record(&mut state, "demo-app", "disk-low", Priority::Normal, t(0));
        let outcome =
            decide_and_record(&mut state, "demo-app", "disk-low", Priority::Normal, t(31));
        assert_eq!(outcome, Outcome::Sent);
    }

    #[test]
    fn the_per_project_cap_queues_a_seventh_send_within_an_hour() {
        let mut state = NotifyState::default();
        for i in 0..PER_PROJECT_HOURLY_CAP {
            let outcome = decide_and_record(
                &mut state,
                "demo-app",
                &format!("key-{i}"),
                Priority::Normal,
                t(i as i64),
            );
            assert_eq!(outcome, Outcome::Sent);
        }
        let seventh = decide_and_record(&mut state, "demo-app", "key-7", Priority::Normal, t(7));
        assert_eq!(seventh, Outcome::Suppressed);
        assert_eq!(state.projects["demo-app"].suppressed_count(), 1);
    }

    #[test]
    fn urgent_bypasses_the_per_project_cap_but_not_the_fleet_cap() {
        let mut state = NotifyState::default();
        for i in 0..PER_PROJECT_HOURLY_CAP {
            decide_and_record(
                &mut state,
                "demo-app",
                &format!("key-{i}"),
                Priority::Normal,
                t(i as i64),
            );
        }
        let urgent = decide_and_record(
            &mut state,
            "demo-app",
            "urgent-key",
            Priority::Urgent,
            t(10),
        );
        assert_eq!(urgent, Outcome::Sent, "urgent bypasses the per-project cap");

        // Now exhaust the fleet-wide cap, spread across enough other
        // projects that none of them individually hits its own
        // per-project cap (which would otherwise confound this check).
        let remaining = FLEET_HOURLY_CAP - PER_PROJECT_HOURLY_CAP - 1;
        for i in 0..remaining {
            let project = format!("other-{}", i / PER_PROJECT_HOURLY_CAP);
            decide_and_record(
                &mut state,
                &project,
                &format!("key-{i}"),
                Priority::Normal,
                t(20 + i as i64),
            );
        }
        assert_eq!(state.fleet_sends.len(), FLEET_HOURLY_CAP);
        let urgent_over_fleet_cap = decide_and_record(
            &mut state,
            "demo-app",
            "another-urgent",
            Priority::Urgent,
            t(40),
        );
        assert_eq!(
            urgent_over_fleet_cap,
            Outcome::Suppressed,
            "the fleet cap is never bypassed"
        );
    }

    #[test]
    fn state_round_trips_through_save_and_load_with_sorted_keys() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-state.json");
        let mut state = NotifyState::default();
        decide_and_record(&mut state, "demo-app", "disk-low", Priority::Normal, t(0));
        state.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        // `projects` sorts before `fleet_sends`... no: alphabetically
        // "fleet_sends" < "projects", confirming key order is sorted, not
        // struct-declaration order (which declares fleet_sends first too,
        // so this also checks nested maps sort, e.g. "sends" < "titles").
        let sends_pos = text.find("\"sends\"").unwrap();
        let titles_pos = text.find("\"titles\"").unwrap();
        assert!(sends_pos < titles_pos);

        let loaded = NotifyState::load(&path).unwrap();
        assert_eq!(loaded.fleet_sends, state.fleet_sends);
    }

    #[test]
    fn missing_state_file_loads_as_empty() {
        let dir = tempdir().unwrap();
        let state = NotifyState::load(&dir.path().join("notify-state.json")).unwrap();
        assert!(state.fleet_sends.is_empty());
    }

    fn sample(project: &str, title: &str) -> QueuedNotification {
        QueuedNotification {
            project: project.to_string(),
            title: title.to_string(),
            message: "body".to_string(),
            priority: "default".to_string(),
            dedup_key: None,
            queued_at: support::now_stamp(),
            kind: None,
            subject: None,
            tags: Vec::new(),
            episode_key: None,
            episode_state: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn enqueue_appends_and_caps_at_oldest_dropped_first() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        for i in 0..(OUTBOX_MAX_LINES + 5) {
            enqueue(&path, sample("demo-app", &format!("n{i}"))).unwrap();
        }
        let records = load_outbox(&path).unwrap();
        assert_eq!(records.len(), OUTBOX_MAX_LINES);
        assert_eq!(records.first().unwrap().title, "n5");
        assert_eq!(
            records.last().unwrap().title,
            format!("n{}", OUTBOX_MAX_LINES + 4)
        );
    }

    /// Card `20261230-b-af83a3`: each record dropped for the limit leaves a
    /// line, redacted and without its text. Revert that fails it: drop
    /// `record_dropped` from [`enqueue`], or cut in [`save_outbox`] again.
    #[test]
    fn a_record_dropped_for_the_limit_is_recorded_in_the_send_log() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let mut full: Vec<QueuedNotification> = (0..=OUTBOX_MAX_LINES)
            .map(|i| sample("demo-app", &format!("n{i}")))
            .collect();
        full[1].project = "ghp_exampleCredential1234567890".to_string();
        save_outbox(&outbox, &full).unwrap();
        assert_eq!(load_outbox(&outbox).unwrap(), full, "only enqueue drops");
        assert!(send_log(dir.path()).is_empty());

        enqueue(&outbox, sample("demo-app", "newest")).unwrap();

        let queued = load_outbox(&outbox).unwrap();
        assert_eq!(queued.len(), OUTBOX_MAX_LINES);
        assert_eq!(queued[0].title, "n2");
        assert_eq!(queued[OUTBOX_MAX_LINES - 1].title, "newest");
        let log = send_log(dir.path());
        assert_eq!(log.len(), 2);
        for (line, record) in log.iter().zip(&full) {
            assert_eq!(line["status"], "dropped");
            assert_eq!(line["title"], record.title);
            assert_eq!(line["queued_at"], record.queued_at);
            assert_eq!(line["id"].as_str().unwrap().len(), 16);
            assert!(support::parse_flexible(line["time"].as_str().unwrap()).is_some());
        }
        assert_eq!(log[0]["project"], "demo-app");
        let text = fs::read_to_string(dir.path().join(SEND_LOG_FILENAME)).unwrap();
        for private in ["body", "ghp_example"] {
            assert!(!text.contains(private), "{private:?} in {text}");
        }
    }

    /// Revert that fails it: drop the record although its line could not be
    /// written, or refuse the new one.
    #[test]
    fn nothing_is_dropped_while_the_send_log_cannot_be_written() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let log = dir.path().join(SEND_LOG_FILENAME);
        let full: Vec<QueuedNotification> = (0..OUTBOX_MAX_LINES)
            .map(|i| sample("demo-app", &format!("n{i}")))
            .collect();
        save_outbox(&outbox, &full).unwrap();
        // A directory in a file's place cannot be written, even by root.
        fs::create_dir(&log).unwrap();
        enqueue(&outbox, sample("demo-app", "first over")).unwrap();
        let queued = load_outbox(&outbox).unwrap();
        assert_eq!(queued.len(), OUTBOX_MAX_LINES + 1);
        assert_eq!(queued[0].title, "n0");

        fs::remove_dir(&log).unwrap();
        enqueue(&outbox, sample("demo-app", "second over")).unwrap();
        let queued = load_outbox(&outbox).unwrap();
        assert_eq!(queued.len(), OUTBOX_MAX_LINES);
        assert_eq!(queued[0].title, "n2");
        assert_eq!(send_log(dir.path()).len(), 2);
    }

    #[test]
    fn load_outbox_skips_unparsable_lines_instead_of_failing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        let good = sample("demo-app", "ok");
        let good_line = serde_json::to_string(&good).unwrap();
        fs::write(&path, format!("not json at all\n{good_line}\n")).unwrap();
        let records = load_outbox(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].title, "ok");
    }

    #[test]
    fn outbox_future_fields_survive_enqueue_and_flush_rewrite() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        // Queued now: an old record would be digested, not replayed.
        let line = concat!(
            r#"{"message":"body","priority":"default","project":"demo-app","queued_at":"QUEUED_AT","tags":[],"title":"future","schema_version":2,"future_note":"already [REDACTED]","metadata":{"attempts":3,"labels":["one",true,null],"nested":{"note":"kept unchanged"}}}"#,
            "\n",
        )
        .replace("QUEUED_AT", &support::now_stamp());
        let expected: serde_json::Value = serde_json::from_str(&line).unwrap();
        fs::write(&path, &line).unwrap();

        let records = load_outbox(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(serde_json::to_value(&records[0]).unwrap(), expected);

        enqueue(&path, sample("demo-app", "new")).unwrap();
        let records = load_outbox(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(serde_json::to_value(&records[0]).unwrap(), expected);

        let mut pushed = Vec::new();
        let replay = flush(dir.path(), &mut |record| {
            pushed.push(serde_json::to_value(record).unwrap());
            false // Keep both records queued, exercising the rewrite after redaction.
        })
        .unwrap();
        assert_eq!(pushed.len(), 2);
        assert_eq!(pushed[0], expected);
        assert!(replay
            .iter()
            .all(|(_, result)| result.outcome == Outcome::Queued && result.unreachable));
        let records = load_outbox(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(serde_json::to_value(&records[0]).unwrap(), expected);
        assert_eq!(records[1].title, "new");
    }

    #[test]
    fn outbox_current_records_round_trip_byte_identically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        let minimal = concat!(
            r#"{"message": "body", "priority": "default", "project": "demo-app", "queued_at": "2026-11-02T00:00:00Z", "tags": [], "title": "current"}"#,
            "\n",
        );
        let full = concat!(
            r#"{"dedup_key": "key", "episode_key": "episode", "episode_state": "episodes.json", "kind": "down", "message": "body", "priority": "default", "project": "demo-app", "queued_at": "2026-11-02T00:00:00Z", "subject": "demo-app", "tags": ["one", "two"], "title": "current"}"#,
            "\n",
        );
        let mut record = sample("demo-app", "current");
        record.queued_at = "2026-11-02T00:00:00Z".into();
        assert_eq!(serialize_outbox(&[record.clone()]), minimal.as_bytes());
        record.dedup_key = Some("key".into());
        record.kind = Some("down".into());
        record.subject = Some("demo-app".into());
        record.tags = vec!["one".into(), "two".into()];
        record.episode_key = Some("episode".into());
        record.episode_state = Some("episodes.json".into());
        assert_eq!(serialize_outbox(&[record]), full.as_bytes());

        let bytes = format!("{minimal}{full}").into_bytes();
        fs::write(&path, &bytes).unwrap();
        let records = load_outbox(&path).unwrap();
        assert_eq!(records.len(), 2);
        save_outbox(&path, &records).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    fn corrupt_copies(dir: &Path, stem: &str) -> Vec<PathBuf> {
        let prefix = format!("{stem}.corrupt-");
        let mut found: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&prefix)
            })
            .collect();
        found.sort();
        found
    }

    /// Card `20261221-b-52f062`: the outbox reader fails open per line but
    /// names what it skipped, and an enqueue never drops a damaged line
    /// without keeping its bytes. Revert that fails it: drop the line
    /// numbers, or rewrite the outbox without the `.corrupt-` copy.
    #[test]
    fn outbox_matrix_names_damage_and_enqueue_keeps_damaged_bytes() {
        let dir = crate::gauge::target_tempdir();
        let path = dir.path().join("notify-outbox.jsonl");
        let good = serde_json::to_string(&sample("demo-app", "ok")).unwrap();

        // Empty, and no final newline.
        fs::write(&path, "").unwrap();
        let read = load_outbox_checked(&path).unwrap();
        assert!(read.records.is_empty() && read.warning().is_none());
        fs::write(&path, &good).unwrap();
        assert_eq!(load_outbox_checked(&path).unwrap().records.len(), 1);

        // Corrupt, non-UTF-8, wrongly typed, and a future extra field.
        let mut future: serde_json::Value = serde_json::from_str(&good).unwrap();
        future["schema_version"] = serde_json::json!(2);
        let mut typed: serde_json::Value = serde_json::from_str(&good).unwrap();
        typed["title"] = serde_json::json!(7);
        let mut bytes = format!("{good}\nnot json\n{typed}\n").into_bytes();
        bytes.extend_from_slice(b"\xff\n");
        bytes.extend_from_slice(format!("{future}\n").as_bytes());
        fs::write(&path, &bytes).unwrap();
        let read = load_outbox_checked(&path).unwrap();
        assert_eq!(read.records.len(), 2, "future extra fields still parse");
        assert_eq!(read.skipped_lines, [2, 3, 4]);
        let warning = read.warning().unwrap();
        assert!(warning.contains(&path.display().to_string()), "{warning}");
        assert!(warning.contains("lines 2, 3, 4"), "{warning}");
        assert_eq!(fs::read(&path).unwrap(), bytes, "a read never rewrites");

        enqueue(&path, sample("demo-app", "new")).unwrap();
        let copies = corrupt_copies(dir.path(), "notify-outbox.jsonl");
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read(&copies[0]).unwrap(), bytes, "damaged bytes kept");
        crate::testing::assert_mode(&copies[0], 0o600);
        assert_eq!(load_outbox(&path).unwrap().len(), 3);
        // A clean outbox makes no further copy.
        enqueue(&path, sample("demo-app", "newer")).unwrap();
        assert_eq!(corrupt_copies(dir.path(), "notify-outbox.jsonl"), copies);

        // Symlink: followed, like the writers' own open. A junction, all that
        // Windows lets everybody make, cannot lead to a file.
        #[cfg(unix)]
        {
            let elsewhere = dir.path().join("elsewhere.jsonl");
            fs::write(&elsewhere, format!("{good}\n")).unwrap();
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
            assert_eq!(load_outbox_checked(&path).unwrap().records.len(), 1);
        }
        fs::remove_file(&path).unwrap();

        // Directory: an error naming the file, and enqueue refuses.
        fs::create_dir(&path).unwrap();
        let error = load_outbox_checked(&path).unwrap_err();
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        assert!(enqueue(&path, sample("demo-app", "x")).is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();

        fs::write(&path, format!("{good}\n")).unwrap();
        let Some(unreadable) = crate::testing::Unreadable::new(&path) else {
            eprintln!(
                "note: skipping notify-outbox mode-000 case; this process reads mode-000 files"
            );
            return;
        };
        let error = load_outbox_checked(&path).unwrap_err();
        #[cfg(unix)]
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        assert!(enqueue(&path, sample("demo-app", "x")).is_err());
        drop(unreadable);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{good}\n"));
    }

    /// Card `20261221-b-52f062`: a stale claim is removed only once its
    /// records and damaged bytes are safe; an unreadable one stays. Revert
    /// that fails it: remove the claim unconditionally after a failed load.
    #[test]
    fn reclaim_keeps_damaged_bytes_and_leaves_an_unreadable_claim() {
        let dir = crate::gauge::target_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let later = std::time::SystemTime::now() + STALE_CLAIM_AFTER + Duration::from_secs(60);
        let good = serde_json::to_string(&sample("demo-app", "ok")).unwrap();

        let damaged = claim_path(&outbox, 101);
        let bytes = format!("{good}\n{{torn");
        fs::write(&damaged, &bytes).unwrap();
        let unreadable = claim_path(&outbox, 102);
        fs::create_dir(&unreadable).unwrap();

        let reclaimed = reclaim_stale_claims(&outbox, later).unwrap();
        assert_eq!(reclaimed.len(), 1);
        assert!(!damaged.exists(), "a readable stale claim is consumed");
        let copies = corrupt_copies(dir.path(), "notify-outbox.jsonl.101.claimed");
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read_to_string(&copies[0]).unwrap(), bytes);
        assert!(unreadable.is_dir(), "an unreadable claim is left in place");
    }

    /// Finding A12: a stale claim's records must be on disk at every point of
    /// a flush, including when there was no outbox to claim beside them.
    /// Revert that fails it: remove the claim before saving its records.
    #[test]
    fn a_recovered_stale_claim_stays_on_disk_until_it_is_delivered() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        enqueue(&outbox, sample("demo-app", "one")).unwrap();
        let stale = claim_outbox(&outbox).unwrap().unwrap();
        let old = std::time::SystemTime::now() - STALE_CLAIM_AFTER - Duration::from_secs(60);
        crate::testing::set_modified(&stale, old);
        assert!(!outbox.exists());

        // What a crash inside the transport would leave behind.
        let mut on_disk = Vec::new();
        let delivered = flush(dir.path(), &mut |_| {
            for entry in fs::read_dir(dir.path()).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if name.starts_with("notify-outbox.jsonl") {
                    on_disk.extend(load_outbox(&path).unwrap());
                }
            }
            true
        })
        .unwrap();
        let titles: Vec<&str> = on_disk.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["one"], "the record must survive a crash mid-send");
        assert_eq!(delivered.len(), 1);
        assert!(!stale.exists());
        assert!(!outbox.exists());
        assert!(flush(dir.path(), &mut |_| true).unwrap().is_empty());
    }

    /// Finding A12: recovery puts old records ahead of newer ones, and keeps
    /// the claim when the outbox it must merge into cannot be read.
    #[test]
    fn reclaim_merges_ahead_of_the_outbox_or_leaves_the_claim() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        enqueue(&outbox, sample("demo-app", "old")).unwrap();
        let stale = claim_outbox(&outbox).unwrap().unwrap();
        let later = std::time::SystemTime::now() + STALE_CLAIM_AFTER + Duration::from_secs(60);

        fs::create_dir(&outbox).unwrap();
        reclaim_stale_claims(&outbox, later).unwrap_err();
        assert_eq!(load_outbox(&stale).unwrap()[0].title, "old");
        fs::remove_dir(&outbox).unwrap();

        enqueue(&outbox, sample("demo-app", "new")).unwrap();
        assert_eq!(reclaim_stale_claims(&outbox, later).unwrap().len(), 1);
        assert!(!stale.exists());
        let titles: Vec<String> = load_outbox(&outbox)
            .unwrap()
            .into_iter()
            .map(|record| record.title)
            .collect();
        assert_eq!(titles, ["old", "new"]);
    }

    fn aged(project: &str, title: &str, hours: i64) -> QueuedNotification {
        let queued = OffsetDateTime::now_utc() - time::Duration::hours(hours);
        QueuedNotification {
            queued_at: support::format_seconds_utc(queued),
            ..sample(project, title)
        }
    }

    fn titles(records: &[QueuedNotification]) -> Vec<&str> {
        records.iter().map(|record| record.title.as_str()).collect()
    }

    /// Flush with a transport that always delivers; returns what it pushed.
    fn flush_delivering(dir: &Path) -> Vec<QueuedNotification> {
        let mut pushed = Vec::new();
        flush(dir, &mut |record| {
            pushed.push(record.clone());
            true
        })
        .unwrap();
        pushed
    }

    /// Age every fleet credit out of the hourly window.
    fn expire_fleet_credits(dir: &Path) {
        let path = dir.join("notify-state.json");
        let mut state = NotifyState::load(&path).unwrap();
        let old = OffsetDateTime::now_utc() - time::Duration::hours(2);
        state.fleet_sends.fill(support::format_seconds_utc(old));
        state.save(&path).unwrap();
    }

    /// What a hub project's own inbox holds.
    fn hub_mail(hub: &Path) -> Vec<String> {
        activity::ProjectLog::open(activity::HUB_PROJECT_NAME, hub)
            .inbox_messages()
            .unwrap()
            .into_iter()
            .map(|message| message.body)
            .collect()
    }

    /// Flush with a hub to mail and a transport that always delivers; returns
    /// the titles it pushed and how many records expired.
    fn flush_with_hub(dir: &Path, hub: &Path) -> (Vec<String>, usize) {
        let mut pushed = Vec::new();
        let results = flush_bounded(
            dir,
            usize::MAX,
            &mut || Ok(hub.to_path_buf()),
            &mut |record: &QueuedNotification| {
                pushed.push(record.title.clone());
                Push::Delivered
            },
        )
        .unwrap();
        let expired = results
            .iter()
            .filter(|(_, result)| result.outcome == Outcome::Expired)
            .count();
        (pushed, expired)
    }

    fn send_log(dir: &Path) -> Vec<serde_json::Value> {
        read_send_log(dir)
            .unwrap()
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Card `20261225-b-ec4911`: a killed flush left a claim of 130 records
    /// queued over three weeks, 23 of them urgent, and the next flush would
    /// have pushed every one. Revert that fails it: replay the claim without
    /// the expiry or the cap.
    #[test]
    fn a_recovered_backlog_expires_the_old_and_caps_the_fresh() {
        let dir = mv_core::test_support::private_tempdir();
        let hub = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let mut records = Vec::new();
        let mut old = Vec::new();
        let mut fresh = Vec::new();
        for i in 0..130_i64 {
            // Every 13th is fresh until the last 20, which all are.
            let is_fresh = i % 13 == 0 || i >= 110;
            let mut record = if is_fresh {
                aged("demo-app", &format!("fresh-{i}"), 2)
            } else {
                aged(&format!("project-{}", i % 4), &format!("old-{i}"), 500 - i)
            };
            if !is_fresh && i <= 23 {
                record.priority = "urgent".to_string();
            }
            if is_fresh {
                fresh.push(record.clone());
            } else {
                old.push(record.clone());
            }
            records.push(record);
        }
        let claim = claim_path(&outbox, 4242);
        save_outbox(&claim, &records).unwrap();
        let stale = std::time::SystemTime::now() - STALE_CLAIM_AFTER - Duration::from_secs(60);
        crate::testing::set_modified(&claim, stale);

        let (pushed, expired) = flush_with_hub(dir.path(), hub.path());

        assert_eq!(expired, old.len());
        let (now, later) = fresh.split_at(FLEET_HOURLY_CAP);
        assert!(!later.is_empty());
        assert_eq!(pushed, titles(now));
        assert_eq!(load_outbox(&outbox).unwrap(), later);
        assert_eq!(
            load_outbox(&dir.path().join(DIGEST_LOG_FILENAME)).unwrap(),
            old,
            "the digest log holds every expired record in full"
        );
        assert_eq!(send_log(dir.path()).len(), old.len());
        assert_eq!(hub_mail(hub.path()).len(), 1);
        assert!(!claim.exists());
    }

    /// Card `20261225-b-ec4911`: records over the cap wait in order, and a
    /// flush inside the same hour cannot send them.
    #[test]
    fn records_over_the_fleet_cap_wait_in_order_for_a_later_flush() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let records: Vec<QueuedNotification> = (0..FLEET_HOURLY_CAP * 2 + 5)
            .map(|i| aged("demo-app", &format!("n{i}"), 2))
            .collect();
        save_outbox(&outbox, &records).unwrap();

        let pushed = flush_delivering(dir.path());
        assert_eq!(titles(&pushed), titles(&records[..FLEET_HOURLY_CAP]));
        let held = load_outbox(&outbox).unwrap();
        assert_eq!(titles(&held), titles(&records[FLEET_HOURLY_CAP..]));

        let replay = flush(dir.path(), &mut |_| panic!("the cap is spent")).unwrap();
        assert_eq!(replay.len(), held.len());
        assert!(replay
            .iter()
            .all(|(_, result)| result.outcome == Outcome::Queued && !result.unreachable));
        assert_eq!(load_outbox(&outbox).unwrap(), held);

        expire_fleet_credits(dir.path());
        let pushed = flush_delivering(dir.path());
        assert_eq!(titles(&pushed), titles(&held[..FLEET_HOURLY_CAP]));
        assert_eq!(
            load_outbox(&outbox).unwrap(),
            &held[FLEET_HOURLY_CAP..],
            "the rest keep their order"
        );
    }

    /// Card `20261229-b-d0ff99`: a sweep tick empties the queue a few at a
    /// time and keeps the rest in order; expired records take none of those
    /// tries. Revert that fails it: drop the `max_attempts` check.
    #[test]
    fn a_bounded_flush_tries_a_few_and_keeps_the_rest_in_order() {
        let dir = mv_core::test_support::private_tempdir();
        let hub = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let mut records: Vec<QueuedNotification> = (0..5)
            .map(|i| aged("demo-app", &format!("n{i}"), 2))
            .collect();
        records.push(aged("demo-app", "old-1", 30));
        records.push(aged("demo-app", "old-2", 40));
        save_outbox(&outbox, &records).unwrap();

        let mut pushed = Vec::new();
        let results = flush_bounded(
            dir.path(),
            3,
            &mut || Ok(hub.path().to_path_buf()),
            &mut |record: &QueuedNotification| {
                pushed.push(record.title.clone());
                Push::Delivered
            },
        )
        .unwrap();

        assert_eq!(pushed, ["n0", "n1", "n2"]);
        assert_eq!(titles(&load_outbox(&outbox).unwrap()), ["n3", "n4"]);
        let held: Vec<&str> = results
            .iter()
            .filter(|(_, result)| result.outcome == Outcome::Queued && !result.unreachable)
            .map(|(record, _)| record.title.as_str())
            .collect();
        assert_eq!(held, ["n3", "n4"]);
    }

    /// Card `20261229-b-d0ff99`: after a 429 or a network failure nothing
    /// more is tried. Revert that fails it: ignore [`Push::Stopped`].
    #[test]
    fn a_stopped_flush_tries_nothing_more_and_loses_nothing() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let records = [
            aged("demo-app", "first", 2),
            aged("demo-app", "second", 2),
            aged("demo-app", "third", 2),
        ];
        save_outbox(&outbox, &records).unwrap();

        let mut attempts = 0;
        let results = flush_bounded(
            dir.path(),
            usize::MAX,
            &mut || panic!("no record is old enough to ask for the hub"),
            &mut |_: &QueuedNotification| {
                attempts += 1;
                Push::Stopped
            },
        )
        .unwrap();

        assert_eq!(attempts, 1);
        assert_eq!(results.len(), 3);
        assert!(results[0].1.unreachable);
        assert!(results[1..].iter().all(|(_, result)| !result.unreachable));
        assert_eq!(load_outbox(&outbox).unwrap(), records);
        assert!(!claim_path(&outbox, std::process::id()).exists());
    }

    /// Card `20261229-b-d0ff99`: the send log is bounded and holds no body.
    /// Revert that fails it: keep every line, or serialize the whole record.
    #[test]
    fn the_send_log_is_bounded_and_never_holds_the_body() {
        let dir = mv_core::test_support::private_tempdir();
        let mut record = sample("demo-app", "disk low");
        record.message = "the private body".to_string();
        for i in 0..SEND_LOG_MAX_LINES + 3 {
            let id = format!("id{i}");
            let id = (i > 3).then_some(id.as_str());
            record_sent(dir.path(), &record, id, "2026-12-29T21:00:00+00:00", 200).unwrap();
        }
        let text = fs::read_to_string(dir.path().join(SEND_LOG_FILENAME)).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), SEND_LOG_MAX_LINES);
        assert_eq!(
            lines[0],
            serde_json::json!({
                "id": null,
                "project": "demo-app",
                "status": 200,
                "time": "2026-12-29T21:00:00+00:00",
                "title": "disk low",
            })
        );
        assert_eq!(
            lines.last().unwrap()["id"],
            format!("id{}", SEND_LOG_MAX_LINES + 2)
        );
        assert!(!text.contains("private body"));
    }

    #[test]
    fn replay_is_pending_for_a_queued_record_or_a_left_claim_only() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        assert!(!replay_pending(&dir.path().join("absent")));
        fs::write(&outbox, "").unwrap();
        assert!(!replay_pending(dir.path()));
        save_outbox(&outbox, &[sample("demo-app", "waiting")]).unwrap();
        assert!(replay_pending(dir.path()));
        fs::rename(&outbox, claim_path(&outbox, 4242)).unwrap();
        assert!(replay_pending(dir.path()));
    }

    /// Card `20261230-b-af83a3`: only an old alert, in the queue or in a left
    /// claim, makes a fleet without a topic touch its queue. Revert that fails
    /// it: ask [`replay_pending`] instead, or look at the outbox alone.
    #[test]
    fn expiry_is_pending_for_an_old_record_only() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        assert!(!expiry_pending(&dir.path().join("absent")));
        assert!(!expiry_pending(dir.path()));
        save_outbox(&outbox, &[aged("demo-app", "young", 23)]).unwrap();
        assert!(replay_pending(dir.path()));
        assert!(!expiry_pending(dir.path()));
        let records = [aged("demo-app", "young", 23), aged("demo-app", "old", 25)];
        save_outbox(&outbox, &records).unwrap();
        assert!(expiry_pending(dir.path()));
        fs::rename(&outbox, claim_path(&outbox, 4242)).unwrap();
        assert!(expiry_pending(dir.path()));
    }

    /// Holding a record back must not be what drops it, so a requeue is not
    /// cut to the outbox's own line cap. Revert that fails it: requeue
    /// through [`enqueue`].
    #[test]
    fn requeueing_held_records_drops_none_past_the_outbox_cap() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        enqueue(&outbox, sample("demo-app", "first")).unwrap();
        let held: Vec<QueuedNotification> = (0..OUTBOX_MAX_LINES)
            .map(|i| sample("demo-app", &format!("n{i}")))
            .collect();
        requeue_held(&outbox, &held).unwrap();
        let queued = load_outbox(&outbox).unwrap();
        assert_eq!(queued[0].title, "first");
        assert_eq!(&queued[1..], held);
    }

    /// Old alerts only: none reaches the phone, each leaves a record, and the
    /// hub gets one mail without a title or a text. Revert that fails it: push
    /// them, or a summary of them, as before.
    #[test]
    fn old_alerts_expire_with_a_record_each_and_one_mail() {
        let dir = mv_core::test_support::private_tempdir();
        let hub = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let old = [
            aged("alpha", "disk low", 30),
            aged("ghp_exampleCredential1234567890", "seat down", 90),
            aged("alpha", "disk low again", 25),
        ];
        save_outbox(&outbox, &old).unwrap();

        assert_eq!(flush_with_hub(dir.path(), hub.path()), (Vec::new(), 3));

        assert!(!outbox.exists());
        assert!(!replay_pending(dir.path()));
        let mail = hub_mail(hub.path());
        assert_eq!(mail.len(), 1);
        for told in [
            "3 alerts waited".to_string(),
            format!(
                "Oldest: {}. Newest: {}.",
                old[1].queued_at, old[2].queued_at
            ),
            "alpha".to_string(),
        ] {
            assert!(mail[0].contains(&told), "{told:?} not in {}", mail[0]);
        }
        for private in ["disk low", "seat down", "body", "ghp_example"] {
            assert!(!mail[0].contains(private), "{private:?} in {}", mail[0]);
        }

        let log = send_log(dir.path());
        assert_eq!(log.len(), 3);
        for (line, record) in log.iter().zip(&old) {
            assert_eq!(line["status"], "expired");
            assert_eq!(line["queued_at"], record.queued_at);
            assert_eq!(line["title"], record.title);
            assert_eq!(line["id"].as_str().unwrap().len(), 16);
            assert!(support::parse_flexible(line["time"].as_str().unwrap()).is_some());
        }
        assert_ne!(log[0]["id"], log[2]["id"]);
        for file in [SEND_LOG_FILENAME, DIGEST_LOG_FILENAME] {
            let text = fs::read_to_string(dir.path().join(file)).unwrap();
            assert!(!text.contains("ghp_example"), "{file} is not redacted");
        }

        // The next tick has nothing to say.
        assert_eq!(flush_with_hub(dir.path(), hub.path()), (Vec::new(), 0));
        assert_eq!(hub_mail(hub.path()), mail);
        assert_eq!(send_log(dir.path()), log);

        // A later one appends to the digest log, past a line a crash left torn.
        let digest = dir.path().join(DIGEST_LOG_FILENAME);
        let mut bytes = fs::read(&digest).unwrap();
        bytes.extend_from_slice(b"{torn");
        fs::write(&digest, &bytes).unwrap();
        enqueue(&outbox, aged("alpha", "later", 25)).unwrap();
        assert_eq!(flush_with_hub(dir.path(), hub.path()), (Vec::new(), 1));
        assert_eq!(
            titles(&load_outbox(&digest).unwrap()),
            ["disk low", "seat down", "disk low again", "later"]
        );
        assert_eq!(hub_mail(hub.path()).len(), 2);
    }

    /// Young alerts, among them those whose age cannot be known, are pushed
    /// and the hub hears nothing. Revert that fails it: count an unreadable
    /// time as old.
    #[test]
    fn a_young_future_or_unreadable_time_is_pushed_not_expired() {
        let dir = mv_core::test_support::private_tempdir();
        let outbox = dir.path().join("notify-outbox.jsonl");
        let records = [
            aged("demo-app", "young", 23),
            aged("demo-app", "future", -48),
            QueuedNotification {
                queued_at: "not a time".to_string(),
                ..sample("demo-app", "unreadable")
            },
            QueuedNotification {
                queued_at: String::new(),
                ..sample("demo-app", "empty")
            },
        ];
        save_outbox(&outbox, &records).unwrap();

        let mut pushed = Vec::new();
        flush_bounded(
            dir.path(),
            usize::MAX,
            &mut || panic!("nothing expired"),
            &mut |record: &QueuedNotification| {
                pushed.push(record.clone());
                Push::Delivered
            },
        )
        .unwrap();
        assert_eq!(pushed, records);
        assert!(!outbox.exists());
        assert!(send_log(dir.path()).is_empty());
    }

    /// A send log or a hub that cannot be written keeps the old alerts queued
    /// and out of both logs, and holds up no young one. Revert that fails it:
    /// ignore the error of `expire_old`.
    #[test]
    fn expired_alerts_stay_queued_until_the_log_and_the_mail_are_written() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Broken {
            LogBeforeTheMail,
            LogAfterTheMail,
            NoHub,
            HubMissing,
            HubUnwritable,
        }
        for broken in [
            Broken::LogBeforeTheMail,
            Broken::LogAfterTheMail,
            Broken::NoHub,
            Broken::HubMissing,
            Broken::HubUnwritable,
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let hub = mv_core::test_support::private_tempdir();
            let outbox = dir.path().join("notify-outbox.jsonl");
            let digest = dir.path().join(DIGEST_LOG_FILENAME);
            let log = dir.path().join(SEND_LOG_FILENAME);
            let hub_state = hub.path().join(".multiverse");
            let old = [aged("alpha", "one", 30), aged("beta", "two", 40)];
            save_outbox(&outbox, &old).unwrap();
            enqueue(&outbox, aged("alpha", "young", 2)).unwrap();
            // A directory in a file's place cannot be written, even by root.
            match broken {
                Broken::LogBeforeTheMail => fs::create_dir(&log).unwrap(),
                Broken::HubUnwritable => fs::write(&hub_state, "in the way").unwrap(),
                _ => {}
            }

            let mut pushed = Vec::new();
            let results = flush_bounded(
                dir.path(),
                usize::MAX,
                &mut || match broken {
                    Broken::NoHub => Err("no hub project".to_string()),
                    Broken::HubMissing => Ok(hub.path().join("absent")),
                    Broken::LogAfterTheMail => {
                        fs::create_dir(&log).unwrap();
                        Ok(hub.path().to_path_buf())
                    }
                    _ => Ok(hub.path().to_path_buf()),
                },
                &mut |record: &QueuedNotification| {
                    pushed.push(record.title.clone());
                    Push::Delivered
                },
            )
            .unwrap();

            assert_eq!(pushed, ["young"], "{broken:?}");
            assert_eq!(load_outbox(&outbox).unwrap(), old, "{broken:?}");
            assert_eq!(results.len(), 3, "{broken:?}");
            assert!(results[..2]
                .iter()
                .all(|(_, result)| result.outcome == Outcome::Queued && !result.unreachable));
            assert!(load_outbox(&digest).unwrap().is_empty(), "{broken:?}");
            assert!(!hub.path().join("absent").exists());

            // Once it can be written they expire, still with only one mail.
            match broken {
                Broken::LogBeforeTheMail | Broken::LogAfterTheMail => {
                    fs::remove_dir(&log).unwrap();
                }
                Broken::HubUnwritable => fs::remove_file(&hub_state).unwrap(),
                _ => assert!(send_log(dir.path()).is_empty(), "{broken:?}"),
            }
            assert_eq!(flush_with_hub(dir.path(), hub.path()), (Vec::new(), 2));
            assert_eq!(hub_mail(hub.path()).len(), 1, "{broken:?}");
            assert_eq!(send_log(dir.path()).len(), 2, "{broken:?}");
            assert_eq!(load_outbox(&digest).unwrap(), old, "{broken:?}");
            assert!(!outbox.exists());
        }
    }

    /// The mail must fit the inbox and the send log must hold the whole batch,
    /// or a large backlog could never expire, or would without a record.
    /// Revert that fails it: name every project, or cut the batch to
    /// [`SEND_LOG_MAX_LINES`].
    #[test]
    fn a_large_backlog_fits_one_mail_and_is_logged_whole() {
        let dir = mv_core::test_support::private_tempdir();
        let hub = mv_core::test_support::private_tempdir();
        let count = SEND_LOG_MAX_LINES + 20;
        let old: Vec<QueuedNotification> = (0..count)
            .map(|i| aged(&format!("{i:03}-{}\n", "é".repeat(200)), "old", 30))
            .collect();
        requeue_held(&dir.path().join("notify-outbox.jsonl"), &old).unwrap();

        assert_eq!(flush_with_hub(dir.path(), hub.path()), (Vec::new(), count));
        assert_eq!(send_log(dir.path()).len(), count);
        let mail = hub_mail(hub.path());
        assert_eq!(mail.len(), 1);
        assert!(mail[0].contains(&format!("and {} more", count - EXPIRED_PROJECTS_NAMED)));
    }

    /// A record whose own send is still inside the hour already has a credit
    /// there. Revert that fails it: count the replay as a second one, which
    /// holds a short outage's whole backlog until those credits expire.
    #[test]
    fn a_replay_within_the_hour_reuses_the_credit_its_send_spent() {
        let dir = mv_core::test_support::private_tempdir();
        for i in 0..FLEET_HOURLY_CAP {
            let record = sample("demo-app", &format!("n{i}"));
            let result = send(dir.path(), &record, Priority::Urgent, &mut |_| false).unwrap();
            assert!(result.unreachable);
        }
        assert_eq!(flush_delivering(dir.path()).len(), FLEET_HOURLY_CAP);
        let state = NotifyState::load(&dir.path().join("notify-state.json")).unwrap();
        assert_eq!(state.fleet_sends.len(), FLEET_HOURLY_CAP);
    }

    /// Finding A13: a corrupt rate-limit cache must not stop an alert.
    #[test]
    fn a_corrupt_notify_state_is_moved_aside_and_the_alert_still_sends() {
        for corrupt in [&b"{\"fleet_sends\": ["[..], &b"\xff\xfe"[..]] {
            let dir = mv_core::test_support::private_tempdir();
            let state_path = dir.path().join("notify-state.json");
            fs::write(&state_path, corrupt).unwrap();
            let mut pushed = 0;
            let result = send(
                dir.path(),
                &sample("demo-app", "quota low"),
                Priority::Urgent,
                &mut |_| {
                    pushed += 1;
                    true
                },
            )
            .unwrap();
            assert_eq!(result.outcome, Outcome::Sent);
            assert_eq!(pushed, 1);
            let copies = corrupt_copies(dir.path(), "notify-state.json");
            assert_eq!(copies.len(), 1);
            assert_eq!(fs::read(&copies[0]).unwrap(), corrupt);
            let state = NotifyState::load(&state_path).unwrap();
            assert_eq!(state.fleet_sends.len(), 1);
        }
    }

    #[test]
    fn missing_outbox_loads_as_empty() {
        let dir = tempdir().unwrap();
        let records = load_outbox(&dir.path().join("notify-outbox.jsonl")).unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn claim_outbox_renames_atomically_and_a_second_claim_finds_nothing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        enqueue(&path, sample("demo-app", "one")).unwrap();

        let claimed = claim_outbox(&path).unwrap().unwrap();
        assert!(claimed.to_string_lossy().contains(".claimed"));
        assert!(!path.exists());

        let second_claim = claim_outbox(&path).unwrap();
        assert!(second_claim.is_none());
    }

    #[test]
    fn old_outbox_claim_is_fresh_and_concurrent_reclaim_leaves_it() {
        use std::time::SystemTime;

        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join("notify-outbox.jsonl");
        enqueue(&path, sample("demo-app", "one")).unwrap();
        let old = SystemTime::now() - STALE_CLAIM_AFTER - Duration::from_secs(60);
        crate::testing::set_modified(&path, old);
        let before = fs::read(&path).unwrap();

        let before_claim = SystemTime::now();
        let claimed = claim_outbox(&path).unwrap().unwrap();
        let now = SystemTime::now();
        let modified = fs::metadata(&claimed).unwrap().modified().unwrap();
        assert!(modified >= before_claim - Duration::from_secs(1));
        assert!(modified <= now);
        assert_eq!(fs::read(&claimed).unwrap(), before);
        assert!(!path.exists());

        // Another flush reaches reclaim before the claimant's first save.
        let reclaim_path = path.clone();
        let within_claim = modified + STALE_CLAIM_AFTER - Duration::from_secs(60);
        let reclaimed =
            std::thread::spawn(move || reclaim_stale_claims(&reclaim_path, within_claim).unwrap())
                .join()
                .unwrap();
        assert!(reclaimed.is_empty());
        assert_eq!(fs::read(&claimed).unwrap(), before);
    }

    #[test]
    fn existing_pid_claim_survives_and_both_claim_names_are_reclaimed() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("notify-outbox.jsonl");
        enqueue(&path, sample("demo-app", "old")).unwrap();
        let old = claim_outbox(&path).unwrap().unwrap();
        assert_eq!(old, claim_path(&path, std::process::id()));
        let before = fs::read(&old).unwrap();
        enqueue(&path, sample("demo-app", "new")).unwrap();
        let new = claim_outbox(&path).unwrap().unwrap();
        assert_ne!(old, new);
        assert_eq!(fs::read(&old).unwrap(), before);
        assert_eq!(load_outbox(&new).unwrap()[0].title, "new");
        let later = std::time::SystemTime::now() + STALE_CLAIM_AFTER + Duration::from_secs(60);
        let mut titles: Vec<_> = reclaim_stale_claims(&path, later)
            .unwrap()
            .into_iter()
            .map(|record| record.title)
            .collect();
        titles.sort();
        assert_eq!(titles, ["new", "old"]);
        assert!(!old.exists());
        assert!(!new.exists());
    }

    #[test]
    fn claim_preserves_a_dangling_pid_claim_and_occupied_suffix() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("notify-outbox.jsonl");
        let old = claim_path(&path, std::process::id());
        let target = root.join("missing");
        // Windows makes a junction without asking whether its target is there.
        mv_core::test_support::link_dir(&target, &old);
        enqueue(&path, sample("demo-app", "one")).unwrap();
        let first = claim_outbox(&path).unwrap().unwrap();
        let before = fs::read(&first).unwrap();
        enqueue(&path, sample("demo-app", "two")).unwrap();
        let second = claim_outbox(&path).unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), before);
        assert!(fs::symlink_metadata(&old).unwrap().is_symlink());
        #[cfg(unix)]
        assert_eq!(fs::read_link(&old).unwrap(), target);
        assert_eq!(load_outbox(&second).unwrap()[0].title, "two");
    }

    #[test]
    fn a_fresh_claim_is_not_reclaimed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        enqueue(&path, sample("demo-app", "one")).unwrap();
        claim_outbox(&path).unwrap();

        let reclaimed = reclaim_stale_claims(&path, std::time::SystemTime::now()).unwrap();
        assert!(reclaimed.is_empty());
    }

    #[test]
    fn a_stale_claim_is_reclaimed_and_removed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        enqueue(&path, sample("demo-app", "one")).unwrap();
        let claimed = claim_outbox(&path).unwrap().unwrap();

        let far_future = std::time::SystemTime::now() + STALE_CLAIM_AFTER + Duration::from_secs(60);
        let reclaimed = reclaim_stale_claims(&path, far_future).unwrap();
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].title, "one");
        assert!(!claimed.exists(), "a reclaimed stale claim file is removed");
    }

    /// `rereview-engine.md` finding "stale claims remain outside the shared
    /// lock": `reclaim_stale_claims`'s read-then-remove ran with no lock at
    /// all, so two concurrent `flush` calls could both `load_outbox` the
    /// same aged `.claimed` file before either removed it, delivering the
    /// same records twice. Two threads racing this call through a barrier,
    /// both backdating the same stale candidate, must split the records
    /// exactly once between them, matching the same-file exclusivity
    /// [`claim_outbox`]/[`enqueue`] already get from this lock.
    #[test]
    fn concurrent_flushes_reclaim_a_stale_claim_exactly_once() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = tempdir().unwrap();
        let path = dir.path().join("notify-outbox.jsonl");
        enqueue(&path, sample("demo-app", "one")).unwrap();
        claim_outbox(&path).unwrap();

        let far_future = std::time::SystemTime::now() + STALE_CLAIM_AFTER + Duration::from_secs(60);
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                reclaim_stale_claims(&path, far_future).unwrap()
            }));
        }
        let total: usize = handles.into_iter().map(|h| h.join().unwrap().len()).sum();
        assert_eq!(
            total, 1,
            "a stale claim must be reclaimed by exactly one of two racing flushes, not both"
        );
    }

    #[test]
    fn collapse_keeps_only_the_recovered_half_of_a_matching_pair() {
        let mut down = sample("demo-app", "demo-app is down");
        down.kind = Some("down".to_string());
        down.subject = Some("demo-app".to_string());
        let mut recovered = sample("demo-app", "demo-app recovered");
        recovered.kind = Some("recovered".to_string());
        recovered.subject = Some("demo-app".to_string());
        let mut unrelated = sample("other", "unrelated");
        unrelated.kind = Some("down".to_string());
        unrelated.subject = Some("other".to_string());

        let collapsed =
            collapse_down_recovered_pairs(vec![down, recovered.clone(), unrelated.clone()]);
        assert_eq!(collapsed, vec![recovered, unrelated]);
    }

    #[test]
    fn collapse_leaves_an_unpaired_down_alone() {
        let mut down = sample("demo-app", "demo-app is down");
        down.kind = Some("down".to_string());
        down.subject = Some("demo-app".to_string());
        let collapsed = collapse_down_recovered_pairs(vec![down.clone()]);
        assert_eq!(collapsed, vec![down]);
    }

    #[test]
    fn flush_drops_a_queued_alert_whose_episode_has_closed() {
        let dir = tempdir().unwrap();
        let episodes = dir.path().join("episodes.json");
        fs::write(
            &episodes,
            r#"{"other":{"first_seen":"2026-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        let mut record = sample("demo-app", "host asleep");
        record.episode_key = Some("host-sleep".into());
        record.episode_state = Some(episodes.display().to_string());
        enqueue(&dir.path().join("notify-outbox.jsonl"), record).unwrap();
        let replay = flush(dir.path(), &mut |_| panic!("closed episode must not push")).unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Stale);
    }

    /// Scout gap #1: `notify.py:832-838` redacts `project`/`title`/
    /// `message`/`dedup_key` before any disk write or push; the Rust `send`
    /// used to write a secret straight through to `notify-outbox.jsonl`,
    /// `notify-state.json`, and the pushed record.
    #[test]
    fn a_bearer_token_in_the_message_never_reaches_disk_or_the_push() {
        let dir = tempdir().unwrap();
        let mut record = sample("demo-app", "leak-check");
        record.message = "see Bearer abcdefghijklmnop for access".to_string();
        let mut pushed_message = String::new();
        let result = send(dir.path(), &record, Priority::Normal, &mut |r| {
            pushed_message = r.message.clone();
            false // unreachable: forces the record into the outbox too
        })
        .unwrap();
        assert_eq!(result.outcome, Outcome::Queued);
        assert!(!pushed_message.contains("abcdefghijklmnop"));

        let outbox_text = fs::read_to_string(dir.path().join("notify-outbox.jsonl")).unwrap();
        assert!(!outbox_text.contains("abcdefghijklmnop"));

        let state_text = fs::read_to_string(dir.path().join("notify-state.json")).unwrap();
        assert!(!state_text.contains("abcdefghijklmnop"));
    }

    /// Critic finding critic-safety.md#6: redaction lives in `send`
    /// (`notify.py:832-838`), which only closes the forward path — `flush`
    /// replays `notify-outbox.jsonl` verbatim, so a secret already on disk
    /// (written by a pre-`a` binary, or any record this file predates)
    /// still reached ntfy unredacted. Writes a Bearer token straight to the
    /// outbox file, bypassing `send` entirely, the way an old on-disk
    /// record would already be sitting there.
    #[test]
    fn flush_redacts_a_replayed_outbox_record_before_pushing_it() {
        let dir = tempdir().unwrap();
        let mut record = sample("demo-app", "leak-check");
        record.message = "see Bearer abcdefghijklmnop for access".to_string();
        enqueue(&dir.path().join("notify-outbox.jsonl"), record).unwrap();

        let mut pushed_message = String::new();
        let replay = flush(dir.path(), &mut |r| {
            pushed_message = r.message.clone();
            true
        })
        .unwrap();

        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.outcome, Outcome::Sent);
        assert!(
            !pushed_message.contains("abcdefghijklmnop"),
            "{pushed_message}"
        );
    }

    /// Scout gap #19: `notify.py:862-865` appends `"(+N suppressed since
    /// HH:MMZ)"` to the first delivered body once a suppressed streak ends.
    #[test]
    fn a_delivered_send_reports_how_many_were_suppressed_before_it() {
        let dir = tempdir().unwrap();
        let record = sample("demo-app", "disk-low");
        // Exhaust the per-project cap with distinct keys so three more
        // sends of this exact (project, title) are suppressed by dedup,
        // not by the cap.
        send(dir.path(), &record, Priority::Normal, &mut |_| true).unwrap();
        for _ in 0..3 {
            let suppressed = send(dir.path(), &record, Priority::Normal, &mut |_| {
                panic!("a suppressed send must not reach the transport")
            })
            .unwrap();
            assert_eq!(suppressed.outcome, Outcome::Suppressed);
        }

        // A different dedup key in the same project is not itself
        // suppressed, but the project's streak still applies to it.
        let mut next_record = record.clone();
        next_record.title = "disk-low-2".to_string();
        let mut pushed_message = String::new();
        send(dir.path(), &next_record, Priority::Normal, &mut |r| {
            pushed_message = r.message.clone();
            true
        })
        .unwrap();
        assert!(
            pushed_message.contains("(+3 suppressed since") && pushed_message.ends_with("Z)"),
            "pushed message was {pushed_message:?}"
        );
    }

    #[test]
    fn send_releases_the_rate_lock_while_the_push_runs() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().to_path_buf();
        let mut acquired = false;
        let result = send(
            &root,
            &sample("demo-app", "disk-low"),
            Priority::Normal,
            &mut |_| {
                // Held locks are per thread, so only another thread contends.
                let path = rate_lock_path(&root);
                acquired = std::thread::spawn(move || {
                    mv_core::lock::acquire(&path, "test", Duration::from_secs(5)).is_ok()
                })
                .join()
                .unwrap();
                true
            },
        )
        .unwrap();
        assert_eq!(result.outcome, Outcome::Sent);
        assert!(acquired, "another sender must get the lock during a push");
    }

    #[test]
    fn a_failed_push_gives_back_the_suppression_streak_it_took() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().to_path_buf();
        let state_path = root.join("notify-state.json");
        let first = sample("demo-app", "disk-low");
        send(&root, &first, Priority::Normal, &mut |_| true).unwrap();
        for _ in 0..2 {
            send(&root, &first, Priority::Normal, &mut |_| true).unwrap();
        }
        let since = NotifyState::load(&state_path).unwrap().projects["demo-app"]
            .suppressed_since()
            .map(str::to_owned);
        assert!(since.is_some());

        let failing = sample("demo-app", "disk-low-2");
        let result = send(&root, &failing, Priority::Normal, &mut |_| {
            // Held back while the push is running.
            let held_back = send(&root, &first, Priority::Normal, &mut |_| true).unwrap();
            assert_eq!(held_back.outcome, Outcome::Suppressed);
            false
        })
        .unwrap();
        assert_eq!(result.outcome, Outcome::Queued);
        assert!(result.unreachable);

        let state = NotifyState::load(&state_path).unwrap();
        let project = &state.projects["demo-app"];
        assert_eq!(project.suppressed_count(), 3);
        assert_eq!(project.suppressed_since().map(str::to_owned), since);
        assert_eq!(
            load_outbox(&root.join("notify-outbox.jsonl")).unwrap(),
            vec![failing]
        );
    }

    #[test]
    fn a_send_during_another_push_does_not_report_the_same_streak_again() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().to_path_buf();
        let first = sample("demo-app", "disk-low");
        for _ in 0..3 {
            send(&root, &first, Priority::Normal, &mut |_| true).unwrap();
        }

        let mut outer = String::new();
        let mut inner = String::new();
        send(
            &root,
            &sample("demo-app", "disk-low-2"),
            Priority::Normal,
            &mut |pushed| {
                outer = pushed.message.clone();
                send(
                    &root,
                    &sample("demo-app", "disk-low-3"),
                    Priority::Normal,
                    &mut |pushed| {
                        inner = pushed.message.clone();
                        true
                    },
                )
                .unwrap();
                true
            },
        )
        .unwrap();
        assert!(outer.contains("(+2 suppressed since"), "{outer:?}");
        assert_eq!(inner, "body");
    }

    #[test]
    fn truncate_title_bounds_to_title_max_chars_with_a_marker() {
        let long = "x".repeat(TITLE_MAX_CHARS + 50);
        let truncated = truncate_title(&long);
        assert_eq!(truncated.chars().count(), TITLE_MAX_CHARS);
        assert!(truncated.ends_with("…[truncated]"));
        assert_eq!(truncate_title("short"), "short");
    }

    #[test]
    fn truncate_body_bounds_to_body_max_bytes_with_a_marker() {
        let long = "y".repeat(BODY_MAX_BYTES + 500);
        let truncated = truncate_body(&long);
        assert!(truncated.len() <= BODY_MAX_BYTES);
        assert!(truncated.ends_with("…[truncated]"));
        assert_eq!(truncate_body("short"), "short");
    }

    #[test]
    fn rename_in_state_text_preserves_unknown_keys_and_merges() {
        // Distinctive whitespace, non-alphabetical key order (`z` before `a`),
        // number spellings (`1.00`, `1e2`, `-0`), and JSON escapes (`\/`,
        // `\u0061`) in unknown top-level entries, unrelated project entries,
        // and unknown per-project fields.
        let future_top_span =
            r#""future_top_level":   {"z": 1.00,  "a": "\u0061\/b", "exp": 1e2, "neg_zero": -0}"#;
        let fleet_sends_span = r#""fleet_sends":   ["2026-12-06T10:00:00Z"]"#;
        let gamma_span = r#""gamma":   {"z": 2.50, "sends": [],  "titles": {}, "unknown": "untouched\/raw", "n": 3e1}"#;
        let alpha_extra_span = r#""future_field": [1.00,  2e0, "\u0061\/c"]"#;
        let beta_extra_span = r#""beta_extra":  {"z": 9.00, "a": "\u0078\/y"}"#;

        // 1. Merge case (`alpha` before `beta`, `gamma` last).
        let text = format!(
            "{{\n  {fleet_sends_span},\n  {future_top_span},\n  \"projects\": {{\n    \"alpha\": {{\"sends\": [\"2026-12-06T10:00:00Z\"], \"titles\": {{\"t\": \"2026-12-06T10:00:00Z\"}}, \"suppressed_count\": 2, \"suppressed_since\": \"2026-12-06T09:00:00Z\", {alpha_extra_span}}},\n    \"beta\": {{\"sends\": [\"2026-12-06T09:30:00Z\"], \"titles\": {{\"t\": \"2026-12-06T11:00:00Z\"}}, \"suppressed_count\": 1, \"suppressed_since\": \"2026-12-06T09:30:00Z\", {beta_extra_span}}},\n    {gamma_span}\n  }}\n}}\n"
        );
        let bytes = rename_project_in_state_text(&text, "alpha", "beta")
            .unwrap()
            .expect("alpha present, so a rewrite is produced");
        let out = String::from_utf8(bytes).unwrap();
        // Original raw spans for unknown top-level, fleet_sends, unrelated
        // project, and unknown fields on both entries survive byte-for-byte.
        assert!(
            out.contains(fleet_sends_span),
            "fleet_sends altered:\n{out}"
        );
        assert!(
            out.contains(future_top_span),
            "future_top_level altered:\n{out}"
        );
        assert!(out.contains(gamma_span), "gamma altered:\n{out}");
        assert!(out.contains(beta_extra_span), "beta_extra altered:\n{out}");
        assert!(
            out.contains(alpha_extra_span),
            "alpha future_field altered:\n{out}"
        );

        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["future_top_level"]["a"], "a/b");
        assert!(value["projects"].get("alpha").is_none());
        let beta = &value["projects"]["beta"];
        assert_eq!(
            beta["sends"],
            serde_json::json!(["2026-12-06T09:30:00Z", "2026-12-06T10:00:00Z"])
        );
        assert_eq!(beta["titles"]["t"], "2026-12-06T11:00:00Z");
        assert_eq!(beta["suppressed_count"], 3);
        assert_eq!(beta["suppressed_since"], "2026-12-06T09:00:00Z");
        assert_eq!(beta["future_field"], serde_json::json!([1.0, 2.0, "a/c"]));
        assert_eq!(value["projects"]["gamma"]["unknown"], "untouched/raw");

        // 2. Merge case with `alpha` LAST in `projects` (trailing-member comma removal).
        let text_last = format!(
            "{{\n  {future_top_span},\n  \"projects\": {{\n    {gamma_span},\n    \"beta\": {{\"sends\": [\"2026-12-06T09:30:00Z\"], {beta_extra_span}}},\n    \"alpha\": {{\"sends\": [\"2026-12-06T10:00:00Z\"], {alpha_extra_span}}}\n  }}\n}}"
        );
        let bytes_last = rename_project_in_state_text(&text_last, "alpha", "beta")
            .unwrap()
            .expect("alpha last merges into beta");
        let out_last = String::from_utf8(bytes_last).unwrap();
        assert!(out_last.contains(future_top_span), "{out_last}");
        assert!(out_last.contains(gamma_span), "{out_last}");
        assert!(out_last.contains(beta_extra_span), "{out_last}");
        assert!(out_last.contains(alpha_extra_span), "{out_last}");
        let value_last: serde_json::Value = serde_json::from_str(&out_last).unwrap();
        assert!(value_last["projects"].get("alpha").is_none());
        assert_eq!(
            value_last["projects"]["beta"]["sends"],
            serde_json::json!(["2026-12-06T09:30:00Z", "2026-12-06T10:00:00Z"])
        );

        // 3. Simple rename (target `delta` absent): ONLY the key span changes;
        // every other byte in the file (including `alpha`'s own value) is verbatim.
        let alpha_value_span =
            r#"{"z": 4.00, "sends": ["2026-12-06T10:00:00Z"],  "esc": "\u0062\/d"}"#;
        let text_simple = format!(
            "{{\n  {future_top_span},\n  \"projects\": {{\n    \"alpha\": {alpha_value_span},\n    {gamma_span}\n  }}\n}}\n"
        );
        let bytes_simple = rename_project_in_state_text(&text_simple, "alpha", "delta")
            .unwrap()
            .expect("simple rename produces bytes");
        let out_simple = String::from_utf8(bytes_simple).unwrap();
        assert_eq!(
            out_simple,
            text_simple.replacen("\"alpha\"", "\"delta\"", 1),
            "simple rename must change ONLY the key literal"
        );

        // 4. Duplicate affected keys refuse without modification.
        let dup_projects =
            r#"{"projects": {"alpha": {"sends": []}}, "projects": {"gamma": {"sends": []}}}"#;
        assert!(rename_project_in_state_text(dup_projects, "alpha", "beta").is_err());
        let dup_alpha = r#"{"projects": {"alpha": {"sends": []}, "alpha": {"sends": []}}}"#;
        assert!(rename_project_in_state_text(dup_alpha, "alpha", "beta").is_err());

        assert!(rename_project_in_state_text(&text, "missing", "beta")
            .unwrap()
            .is_none());
        assert!(rename_project_in_state_text("not json", "alpha", "beta").is_err());
    }

    #[test]
    fn rename_in_outbox_text_rewrites_only_matching_rows_and_keeps_others_byte_identical() {
        let untouched = r#"{"title":"x","project":"gamma",   "future":{"nested":1}}"#;
        let malformed = r#"{"oops": this is not json"#;
        let matching = r#"{"body": "b", "episode_key": "picker_blocked|alpha|q", "episode_state": "/repo/old/.multiverse/notify-state.json", "project": "alpha", "subject": "alpha", "unknown_key": [1, "two"]}"#;
        let text = format!("{untouched}\n\n{malformed}\n{matching}\n");
        let (bytes, count) = rename_project_in_outbox_text(
            &text,
            "alpha",
            "beta",
            Some(Path::new("/repo/old")),
            Some(Path::new("/repo/new")),
        )
        .unwrap()
        .expect("one matching row");
        assert_eq!(count, 1);
        let out = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(
            lines[0], untouched,
            "untouched row must stay byte-identical"
        );
        assert_eq!(lines[1], "", "blank line kept");
        assert_eq!(
            lines[2], malformed,
            "unparseable unrelated row kept verbatim"
        );
        let rewritten: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(rewritten["project"], "beta");
        assert_eq!(rewritten["subject"], "beta");
        assert_eq!(rewritten["episode_key"], "picker_blocked|beta|q");
        // Compared as a path: Windows joins the new root with its own separator.
        assert_eq!(
            Path::new(rewritten["episode_state"].as_str().unwrap()),
            Path::new("/repo/new/.multiverse/notify-state.json")
        );
        assert_eq!(rewritten["unknown_key"], serde_json::json!([1, "two"]));
        assert_eq!(lines[4], "");
        assert_eq!(lines.len(), 5);

        assert!(
            rename_project_in_outbox_text(untouched, "alpha", "beta", None, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rename_in_outbox_text_refuses_when_an_unparseable_row_mentions_the_project() {
        let text = "{\"project\": \"alpha\", \"title\": \"ok\"}\n{\"project\": \"alpha\", broken\n";
        let err = rename_project_in_outbox_text(text, "alpha", "beta", None, None).unwrap_err();
        assert!(err.to_string().contains("line 2"), "{err}");
    }

    /// Fails if a row that an earlier version wrote with other separators is
    /// left at the old folder, moved in another spelling, or, when it cannot be
    /// parsed, passed over in silence.
    #[cfg(windows)]
    #[test]
    fn rename_in_outbox_text_knows_each_spelling_of_the_old_folder() {
        let rename = |text: &str| {
            rename_project_in_outbox_text(
                text,
                "alpha",
                "beta",
                Some(Path::new(r"\\?\C:\repo\old")),
                Some(Path::new(r"C:\repo\new")),
            )
        };
        for state in [
            r"C:\repo\old\.multiverse\state.json",
            "C:/repo/old/.multiverse/state.json",
            r"C:\repo\old\.multiverse/state.json",
        ] {
            let row = serde_json::json!({ "episode_state": state }).to_string();
            let (bytes, count) = rename(&row).unwrap().expect(state);
            assert_eq!(count, 1);
            let moved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                moved["episode_state"],
                r"C:\repo\new\.multiverse\state.json"
            );
            assert!(rename(&format!("{row} broken")).is_err(), "{state}");
        }
    }
}
