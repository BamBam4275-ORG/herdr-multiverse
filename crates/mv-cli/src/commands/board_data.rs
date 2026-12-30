//! [`LiveSource`]: the real [`super::board::BoardDataSource`], wiring
//! `multiverse board` to configured projects (`mv-config`), their tasks
//! and backlog (`mv-state::{tasks,backlog,index}`), fleet account/seat
//! health (`mv-engine::{breaker,seatstate,limits}`), and a live Herdr
//! `agent list`/`workspace list` (run through the shared
//! `mv_engine::mv_herdr::run::run` runner, so a transient spawn failure —
//! Linux ETXTBSY on a binary still open for writing, a brief fd/process
//! shortage — is retried rather than read as an unreachable Herdr; the
//! reply is read with this file's hand-rolled JSON reader).
//!
//! A one-shot board reconciles settled tasks, closes their confirmed idle panes,
//! and expires stranded AWAITING tasks through `mv_state::tasks::reconcile_project`.
//! `--no-reconcile`, `--read-only`, and watch skip these lifecycle writes.
//! A completed pass stamps the project `.multiverse/orchestrator-pass` marker.
//! A failed Herdr listing also skips reconciliation. Prompt reads never trip
//! breakers or append limit events. Rendering remains in the pure `mv-board` crate.
//!
//! Degraded state is labelled in the header, beside the `herdr unavailable`
//! banner (card `20261218-b-79595e`): per project, `<name>: degraded: routing
//! append failed; N outcomes not recorded; next sweep retries` when this
//! frame's own reconcile append failed, else `<name>: routing retry pending
//! since <stamp> (N outcomes not recorded)` while sweep's retry marker is
//! present, and `<name>: N damaged routing lines skipped` when the log holds
//! lines every fold dropped. A healthy fleet adds no line. A damaged
//! `gauge-state.json` adds one fleet line, `degraded: gauge store <file> ...;
//! quota gauges show as unknown` (card `20261221-b-35c372`), read through
//! the non-printing `mv_state::gauge::read` once per poll and never written
//! to stderr, which `board --watch` would overdraw. A `routing.log` that is
//! not UTF-8 reads as `mail unreadable` on the MAIL card, never an empty
//! inbox (card `20261221-b-558966`).
//! Unavailable project paths or unreadable capacity histories leave worker
//! and seat counts unknown with an in-frame degraded note, never stderr.
//!
//! Remaining resolution details:
//!
//! - An UNRECORDED task whose recorded pane is confirmed gone, or whose
//!   status file says `done` while its own writing-role lane still holds
//!   uncommitted work, or is there but `git` could not read it
//!   (`dirty_lane_detail`), is sorted first in IN PROGRESS by
//!   `mv_board::card::placement`: its Nexus has to look at it. `board.py`
//!   puts it in BLOCKED, which here holds only what waits for the human.
//!   The dirty-lane check itself (`dirty_lane_detail`,
//!   `lane_porcelain`, `describe_dirty` below) is narrowed relative to
//!   `worktrees.DirtyDetail.describe()`: it reports modified/untracked
//!   counts and up to three example paths, but not the trailing "N
//!   commits ahead", which needs a merge-base lookup this file does not
//!   make.
//! - `limited_count` comes from a raw count of `event=limit` records naming
//!   the task — real, but not `supersede`-aware the way `board.py`'s fuller
//!   resolve is. `acknowledged` asks whether the newest outcome line is the
//!   acknowledged one (`mv_state::tasks::acknowledged_tasks`).
//! - OWED REPLIES, MAIL, and LAST CYCLE are filled from each project's
//!   routing log / `activity.cursor` / `activity.lastseen` /
//!   `orchestrator-pass`. MAIL is one line per project **in the board's
//!   view** even at unread 0 (`board.py`'s `_mail_card_lines`); a project
//!   with no live orchestrator pane is marked `offline (no live
//!   Nexus)` rather than stale. LAST CYCLE is scoped to cycling
//!   projects only (live orchestrator pane + interactive seat), so an
//!   empty Herdr listing renders `(none)`. `read_inbox` is never called:
//!   it writes `activity.lastseen`, which `--read-only` must not do.
//! - Every account now gets a quota window line (`LiveSource::read_quota`,
//!   card `20261102-b-c1a2e5`) through the shared read-only
//!   `accounts::read_seat_gauge` view: configured `[accounts.<name>.usage]`
//!   providers read their normalized `gauge-state.json` entry; unconfigured
//!   seats read their passive vendor source without spawning a provider,
//!   `curl`, or `grok`, and without writing `gauge-state.json`. Missing or
//!   stale readings fall back to `"window: n/a (...)"`.
//! - Claude accounts now get a real 24h token total (`claude_tokens_24h`,
//!   card `20261102-b-2c4922`'s token-usage half): every `*.jsonl` under
//!   `<config_dir>/projects/`, summed with `mv_engine::usage::
//!   sum_assistant_tokens_since` — the same per-message, not per-file,
//!   24h cutoff that function was already built for. Codex accounts now
//!   get the same treatment (`codex_tokens_24h`, card `20261102-b-06b7a0`):
//!   every `*.jsonl` under `<config_dir>/sessions/` modified in the last
//!   24h, read with the new `mv_engine::usage::codex_session_tokens`
//!   primitive — each file's own newest `total_token_usage` reading is
//!   already cumulative for that whole session, so this sums *across*
//!   files rather than across lines within one, mirroring Python's
//!   `limits.codex_tokens_last_24h`/`_codex_session_tokens`. Grok still
//!   leaves `tokens_24h: None` (renders as the existing no-data case):
//!   Python's own `usage.py` never computes a real number for it either
//!   (no evidenced log source).
//! - GRANTS and seat-targeted account grant lines come from the same
//!   [`GrantReservations`] projection `workers`/`accounts` render (its
//!   lock-scoped, non-expiring store read and public JSON fields). A store
//!   that cannot be read renders as unknown (`?`), never as zero reserved
//!   lanes, and the board still renders. Live workers never imply a grant.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::ArgMatches;
use time::OffsetDateTime;

use mv_board::accounts::{AccountSnapshot, AccountState};
use mv_board::card::{
    placement, BacklogItemSnapshot, BacklogStatus, DirtyDone, DispatchedTaskSnapshot,
    LiveAgentStatus, Placement, TaskOutcome,
};
use mv_board::render::{BoardSnapshot, FleetHealth, FleetSnapshot, ProjectSnapshot};
use mv_board::status_cards::{
    GrantEntry, GrantsSnapshot, LastCycleEntry, MailEntry, OwedReply, ReviewEntry, SeatsSnapshot,
};
use mv_config::load::{Account, Config, Project};
use mv_config::roles::Role;
use mv_core::time::now_utc;
use mv_engine::{breaker, limits, usage};
use mv_state::activity::{CloseRecord, MessageRecord};
use mv_state::backlog;
use mv_state::backlog::BacklogItem;
use mv_state::index::records as index_records;
use mv_state::index::{FileKey, IndexedRecord, LogSnapshot, Selector};
use mv_state::log::LogRecord;
use mv_state::paths::is_valid_task_id;
use mv_state::tasks::{AgentPanes, ReconcileRequest, TaskStatus};

use super::board::{BoardDataSource, BoardScope, BoardView};
use super::doctor::state_dir_from_config;
use super::fleet_facts::{
    configured_projects, cycle_stamps, cycling_and_parked, last_mail_look, mail_state_from,
    owed_asks_from, project_short, projects_in_declaration_order, worker_counts, DamagedFold,
    LiveAgent, MailState, ProjectMailFold, WorkerCounts,
};
use super::run_herdr;
use super::workers::GrantReservations;
use crate::exit::Failure;

// --- a minimal, read-only JSON reader. It predates `serde_json` becoming
// a runtime dependency of this crate (card `20261204-b-b04f14`);
// `commands::workers` reads its Herdr listing through this one too, via
// [`parse_herdr_listing`]. ---

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub(super) fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(super) fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    pub(super) fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }

    pub(super) fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Number(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => {
                let value = *n as u64;
                ((value as f64) == *n).then_some(value)
            }
            _ => None,
        }
    }

    pub(super) fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    pub(super) fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }

    pub(super) fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Json::Object(entries) => Some(entries),
            _ => None,
        }
    }
}

pub(super) struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b) if b.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, b: u8) -> Option<()> {
        if self.peek() == Some(b) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    pub(super) fn parse(text: &'a str) -> Option<Json> {
        let mut parser = Self::new(text);
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos == parser.bytes.len() {
            Some(value)
        } else {
            None
        }
    }

    fn parse_value(&mut self) -> Option<Json> {
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(Json::String),
            b't' => self.parse_literal("true", Json::Bool(true)),
            b'f' => self.parse_literal("false", Json::Bool(false)),
            b'n' => self.parse_literal("null", Json::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => None,
        }
    }

    fn parse_literal(&mut self, literal: &str, value: Json) -> Option<Json> {
        let end = self.pos + literal.len();
        if self.bytes.get(self.pos..end) == Some(literal.as_bytes()) {
            self.pos = end;
            Some(value)
        } else {
            None
        }
    }

    fn parse_number(&mut self) -> Option<Json> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(
            self.peek(),
            Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
        ) {
            self.pos += 1;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<f64>()
            .ok()
            .map(Json::Number)
    }

    fn parse_string(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let b = *self.bytes.get(self.pos)?;
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let escape = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut code = self.parse_hex_quad()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                self.expect(b'\\')?;
                                self.expect(b'u')?;
                                let low = self.parse_hex_quad()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return None;
                                }
                                code = 0x10000 + ((code - 0xD800) << 10) + low - 0xDC00;
                            }
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                _ => {
                    let rest = &self.bytes[self.pos - 1..];
                    let ch_len = utf8_len(b);
                    let slice = rest.get(..ch_len)?;
                    out.push_str(std::str::from_utf8(slice).ok()?);
                    self.pos += ch_len - 1;
                }
            }
        }
    }

    fn parse_hex_quad(&mut self) -> Option<u32> {
        let hex = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?).ok()?;
        let code = u32::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(code)
    }

    fn parse_array(&mut self) -> Option<Json> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(Json::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    return Some(Json::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self) -> Option<Json> {
        self.expect(b'{')?;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(Json::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':')?;
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b'}' => {
                    self.pos += 1;
                    return Some(Json::Object(entries));
                }
                _ => return None,
            }
        }
    }
}

fn utf8_len(first_byte: u8) -> usize {
    if first_byte & 0x80 == 0 {
        1
    } else if first_byte & 0xE0 == 0xC0 {
        2
    } else if first_byte & 0xF0 == 0xE0 {
        3
    } else {
        4
    }
}

// --- Herdr access -------------------------------------------------------

/// One account's most recent quota reading — percent left on its primary
/// window, and secondary (e.g. weekly) window if it has one, plus the
/// per-window clocks `at_or_below` needs to reuse
/// [`super::accounts::gauge_is_stale`]. See `LiveSource::read_quota`.
#[derive(Debug, Clone, PartialEq, Default)]
struct QuotaReading {
    primary: Option<f64>,
    secondary: Option<f64>,
    summary: Option<String>,
    observed_at: Option<OffsetDateTime>,
    observed_at_secondary: Option<OffsetDateTime>,
    resets_at: Option<OffsetDateTime>,
    resets_at_secondary: Option<OffsetDateTime>,
    window_minutes: Option<u32>,
    window_minutes_secondary: Option<u32>,
}

impl QuotaReading {
    /// Copy this gauge entry's observation/reset/window clocks onto a
    /// reading whose percents are already filled — the same fields
    /// [`super::accounts::gauge_is_stale`] consults.
    fn with_clocks(mut self, entry: &mv_state::gauge::GaugeEntry) -> Self {
        self.observed_at = entry
            .observed_at
            .as_deref()
            .and_then(breaker::parse_stored_timestamp);
        self.observed_at_secondary =
            limits::secondary_observed_at(entry).and_then(breaker::parse_stored_timestamp);
        self.resets_at = entry
            .resets_at
            .as_deref()
            .and_then(breaker::parse_stored_timestamp);
        self.resets_at_secondary = entry
            .resets_at_secondary
            .as_deref()
            .and_then(breaker::parse_stored_timestamp);
        self.window_minutes = entry.window_minutes;
        self.window_minutes_secondary = entry.window_minutes_secondary;
        self
    }

    /// Whether either *fresh* window is at or below `floor` — `board.py`'s
    /// `is_draining` check, which treats either window crossing the fleet
    /// quota floor as draining, not only the primary one. A window
    /// [`super::accounts::gauge_is_stale`] would discard is ignored, the
    /// same per-window gate `accounts::draining_detail` already applies: a
    /// stale primary must not hide a still-live, still-critical secondary,
    /// and vice versa.
    fn at_or_below(&self, floor: f64, now: OffsetDateTime) -> bool {
        let primary = (!super::accounts::gauge_is_stale(
            self.resets_at,
            self.observed_at,
            self.window_minutes,
            now,
        ))
        .then_some(self.primary)
        .flatten()
        .is_some_and(|p| p <= floor);
        let secondary = (!super::accounts::gauge_is_stale(
            self.resets_at_secondary,
            self.observed_at_secondary,
            self.window_minutes_secondary,
            now,
        ))
        .then_some(self.secondary)
        .flatten()
        .is_some_and(|p| p <= floor);
        primary || secondary
    }
}

/// `$HERDR_BIN_PATH` when set and non-blank, else the bare `herdr` token —
/// the same semantics every other direct-subprocess command in this crate
/// (`doctor`, `workers`) already duplicates locally.
#[cfg(not(test))]
pub(super) fn herdr_binary() -> String {
    match std::env::var("HERDR_BIN_PATH") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => "herdr".to_string(),
    }
}

/// Never resolves to a real binary under `cargo test`.
#[cfg(test)]
pub(super) fn herdr_binary() -> String {
    "mv-cli-test-herdr-stub-should-never-exist".to_string()
}

/// A fake Herdr running `body` for every call, at `herdr` in a fresh
/// directory under this workspace's own `target/fake-herdr/` (ignored by
/// git, never a shared `/tmp`). The directory goes when the guard drops.
#[cfg(all(test, unix))]
pub(super) fn fake_herdr_in_target(body: &str) -> (tempfile::TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fake-herdr");
    std::fs::create_dir_all(&parent).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("mv-cli-")
        .tempdir_in(&parent)
        .unwrap();
    let path = dir.path().join("herdr");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, path)
}

/// One `herdr agent list` call. `Err` means "could not get a trustworthy
/// reply" (spawn failure, nonzero exit, or a reply
/// [`parse_herdr_listing`] rejects: non-JSON, no `result.agents` array, or
/// a record without a string `pane_id`) — every caller renders that as
/// "unreachable", never as an empty fleet. Carries why, not just that: `cmd_board`'s own "herdr
/// unavailable — showing recorded state unchanged (...)" banner
/// (`cli.py:8375`) names the actual `DispatchError`, and a caller here
/// needs that same text to print the matching banner rather than silently
/// rendering a fleet with every agent missing.
pub(super) fn fetch_live_agents(binary: &str) -> Result<Vec<LiveAgent>, String> {
    // A spawn failure's text is `mv_herdr::error::HerdrError::MissingBinary`'s
    // own ("herdr binary ... could not be run: ...") — the wording this
    // function duplicated before it ran through the shared runner.
    let result =
        run_herdr(mv_engine::mv_herdr::argv::agent_list(), binary).map_err(|e| e.to_string())?;
    if result.returncode != 0 {
        return Err(format!(
            "herdr agent list exited {}",
            exit_code_text(result.returncode)
        ));
    }
    parse_live_agents(result.stdout.trim())
}

/// The runner reports a signal-killed child as `-1`; this file has always
/// rendered that as `?`.
fn exit_code_text(returncode: i32) -> String {
    if returncode < 0 {
        "?".to_string()
    } else {
        returncode.to_string()
    }
}

fn parse_live_agents(stdout: &str) -> Result<Vec<LiveAgent>, String> {
    Ok(
        parse_herdr_listing(stdout, HerdrListing::Agents, NeedsCwd::Never)?
            .into_iter()
            .map(|record| LiveAgent {
                pane_id: record.pane_id,
                name: record.name.unwrap_or_default(),
                status: record.agent_status.unwrap_or_default(),
            })
            .collect(),
    )
}

pub(super) use mv_engine::mv_herdr::listing::{
    parse_herdr_listing, HerdrListing, HerdrRecord, NeedsCwd,
};

fn agent_statuses(agents: &[LiveAgent]) -> Vec<mv_state::tasks::LiveAgentStatus> {
    agents
        .iter()
        .filter(|agent| !agent.pane_id.is_empty())
        .map(|agent| mv_state::tasks::LiveAgentStatus {
            pane_id: agent.pane_id.clone(),
            name: (!agent.name.is_empty()).then(|| agent.name.clone()),
            status: agent.status.parse().ok(),
        })
        .collect()
}

/// Reuse the board's first fleet probe; pane teardown still requires a fresh one.
struct BoardAgents<'a> {
    binary: &'a str,
    first: Option<Vec<mv_state::tasks::LiveAgentStatus>>,
}

impl AgentPanes for BoardAgents<'_> {
    fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
        self.list_checked()
            .unwrap_or_default()
            .into_iter()
            .map(|agent| mv_state::tasks::LiveAgent {
                pane_id: agent.pane_id,
            })
            .collect()
    }

    fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
        if let Some(first) = self.first.take() {
            return Some(first);
        }
        fetch_live_agents(self.binary)
            .ok()
            .map(|agents| agent_statuses(&agents))
    }

    fn read_styled(&mut self, pane: &str) -> Option<String> {
        run_herdr(
            mv_engine::mv_herdr::argv::pane_read_styled(pane),
            self.binary,
        )
        .ok()
        .filter(|result| result.ok())
        .map(|result| result.stdout)
    }

    fn close(&mut self, pane: &str) -> bool {
        run_herdr(mv_engine::mv_herdr::argv::pane_close(pane), self.binary)
            .is_ok_and(|result| result.ok())
    }
}

/// Adapter for the engine's report-only stuck probe. Only pane reads are allowed.
struct BoardReads<'a>(&'a str);

impl mv_engine::runner::Herdr for BoardReads<'_> {
    fn call(
        &mut self,
        command: &mv_engine::mv_herdr::argv::HerdrCommand,
        timeout: std::time::Duration,
    ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError> {
        if command.argv.get(1).map(String::as_str) != Some("pane")
            || command.argv.get(2).map(String::as_str) != Some("read")
        {
            return Err(mv_engine::runner::RunnerError::Refused(
                "board probe only permits pane reads".into(),
            ));
        }
        let mut command = command.clone();
        command.argv[0] = self.0.to_owned();
        Ok(mv_engine::mv_herdr::run::run(&command, Some(timeout))?)
    }
}

fn workspace_labels(value: &Json) -> Option<Vec<String>> {
    let result = value.get("result")?.as_object()?;
    let workspaces = result
        .iter()
        .find(|(k, _)| k == "workspaces")
        .map(|(_, v)| v)
        .and_then(Json::as_array)
        .unwrap_or(&[]);
    Some(
        workspaces
            .iter()
            .filter_map(|workspace| workspace.get("label")?.as_str().map(str::to_string))
            .collect(),
    )
}

// --- scope resolution ----------------------------------------------------

/// What [`LiveSource::resolve_scope_with`] handed back: a scoped project list
/// with its scope-header line, or a fully-formed message (the degraded
/// `--active` outcomes `board.py` can reach without an error) in place of
/// a rendered board.
enum Resolved {
    Projects(Vec<Project>, Option<String>),
    Message(Vec<String>),
}

/// `project: {name} only` for one project, `projects: a, b, c` for more —
/// `cmd_board`'s own scope-header fallback once neither the `fleet` nor
/// `active` scope kind applies.
fn scope_header(projects: &[Project]) -> String {
    if projects.len() == 1 {
        format!(
            "project: {} only (one-project view; --all for the fleet)",
            mv_board::layout::sanitize_field(&projects[0].name)
        )
    } else {
        format!(
            "projects: {}",
            projects
                .iter()
                .map(|p| mv_board::layout::sanitize_field(&p.name))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// Select the closest configured ancestor of cwd, including nested projects.
fn cwd_project(config: &Config) -> Option<Project> {
    cwd_project_at(config, &std::env::current_dir().ok()?)
}

fn cwd_project_at(config: &Config, cwd: &Path) -> Option<Project> {
    let canonical_cwd = crate::commands::canonical(cwd).ok()?;
    projects_in_declaration_order(config)
        .into_iter()
        .filter_map(|project| {
            let path = crate::commands::canonical(project.path.value()?).ok()?;
            canonical_cwd.starts_with(&path).then_some((path, project))
        })
        .max_by_key(|(path, _)| path.components().count())
        .map(|(_, project)| project)
}

// --- the real data source -------------------------------------------------

type Tokens24hKey = (String, PathBuf);

struct CachedTokens24h {
    computed_at: OffsetDateTime,
    value: Option<String>,
}

#[cfg(test)]
thread_local! {
    static GAUGE_LOADS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static TOKEN_24H_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static CLAUDE_TRANSCRIPT_PARSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_gauge_load_count() {
    GAUGE_LOADS.with(|count| count.set(0));
}

#[cfg(test)]
fn gauge_load_count() -> u32 {
    GAUGE_LOADS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_token_24h_read_count() {
    TOKEN_24H_READS.with(|count| count.set(0));
}

#[cfg(test)]
fn token_24h_read_count() -> u32 {
    TOKEN_24H_READS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_claude_transcript_parse_count() {
    CLAUDE_TRANSCRIPT_PARSES.with(|count| count.set(0));
}

#[cfg(test)]
fn claude_transcript_parse_count() -> u32 {
    CLAUDE_TRANSCRIPT_PARSES.with(std::cell::Cell::get)
}

/// One poll's gauge-store read. [`mv_state::gauge::read`], not `load`: a
/// damaged store comes back as a warning the frame renders in its header
/// ([`gauge_degraded_line`]) instead of a line on stderr.
fn load_gauges(state_dir: &Path) -> mv_state::gauge::GaugeRead {
    #[cfg(test)]
    GAUGE_LOADS.with(|count| count.set(count.get() + 1));
    mv_state::gauge::read(state_dir)
}

/// A damaged gauge store's one display line, shared by the board header
/// and plain `status`: [`mv_state::gauge::read`]'s warning (it names the
/// file and why it was ignored) as a `degraded:` line. Callers sanitize.
pub(super) fn gauge_degraded_line(warning: &str) -> String {
    format!(
        "degraded: {}",
        warning.strip_prefix("warning: ").unwrap_or(warning)
    )
}

fn counts_degraded_line(error: &mv_state::log::HistoryUnreadable) -> String {
    format!("degraded: {error}; worker and seat counts unknown")
}

/// Admission stores are reported in-frame by board and status. No read here
/// logs to stderr or resets damaged bytes.
pub(super) fn admission_degraded_lines(state_dir: &Path) -> Vec<String> {
    [
        mv_state::breaker_store::load(state_dir).err(),
        mv_state::seatstate_store::load(state_dir).err(),
    ]
    .into_iter()
    .flatten()
    .map(|error| admission_degraded_line(&error))
    .collect()
}

pub(super) fn admission_degraded_line(error: &mv_state::breaker_store::StoreError) -> String {
    mv_board::layout::sanitize_field(&format!("degraded: {error}"))
}

/// [`breaker::pool_status`] against a gauge map this poll already read.
/// `pool_status` re-reads the store through `mv_state::gauge::load`, which
/// prints a damaged store's warning on stderr; the board and `status`
/// report that store in their own output instead (card
/// `20261221-b-35c372`). Same entry, gauge, and clock as `pool_status`.
pub(super) fn pool_status_with_gauges(
    state_dir: &Path,
    pool: &str,
    gauges: &mv_state::gauge::GaugeMap,
) -> Result<breaker::BreakerStatus, mv_state::breaker_store::StoreError> {
    let now = OffsetDateTime::now_utc();
    let entries = mv_state::breaker_store::load(state_dir)?;
    let gauge = gauges.get(pool).and_then(breaker::gauge_reading_from_entry);
    Ok(breaker::read_status(entries.get(pool), gauge.as_ref(), now))
}

/// Log-derived folds for one project. Bytes of `routing.log` are dropped
/// after folding; status files, pane reads, git probes, and `now`-derived
/// values are not stored here.
struct ProjectEntry {
    key: Option<FileKey>,
    folded_at: Instant,
    loaded_poll: u64,
    task_records: Vec<LogRecord>,
    task_indexed: Vec<IndexedRecord>,
    backlog: Vec<BacklogItem>,
    inbox: Result<Vec<MessageRecord>, DamagedFold>,
    closes: Result<Vec<CloseRecord>, DamagedFold>,
    /// The log's highest mail `seq`; `None` when `routing.log` is not
    /// UTF-8 and no `seq` could be read, so MAIL shows `mail unreadable`
    /// rather than an empty inbox (card `20261221-b-558966`).
    high_water: Option<u64>,
    /// Routing lines every fold above skipped because they failed to
    /// parse — shown in the board header so an incomplete history is
    /// labelled as such (card `20261218-b-79595e`). Newer-schema records
    /// are counted in `future_lines` instead.
    damaged_lines: usize,
    /// Versioned records from a newer schema (`v=2`+) the folds skipped.
    future_lines: usize,
    /// Why `routing.log` exists but could not be read (a directory, a
    /// symlink, mode 000, ...). The folds above are then empty, which the
    /// header must label rather than show as a project with no history.
    history_unreadable: Option<String>,
}

/// Per-`LiveSource` cache of [`ProjectEntry`] values. One instance serves
/// every watch frame; a one-shot board only sees the within-frame reuse.
struct FrameCache {
    poll: u64,
    clock: std::cell::Cell<Option<Instant>>,
    entries: HashMap<PathBuf, ProjectEntry>,
}

#[cfg(test)]
thread_local! {
    static LOG_LOADS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, unix))]
fn reset_log_load_count() {
    LOG_LOADS.with(|count| count.set(0));
}

#[cfg(all(test, unix))]
fn log_load_count() -> u32 {
    LOG_LOADS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn note_log_load() {
    LOG_LOADS.with(|count| count.set(count.get() + 1));
}

/// The key of the file at `path` now, or `None` when it cannot be asked.
#[cfg(unix)]
fn file_key(path: &Path) -> Option<FileKey> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(FileKey {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
        ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
    })
}

#[cfg(windows)]
fn file_key(path: &Path) -> Option<FileKey> {
    // Only an open file tells its identity and its change time there.
    let file = std::fs::File::open(path).ok()?;
    let stamp = mv_core::secure_open::file_stamp(&file).ok()?;
    Some(FileKey::from(stamp))
}

impl FrameCache {
    fn new() -> Self {
        Self {
            poll: 0,
            clock: std::cell::Cell::new(None),
            entries: HashMap::new(),
        }
    }

    fn now(&self) -> Instant {
        self.clock.get().unwrap_or_else(Instant::now)
    }

    fn begin_poll(&mut self) {
        self.poll = self.poll.wrapping_add(1);
    }

    fn is_fresh(&self, root: &Path, tick: Option<Duration>) -> bool {
        let Some(entry) = self.entries.get(root) else {
            return false;
        };
        if entry.loaded_poll == self.poll {
            return true;
        }
        if let Some(tick) = tick {
            if self.now().saturating_duration_since(entry.folded_at) >= tick {
                return false;
            }
        }
        let Some(key) = entry.key else {
            return false;
        };
        let Ok(path) = mv_state::log::routing_log_path_for_root(root) else {
            return false;
        };
        file_key(&path) == Some(key)
    }

    fn ensure(&mut self, project: &Project, root: &Path, tick: Option<Duration>) {
        if self.is_fresh(root, tick) {
            return;
        }
        let entry = load_project_entry(project, root, self.now(), self.poll);
        self.entries.insert(root.to_path_buf(), entry);
    }

    fn get(&self, root: &Path) -> Option<&ProjectEntry> {
        self.entries.get(root)
    }
}

fn load_project_entry(project: &Project, root: &Path, now: Instant, poll: u64) -> ProjectEntry {
    #[cfg(test)]
    note_log_load();
    // An unreadable log folds as empty, but is labelled in the header and
    // skips reconcile instead of reading as a project with no history.
    let (snapshot, history_unreadable) = match mv_state::log::read_history_for_root(root) {
        Ok((_, snapshot)) => (snapshot, None),
        Err(error) => (
            LogSnapshot {
                key: None,
                bytes: Vec::new(),
            },
            Some(error.to_string()),
        ),
    };
    let task_indexed = snapshot.records(Selector::Tasks);
    let task_records: Vec<LogRecord> = task_indexed.iter().filter_map(|r| r.parse().ok()).collect();
    let all_indexed = snapshot.records(Selector::All);
    // Every damaged line is skipped by the folds here, task history
    // included; count them rather than dropping them silently.
    let future_lines = mv_state::tasks::count_future_version_records(&all_indexed);
    let damaged_lines = mv_state::tasks::count_damaged_records(&all_indexed) - future_lines;
    let all_records: Vec<LogRecord> = all_indexed.iter().filter_map(|r| r.parse().ok()).collect();
    let backlog = backlog::read_items_from(&all_records, false);
    let log = mv_state::activity::ProjectLog::open_with_aliases(
        project.name.clone(),
        &project.previous_names,
        root,
    );
    let (inbox, closes, high_water) = match std::str::from_utf8(&snapshot.bytes) {
        Ok(text) => (
            log.inbox_and_closes_from_text(text)
                .map(|(messages, _)| messages)
                .map_err(|_| DamagedFold),
            mv_state::activity::ProjectLog::own_updates_and_closes_from_text(text)
                .map(|(_, closes)| closes)
                .map_err(|_| DamagedFold),
            Some(mv_state::activity::ProjectLog::high_water_seq_from_text(
                text,
            )),
        ),
        Err(_) => (Err(DamagedFold), Err(DamagedFold), None),
    };
    ProjectEntry {
        key: snapshot.key,
        folded_at: now,
        loaded_poll: poll,
        task_records,
        task_indexed,
        backlog,
        inbox,
        closes,
        high_water,
        damaged_lines,
        future_lines,
        history_unreadable,
    }
}

/// The real [`super::board::BoardDataSource`] — see the module doc above
/// for what it wires together and narrows relative to the Python oracle.
pub(crate) struct LiveSource {
    config: Config,
    state_dir: PathBuf,
    active: bool,
    reconcile: bool,
    read_only: bool,
    watch_tick: Option<std::time::Duration>,
    agent_fingerprint: std::cell::Cell<u64>,
    tokens_24h_cache: std::cell::RefCell<HashMap<Tokens24hKey, CachedTokens24h>>,
    frame_cache: std::cell::RefCell<FrameCache>,
}

impl LiveSource {
    /// Resolve config from `args` (or the env/default path) and build a
    /// `LiveSource` ready to answer `board`'s queries for it.
    pub(crate) fn load(args: &ArgMatches) -> Result<Self, Failure> {
        let path = mv_config::load::resolve_config_path_from_env(
            args.get_one::<String>("config").map(Path::new),
        )
        .map_err(|error| Failure::Config(format!("could not resolve the config path: {error}")))?;
        super::doctor::check_state_dir(&path)?;
        let config = mv_config::load::load_config(&path)
            .map_err(|error| Failure::Config(error.to_string()))?;
        let state_dir = state_dir_from_config(&path);
        let read_only = args.get_flag("read-only")
            || std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1");
        let watch_tick = match args.get_one::<crate::args::WatchArg>("watch") {
            Some(crate::args::WatchArg::Seconds(seconds)) => Some(
                std::time::Duration::try_from_secs_f64(*seconds)
                    .unwrap_or(std::time::Duration::MAX),
            ),
            Some(crate::args::WatchArg::FromConfig) => Some(std::time::Duration::from_secs(
                u64::from(config.board.refresh_seconds.max(1)),
            )),
            None => None,
        };
        Ok(Self {
            config,
            state_dir,
            active: args.get_flag("active"),
            reconcile: !args.get_flag("no-reconcile") && !read_only && watch_tick.is_none(),
            read_only,
            watch_tick,
            agent_fingerprint: std::cell::Cell::new(0),
            tokens_24h_cache: std::cell::RefCell::new(HashMap::new()),
            frame_cache: std::cell::RefCell::new(FrameCache::new()),
        })
    }

    /// `[board].refresh_seconds`, the interval a bare `board --watch` uses.
    pub(crate) fn refresh_seconds(&self) -> u32 {
        self.config.board.refresh_seconds.max(1)
    }

    #[cfg(test)]
    fn resolve_scope(&self, scope: &BoardScope) -> Result<Resolved, Failure> {
        self.resolve_scope_with(scope, &herdr_binary())
    }

    #[cfg(all(test, unix))]
    fn set_frame_clock(&self, now: Instant) {
        self.frame_cache.borrow().clock.set(Some(now));
    }

    #[cfg(all(test, unix))]
    fn advance_frame_clock(&self, tick: Duration) {
        let cache = self.frame_cache.borrow();
        let now = cache.now();
        cache.clock.set(Some(now + tick));
    }

    fn resolve_scope_with(&self, scope: &BoardScope, binary: &str) -> Result<Resolved, Failure> {
        let resolved = self.resolve_base_scope(scope)?;
        if !self.active && *scope != BoardScope::Active {
            return Ok(resolved);
        }
        let Resolved::Projects(mut projects, header) = resolved else {
            return Ok(resolved);
        };
        let output = match run_herdr(mv_engine::mv_herdr::argv::workspace_list(), binary) {
            Ok(output) => output,
            Err(error) => {
                // A spawn failure keeps naming the bare OS error, as it did
                // before this ran through the shared runner.
                let reason = std::error::Error::source(&error)
                    .map_or_else(|| error.to_string(), ToString::to_string);
                return Ok(Resolved::Message(vec![format!(
                    "herdr unavailable — showing recorded state unchanged ({reason})"
                )]));
            }
        };
        if output.returncode != 0 {
            return Err(Failure::Operation(format!(
                "could not reach Herdr to check active workspaces: exit {}",
                exit_code_text(output.returncode)
            )));
        }
        let labels = JsonParser::parse(output.stdout.trim())
            .as_ref()
            .and_then(workspace_labels)
            .unwrap_or_default();
        projects.retain(|project| labels.contains(&project.name));
        if projects.is_empty() {
            return Ok(Resolved::Message(vec!["no active projects".into()]));
        }
        let word = if projects.len() == 1 {
            "project"
        } else {
            "projects"
        };
        let header = if *scope == BoardScope::Active {
            let total = self.config.projects.len();
            let total_word = if total == 1 { "project" } else { "projects" };
            format!("fleet: active {} of {total} {total_word}", projects.len())
        } else if header
            .as_deref()
            .is_some_and(|h| h.starts_with("fleet: all "))
        {
            format!("fleet: all {} {word}", projects.len())
        } else {
            scope_header(&projects)
        };
        Ok(Resolved::Projects(projects, Some(header)))
    }

    fn resolve_base_scope(&self, scope: &BoardScope) -> Result<Resolved, Failure> {
        match scope {
            BoardScope::Named(names) => {
                let mut seen = HashSet::new();
                let mut unknown = Vec::new();
                let mut projects = Vec::new();
                for name in names {
                    if !seen.insert(name.clone()) {
                        continue;
                    }
                    match self.config.projects.get(name) {
                        Some(project) => projects.push(project.clone()),
                        None => unknown.push(name.clone()),
                    }
                }
                if !unknown.is_empty() {
                    if let Some(err) = super::renamed_projects_error(&self.config, &unknown) {
                        return Err(err);
                    }
                    let mut known: Vec<&str> =
                        self.config.projects.keys().map(String::as_str).collect();
                    known.sort_unstable();
                    let known = if known.is_empty() {
                        "(none)".to_string()
                    } else {
                        known.join(", ")
                    };
                    return Err(Failure::Config(format!(
                        "no such project: {}; configured: {known} (see `multiverse projects`)",
                        mv_board::layout::sanitize_field(&unknown.join(", ")),
                        known = mv_board::layout::sanitize_field(&known)
                    )));
                }
                let header = scope_header(&projects);
                Ok(Resolved::Projects(projects, Some(header)))
            }
            BoardScope::All => {
                let projects = projects_in_declaration_order(&self.config);
                let word = if projects.len() == 1 {
                    "project"
                } else {
                    "projects"
                };
                let header = format!("fleet: all {} {word}", projects.len());
                Ok(Resolved::Projects(projects, Some(header)))
            }
            BoardScope::Here => match cwd_project(&self.config) {
                Some(project) => {
                    let header = scope_header(std::slice::from_ref(&project));
                    Ok(Resolved::Projects(vec![project], Some(header)))
                }
                None => Err(Failure::Config(
                    "--here requires the current directory to be inside a configured project"
                        .to_owned(),
                )),
            },
            BoardScope::Active => Ok(Resolved::Projects(
                projects_in_declaration_order(&self.config),
                None,
            )),
            BoardScope::Default => match cwd_project(&self.config) {
                Some(project) if project.name != mv_state::activity::HUB_PROJECT_NAME => {
                    let header = scope_header(std::slice::from_ref(&project));
                    Ok(Resolved::Projects(vec![project], Some(header)))
                }
                _ => {
                    let projects = projects_in_declaration_order(&self.config);
                    let word = if projects.len() == 1 {
                        "project"
                    } else {
                        "projects"
                    };
                    let header = format!("fleet: all {} {word}", projects.len());
                    Ok(Resolved::Projects(projects, Some(header)))
                }
            },
        }
    }

    #[cfg(test)]
    fn account_snapshot(
        &self,
        account: &Account,
        agents: Option<&[LiveAgent]>,
        as_of: &str,
        now: OffsetDateTime,
    ) -> AccountSnapshot {
        let gauges = load_gauges(&self.state_dir).map;
        let mut poll_tokens = HashMap::new();
        let counts = agents.and_then(|list| {
            super::fleet_facts::cap_counts(&self.config, list, now)
                .ok()
                .flatten()
        });
        self.account_snapshot_with(
            account,
            counts.as_ref(),
            as_of,
            now,
            &gauges,
            &mut poll_tokens,
        )
    }

    fn account_snapshot_with(
        &self,
        account: &Account,
        cap_counts: Option<&HashMap<String, u32>>,
        _as_of: &str,
        now: OffsetDateTime,
        gauges: &mv_state::gauge::GaugeMap,
        poll_tokens: &mut HashMap<Tokens24hKey, Option<String>>,
    ) -> AccountSnapshot {
        let status_result = pool_status_with_gauges(&self.state_dir, &account.pool, gauges);
        let seat_state = mv_state::seatstate_store::load(&self.state_dir);
        let admission_error = status_result
            .as_ref()
            .err()
            .or_else(|| seat_state.as_ref().err());
        let entry = seat_state
            .as_ref()
            .ok()
            .and_then(|map| map.get(&account.name));
        let cap = entry.and_then(|entry| entry.cap).filter(|cap| *cap >= 1);
        let open = cap_counts.map(|counts| counts.get(&account.short).copied().unwrap_or(0));
        let lent = entry.and_then(|entry| entry.lend).unwrap_or(true);
        // An error below always renders FENCED with the degraded reason;
        // this placeholder is never shown as an available pool.
        let status = status_result.as_ref().ok();
        // `account.unavailable_until` is a scheduled return time, not a
        // standing flag — only still-future counts against the seat
        // (`selector::availability` check 2 / `accounts._availability`).
        let unavailable_until_future = account
            .unavailable_until
            .as_deref()
            .and_then(|value| mv_core::time::parse_flexible(value).ok())
            .is_some_and(|until| until > now);
        // A capped seat whose open-agent count is unreadable (Herdr
        // unreachable) reads AT CAP, not AVAILABLE — `selector::
        // availability` check 5's own fail-closed posture (`None` is
        // "treated as at-cap for a capped seat, not as zero open"); an
        // uncapped seat never reaches this check at all. Confirmed on the
        // real fleet via `scripts/rehearsal/read_parity.sh` (this task's
        // `result.md`): every capped seat read AVAILABLE here with a fake
        // `HERDR_BIN_PATH`, where Python's board reads it as full.
        let at_cap = cap.is_some_and(|cap| open.is_none_or(|open| open >= cap));

        let (quota, provider_error) = self.read_quota(account, gauges, now);
        let floor = self.config.dispatch_min_quota_percent;
        let draining = floor > 0
            && quota
                .as_ref()
                .is_some_and(|q| q.at_or_below(f64::from(floor), now));

        // Mirrors `selector::availability`'s check order (1. available, 2.
        // unavailable_until, 3. lent, 4. breaker, 5. cap) with the same
        // HALF-OPEN carve-out `board.py`'s `account_states` gives it ahead
        // of that chain: a trial seat still reads HALF-OPEN, not FENCED,
        // as long as the three human-owned gates (available/until/lent)
        // and the cap are otherwise clear.
        let (state, detail) = if let Some(error) = admission_error {
            (AccountState::Fenced, Some(admission_degraded_line(error)))
        } else if status.is_some_and(|status| status.half_open)
            && account.available
            && !unavailable_until_future
            && lent
            && !at_cap
        {
            (
                AccountState::HalfOpen,
                Some(format!(
                    "(trial: {})",
                    status
                        .and_then(|status| status.trial_task_id.as_deref())
                        .unwrap_or("unclaimed")
                )),
            )
        } else if !account.available {
            (
                AccountState::Fenced,
                Some(
                    account
                        .unavailable_reason
                        .clone()
                        .unwrap_or_else(|| "unavailable in config".to_string()),
                ),
            )
        } else if unavailable_until_future {
            (
                AccountState::Fenced,
                Some("unavailable until a future time".to_string()),
            )
        } else if !lent {
            (
                AccountState::Fenced,
                Some(
                    "lent off \u{2014} not in chains right now (`accounts lend` to change it)"
                        .to_string(),
                ),
            )
        } else if status.is_some_and(|status| status.open) {
            (
                AccountState::Fenced,
                Some(fenced_board_detail(status.expect("healthy breaker"), now)),
            )
        } else if at_cap {
            (AccountState::AtCap, None)
        } else if draining {
            (
                AccountState::Draining,
                Some(format!(
                    "draining: at or below the fleet quota floor of {floor}%"
                )),
            )
        } else {
            (AccountState::Available, None)
        };

        let mut quota_windows = Vec::new();
        match &quota {
            Some(reading) => {
                if let Some(summary) = reading.summary.as_ref() {
                    quota_windows.push(summary.clone());
                } else {
                    if let Some(primary) = reading.primary {
                        quota_windows.push(format!("primary: {primary:.0}% left"));
                    }
                    if let Some(secondary) = reading.secondary {
                        quota_windows.push(format!("secondary: {secondary:.0}% left"));
                    }
                }
            }
            None => quota_windows.push(
                if matches!(account.kind.as_str(), "claude" | "antigravity" | "grok") {
                    "window: n/a (no usage gauge)".to_string()
                } else {
                    "window: n/a (not reported)".to_string()
                },
            ),
        }

        let model = account
            .model
            .clone()
            .or_else(|| {
                self.config
                    .roles
                    .get(&Role::Builder)
                    .and_then(|settings| settings.models.get(&account.kind).cloned())
            })
            .unwrap_or_else(|| account.vendor.clone());
        let over_cap = matches!((open, cap), (Some(o), Some(c)) if o > c);
        // Python's `_account_card_corner` only prints `as of HH:MM` when
        // `account_usage.cached_at` is set. A seat with no usage snapshot
        // (the fuzz CONFIG's empty Codex home) draws a bare title.

        AccountSnapshot {
            name: account.name.clone(),
            model,
            vendor: account.vendor.clone(),
            kind: account.kind.clone(),
            state,
            seats_open: open,
            seats_free: cap.zip(open).map(|(cap, open)| cap.saturating_sub(open)),
            seats_total: cap,
            over_cap,
            detail,
            quota_windows,
            tokens_24h: self.tokens_24h(account, now, poll_tokens),
            as_of: None,
            // Filled by `fleet_health` from the shared grant read; stays
            // unknown rather than none if that never happens.
            grants: GrantsSnapshot::Unknown,
            provider_error: provider_error.map(str::to_owned),
        }
    }

    /// `account`'s most recent quota reading, for the ACCOUNTS card's
    /// window lines and DRAINING check, read through the shared read-only
    /// [`super::accounts::read_seat_gauge`] view, paired with that view's
    /// stored configured-provider error kind (the card's `provider error`
    /// marker). Never spawns a usage provider, `curl`, or `grok`, and never
    /// writes `gauge-state.json`.
    fn read_quota(
        &self,
        account: &Account,
        gauges: &mv_state::gauge::GaugeMap,
        now: OffsetDateTime,
    ) -> (Option<QuotaReading>, Option<&'static str>) {
        let view = super::accounts::read_seat_gauge(account, &self.state_dir, gauges, now);
        let reading = view
            .display
            .and_then(|entry| Self::quota_reading(account, &entry, now));
        (reading, view.provider_error)
    }

    /// One [`super::accounts::read_seat_gauge`] display entry as the
    /// card's [`QuotaReading`], or `None` when it carries no usable window.
    fn quota_reading(
        account: &Account,
        entry: &mv_state::gauge::GaugeEntry,
        now: OffsetDateTime,
    ) -> Option<QuotaReading> {
        let reading = entry.percent_left.map(|primary| {
            QuotaReading {
                primary: Some(primary),
                secondary: entry.percent_left_secondary,
                summary: (account.usage.is_none()
                    && (account.kind == "claude" || account.vendor == "claude"))
                    .then(|| {
                        entry
                            .label
                            .clone()
                            .filter(|label| super::accounts::claude_label_is_gateway_summary(label))
                    })
                    .flatten(),
                ..Default::default()
            }
            .with_clocks(entry)
        })?;
        if account.usage.is_none()
            && (account.kind == "claude" || account.vendor == "claude")
            && !super::accounts::entry_has_fresh_window(entry, now)
        {
            return None;
        }
        Some(reading)
    }

    /// `account`'s 24h token total for the ACCOUNTS card, or `None` for a
    /// kind this crate has no reader for (see the module doc's "Claude
    /// accounts now get a real 24h token total" note). `claude` and
    /// `codex` are wired today, matching Python's own `kind`-exact dispatch
    /// (`usage._compute_account_usage`: only those two kinds have an
    /// evidenced log source) — `claude-work`/`codex-work` sibling pools are not.
    ///
    /// Deduplicates accounts sharing `(kind, config_dir)` within a poll via
    /// `poll_tokens`, and in watch mode caches the formatted total in
    /// `self.tokens_24h_cache` for one watch tick (tokens are excluded from
    /// the watch fingerprint and only appear when a redraw happens).
    fn tokens_24h(
        &self,
        account: &Account,
        now: OffsetDateTime,
        poll_tokens: &mut HashMap<Tokens24hKey, Option<String>>,
    ) -> Option<String> {
        if !matches!(account.kind.as_str(), "claude" | "codex") {
            return None;
        }
        let dir = account.config_dir.value()?;
        let key = (account.kind.clone(), PathBuf::from(dir));
        if let Some(cached) = poll_tokens.get(&key) {
            return cached.clone();
        }
        if let Some(tick) = self.watch_tick {
            let tick = time::Duration::try_from(tick).unwrap_or(time::Duration::MAX);
            if let Some(entry) = self.tokens_24h_cache.borrow().get(&key) {
                if now >= entry.computed_at && (now - entry.computed_at) < tick {
                    poll_tokens.insert(key, entry.value.clone());
                    return entry.value.clone();
                }
            }
        }
        #[cfg(test)]
        TOKEN_24H_READS.with(|count| count.set(count.get() + 1));
        let value = match account.kind.as_str() {
            "claude" => {
                claude_tokens_24h(dir, now, &self.state_dir, self.read_only).map(format_tokens_24h)
            }
            "codex" => codex_tokens_24h(dir, now).map(format_tokens_24h),
            _ => None,
        };
        if self.watch_tick.is_some() {
            self.tokens_24h_cache.borrow_mut().insert(
                key.clone(),
                CachedTokens24h {
                    computed_at: now,
                    value: value.clone(),
                },
            );
        }
        poll_tokens.insert(key, value.clone());
        value
    }

    /// `agents` is `None` exactly when the live `herdr agent list` call
    /// failed — the SEATS card still renders then (card
    /// `20261102-b-48f352`), with `live_agents`/`open_seats` left `None`
    /// rather than guessed at zero; `seat_cap` is config and stays known
    /// either way, matching `board.py`'s `WorkersSnapshot`. Unreadable
    /// capacity history also leaves counts unknown and returns a header note.
    fn seats_snapshot(&self, agents: Option<&[LiveAgent]>) -> (SeatsSnapshot, Option<String>) {
        let seat_cap = self.config.max_concurrent;
        let mut snapshot = SeatsSnapshot {
            working: None,
            live_agents: None,
            open_seats: None,
            seat_cap,
            unrecognized: Vec::new(),
        };
        let Some(agents) = agents else {
            return (snapshot, None);
        };
        match worker_counts(&self.config, agents) {
            Ok(WorkerCounts { live, working }) => {
                snapshot.working = Some(working);
                snapshot.live_agents = Some(live);
                snapshot.open_seats = Some(seat_cap.saturating_sub(live));
                (snapshot, None)
            }
            Err(error) => (snapshot, Some(counts_degraded_line(&error))),
        }
    }

    #[cfg(test)]
    fn fleet_health(
        &self,
        view: &[Project],
        agents: Option<&[LiveAgent]>,
        now: OffsetDateTime,
    ) -> FleetHealth {
        self.fleet_health_and_warnings(view, agents, now, &herdr_binary())
            .0
    }

    /// The ACCOUNTS/SEATS/MAIL/... fleet health for one poll, plus header
    /// warnings for a damaged gauge store or unreadable capacity history.
    /// A shared worker/seat history failure adds just one note.
    fn fleet_health_and_warnings(
        &self,
        view: &[Project],
        agents: Option<&[LiveAgent]>,
        now: OffsetDateTime,
        binary: &str,
    ) -> (FleetHealth, Vec<String>) {
        let as_of = clock_hhmm(now);
        let mut accounts: Vec<&Account> = self.config.accounts.values().collect();
        accounts.sort_by(|a, b| a.name.cmp(&b.name));
        // One lock-free snapshot read per frame (`grant_store::load_snapshot`),
        // so a dispatch holding the fleet lock never stalls a frame. A failed
        // read is unknown for the GRANTS card and every account, but never
        // fails the board. An absent store means no grants, and no read
        // creates the state dir or `dispatch.lock` (`--read-only` leaves
        // that tree unchanged).
        let reservations = if mv_state::grant_store::store_path(&self.state_dir).exists() {
            GrantReservations::load(&self.state_dir, now.unix_timestamp()).ok()
        } else {
            Some(GrantReservations::default())
        };
        let mv_state::gauge::GaugeRead {
            map: gauges,
            warning: gauge_warning,
        } = if accounts.is_empty() {
            Default::default()
        } else {
            load_gauges(&self.state_dir)
        };
        let mut warnings: Vec<String> = gauge_warning
            .as_deref()
            .map(gauge_degraded_line)
            .into_iter()
            .collect();
        warnings.extend(admission_degraded_lines(&self.state_dir));
        let cap_counts =
            agents.and_then(
                |list| match super::fleet_facts::cap_counts(&self.config, list, now) {
                    Ok(counts) => counts,
                    Err(error) => {
                        warnings.push(counts_degraded_line(&error));
                        None
                    }
                },
            );
        let mut poll_tokens = HashMap::new();
        let accounts = accounts
            .iter()
            .map(|account| {
                let mut snapshot = self.account_snapshot_with(
                    account,
                    cap_counts.as_ref(),
                    &as_of,
                    now,
                    &gauges,
                    &mut poll_tokens,
                );
                let seat = reservations
                    .as_ref()
                    .map(|grants| grants.for_seat(Some(&account.name)));
                snapshot.grants = grants_snapshot(seat.as_ref(), now);
                snapshot
            })
            .collect();
        // Built unconditionally — `seat_cap` is config, known regardless of
        // whether Herdr answered, and `board.py` keeps rendering the SEATS
        // card with `?` placeholders rather than dropping the whole row
        // when the live listing failed (card `20261102-b-48f352`).
        let (seats, warning) = self.seats_snapshot(agents);
        if let Some(warning) = warning {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        let seats = Some(seats);
        let (cycling, mut parked) = cycling_and_parked(&self.config, view, agents);
        // A Nexus started without dispatch history never reaches the task
        // prompt probe. Only board snapshots add this visible read; status
        // keeps using the listing-only `cycling_and_parked` facts.
        if let Some(agents) = agents {
            for project in &cycling {
                let Some(agent) = agents.iter().find(|agent| {
                    super::fleet_facts::is_live_nexus_name(&self.config, project, &agent.name)
                }) else {
                    continue;
                };
                if !matches!(agent.status.as_str(), "idle" | "done") || agent.pane_id.is_empty() {
                    continue;
                }
                let kind = self
                    .config
                    .nexus_account(&project.name)
                    .map_or("", |account| account.kind.as_str());
                if read_pane_visible(binary, &agent.pane_id).is_some_and(|text| {
                    mv_engine::runner::dialog_or_menu_reason(&text, kind).is_some()
                }) {
                    parked.insert(project.name.clone());
                }
            }
        }
        let cycling_names: HashSet<String> = cycling.iter().map(|p| p.name.clone()).collect();
        let herdr_ok = agents.is_some();
        let health = FleetHealth {
            accounts,
            // `running` is only knowable once Herdr answered; `capacity` is
            // config and stays known even when it did not (matches
            // `board.py`'s `WorkersSnapshot.max_concurrent`, never gated on
            // `herdr_ok`).
            accounts_running: seats.as_ref().and_then(|s| s.live_agents),
            accounts_capacity: Some(self.config.max_concurrent),
            seats,
            owed_replies: self.owed_replies(view, now),
            mail: self.mail_entries(view, &cycling_names, herdr_ok, now),
            last_cycle: self.last_cycle_entries(view, &cycling_names, &parked, herdr_ok, now),
            grants: grants_snapshot(reservations.as_ref(), now),
            review: self.review_entries(view),
        };
        (health, warnings)
    }

    /// The REVIEW card: each project in view pinned to one seat, or with
    /// borrowed-Critic dispatch records, in view order. The borrowed tasks
    /// come from the same routing-log read `status` uses
    /// ([`super::status::borrowed_critic_tasks`]).
    fn review_entries(&self, view: &[Project]) -> Vec<ReviewEntry> {
        view.iter()
            .filter_map(|project| {
                let placement = self.config.placement(&project.name);
                let borrowed_critics = super::status::borrowed_critic_tasks(project);
                if placement.seat.is_none() && borrowed_critics.is_empty() {
                    return None;
                }
                Some(ReviewEntry {
                    project: project_short(project),
                    single_vendor_review: placement.single_vendor_review(),
                    seat: placement.seat,
                    borrowed_critics,
                })
            })
            .collect()
    }

    fn project_fold(&self, project: &Project, root: &Path) -> std::cell::Ref<'_, ProjectEntry> {
        {
            let mut cache = self.frame_cache.borrow_mut();
            cache.ensure(project, root, self.watch_tick);
        }
        std::cell::Ref::map(self.frame_cache.borrow(), |cache| {
            cache.get(root).expect("ensure just inserted this project")
        })
    }

    fn mail_folds(&self) -> HashMap<String, ProjectMailFold> {
        let projects = configured_projects(&self.config);
        let mut cache = self.frame_cache.borrow_mut();
        let mut folds = HashMap::new();
        for (project, root) in &projects {
            cache.ensure(project, root, self.watch_tick);
            if let Some(entry) = cache.get(root) {
                folds.insert(
                    project.name.clone(),
                    ProjectMailFold {
                        inbox: entry.inbox.clone(),
                        closes: entry.closes.clone(),
                    },
                );
            }
        }
        folds
    }

    fn mail_entries(
        &self,
        view: &[Project],
        cycling: &HashSet<String>,
        herdr_ok: bool,
        now: OffsetDateTime,
    ) -> Vec<MailEntry> {
        // `board.py`'s `_mail_card_lines` sorts the board's own view by
        // name and emits one line per project, even at unread 0. A
        // project with no live orchestrator pane is offline: its unread
        // count still prints, but the age is replaced so old mail cannot
        // read as a stale-cycle warning. An `autostart = false` project
        // with no live Nexus shows `dormant (manual start)` instead of
        // `offline (no live Nexus)`.
        let mut projects: Vec<&Project> = view.iter().collect();
        projects.sort_by(|a, b| a.name.cmp(&b.name));
        projects
            .into_iter()
            .filter_map(|project| {
                let path = project.path.value()?.to_owned();
                Some((project, PathBuf::from(path)))
            })
            .map(|(project, root)| {
                let label = project_short(project);
                let offline = !cycling.contains(&project.name);
                let dormant = herdr_ok && !project.autostart && offline;
                let fold = self.project_fold(project, &root);
                let inbox = fold.inbox.as_deref().unwrap_or(&[]);
                let mail = match fold.high_water {
                    Some(high_water) => mail_state_from(&root, inbox, high_water),
                    None => MailState::Unreadable,
                };
                match mail {
                    MailState::CursorAhead { cursor, high_water } => MailEntry {
                        project: format!("⚠ {label}"),
                        unread: 0,
                        last_look_age: Some(format!("cursor corrupt ({cursor}>{high_water})")),
                    },
                    MailState::Unreadable => MailEntry {
                        project: label,
                        unread: 0,
                        last_look_age: Some("mail unreadable".into()),
                    },
                    MailState::Unread(unread) => {
                        let last_look_age = if dormant {
                            Some("dormant (manual start)".into())
                        } else if offline {
                            Some("offline (no live Nexus)".into())
                        } else {
                            match last_mail_look(&root) {
                                None => None,
                                Some(when) => {
                                    elapsed_compact(&when, now).or(Some("unknown".into()))
                                }
                            }
                        };
                        MailEntry {
                            project: label,
                            unread,
                            last_look_age,
                        }
                    }
                }
            })
            .collect()
    }

    fn last_cycle_entries(
        &self,
        view: &[Project],
        cycling: &HashSet<String>,
        parked: &HashSet<String>,
        herdr_ok: bool,
        now: OffsetDateTime,
    ) -> Vec<LastCycleEntry> {
        // LAST CYCLE is scoped to cycling projects (plus `autostart = false`
        // projects with no live Nexus, rendered as `dormant (manual start)`).
        // An `autostart = true` project with no live orchestrator pane is
        // omitted so an empty cycling set renders the card's own `(none)`.
        const STALE_SECS: u64 = (mv_board::layout::STALE_AFTER_MINUTES * 60) as u64;
        view.iter()
            .filter_map(|project| {
                let path = project.path.value()?.to_owned();
                if !cycling.contains(&project.name) {
                    if herdr_ok && !project.autostart {
                        return Some(LastCycleEntry {
                            project: project_short(project),
                            mail_at: None,
                            reconcile_at: None,
                            backlog_at: None,
                            overdue: false,
                            parked: false,
                            dormant: true,
                        });
                    }
                    return None;
                }
                let root = PathBuf::from(path);
                let label = project_short(project);
                let stamps = cycle_stamps(&root);
                let mail_secs = stamps
                    .mail
                    .as_deref()
                    .and_then(|when| elapsed_secs(when, now));
                let reconcile_secs = stamps
                    .reconcile
                    .as_deref()
                    .and_then(|stamp| elapsed_secs(stamp, now));
                let backlog_secs = stamps
                    .backlog
                    .as_deref()
                    .and_then(|stamp| elapsed_secs(stamp, now));
                let overdue = [mail_secs, reconcile_secs, backlog_secs]
                    .into_iter()
                    .any(|secs| secs.is_none_or(|s| s >= STALE_SECS));
                Some(LastCycleEntry {
                    project: label,
                    mail_at: mail_secs.map(compact_elapsed_u64),
                    reconcile_at: reconcile_secs.map(compact_elapsed_u64),
                    backlog_at: backlog_secs.map(compact_elapsed_u64),
                    overdue,
                    parked: parked.contains(&project.name),
                    dormant: false,
                })
            })
            .collect()
    }

    fn owed_replies(&self, view: &[Project], now: OffsetDateTime) -> Vec<OwedReply> {
        let shorts: HashMap<String, String> = configured_projects(&self.config)
            .iter()
            .map(|(project, _)| (project.name.clone(), project_short(project)))
            .collect();
        owed_asks_from(&self.config, view, &self.mail_folds())
            .into_iter()
            .map(|ask| {
                let wait_secs = elapsed_secs(&ask.when, now);
                OwedReply {
                    project: shorts
                        .get(&ask.project)
                        .cloned()
                        .unwrap_or_else(|| ask.project.clone()),
                    sender: shorts
                        .get(&ask.from_project)
                        .cloned()
                        .unwrap_or_else(|| ask.from_project.clone()),
                    seq: ask.seq,
                    wait_text: wait_secs.map_or_else(|| "?".to_string(), compact_elapsed_u64),
                    warn: wait_secs.is_some_and(|s| s >= 24 * 3600),
                }
            })
            .collect()
    }

    fn project_snapshot(
        &self,
        project: &Project,
        agents: Option<&[LiveAgent]>,
        now: OffsetDateTime,
        binary: &str,
    ) -> ProjectSnapshot {
        let short = project_short(project);
        let github = mv_state::github_freshness::load(&self.state_dir, &project.name)
            .map(|entry| mv_state::github_freshness::board_label(&entry));
        let Some(raw_path) = project.path.value() else {
            return ProjectSnapshot {
                name: project.name.clone(),
                short,
                tasks: Vec::new(),
                backlog: Vec::new(),
                github,
            };
        };
        let root = PathBuf::from(raw_path);
        let (mut tasks, sweep_tasks, backlog) = {
            let fold = self.project_fold(project, &root);
            let tasks = resolve_tasks_from(
                &fold.task_records,
                &mv_state::tasks::acknowledged_tasks(&fold.task_indexed),
                &root,
                agents,
                now,
                Some((&self.config, binary)),
            );
            let sweep_tasks = mv_state::tasks::sweep_tasks_from(&root, &fold.task_indexed);
            let backlog = resolve_backlog_from(&fold.backlog, now);
            (tasks, sweep_tasks, backlog)
        };
        let stuck = if let Some(live) = agents {
            mv_engine::sweep_nudges::confirmed_stuck_notes(
                &root,
                &sweep_tasks,
                &agent_statuses(live),
                &self.config,
                now,
                &[],
                &mut BoardReads(binary),
            )
        } else {
            Vec::new()
        };
        // Read once for this whole render pass, shared across every task
        // below — never re-derived per task (the same "once per prune pass,
        // not once per entry" discipline `mv_state::nudge_memory`'s own
        // callers must keep, task `20261118-builder-bda758`).
        let recorded: std::collections::BTreeSet<&str> = sweep_tasks
            .iter()
            .filter(|task| task.recorded)
            .map(|task| task.task_id.as_str())
            .collect();
        let nudged = finish_nudge_claims(&root, &recorded);
        for task in &mut tasks {
            let mut notes = Vec::new();
            if let Some(note) = task.state_note.take() {
                notes.push(note);
            }
            if let Some(note) = stuck.iter().find(|note| {
                note.strip_prefix("stuck: ")
                    .is_some_and(|rest| rest.starts_with(&format!("{} (", task.task_id)))
            }) {
                notes.push(note.clone());
            }
            if nudged.contains(task.task_id.as_str()) {
                notes.push(format!("nudged: {}", task.task_id));
            }
            task.state_note = (!notes.is_empty()).then(|| notes.join(", "));
        }
        // Lock-free; a missing or empty store adds nothing. A corrupt
        // ticket is a synthetic card, never an empty column.
        tasks.extend(queued_task_snapshots(&self.state_dir, &project.name, now));
        ProjectSnapshot {
            name: project.name.clone(),
            short,
            tasks,
            backlog,
            github,
        }
    }
}

impl BoardDataSource for LiveSource {
    fn force_color(&self) -> bool {
        self.config.board.color
    }

    fn fingerprint(&self, view: &BoardView) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (
            super::board::fingerprint_view(view),
            self.agent_fingerprint.get(),
        )
            .hash(&mut hasher);
        hasher.finish()
    }

    fn snapshot(&self, scope: &BoardScope) -> Result<(Option<String>, BoardView), Failure> {
        self.snapshot_with(scope, &herdr_binary())
    }
}

impl LiveSource {
    fn snapshot_with(
        &self,
        scope: &BoardScope,
        binary: &str,
    ) -> Result<(Option<String>, BoardView), Failure> {
        if self.config.projects.is_empty() {
            return Err(Failure::Config(
                "no projects configured; run `multiverse add` or `multiverse new`".to_owned(),
            ));
        }
        match self.resolve_scope_with(scope, binary)? {
            Resolved::Message(lines) => Ok((None, BoardView::Message(lines))),
            Resolved::Projects(projects, header) => {
                self.frame_cache.borrow_mut().begin_poll();
                // `cmd_board` prints its own "herdr unavailable — showing
                // recorded state unchanged (...)" banner the instant this
                // call fails (`cli.py:8375`) and then renders the rest of
                // the board anyway, with every live-agent fact reading
                // "unknown" rather than "none" — never silently rendering
                // as if the fleet were simply idle.
                let fetched = fetch_live_agents(binary);
                let banner = fetched.as_ref().err().map(|reason| {
                    format!(
                        "herdr unavailable \u{2014} showing recorded state unchanged ({reason})"
                    )
                });
                let agents = fetched.ok();
                let mut reconcile_failed: HashMap<String, usize> = HashMap::new();
                {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    let mut signature: Vec<_> = agents
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .map(|agent| (&agent.pane_id, &agent.name, &agent.status))
                        .collect();
                    signature.sort_unstable();
                    (agents.is_some(), signature).hash(&mut hasher);
                    self.agent_fingerprint.set(hasher.finish());
                }
                let now = now_utc();
                if self.reconcile {
                    if let Some(live) = agents.as_deref() {
                        let overrides = self
                            .config
                            .accounts
                            .values()
                            .filter_map(|account| {
                                account
                                    .awaiting_lease_minutes_override
                                    .map(|minutes| (account.name.clone(), minutes))
                            })
                            .collect();
                        for project in &projects {
                            let Some(root) = project.path.value().map(Path::new) else {
                                continue;
                            };
                            // Never reconcile from history that cannot be
                            // read: its empty fold would look like a
                            // project with nothing recorded. The header
                            // names the condition (`degraded_lines`).
                            if mv_state::log::probe_history_for_root(root).is_err() {
                                continue;
                            }
                            let mut panes = BoardAgents {
                                binary,
                                first: Some(agent_statuses(live)),
                            };
                            let outcome = mv_state::tasks::reconcile_project(
                                root,
                                ReconcileRequest {
                                    only_task: None,
                                    close_panes: true,
                                    expire_stale: true,
                                    lease_minutes: self.config.awaiting_lease_minutes,
                                    lease_overrides: &overrides,
                                    now,
                                    require_live: true,
                                },
                                &mut panes,
                                |task, agents| {
                                    super::dispatch::pane_may_close(
                                        root,
                                        Some(&self.config),
                                        task,
                                        task.pane.as_deref().unwrap_or(""),
                                        agents,
                                    )
                                },
                            );
                            if !outcome.append_failed.is_empty() {
                                reconcile_failed
                                    .insert(project.name.clone(), outcome.append_failed.len());
                            }
                            let marker = mv_core::path::join(root, ".multiverse/orchestrator-pass");
                            let stamp = mv_core::time::format_seconds_utc(now);
                            if let Some(parent) = marker.parent() {
                                if let Err(error) = std::fs::create_dir_all(parent).and_then(|()| {
                                    std::fs::write(
                                        &marker,
                                        format!("reconcile={stamp}\tbacklog={stamp}\n"),
                                    )
                                }) {
                                    return Err(Failure::Operation(format!(
                                        "could not write orchestrator-pass: {error}"
                                    )));
                                }
                            }
                        }
                    }
                }
                let (fleet_health, fleet_warnings) =
                    self.fleet_health_and_warnings(&projects, agents.as_deref(), now, binary);
                let view = if projects.len() == 1 {
                    BoardView::Project(BoardSnapshot {
                        project: self.project_snapshot(
                            &projects[0],
                            agents.as_deref(),
                            now,
                            binary,
                        ),
                        fleet_health,
                    })
                } else {
                    BoardView::Fleet(FleetSnapshot {
                        projects: projects
                            .iter()
                            .map(|project| {
                                self.project_snapshot(project, agents.as_deref(), now, binary)
                            })
                            .collect(),
                        fleet_health,
                    })
                };
                // Card `20261218-b-79595e`: per-project degraded state joins
                // the Herdr banner in the header's warning area.
                // Card `20261221-b-35c372`: a damaged gauge store is one
                // fleet line here, never stderr under the alternate screen.
                let mut warnings: Vec<String> = banner
                    .into_iter()
                    .chain(fleet_warnings)
                    .map(|line| mv_board::layout::sanitize_field(&line))
                    .collect();
                warnings.extend(self.degraded_lines(&projects, &reconcile_failed));
                let banner = (!warnings.is_empty()).then(|| warnings.join("\n"));
                let header = match (banner, header) {
                    (Some(banner), Some(header)) => Some(format!("{banner}\n{header}")),
                    (Some(banner), None) => Some(banner),
                    (None, header) => header,
                };
                let project_halts = mv_state::halt::read_project_halt_states(&self.state_dir)
                    .map_err(|error| {
                        Failure::Operation(format!("could not read project halt states: {error}"))
                    })?;
                let lines: Vec<String> = project_halts
                    .iter()
                    .map(|(name, state)| {
                        mv_board::layout::sanitize_field(&mv_state::halt::format_project_halt_line(
                            name, state,
                        ))
                    })
                    .collect();
                let header = if lines.is_empty() {
                    header
                } else {
                    Some(match header {
                        Some(header) => format!("{}\n{header}", lines.join("\n")),
                        None => lines.join("\n"),
                    })
                };
                Ok((header, view))
            }
        }
    }
}

impl LiveSource {
    /// Card `20261218-b-79595e`: one header line per degraded condition per
    /// project in view, in view order — a retired role key that blocks the
    /// project, then this frame's own reconcile append failure (else a
    /// pending sweep retry marker), then the count of damaged routing lines
    /// the folds skipped. Empty for a healthy fleet,
    /// so its board is byte-identical to before.
    fn degraded_lines(
        &self,
        projects: &[Project],
        reconcile_failed: &HashMap<String, usize>,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        for project in projects {
            // Short on purpose: the header is clipped to the terminal width,
            // and the full refusal leads with the roster's path.
            if let Some(blocked) = self.config.blocked_projects.get(&project.name) {
                lines.push(format!(
                    "{}: blocked: roster.toml: retired role key {:?}; run `multiverse check`",
                    project.name, blocked.key,
                ));
            }
            let Some(root) = project.path.value().map(PathBuf::from) else {
                continue;
            };
            if let Some(&count) = reconcile_failed.get(&project.name) {
                lines.push(format!(
                    "{}: degraded: routing append failed; {} not recorded; next sweep retries",
                    project.name,
                    super::sweep::outcomes(count),
                ));
            } else if let Some(marker) =
                mv_state::tasks::read_routing_retry(&self.state_dir, &project.name)
            {
                lines.push(format!(
                    "{}: routing retry pending since {} ({} not recorded)",
                    project.name,
                    marker.since,
                    super::sweep::outcomes(marker.tasks.len()),
                ));
            }
            let fold = self.project_fold(project, &root);
            if let Some(reason) = &fold.history_unreadable {
                lines.push(format!(
                    "{}: degraded: {reason}; reconcile skipped",
                    project.name,
                ));
            }
            if fold.damaged_lines > 0 {
                lines.push(format!(
                    "{}: {}",
                    project.name,
                    damaged_lines_skipped(fold.damaged_lines)
                ));
            }
            if fold.future_lines > 0 {
                lines.push(format!(
                    "{}: {}",
                    project.name,
                    future_lines_skipped(fold.future_lines)
                ));
            }
        }
        lines
            .into_iter()
            .map(|line| mv_board::layout::sanitize_field(&line))
            .collect()
    }
}

/// `"1 routing line from a newer schema skipped"` / `"2 routing lines ..."`.
fn future_lines_skipped(count: usize) -> String {
    if count == 1 {
        "1 routing line from a newer schema skipped".to_string()
    } else {
        format!("{count} routing lines from a newer schema skipped")
    }
}

/// `"1 damaged routing line skipped"` / `"3 damaged routing lines skipped"`.
pub(super) fn damaged_lines_skipped(count: usize) -> String {
    if count == 1 {
        "1 damaged routing line skipped".to_string()
    } else {
        format!("{count} damaged routing lines skipped")
    }
}

fn clock_hhmm(now: OffsetDateTime) -> String {
    format!("{:02}:{:02}", now.hour(), now.minute())
}

fn today_str(now: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

/// Every `*.jsonl` under `dir`, recursively — the same depth-bounded
/// walk `mv_engine::limits::read_and_record_codex_usage` uses for
/// Codex's own sessions tree, duplicated here rather than shared: that
/// walk is private to `mv-engine`, and nothing in this crate's reach
/// exposes an equivalent for Claude's `projects/` tree.
fn collect_jsonl(dir: &Path, depth: usize, paths: &mut Vec<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            collect_jsonl(&path, depth - 1, paths);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
            paths.push(path);
        }
    }
}

/// A file's own `(size, mtime)` identity — the cache key
/// [`claude_tokens_24h`]'s on-disk per-file cache and [`load_token_cache`]/
/// [`save_token_cache`] key on. With the nanoseconds (not just whole seconds)
/// because a fast-moving transcript can be rewritten more than once a
/// second; keying on seconds alone would let a same-second edit look
/// unchanged and read a stale cached sum.
fn file_identity(size: u64, modified: OffsetDateTime) -> (u64, i64, i64) {
    (
        size,
        modified.unix_timestamp(),
        i64::from(modified.nanosecond()),
    )
}

/// One transcript's extracted `(timestamp_ms, tokens)` pairs, kept
/// per-message rather than folded into a single sum — a cache hit can then
/// reapply *this* call's own 24h cutoff without re-reading or re-parsing
/// the file, which a cached final sum could not do once the sliding
/// window moved past the instant it was computed. Mirrors
/// `mv_engine::usage::sum_assistant_tokens_since`'s own filter/parse
/// (`type == "assistant"`, `message.usage`'s numeric fields summed,
/// missing `timestamp_ms` kept rather than excluded) using this file's own
/// hand-rolled `Json` reader in place of `serde_json::Value`, written
/// before `serde_json` was a runtime dependency of `mv-cli`.
fn extract_assistant_token_messages(transcript_jsonl: &str) -> Vec<(Option<i64>, u64)> {
    #[cfg(test)]
    CLAUDE_TRANSCRIPT_PARSES.with(|count| count.set(count.get() + 1));
    transcript_jsonl
        .lines()
        .filter_map(JsonParser::parse)
        .filter(|record| record.get("type").and_then(Json::as_str) == Some("assistant"))
        .filter_map(|record| {
            let usage = record.get("message")?.get("usage")?;
            let tokens = usage
                .as_object()?
                .iter()
                .filter_map(|(_, value)| match value {
                    Json::Number(n) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
                    _ => None,
                })
                .sum();
            let timestamp_ms = record.get("timestamp_ms").and_then(|value| match value {
                Json::Number(n) => Some(*n as i64),
                _ => None,
            });
            Some((timestamp_ms, tokens))
        })
        .collect()
}

type TokenCacheEntry = (u64, i64, i64, Vec<(Option<i64>, u64)>);

/// Where [`claude_tokens_24h`] keeps its per-file message cache — inside
/// the plugin state dir (`HERDR_PLUGIN_STATE_DIR`), alongside
/// `breaker-state.json`/`seat-state.json`/`gauge-state.json`, keyed by a
/// hash of `config_dir` so multiple Claude accounts pointing at different
/// config directories each keep their own bounded cache file instead of
/// evicting one another's entries on every poll.
fn claude_token_cache_path(state_dir: &Path, config_dir: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for component in Path::new(config_dir).components() {
        hasher.update(component.as_os_str().as_encoded_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    state_dir.join(format!("claude-token-scan-cache-{hash}.tsv"))
}

/// `size\tmtime_sec\tmtime_nsec\tmessages\tpath` per line — `messages` is
/// `;`-joined `timestamp_or_empty:tokens` pairs. A line that fails to
/// parse (truncated write, foreign format) is dropped rather than
/// aborting the whole cache load: a cold cache is only a missed
/// optimization, never a wrong answer, since every entry is re-verified
/// against the file's current `(size, mtime)` before use.
fn load_token_cache(cache_path: &Path) -> HashMap<PathBuf, TokenCacheEntry> {
    let Ok(contents) = std::fs::read_to_string(cache_path) else {
        return HashMap::new();
    };
    contents
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(5, '\t');
            let size: u64 = fields.next()?.parse().ok()?;
            let mtime_sec: i64 = fields.next()?.parse().ok()?;
            let mtime_nsec: i64 = fields.next()?.parse().ok()?;
            let messages_field = fields.next()?;
            let path = PathBuf::from(fields.next()?);
            let messages = if messages_field.is_empty() {
                Vec::new()
            } else {
                messages_field
                    .split(';')
                    .filter_map(|entry| {
                        let (ts, tokens) = entry.split_once(':')?;
                        let tokens: u64 = tokens.parse().ok()?;
                        let ts = if ts.is_empty() {
                            None
                        } else {
                            Some(ts.parse::<i64>().ok()?)
                        };
                        Some((ts, tokens))
                    })
                    .collect()
            };
            Some((path, (size, mtime_sec, mtime_nsec, messages)))
        })
        .collect()
}

/// Writes exactly the entries [`claude_tokens_24h`] actually consulted
/// this run — every file older than the 24h mtime prefilter is already
/// dropped before it ever reaches the cache, so the file a save writes is
/// always the current candidate set, never an ever-growing history of
/// files that aged out, let alone ones since deleted. Best-effort: a
/// failed write (missing state dir, no space) only costs the next call a
/// re-read, never a wrong total, so this ignores the result rather than
/// surfacing an error board rendering has no use for.
fn save_token_cache(cache_path: &Path, entries: &HashMap<PathBuf, TokenCacheEntry>) {
    let Some(parent) = cache_path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let mut paths: Vec<&PathBuf> = entries.keys().collect();
    paths.sort();
    let mut out = String::new();
    for path in paths {
        let (size, mtime_sec, mtime_nsec, messages) = &entries[path];
        let joined = messages
            .iter()
            .map(|(ts, tokens)| match ts {
                Some(ts) => format!("{ts}:{tokens}"),
                None => format!(":{tokens}"),
            })
            .collect::<Vec<_>>()
            .join(";");
        out.push_str(&format!(
            "{size}\t{mtime_sec}\t{mtime_nsec}\t{joined}\t{}\n",
            path.display()
        ));
    }
    let _ = mv_core::atomic::write_atomic(cache_path, out.as_bytes());
}

/// Claude's 24h token total: every `*.jsonl` under `<config_dir>/projects/`
/// modified in the last 24h (Python's `usage._claude_tokens_last_24h`'s own
/// tree and file-mtime prefilter — the same recently-modified-only bound
/// [`codex_tokens_24h`] uses, for the same reason). Surviving files are
/// then summed with each message's own usage block, filtered to the same
/// per-message 24h cutoff `mv_engine::usage::sum_assistant_tokens_since`
/// applies — except a file whose `(size, mtime)` matches
/// [`load_token_cache`]'s on-disk entry skips the read and re-parse
/// entirely, reusing its cached `(timestamp_ms, tokens)` pairs instead.
/// Tens of thousands of these files are typically untouched between two
/// `board` calls — only a handful of actively-written sessions change —
/// so a warm cache turns most of this scan into a cache-file read instead
/// of walking every transcript on disk. `None` only when `projects/`
/// itself cannot be listed (missing, unreadable, or not a directory) — no
/// evidenced log at all, same as Python's "nothing to show" case; a
/// directory that exists but has had no recent activity still returns
/// `Some(0)`, a real answer rather than "n/a".
fn claude_tokens_24h(
    config_dir: &str,
    now: OffsetDateTime,
    state_dir: &Path,
    read_only: bool,
) -> Option<u64> {
    let root = Path::new(config_dir).join("projects");
    if !root.is_dir() {
        return None;
    }
    let mut paths = Vec::new();
    collect_jsonl(&root, 6, &mut paths);
    let cutoff = now - time::Duration::hours(24);
    let cutoff_ms = cutoff.unix_timestamp() * 1000;

    let cache_path = claude_token_cache_path(state_dir, config_dir);
    let previous = load_token_cache(&cache_path);
    let mut next = HashMap::with_capacity(paths.len());
    let mut total = 0u64;
    // Whether this pass found anything [`load_token_cache`] didn't already
    // have — a fully warm run (every candidate file already cached at its
    // current size/mtime, and no stale entries dropped) has nothing new to
    // persist, so it skips the fsync'd rewrite below entirely rather than
    // paying that cost just to write back the same bytes it read.
    let mut cache_changed = false;

    for path in &paths {
        let Ok(metadata) = std::fs::metadata(path) else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let modified = OffsetDateTime::from(modified);
        if modified < cutoff {
            continue;
        }
        let (size, mtime_sec, mtime_nsec) = file_identity(metadata.len(), modified);

        let cached = previous.get(path).and_then(|entry| {
            let &(cached_size, cached_sec, cached_nsec, ref messages) = entry;
            (cached_size == size && cached_sec == mtime_sec && cached_nsec == mtime_nsec)
                .then(|| messages.clone())
        });
        let messages = match cached {
            Some(messages) => messages,
            None => {
                cache_changed = true;
                let Some(contents) = std::fs::read_to_string(path).ok() else {
                    continue;
                };
                extract_assistant_token_messages(&contents)
            }
        };

        total += messages
            .iter()
            .filter(|(ts, _)| ts.is_none_or(|ts| ts >= cutoff_ms))
            .map(|(_, tokens)| tokens)
            .sum::<u64>();
        next.insert(path.clone(), (size, mtime_sec, mtime_nsec, messages));
    }

    cache_changed |= previous.len() != next.len();
    if !read_only && cache_changed {
        save_token_cache(&cache_path, &next);
    }
    Some(total)
}

/// Reads at most the final `max_bytes` of `path` — enough, almost always,
/// for [`codex_session_tokens`](usage::codex_session_tokens) to find the
/// newest `total_token_usage` reading it wants, without a full read of a
/// session log that can run to many megabytes once a long session has
/// piled up. The first (possibly truncated) line in a seeked-into read is
/// simply unparsable JSON and already skipped by that function's own
/// per-line tolerance, so no explicit trimming is needed here.
fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Bytes [`read_tail`] reads before trying [`usage::codex_session_tokens`]
/// on a Codex session log — generous enough that the newest
/// `total_token_usage` reading is virtually always inside it, since it is
/// written last.
const CODEX_TAIL_BYTES: u64 = 256 * 1024;

/// [`usage::codex_session_tokens`] only wants the single newest reading in
/// the file, so reading its tail is (almost always) exactly as correct as
/// reading the whole thing, for a fraction of the bytes. The rare miss — a
/// reading that sits further back than [`CODEX_TAIL_BYTES`] from EOF, past
/// a very large trailing write with no usage block of its own — falls
/// back to a full read, so the result this returns never actually depends
/// on the tail guess: it is either the same answer, faster, or the same
/// answer, at the old cost.
fn codex_session_tokens_from_tail(path: &Path) -> Option<(u64, u64)> {
    if let Some(tail) = read_tail(path, CODEX_TAIL_BYTES) {
        if let Some(tokens) = usage::codex_session_tokens(&tail) {
            return Some(tokens);
        }
    }
    let contents = std::fs::read_to_string(path).ok()?;
    usage::codex_session_tokens(&contents)
}

/// Codex's 24h token total (card `20261102-b-06b7a0`): every `*.jsonl`
/// under `<config_dir>/sessions/` with an mtime inside the last 24h —
/// Python's `limits.codex_tokens_last_24h`'s own file-level cutoff, used
/// here (unlike Claude's per-message cutoff above) because a Codex log's
/// `total_token_usage` reading is already that whole session's cumulative
/// total: filtering by file mtime is what "modified in the last 24h" means
/// for a file-level running total, where a per-message timestamp check
/// would not apply. [`codex_session_tokens_from_tail`] reads the newest
/// such reading out of one file without a full read; this sums both token
/// counts, across files, into the one combined number `format_tokens_24h`
/// prints (see its own doc comment). `None` only when `sessions/` itself
/// cannot be listed, same posture as [`claude_tokens_24h`].
fn codex_tokens_24h(config_dir: &str, now: OffsetDateTime) -> Option<u64> {
    let root = Path::new(config_dir).join("sessions");
    if !root.is_dir() {
        return None;
    }
    let mut paths = Vec::new();
    collect_jsonl(&root, 5, &mut paths);
    let cutoff = now - time::Duration::hours(24);
    let (total_in, total_out) = paths
        .iter()
        .filter(|path| {
            std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| OffsetDateTime::from(modified) >= cutoff)
        })
        .filter_map(|path| codex_session_tokens_from_tail(path))
        .fold((0u64, 0u64), |(total_in, total_out), (input, output)| {
            (total_in + input, total_out + output)
        });
    Some(total_in + total_out)
}

/// `n` tokens, compacted the same way Python's `_format_token_pair` scales
/// one side of its in/out pair: millions/thousands to one decimal place,
/// anything under 1,000 printed exactly. This crate only ever has the
/// combined total (`mv_engine::usage::sum_assistant_tokens_since` sums a
/// message's whole `usage` block, not `tokens_in`/`tokens_out`
/// separately), so the ACCOUNTS card shows one number, not Python's
/// `"41.2M in · 0.9M out"` pair.
fn format_tokens_24h(total: u64) -> String {
    if total >= 1_000_000 {
        format!("{:.1}M", total as f64 / 1_000_000.0)
    } else if total >= 1_000 {
        format!("{:.1}K", total as f64 / 1_000.0)
    } else {
        total.to_string()
    }
}

/// `board.py`'s `_format_reset_eta`: hours-and-minutes (`2h10m`), with a
/// `Nd` prefix past 24h that drops minutes. Used only on the board's
/// FENCED account/SEATS detail — `breaker::describe` is the listing skip
/// reason, a different string.
fn format_reset_eta(seconds: i64) -> String {
    let total = seconds.max(0);
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 && minutes > 0 {
        format!("{hours}h{minutes}m")
    } else if hours > 0 {
        format!("{hours}h")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "under 1m".to_string()
    }
}

/// Board view of a [`GrantReservations`] projection, read back from its
/// public JSON (the `workers --json` `grants` object) because its grant list
/// is private to `workers`. `None` (the store could not be read) and any
/// field that does not parse are `Unknown`, never an empty list.
fn grants_snapshot(
    reservations: Option<&GrantReservations>,
    now: OffsetDateTime,
) -> GrantsSnapshot {
    let Some(reservations) = reservations else {
        return GrantsSnapshot::Unknown;
    };
    let entries = serde_json::from_str::<serde_json::Value>(&reservations.json())
        .ok()
        .and_then(|value| {
            value
                .get("reservations")?
                .as_array()?
                .iter()
                .map(|grant| grant_entry(grant, now))
                .collect::<Option<Vec<_>>>()
        });
    entries.map_or(GrantsSnapshot::Unknown, GrantsSnapshot::Known)
}

fn grant_entry(grant: &serde_json::Value, now: OffsetDateTime) -> Option<GrantEntry> {
    let text = |key: &str| grant.get(key)?.as_str().map(str::to_owned);
    let lanes = |key: &str| u32::try_from(grant.get(key)?.as_u64()?).ok();
    let optional = |key: &str| match grant.get(key)? {
        serde_json::Value::Null => Some(None),
        value => value.as_str().map(|s| Some(s.to_owned())),
    };
    let expires_at = grant.get("expires_at")?.as_i64()?;
    Some(GrantEntry {
        id: text("id")?,
        project: text("project")?,
        remaining: lanes("remaining_lanes")?,
        used: lanes("consumed_lanes")?,
        total: lanes("total_lanes")?,
        expires_in: format_reset_eta(expires_at - now.unix_timestamp()),
        seat: optional("seat")?,
        role: optional("role")?,
    })
}

/// `board.py` `account_states`' FENCED branch (not `breaker::describe`).
fn fenced_board_detail(status: &breaker::BreakerStatus, now: OffsetDateTime) -> String {
    let mut detail = if status
        .reset_at
        .is_some_and(|reset| reset.year() == breaker::NO_AUTOMATIC_RESET_YEAR)
    {
        "needs human (out of credits)".to_string()
    } else if status.open {
        match status.reset_at {
            Some(reset) if reset > now => {
                format!(
                    "resets in {}",
                    format_reset_eta((reset - now).whole_seconds())
                )
            }
            _ => "resets now".to_string(),
        }
    } else {
        "needs human".to_string()
    };
    if status.manual {
        detail = format!("(manual) {detail}");
    }
    if status.gauge_would_reopen {
        detail = format!("{detail} \u{2014} gauge shows open; manual fence held");
    }
    detail
}

/// `Ns`/`Nm`/`Nh` — `board.py`'s `_compact_elapsed`: a card's status line
/// has room for "13m", not "13 min".
fn compact_elapsed(seconds: i64) -> String {
    compact_elapsed_u64(seconds.max(0) as u64)
}

fn compact_elapsed_u64(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3_600)
    }
}

fn elapsed_secs(when: &str, now: OffsetDateTime) -> Option<u64> {
    let at = mv_core::time::parse_flexible(when).ok()?;
    if at > now {
        return None;
    }
    Some((now - at).whole_seconds().max(0) as u64)
}

fn elapsed_compact(when: &str, now: OffsetDateTime) -> Option<String> {
    elapsed_secs(when, now).map(compact_elapsed_u64)
}

/// Queued tickets for `project` as in-progress board cards. Snapshot is
/// lock-free and creates nothing. A missing store is empty; a corrupt
/// ticket is one synthetic card naming `multiverse queue cancel`, on
/// every project, because the body cannot name which project it belongs to.
fn queued_task_snapshots(
    state_dir: &Path,
    project: &str,
    now: OffsetDateTime,
) -> Vec<DispatchedTaskSnapshot> {
    match mv_state::queue_store::QueueStore::new(state_dir).snapshot() {
        Ok(snapshot) => snapshot
            .waiting
            .iter()
            .filter(|entry| entry.ticket.project == project)
            .map(|entry| queued_task_snapshot(entry, now))
            .collect(),
        Err(error) => vec![unreadable_queued_snapshot(&error)],
    }
}

fn unreadable_queued_snapshot(error: &mv_state::queue_store::StoreError) -> DispatchedTaskSnapshot {
    let task_id = match error {
        mv_state::queue_store::StoreError::CorruptTicket { path, .. } => {
            super::queue::task_id_from_ticket_path(path)
                .unwrap_or("unreadable")
                .to_string()
        }
        _ => "unreadable".to_string(),
    };
    DispatchedTaskSnapshot {
        task_id,
        title: Some("unreadable queue".into()),
        role: String::new(),
        account: "-".into(),
        elapsed_text: "0s".into(),
        elapsed_seconds: Some(0),
        limited_count: 0,
        outcome: None,
        live_status: None,
        state_note: Some(super::queue::unreadable_queue_line(error)),
        stale_pane_note: None,
        dirty_done_detail: None,
        acknowledged: false,
        corner_clock: None,
        corner_age: None,
        agent: None,
    }
}

fn queued_task_snapshot(
    entry: &mv_state::queue_store::QueuedTicket,
    now: OffsetDateTime,
) -> DispatchedTaskSnapshot {
    let ticket = &entry.ticket;
    let elapsed_seconds = mv_engine::queue::wait_seconds_since(&ticket.enqueued_at, now);
    let (corner_clock, corner_age) = card_corner_from_stamp(&ticket.enqueued_at, now);
    let account = ticket
        .seat_chain
        .first()
        .filter(|seat| !seat.is_empty())
        .cloned()
        .unwrap_or_else(|| "-".to_string());
    DispatchedTaskSnapshot {
        task_id: ticket.task_id.clone(),
        title: ticket
            .title
            .as_deref()
            .map(mv_board::layout::sanitize_title),
        role: display_role(&ticket.role),
        account,
        elapsed_text: compact_elapsed(elapsed_seconds as i64),
        elapsed_seconds: Some(elapsed_seconds),
        limited_count: 0,
        outcome: None,
        live_status: None,
        state_note: Some(format!("queued, position {}", entry.position)),
        stale_pane_note: None,
        dirty_done_detail: None,
        acknowledged: false,
        corner_clock,
        corner_age,
        agent: None,
    }
}

fn display_role(raw: &str) -> String {
    // `board.py`'s `_task_card`/`_backlog_card` print `task.role`/
    // `item.role` verbatim — never title-cased — so a freshly dispatched
    // task whose log already carries the current, lowercase config key
    // (`scout`, not `Scout`) must render exactly that, not `Role::
    // display_name()`'s capitalized form (found via `conformance/
    // diff_fuzz.py` seed 50034: a dispatch's own board card showed
    // `Scout` where Python showed `scout`). A legacy on-disk key (e.g.
    // `fixer`) maps to its current lowercase config key (`builder`) so
    // the board never shows a retired name — history readers still
    // accept the old key on disk, this only changes what the card
    // prints. A string that is neither a current nor a legacy key
    // (`archaeologist`) renders verbatim.
    match Role::from_any_config_key(raw) {
        Ok(role) => role.config_key().to_string(),
        Err(_) => raw.to_string(),
    }
}

fn month_abbrev(month: time::Month) -> &'static str {
    match month {
        time::Month::January => "Jan",
        time::Month::February => "Feb",
        time::Month::March => "Mar",
        time::Month::April => "Apr",
        time::Month::May => "May",
        time::Month::June => "Jun",
        time::Month::July => "Jul",
        time::Month::August => "Aug",
        time::Month::September => "Sep",
        time::Month::October => "Oct",
        time::Month::November => "Nov",
        time::Month::December => "Dec",
    }
}

fn card_corner_from_stamp(when: &str, now: OffsetDateTime) -> (Option<String>, Option<String>) {
    match mv_core::time::parse_flexible(when) {
        Ok(at) => card_corner_from_instant(at, now),
        Err(_) => (None, None),
    }
}

/// Resolve the local calendar fields through the system timezone rules,
/// including `TZ` and the offset at this instant, like `astimezone(None)`.
/// A render touching thousands of cards shares one parse of the IANA
/// tzdata (`mv_core::time::local_datetime` caches it per process); every
/// card after that is a pure offset lookup, not a spawned `date`.
fn card_corner_local_time(instant: OffsetDateTime) -> Option<time::PrimitiveDateTime> {
    mv_core::time::local_datetime(instant)
}

/// A stamp ahead of `now` (the host clock stepped back after the write)
/// keeps its own clock and reads as zero age, rather than losing the corner.
fn card_corner_from_instant(
    at: OffsetDateTime,
    now: OffsetDateTime,
) -> (Option<String>, Option<String>) {
    let (Some(local), Some(local_now)) = (card_corner_local_time(at), card_corner_local_time(now))
    else {
        return (None, None);
    };
    let clock = if local.date() == local_now.date() {
        format!("{:02}:{:02}", local.hour(), local.minute())
    } else {
        let yesterday = local_now - time::Duration::days(1);
        if local.date() == yesterday.date() {
            format!("yday {:02}:{:02}", local.hour(), local.minute())
        } else {
            let mut date_text = format!("{} {}", month_abbrev(local.month()), local.day());
            if local.year() != local_now.year() {
                date_text.push_str(&format!(" {}", local.year()));
            }
            date_text
        }
    };
    let minutes = ((now - at).whole_seconds().max(0) as u64) / 60;
    let age = if minutes < 60 {
        format!("{minutes}m")
    } else {
        let hours = minutes / 60;
        if hours < 24 {
            format!("{hours}h")
        } else {
            let days = hours / 24;
            if days < 30 {
                format!("{days}d")
            } else {
                let months = days / 30;
                if months < 12 {
                    format!("{months}mo")
                } else {
                    format!("{}y", months / 12)
                }
            }
        }
    };
    (Some(clock), Some(age))
}

#[cfg(test)]
fn latest_matching<'a>(
    records: &'a [LogRecord],
    event: &str,
    task_id: &str,
) -> Option<&'a LogRecord> {
    records.iter().rev().find(|record| {
        record.event() == event && record.fields.get("task").map(String::as_str) == Some(task_id)
    })
}

/// Last-write-wins fold of every task-scoped event in `records`. One
/// forward pass replaces the per-task reverse scans (last matching
/// dispatch/started, last result/supersede, and a full-log
/// `limit` count) that [`resolve_one_task`] used to do — at fleet scale
/// that was O(tasks × log lines) and dominated a warm `board --all`.
pub(super) struct TaskEvents<'a> {
    pub(super) dispatch: Option<&'a LogRecord>,
    /// `event=pane`'s own record — written the instant the pane exists,
    /// before `started` (`record_pane`, Scout 67a619 finding 1). The only
    /// pane [`TaskEvents::effective_pane`] has for a task killed between
    /// pane creation and `agent start` (card `20261118-b-c328a3` M2).
    pane: Option<&'a LogRecord>,
    pub(super) started: Option<&'a LogRecord>,
    pub(super) outcome: Option<&'a LogRecord>,
    limited_count: u32,
    /// No later task was started in [`TaskEvents::effective_pane`].
    owns_pane: bool,
}

impl<'a> TaskEvents<'a> {
    /// The pane to treat as "where this task is running": `started`'s
    /// `pane=` field when `agent start` recorded one, else the earlier,
    /// durable `event=pane` line — the only pane recorded for a task
    /// killed between pane creation and `agent start` (card
    /// `20261118-b-c328a3` M2). Every read in this module that means "the
    /// task's live pane" goes through this one helper instead of reading
    /// `started`/`pane` directly, so the fallback cannot drift between
    /// call sites again (card `20261118-b-9226e1`).
    pub(super) fn effective_pane(&self) -> Option<&'a String> {
        self.started
            .and_then(|r| r.fields.get("pane"))
            .or_else(|| self.pane.and_then(|r| r.fields.get("pane")))
    }

    /// `listed`, the agent Herdr lists in this task's pane, unless it is
    /// known to be somebody else's: a later task was started there, or it
    /// has another name than the one recorded. For a run without an outcome.
    /// Old history has no agent name and a listing can lack one; that alone
    /// must not show a working lane as gone.
    pub(super) fn run_agent<'b>(&self, listed: Option<&'b LiveAgent>) -> Option<&'b LiveAgent> {
        let recorded = self
            .dispatch
            .and_then(|record| record.fields.get("agent"))
            .map_or("", String::as_str);
        listed.filter(|agent| {
            self.owns_pane && mv_state::tasks::may_be_same_agent(recorded, &agent.name)
        })
    }

    /// `listed`, the agent Herdr lists in this task's pane, if it is proven
    /// to be still this task's own: [`TaskEvents::run_agent`], with both
    /// names present. Once a run has ended, nothing less counts.
    pub(super) fn own_agent<'b>(&self, listed: Option<&'b LiveAgent>) -> Option<&'b LiveAgent> {
        let name = self.dispatch?.fields.get("agent")?;
        listed.filter(|agent| self.owns_pane && &agent.name == name)
    }
}

pub(super) fn index_task_events(records: &[LogRecord]) -> HashMap<&str, TaskEvents<'_>> {
    let mut map: HashMap<&str, TaskEvents<'_>> = HashMap::new();
    let mut pane_owner: HashMap<&str, &str> = HashMap::new();
    for record in records {
        let Some(task_id) = record.fields.get("task").map(String::as_str) else {
            continue;
        };
        if task_id.is_empty() {
            continue;
        }
        let entry = map.entry(task_id).or_insert(TaskEvents {
            dispatch: None,
            pane: None,
            started: None,
            outcome: None,
            limited_count: 0,
            owns_pane: false,
        });
        if matches!(record.event(), "pane" | "started") {
            if let Some(pane) = record.fields.get("pane") {
                pane_owner.insert(pane, task_id);
            }
        }
        match record.event() {
            "dispatch" => entry.dispatch = Some(record),
            "pane" => entry.pane = Some(record),
            "started" => {
                entry.started = Some(record);
                // The lane was adopted: it is running, not failed.
                if entry.outcome.is_some_and(mv_state::tasks::is_failed_start) {
                    entry.outcome = None;
                }
            }
            "limit" => entry.limited_count += 1,
            "result" if record.fields.get("status").map(String::as_str) != Some("none") => {
                entry.outcome = Some(record);
            }
            "supersede" => entry.outcome = Some(record),
            _ => {}
        }
    }
    for (task_id, entry) in &mut map {
        entry.owns_pane = entry
            .effective_pane()
            .is_some_and(|pane| !pane.is_empty() && pane_owner.get(pane.as_str()) == Some(task_id));
    }
    map
}

/// A task's current outcome record: the *last* `event=result`/`event=
/// supersede` line naming it, in file order — mirroring `tasks.py`'s own
/// fold (`resolve`'s log walk sets `task.status` from whichever of the two
/// event kinds it meets later in the file, a `supersede` simply overwriting
/// whatever an earlier `result` left there). Scanning for only `"result"`
/// here would leave a task's outcome stuck at a long-superseded `blocked`
/// verdict forever once a later `supersede` line corrected it to `done` —
/// confirmed against the real fleet, where every project has many more
/// `event=supersede` lines than raw `status=blocked` results (this task's
/// `result.md`). A `result` line carrying `status=none` is skipped, same as
/// `tasks.py`'s `resolve`: a past runner bug once wrote that for a turn that
/// only looked settled, and `TaskStatus` has no such value.
#[cfg(test)]
fn latest_outcome<'a>(records: &'a [LogRecord], task_id: &str) -> Option<&'a LogRecord> {
    records.iter().rev().find(|record| {
        record.fields.get("task").map(String::as_str) == Some(task_id)
            && match record.event() {
                "result" => record.fields.get("status").map(String::as_str) != Some("none"),
                "supersede" => true,
                _ => false,
            }
    })
}

/// Every dispatched task the project's own `routing.log` knows about, each
/// resolved further against its own status file under
/// `root/.multiverse/tasks`. See the module doc for what this narrows
/// relative to `tasks.resolve`.
///
/// The task-id universe comes from `event=dispatch` records alone, the
/// same way `tasks.py`'s own `resolve` builds it — never from listing
/// `.multiverse/tasks/` (card `20261102-b-8fad3e`). A directory listing
/// picks up a task whose own writeup (`<task-id>-result.md`) sits as a
/// loose *file* directly under `tasks/` (confirmed on the real fleet:
/// one project has 34 of them) and whose name still matches
/// `is_valid_task_id`'s permissive `[A-Za-z0-9._-]` pattern — rendering a
/// phantom IN PROGRESS card Python never shows, since it never learns a
/// dispatch-less task exists at all. A task that predates structured
/// dispatch logging (no `event=dispatch` line at all, only a leftover
/// directory) is the same case from the other side, and Python never
/// shows that one either.
#[cfg(test)]
fn resolve_tasks(
    root: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
) -> Vec<DispatchedTaskSnapshot> {
    resolve_tasks_with(root, agents, now, None)
}

pub(super) fn resolve_tasks_with(
    root: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
    context: Option<(&Config, &str)>,
) -> Vec<DispatchedTaskSnapshot> {
    let is_hub = context.map_or_else(
        || mv_state::log::is_hub_root(root),
        |(_, name)| name == mv_state::activity::HUB_PROJECT_NAME,
    );
    let indexed = mv_state::log::routing_log_path(root, is_hub)
        .ok()
        .and_then(|log_path| index_records(&log_path, Selector::Tasks).ok())
        .unwrap_or_default();
    let records: Vec<LogRecord> = indexed.iter().filter_map(|r| r.parse().ok()).collect();
    let acknowledged = mv_state::tasks::acknowledged_tasks(&indexed);
    resolve_tasks_from(&records, &acknowledged, root, agents, now, context)
}

/// The tasks behind the board's "N acknowledged outcomes" line, for `tasks
/// --acknowledged`: the same resolve and the same rule, so that the list and
/// the count agree.
pub(super) fn acknowledged_outcomes(
    root: &Path,
    live: Option<&[mv_state::tasks::LiveAgentStatus]>,
) -> HashSet<String> {
    let agents: Option<Vec<LiveAgent>> = live.map(|live| {
        live.iter()
            .map(|agent| LiveAgent {
                pane_id: agent.pane_id.clone(),
                name: agent.name.clone().unwrap_or_default(),
                status: agent
                    .status
                    .map(|status| status.as_str().to_string())
                    .unwrap_or_default(),
            })
            .collect()
    });
    resolve_tasks_with(root, agents.as_deref(), now_utc(), None)
        .into_iter()
        .filter(|task| placement(task) == Placement::Acknowledged)
        .map(|task| task.task_id)
        .collect()
}

/// One project resolve's live agents, keyed once so each task's pane and
/// agent-name checks are lookups rather than scans of the whole listing
/// (those scans made a large board O(tasks × agents)). Each lookup keeps
/// the slice scan it replaced: the *first* agent on a pane, and whether
/// *any* agent carries a name (or a name while Herdr reads it `blocked`).
struct LiveAgentIndex<'a> {
    by_pane: HashMap<&'a str, &'a LiveAgent>,
    names: HashSet<&'a str>,
    blocked_names: HashSet<&'a str>,
}

impl<'a> LiveAgentIndex<'a> {
    fn new(agents: &'a [LiveAgent]) -> Self {
        let mut index = Self {
            by_pane: HashMap::with_capacity(agents.len()),
            names: HashSet::with_capacity(agents.len()),
            blocked_names: HashSet::new(),
        };
        for agent in agents {
            index.by_pane.entry(agent.pane_id.as_str()).or_insert(agent);
            index.names.insert(agent.name.as_str());
            if agent.status == "blocked" {
                index.blocked_names.insert(agent.name.as_str());
            }
        }
        index
    }

    fn by_pane(&self, pane: &str) -> Option<&'a LiveAgent> {
        self.by_pane.get(pane).copied()
    }

    fn has_name(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    fn has_blocked_name(&self, name: &str) -> bool {
        self.blocked_names.contains(name)
    }
}

/// `acknowledged` is [`mv_state::tasks::acknowledged_tasks`]'s answer for the
/// same records.
fn resolve_tasks_from(
    records: &[LogRecord],
    acknowledged: &std::collections::BTreeSet<String>,
    root: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
    context: Option<(&Config, &str)>,
) -> Vec<DispatchedTaskSnapshot> {
    let events = index_task_events(records);
    let agents = agents.map(LiveAgentIndex::new);
    let agents = agents.as_ref();
    let mut newest_name = HashMap::new();
    for record in records {
        if record.event() == "dispatch" {
            if let (Some(name), Some(task)) =
                (record.fields.get("agent"), record.fields.get("task"))
            {
                newest_name.insert(name.as_str(), task.as_str());
            }
        }
    }
    let mut ids: Vec<&str> = events
        .iter()
        .filter(|(task_id, entry)| entry.dispatch.is_some() && is_valid_task_id(task_id))
        .map(|(task_id, _)| *task_id)
        .collect();
    ids.sort_unstable();

    // Per-task log scans used to dominate a warm board; the index above is
    // one pass. `dirty_lane_detail`'s `git status` is still the only
    // subprocess, and only for a rare unrecorded-done writing-role lane —
    // `lane_probe_cache` keeps that to at most one spawn per distinct lane
    // in this project, so a lane revisited by more than one historical
    // dispatch (an `--into` chain) is not re-asked.
    let mut lane_probe_cache: LaneProbeCache = HashMap::new();
    ids.into_iter()
        .filter_map(|task_id| {
            let event = events.get(task_id).expect("indexed from the same map");
            let legacy_owner = event
                .dispatch
                .and_then(|record| record.fields.get("agent"))
                .is_some_and(|name| newest_name.get(name.as_str()) == Some(&task_id));
            let mut task = resolve_one_task(
                task_id,
                root,
                event,
                agents,
                now,
                legacy_owner,
                acknowledged.contains(task_id),
                &mut lane_probe_cache,
            )?;
            let listed = event
                .effective_pane()
                .and_then(|pane| agents?.by_pane(pane));
            apply_ended_pane(&mut task, event.own_agent(listed));
            if let Some((config, binary)) = context {
                probe_task_prompt(&mut task, event, agents, config, binary);
            }
            Some(task)
        })
        .collect()
}

/// Adds what a task's own live pane says once the run has ended: the log
/// holds a blocked outcome, or the status file holds a token, readable or
/// not. A prompt that is open there still waits for the human. Otherwise an
/// open pane keeps the card of an acknowledged outcome on the board.
fn apply_ended_pane(task: &mut DispatchedTaskSnapshot, own: Option<&LiveAgent>) {
    let recorded = task.outcome == Some(TaskOutcome::Blocked);
    let Some(agent) = own.filter(|_| recorded || ended_unrecorded(task)) else {
        return;
    };
    if agent.status == "blocked" {
        task.live_status = Some(LiveAgentStatus::HerdrBlocked);
        add_state_note(task, "blocked on a prompt in its pane".to_string());
    } else if recorded {
        task.live_status = Some(if agent.status == "working" {
            LiveAgentStatus::Running
        } else {
            LiveAgentStatus::Stalled
        });
        add_state_note(task, "its pane is still open".to_string());
    }
}

/// Whether the status file holds a token that the log has no outcome for.
fn ended_unrecorded(task: &DispatchedTaskSnapshot) -> bool {
    matches!(
        task.live_status,
        Some(LiveAgentStatus::Unrecorded | LiveAgentStatus::Garbled)
    )
}

/// Puts `note` first: it is news about the pane, and a card has little room.
fn add_state_note(task: &mut DispatchedTaskSnapshot, note: String) {
    task.state_note = Some(match task.state_note.take() {
        Some(before) => format!("{note}, {before}"),
        None => note,
    });
}

/// The two roles Python's reference gives their own worktree and branch
/// (`roles.WRITING_ROLES`: Builder, Artisan — see
/// `AGENTS.md`'s new-name list). Mirrors `mv_state::tasks::is_writing_role`,
/// private to its own crate; duplicated here rather than exposed, the same
/// call this file already made for its own JSON reader (module doc) and
/// `herdr_binary`'s format string.
pub(super) fn is_writing_role(role: &str) -> bool {
    matches!(role, "fixer" | "builder" | "designer" | "artisan")
}

// Counts actual `git` spawns from `lane_porcelain` — a thread-local so
// parallel `#[test]` functions (cargo's default) never see each other's
// probes, since each test runs on its own OS thread. Test-only: this is
// the "counting fake" a real git runner seam does not exist for here
// (board-git-batch-builder.md's "existing git runner seam or a counting
// fake"), proving `resolve_tasks_with`'s per-project `LaneProbeCache`
// actually elides a repeat spawn rather than merely returning the same
// string by coincidence.
#[cfg(test)]
thread_local! {
    static LANE_GIT_PROBES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_lane_git_probe_count() {
    LANE_GIT_PROBES.with(|count| count.set(0));
}

#[cfg(test)]
pub(super) fn lane_git_probe_count() -> u32 {
    LANE_GIT_PROBES.with(std::cell::Cell::get)
}

// Counts calls into `mv_state::tasks::read_writer_status` from
// `resolve_one_task` — same thread-local-per-test shape as
// `LANE_GIT_PROBES` above, proving a task whose outcome is already
// recorded never pays for the lane/main-checkout status-file probe.
#[cfg(test)]
thread_local! {
    static STATUS_FILE_PROBES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_status_file_probe_count() {
    STATUS_FILE_PROBES.with(|count| count.set(0));
}

#[cfg(test)]
fn status_file_probe_count() -> u32 {
    STATUS_FILE_PROBES.with(std::cell::Cell::get)
}

/// Bound on one lane `git` call. Admission makes some of them under
/// `dispatch.lock`, so a hung one (a stuck filesystem, an fsmonitor that
/// never answers) must not hold that lock without limit.
const LANE_GIT_TIMEOUT: Duration = Duration::from_secs(30);

// Shortens [`LANE_GIT_TIMEOUT`] on the calling test's own thread, so a
// hung-git test does not wait out the real bound.
#[cfg(test)]
thread_local! {
    static TEST_LANE_GIT_TIMEOUT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(all(test, unix))]
pub(super) fn set_lane_git_timeout(timeout: Duration) {
    TEST_LANE_GIT_TIMEOUT.with(|slot| slot.set(Some(timeout)));
}

fn lane_git_timeout() -> Duration {
    #[cfg(test)]
    if let Some(timeout) = TEST_LANE_GIT_TIMEOUT.with(std::cell::Cell::get) {
        return timeout;
    }
    LANE_GIT_TIMEOUT
}

/// `git -C <dir> <args>` through the shared bounded runner, killed with its
/// process group after [`LANE_GIT_TIMEOUT`]. `Err` says why git gave no
/// answer; a non-zero exit is still `Ok`.
pub(super) fn bounded_git(
    dir: &Path,
    args: &[&str],
) -> Result<mv_engine::mv_herdr::envelope::CommandResult, String> {
    use mv_engine::mv_herdr::argv::HerdrCommand;
    use mv_engine::mv_herdr::error::HerdrError;

    let dir = dir
        .to_str()
        .ok_or_else(|| format!("git: non-UTF-8 path {}", dir.display()))?;
    let mut argv = vec!["git".to_string(), "-C".to_string(), dir.to_string()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let command = HerdrCommand {
        purpose: "git".into(),
        ..HerdrCommand::new(argv)
    };
    mv_engine::mv_herdr::run::run(&command, Some(lane_git_timeout())).map_err(|error| match error {
        // The runner's own text for these three talks about Herdr.
        HerdrError::MissingBinary { source, .. } | HerdrError::SpawnFailed { source, .. } => {
            format!("git: {source}")
        }
        HerdrError::Timeout { timeout_secs, .. } => {
            format!("git: no answer within {timeout_secs}s")
        }
        error => error.to_string(),
    })
}

/// `git status --porcelain` for a lane's own worktree directory, mirroring
/// `mv_state::tasks::lane_porcelain` (private to its crate, duplicated for
/// the same reason as `is_writing_role` above). `None` when the lane
/// directory is gone or git could not be read, a git that ran past
/// [`LANE_GIT_TIMEOUT`] included; [`lane_is_unreadable`] tells the two apart.
/// Spawns `git` every time it is called; callers that may ask
/// about the same lane more than once in a single board build (a lane
/// revisited by a later `--into` dispatch sharing the same branch) should
/// go through [`cached_lane_porcelain`] instead so the second ask costs a
/// map lookup, not a second subprocess — git's own status plumbing has no
/// way to answer for more than one worktree in a single invocation, so a
/// repeat ask of the *same* worktree is the only spawn this file can avoid.
fn lane_porcelain(root: &Path, lane_task_id: &str) -> Option<String> {
    let lane_root = mv_core::path::join(root, ".multiverse/worktrees").join(lane_task_id);
    if !lane_root.is_dir() {
        return None;
    }
    #[cfg(test)]
    LANE_GIT_PROBES.with(|count| count.set(count.get() + 1));
    // `--no-optional-locks`: never refresh the lane's index stat cache, so
    // this probe stays a pure read for `board --read-only` and `status`.
    let output = bounded_git(
        &lane_root,
        &["--no-optional-locks", "status", "--porcelain"],
    )
    .ok()?;
    output.ok().then_some(output.stdout)
}

/// One project's worth of [`lane_porcelain`] results, keyed by
/// `lane_task_id`, scoped to a single `resolve_tasks_with` call — the
/// unit of batching git's per-worktree status actually allows, since a
/// `git status` reads one worktree's own index and cannot answer for
/// several at once. Several historical task ids can name the same lane
/// (a task dispatched `--into` an existing lane keeps dispatching more
/// work into that same branch/worktree), and each one reaching the
/// UNRECORDED-done check below used to re-spawn `git` for a directory
/// this same pass had already read.
pub(super) type LaneProbeCache = HashMap<String, Option<String>>;

pub(super) fn cached_lane_porcelain(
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

/// Whether a `None` from [`cached_lane_porcelain`] means `git` gave no answer
/// for a lane that is still on disk, rather than a lane that is gone. One
/// `stat`, never another `git`.
fn lane_is_unreadable(root: &Path, lane_task_id: &str) -> bool {
    mv_core::path::join(root, ".multiverse/worktrees")
        .join(lane_task_id)
        .is_dir()
}

/// What's dirty in a lane, for the "done but lane has uncommitted
/// changes(...)" note — a narrowed `worktrees.DirtyDetail.describe()`:
/// modified/untracked counts plus up to three example paths, in the same
/// wording. Narrowed because it drops the trailing "N commits ahead",
/// which needs a merge-base lookup this function does not make.
fn describe_dirty(porcelain: &str) -> String {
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

/// Whether `task_id`'s own lane still holds uncommitted work, for a status
/// file that says `done` with no `event=result` confirming it yet — the
/// contradiction `board.py`'s `_dirty_done`/`_dirty_lane_detail` refuses to
/// paper over (critic finding 6: "dirty-done left IN PROGRESS"). `branch`
/// is the dispatch record's own `branch=` field — the lane a task
/// dispatched `--into` another one actually owns — falling back to
/// `task_id` itself when no dispatch record carried it. The lane's own
/// `.multiverse` audit state never counts — the same
/// [`mv_state::tasks::without_lane_state`] rule `tasks --reconcile`'s
/// gate applies, so the board and the reconcile gate agree (card
/// `20261219-b-1288cd`). A lane still on disk that `git` could not read is
/// [`DirtyDone::Unreadable`]: it is not known to be clean (card
/// `20261229-b-b74759`).
pub(super) fn dirty_lane_detail(
    root: &Path,
    role: &str,
    branch: Option<&str>,
    task_id: &str,
    lane_probe_cache: &mut LaneProbeCache,
) -> Option<DirtyDone> {
    if !is_writing_role(role) {
        return None;
    }
    let lane_task_id = branch
        .and_then(|b| b.strip_prefix("multiverse/"))
        .unwrap_or(task_id);
    let Some(porcelain) = cached_lane_porcelain(root, lane_task_id, lane_probe_cache) else {
        return lane_is_unreadable(root, lane_task_id).then_some(DirtyDone::Unreadable);
    };
    let porcelain = mv_state::tasks::without_lane_state(&porcelain);
    if porcelain.is_empty() {
        return None;
    }
    Some(DirtyDone::Uncommitted(describe_dirty(&porcelain)))
}

fn read_pane_visible(binary: &str, pane: &str) -> Option<String> {
    let output = run_herdr(
        mv_engine::mv_herdr::argv::agent_read(pane, Some("visible"), None),
        binary,
    )
    .ok()?;
    (output.returncode == 0).then_some(output.stdout)
}

fn probe_task_prompt(
    task: &mut DispatchedTaskSnapshot,
    events: &TaskEvents<'_>,
    agents: Option<&LiveAgentIndex<'_>>,
    config: &Config,
    binary: &str,
) {
    // Python's `cmd_board` (`cli.py:8674-8680`) only calls
    // `find_blocking_prompt` for `task.state in (RUNNING, STALLED)` — a
    // task Herdr already reports `blocked` is routed straight to the
    // BLOCKED column by `herdr_blocked` instead (a separate, pre-computed
    // set), never through this probe. Found via `conformance/diff_fuzz.py`
    // seed 50007 (an extra `agent read` for a herdr-blocked pane).
    // A run that ended is probed too, once its pane is known to be its own:
    // a prompt can still be open there.
    let ended = task.outcome.is_some() || ended_unrecorded(task);
    if !ended
        && !matches!(
            task.live_status,
            Some(LiveAgentStatus::Running | LiveAgentStatus::Stalled)
        )
    {
        return;
    }
    if task.agent.as_deref().is_none_or(str::is_empty) {
        return;
    }
    let Some(pane) = events.effective_pane() else {
        return;
    };
    let listed = agents.and_then(|agents| agents.by_pane(pane));
    let Some(current) = events.run_agent(listed) else {
        return;
    };
    if current.status == "working" {
        return;
    }
    if ended && (current.status == "blocked" || events.own_agent(Some(current)).is_none()) {
        return;
    }
    let Some(account) = config.accounts.get(&task.account) else {
        return;
    };
    let Some(text) = read_pane_visible(binary, pane) else {
        return;
    };
    // Card `20261122-b-97e7c2`: only the dialog region counts, so a codex
    // report quoting "trust and continue" above an idle composer is not a
    // live folder-trust dialog.
    let rule = if account.kind == "codex"
        && mv_engine::blocking_prompt::dialog_region(&text)
            .to_lowercase()
            .contains("trust and continue")
    {
        Some("codex_directory_trust_prompt".to_string())
    } else {
        mv_engine::blocking_prompt::classify_prompt(&text, &account.kind).map(|prompt| prompt.rule)
    };
    if let Some(rule) = rule {
        task.live_status = Some(LiveAgentStatus::PromptBlocked);
        set_prompt_note(task, ended, format!("blocked on prompt: {rule}"));
    } else if let Some(reason @ ("menu" | "approval dialog or menu")) =
        mv_engine::runner::attention_reason_for(&text, &account.kind)
    {
        // Card `20261226-b-d974d7`: an open AskUserQuestion picker can
        // still report idle/done, including approval-worded questions.
        // Reuse the vendor-aware detector on the same visible read so
        // the board shows it as BLOCKED.
        task.live_status = Some(LiveAgentStatus::PromptBlocked);
        set_prompt_note(
            task,
            ended,
            format!("blocked on prompt: {reason} (open picker)"),
        );
    } else if ended {
        // Its outcome already says more than a background job would.
    } else if account.kind == "claude"
        && matches!(current.status.as_str(), "idle" | "done")
        && mv_engine::sweep_nudges::waiting_on_shell(&text)
    {
        // Card `20261122-b-e98304`: Herdr reads this pane idle/done, but
        // its footer still shows a background shell or monitor running —
        // the lane is waiting on its own job, not stalled. Same pane read
        // as the prompt probe above; display only, like `workers`'s own
        // STATUS cell.
        task.live_status = Some(LiveAgentStatus::Running);
        task.state_note = Some(
            "waiting-on-shell: a background shell is still running \u{2014} not finished, \
             do not reclaim"
                .to_string(),
        );
    } else if account.kind == "antigravity"
        && matches!(current.status.as_str(), "idle" | "done")
        && mv_engine::sweep_nudges::waiting_on_agy_task(&text)
    {
        // Card `20261204-b-967102`: Herdr reads this pane idle/done, but
        // the screen still shows an agy background task running (`N
        // task(s)` in the footer, or a `● [HH:MM:SS] … running` line) —
        // the lane is waiting on its own job, not stalled. Same pane
        // read as the prompt probe above.
        task.live_status = Some(LiveAgentStatus::Running);
        task.state_note = Some(
            "waiting-on-task: a background task is still running \u{2014} not finished, \
             do not reclaim"
                .to_string(),
        );
    }
}

/// A prompt replaces the note of a lane that merely stalled at it. A run that
/// `ended` keeps its own note behind it: that reason is still true.
fn set_prompt_note(task: &mut DispatchedTaskSnapshot, ended: bool, note: String) {
    if !ended {
        task.state_note = None;
    }
    add_state_note(task, note);
}

fn resolve_title(root: &Path, task_id: &str, branch: Option<&str>) -> Option<String> {
    use std::io::Read;
    let relative = Path::new(".multiverse/tasks")
        .join(task_id)
        .join("brief.md");
    let mut reader = match mv_core::secure_open::open_regular(root, &relative, "brief") {
        Ok(reader) => reader,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let lane_id = branch
                .and_then(|b| b.strip_prefix("multiverse/"))
                .unwrap_or(task_id);
            let lane = mv_state::tasks::safe_lane_root(root, lane_id)?;
            mv_core::secure_open::open_regular(&lane, &relative, "brief").ok()?
        }
        Err(_) => return None,
    };
    let mut text = String::new();
    reader.read_to_string(&mut text).ok()?;
    let mut lines = text.lines().skip_while(|line| *line != "## Goal");
    lines.next()?;
    let line = lines.map(str::trim).find(|line| !line.is_empty())?;
    if line.starts_with('#') || line.starts_with("```") {
        return None;
    }
    Some(mv_board::layout::sanitize_title(line))
}

#[allow(clippy::too_many_arguments)]
fn resolve_one_task(
    task_id: &str,
    root: &Path,
    events: &TaskEvents<'_>,
    agents: Option<&LiveAgentIndex<'_>>,
    now: OffsetDateTime,
    legacy_owner: bool,
    acknowledged: bool,
    lane_probe_cache: &mut LaneProbeCache,
) -> Option<DispatchedTaskSnapshot> {
    let dispatch = events.dispatch;
    let role = dispatch
        .and_then(|r| r.fields.get("role").cloned())
        .unwrap_or_default();
    let account = dispatch
        .and_then(|r| r.fields.get("account").cloned())
        .unwrap_or_else(|| "-".to_string());
    let recorded_agent = dispatch.and_then(|r| r.fields.get("agent").cloned());
    // A kill between pane creation and `agent start` leaves only the
    // durable `event=pane` line, no `event=started` — falling back to it
    // here is what keeps that crash window reading as a live pane instead
    // of a lying AWAITING (card `20261118-b-c328a3` M2).
    let pane = events.effective_pane().filter(|p| !p.is_empty());
    let matched =
        events.run_agent(agents.and_then(|list| pane.and_then(|pane| list.by_pane(pane))));
    let branch = dispatch.and_then(|r| r.fields.get("branch").cloned());
    let dispatched_at = dispatch.and_then(|r| mv_core::time::parse_flexible(&r.when).ok());
    let started_at = events
        .started
        .and_then(|r| mv_core::time::parse_flexible(&r.when).ok());
    let finished_at = events
        .outcome
        .and_then(|record| mv_core::time::parse_flexible(&record.when).ok());
    let recorded_status = events.outcome.and_then(|r| r.fields.get("status").cloned());

    // A writer runs in its own worktree, so its status file lands at
    // `.multiverse/worktrees/<lane_task_id>/` under the project root, not
    // in the main checkout — the log alone never says which, so both
    // locations are checked, lane first (`tasks.py`'s `resolve`). Reusing
    // `mv_state::tasks::read_writer_status_verbose` (already `sweep`'s own
    // lane lookup, and the same reader `commands::tasks::build_rows` uses)
    // rather than reading `tasks_dir` directly — found via
    // `conformance/diff_fuzz.py` seed 50010, which left a writing role's
    // freshly-finished task reading STALLED instead of UNRECORDED because
    // only the main checkout's status file was ever consulted. The
    // `_verbose` reader (rather than plain `read_writer_status`) keeps a
    // garbled token distinct from silence — card `20261117-b-46b159`: the
    // terminal-only reader collapsed both to the same `None`, so the board
    // showed a corrupted write ("donedone") as plain RUNNING instead of
    // flagging it the way `tasks` already does.
    //
    // Only reached when `recorded_status` is `None`: every branch below
    // that fires on a `Some` (`"blocked"`'s own outcome, or the `_ =>
    // return None` for every other recorded terminal value) never reads
    // `status` at all, so probing the status file for an already-recorded
    // task bought nothing but two stat/open calls per historical task —
    // card `20261117-b-18fd71` item 1.
    let (status, unrecognized_status) = if recorded_status.is_none() {
        let lane_task_id = branch
            .as_deref()
            .and_then(|b| b.strip_prefix("multiverse/"))
            .unwrap_or(task_id);
        #[cfg(test)]
        STATUS_FILE_PROBES.with(|count| count.set(count.get() + 1));
        match mv_state::tasks::read_writer_status_verbose(
            root,
            mv_state::tasks::TaskRef {
                task_id,
                lane_task_id,
                launch_id: dispatch
                    .and_then(|r| r.fields.get("launch_id"))
                    .map(String::as_str),
            },
            started_at.or(dispatched_at),
        ) {
            mv_state::tasks::StatusRead::Terminal(status) => (Some(status), None),
            mv_state::tasks::StatusRead::Unrecognized(raw) => (None, Some(raw)),
            mv_state::tasks::StatusRead::Absent => (None, None),
        }
    } else {
        (None, None)
    };

    let limited_count = events.limited_count;

    // `board.py`'s `_state_elapsed`: "how long has this task held its
    // *current* state" — `finished_at` (when a terminal outcome exists)
    // or `dispatched_at` otherwise, never `started_at`. Using `started_at`
    // here (as this used to) keeps counting from the original dispatch's
    // own stamp even after a later `tasks --close-stranded`/`backlog done`
    // etc. records an outcome, so a task blocked moments ago read back with
    // years of elapsed time inherited from a stale fixture's dispatch —
    // found via `conformance/diff_fuzz.py` seed 50000. `_stale_pane_note`
    // is the one caller that still wants `started_at or dispatched_at`
    // (below); this is only the card's own displayed/sorted elapsed.
    let elapsed_at = finished_at.or(dispatched_at);
    let elapsed_seconds = elapsed_at.map(|at| (now - at).whole_seconds().max(0) as u64);
    let elapsed_text = elapsed_seconds
        .map(|seconds| compact_elapsed(seconds as i64))
        .unwrap_or_else(|| "?".to_string());
    let base_at = started_at.or(dispatched_at);

    let mut outcome = None;
    let mut state_note = None;
    let mut stale_pane_note = None;
    let mut live_status = None;
    let mut dirty_done_detail = None;

    if let Some(recorded) = recorded_status.as_deref() {
        match recorded {
            "blocked" => outcome = Some(TaskOutcome::Blocked),
            // "done"/"failed" are the only other tokens a specialist's own
            // status file can hold (`TaskStatus::parse`), but a human
            // correction (`tasks --supersede ... --status TEXT`) can record
            // any free text instead — e.g. `--status superseded`. Every one
            // of those non-"blocked" recorded values means the same thing
            // to the board: the task is settled, not still needing a
            // decision, so it leaves the active columns exactly like a
            // recorded `done`/`failed` outcome already did. Previously only
            // the literal `"done"`/`"failed"` strings matched here and
            // anything else (including `"superseded"`) fell through to the
            // `_ => {}` arm below, leaving `outcome`/`live_status` both
            // unset and the task fell back into IN PROGRESS with no
            // explanation (card 20261108-b-9140f8).
            _ => return None,
        }
    } else if let Some(raw) = unrecognized_status.as_deref() {
        // GARBLED, always ahead of the live-pane probe below: a status
        // file holding a token outside done/blocked/failed is never shown
        // as merely running, no matter what Herdr reports for the pane —
        // card `20261117-b-46b159`, consistent with `tasks`'s own
        // `classify` (`commands/tasks.rs`).
        live_status = Some(LiveAgentStatus::Garbled);
        let token = mv_board::layout::truncate(raw, 80);
        state_note = Some(format!(
            "status file holds an unrecognized value ('{token}'): neither empty (still running) \
             nor one of done/blocked/failed \u{2014} needs a look, not an assumption \
             either way. `--close-stranded` can record a terminal outcome for it."
        ));
    } else if let Some(status) = status {
        live_status = Some(LiveAgentStatus::Unrecorded);
        // UNRECORDED: a terminal status was written, but no `event=result`
        // confirms it yet.
        let still_working = matched.is_some_and(|agent| agent.status == "working");
        // `_dirty_done` only ever fires for a `done` status — Python's
        // `_dirty_lane_detail` gates on `recovered_status == DONE` first —
        // and never when the task's own pane is confirmed still running a
        // fix round (checked first, same order `tasks.py`'s own
        // `if ... elif (detail := _dirty_lane_detail(...)) ...` uses).
        if !still_working && status == TaskStatus::Done {
            dirty_done_detail =
                dirty_lane_detail(root, &role, branch.as_deref(), task_id, lane_probe_cache);
        }
        // `tasks.py`'s `resolve`: `live_agents is not None and task.pane and
        // task.pane not in live_agents.panes` — a herdr listing alone is not
        // "pane gone"; the recorded pane must be missing *from* that listing.
        // A pane that is still present (just not `working`) is the ordinary
        // "needs --reconcile" case below, same as when no listing exists at
        // all. Checking `agents.is_some()` alone wrongly called every
        // UNRECORDED task "pane gone" whenever Herdr was merely reachable —
        // found via `conformance/diff_fuzz.py` seed 50034, which also marked
        // the card as one its Nexus has to look at (`card::placement`).
        let pane_confirmed_gone = agents.is_some() && pane.is_some() && matched.is_none();
        state_note = match (
            still_working,
            dirty_done_detail.is_some(),
            pane_confirmed_gone,
        ) {
            (true, _, _) => Some(
                "unrecorded, but its pane is still working \u{2014} not --reconcile's".to_string(),
            ),
            // `dirty_done_detail` already carries the card's note on the
            // lane (`card::task_card`); a generic state note here would
            // just repeat it.
            (false, true, _) => None,
            (false, false, true) => Some(format!("pane gone, status {}", status.as_str())),
            (false, false, false) => Some("unrecorded, needs --reconcile".to_string()),
        };
    } else {
        // No status file: still actively dispatched (RUNNING/AWAITING/
        // STALLED).
        let legacy_live = pane.is_none()
            && legacy_owner
            && agents.is_some_and(|agents| {
                recorded_agent
                    .as_deref()
                    .is_some_and(|name| agents.has_name(name))
            });
        match (agents, matched) {
            (Some(_), _) if legacy_live => live_status = Some(LiveAgentStatus::Running),
            (None, _) => live_status = Some(LiveAgentStatus::Running),
            (Some(_), Some(agent))
                if !matches!(
                    agent.status.as_str(),
                    "idle" | "done" | "blocked" | "unknown"
                ) =>
            {
                // A healthy, working agent is never "possibly frozen" on
                // age alone — a Builder routinely runs for hours. Scout
                // 342332 finding 4's own age-only gate here (reverted by
                // the frozen-pane rework) flagged nearly every live lane;
                // the real signal (idle/done with no terminal status —
                // host-sleep's shape) lives in the arm below, where Herdr
                // actually reports the pane not working.
                live_status = Some(LiveAgentStatus::Running);
            }
            (Some(_), Some(agent)) => {
                live_status = Some(LiveAgentStatus::Stalled);
                state_note = Some("stalled, agent is live but not working".to_string());
                // Frozen-pane rework (Scout 342332 finding 4, reworked):
                // gate "possibly frozen" on a real signal, not age alone.
                // Signal (a) — Herdr reports the agent idle/done (ready
                // for input, not working) while no terminal status file
                // exists — is the host-sleep shape seen on 2026-11-17: an
                // idle prompt, no status, hours old. `blocked`/`unknown`
                // are left as plain "stalled": `blocked` is either routed
                // to HerdrBlocked below (when the recorded agent name
                // matches) or genuinely ambiguous with no recorded name,
                // and `unknown` proves nothing either way (`AgentState`'s
                // own doc comment). Reuses `mv_board::layout::
                // STALE_AFTER_MINUTES`, the same threshold the AWAITING
                // stale-pane check below already applies, rather than a
                // second number for the same kind of silence.
                if matches!(agent.status.as_str(), "idle" | "done") {
                    if let Some(at) = base_at {
                        let elapsed = now - at;
                        if elapsed > time::Duration::minutes(mv_board::layout::STALE_AFTER_MINUTES)
                        {
                            state_note = Some(format!(
                                "possibly frozen: agent reports {} with no status file for {} \
                                 \u{2014} not acted on; try `herdr agent prompt {}` or \
                                 `dispatch --into {task_id}`",
                                agent.status,
                                compact_elapsed(elapsed.whole_seconds().max(0)),
                                recorded_agent.as_deref().unwrap_or("<agent>"),
                            ));
                        }
                    }
                }
            }
            (Some(_), None) => {
                live_status = Some(LiveAgentStatus::Awaiting);
                state_note = Some("awaiting, no live agent".to_string());
                if pane.is_some() {
                    if let Some(at) = base_at {
                        let elapsed = now - at;
                        if elapsed > time::Duration::minutes(mv_board::layout::STALE_AFTER_MINUTES)
                        {
                            stale_pane_note = Some(format!(
                                "stale: pane gone {}",
                                compact_elapsed(elapsed.whole_seconds().max(0))
                            ));
                        }
                    }
                }
            }
        }
        // `board.py`'s `_split_dispatched`: a RUNNING/STALLED task whose own
        // *recorded* `agent=` name (not necessarily the pane this match just
        // looked at) is one Herdr currently reports `blocked` is routed to
        // BLOCKED outright, with no note (`_blocked_card` never calls
        // `_state_note`) — `t.agent and t.agent in herdr_blocked`. The
        // `and` matters: an old dispatch line with no `agent=` field (a
        // pre-`agent=` fixture, or any other reason the name was never
        // recorded) can never satisfy it, so that task stays STALLED/
        // IN PROGRESS even while its own live pane happens to read
        // `blocked` — found via `conformance/diff_fuzz.py` seed 50005,
        // which seeds exactly that shape of history.
        if matches!(
            live_status,
            Some(LiveAgentStatus::Running | LiveAgentStatus::Stalled)
        ) {
            let herdr_blocked = recorded_agent
                .as_deref()
                .is_some_and(|name| agents.is_some_and(|list| list.has_blocked_name(name)));
            if herdr_blocked {
                live_status = Some(LiveAgentStatus::HerdrBlocked);
                state_note = None;
            }
        }
    }

    let (corner_clock, corner_age) = match finished_at.or(dispatched_at) {
        Some(at) => card_corner_from_instant(at, now),
        None => (None, None),
    };
    let role = display_role(&role);

    Some(DispatchedTaskSnapshot {
        task_id: task_id.to_string(),
        title: dispatch
            .and_then(|r| r.fields.get("title"))
            .and_then(|title| JsonParser::parse(title))
            .and_then(|title| title.as_str().map(mv_board::layout::sanitize_title))
            .or_else(|| resolve_title(root, task_id, branch.as_deref())),
        role,
        account,
        elapsed_text,
        elapsed_seconds,
        limited_count,
        outcome,
        live_status,
        state_note,
        stale_pane_note,
        dirty_done_detail,
        acknowledged,
        corner_clock,
        corner_age,
        agent: recorded_agent,
    })
}

/// One project's finish-nudge claim map, loaded once per poll. Mirrors
/// `mv_state::nudge_memory::finish_nudge_already_sent` (14-day retention,
/// recorded tasks dropped) so the board does not re-read the JSON file
/// once per task.
fn finish_nudge_claims(
    root: &Path,
    recorded: &std::collections::BTreeSet<&str>,
) -> std::collections::BTreeSet<String> {
    let path = mv_core::path::join(root, ".multiverse/finish-nudge-memory.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return std::collections::BTreeSet::new();
    };
    let Ok(raw) = serde_json::from_str::<std::collections::BTreeMap<String, String>>(&text) else {
        return std::collections::BTreeSet::new();
    };
    let cutoff = now_utc() - time::Duration::days(14);
    raw.into_iter()
        .filter(|(task_id, sent_at)| {
            if recorded.contains(task_id.as_str()) {
                return false;
            }
            mv_core::time::parse_flexible(sent_at).is_ok_and(|observed| observed >= cutoff)
        })
        .map(|(task_id, _)| task_id)
        .collect()
}

/// Every backlog item in `root`'s own log, mapped onto the board's
/// snapshot shape. `split_backlog` (already real in `mv-board::card`)
/// does the `open`/`asked`/`done` column routing from here.
#[cfg(test)]
fn resolve_backlog(root: &Path, now: OffsetDateTime) -> Vec<BacklogItemSnapshot> {
    resolve_backlog_from(&backlog::read_items(root, false), now)
}

fn resolve_backlog_from(items: &[BacklogItem], now: OffsetDateTime) -> Vec<BacklogItemSnapshot> {
    let today = today_str(now);
    items
        .iter()
        .cloned()
        .enumerate()
        .map(|(order, item)| {
            let status = match item.state.as_str() {
                "asked" => BacklogStatus::Asked,
                "done" => BacklogStatus::Done,
                _ => BacklogStatus::Open,
            };
            let priority = match item.priority.as_str() {
                "P1" => 1,
                "P3" => 3,
                _ => 2,
            };
            let answered = backlog::answered(&item);
            let overdue = item.is_overdue(&today);
            let elapsed_seconds = mv_core::time::parse_flexible(&item.updated_at)
                .ok()
                .map(|at| (now - at).whole_seconds().max(0) as u64);
            let (corner_clock, corner_age) = card_corner_from_stamp(&item.updated_at, now);
            let role_hint = (!item.role.is_empty()).then(|| display_role(&item.role));
            BacklogItemSnapshot {
                id: item.item,
                title: item.title,
                priority,
                created_order: order as u64,
                due_text: (!item.due.is_empty()).then_some(item.due),
                overdue,
                role_hint,
                status,
                answered,
                elapsed_seconds,
                corner_clock,
                corner_age,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::commands::fleet_facts::read_orchestrator_pass;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;

    /// Card `20261110-b-e592db`: `LiveSource::load` reaches
    /// `mv_config::load::config_state_dir_from_env` internally, before a
    /// test can override the loaded `state_dir` field by hand — same
    /// failure mode `commands::dispatch`'s own `StateDirEnvGuard`
    /// (`dispatch.rs` line ~4272) exists to close. Wraps [`HerdrEnvGuard`]
    /// for the one process-wide lock, same shape as that guard, but takes
    /// the target directory explicitly (like `HerdrEnvGuard::set`) so
    /// `.load()` resolves `state_dir` to the same path a test would
    /// otherwise have to overwrite by hand afterward.
    #[cfg(unix)]
    struct StateDirEnvGuard {
        _herdr: HerdrEnvGuard,
        previous_state_dir: Option<std::ffi::OsString>,
        previous_plugin_state_dir: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl StateDirEnvGuard {
        fn set(path: &Path) -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let previous_state_dir = std::env::var_os("MULTIVERSE_STATE_DIR");
            let previous_plugin_state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR");
            let previous_config = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_STATE_DIR", path);
            std::env::set_var("HERDR_PLUGIN_STATE_DIR", path);
            std::env::remove_var("MULTIVERSE_CONFIG");
            Self {
                _herdr: herdr,
                previous_state_dir,
                previous_plugin_state_dir,
                previous_config,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for StateDirEnvGuard {
        fn drop(&mut self) {
            match self.previous_state_dir.take() {
                Some(value) => std::env::set_var("MULTIVERSE_STATE_DIR", value),
                None => std::env::remove_var("MULTIVERSE_STATE_DIR"),
            }
            match self.previous_plugin_state_dir.take() {
                Some(value) => std::env::set_var("HERDR_PLUGIN_STATE_DIR", value),
                None => std::env::remove_var("HERDR_PLUGIN_STATE_DIR"),
            }
            match self.previous_config.take() {
                Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                None => std::env::remove_var("MULTIVERSE_CONFIG"),
            }
        }
    }

    /// [`StateDirEnvGuard`]'s twin for forcing `MULTIVERSE_CONFIG` to the
    /// `.cargo/config.toml` sentinel rather than clearing it, so a
    /// `--config`-less `LiveSource::load` hits the sentinel refusal
    /// without touching cwd.
    struct ForbiddenConfigEnvGuard {
        _herdr: HerdrEnvGuard,
        previous: Option<std::ffi::OsString>,
    }

    impl ForbiddenConfigEnvGuard {
        fn set() -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let previous = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var(
                "MULTIVERSE_CONFIG",
                mv_config::load::FORBIDDEN_LIVE_CONFIG_SENTINEL,
            );
            Self {
                _herdr: herdr,
                previous,
            }
        }
    }

    impl Drop for ForbiddenConfigEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                None => std::env::remove_var("MULTIVERSE_CONFIG"),
            }
        }
    }

    /// Scout finding `20261117-scout-9077fc`#1: `LiveSource::load` used to
    /// map an unresolvable config path to `Failure::Operation` (exit 1),
    /// unlike `migrate.rs`/`review_policy.rs`'s identical failure. Revert-
    /// checked: this failed (`code 1`) while the mapping above was still
    /// `Operation`.
    #[test]
    fn an_unresolvable_config_path_is_needs_config_not_operation() {
        let _guard = ForbiddenConfigEnvGuard::set();
        let args = crate::args::command()
            .try_get_matches_from(["multiverse", "board"])
            .unwrap();
        let err = match LiveSource::load(args.subcommand_matches("board").unwrap()) {
            Ok(_) => panic!("expected the sentinel config path to be refused"),
            Err(err) => err,
        };
        assert_eq!(err.code(), 3);
        assert!(err
            .to_string()
            .contains("could not resolve the config path"));
    }

    #[test]
    fn json_parser_reads_the_agent_list_fixture_shape() {
        let text = r#"{"result": {"agents": [{"agent": "codex", "agent_status": "working", "name": "sandbox-scou-sb"}]}}"#;
        let value = JsonParser::parse(text).unwrap();
        let agents = value.get("result").unwrap().get("agents").unwrap();
        assert_eq!(agents.as_array().unwrap().len(), 1);
    }

    #[test]
    fn json_parser_reads_workspace_labels() {
        let text = r#"{"result": {"workspaces": [{"label": "sandbox"}, {"label": "widgets"}]}}"#;
        let value = JsonParser::parse(text).unwrap();
        assert_eq!(
            workspace_labels(&value).unwrap(),
            vec!["sandbox".to_string(), "widgets".to_string()]
        );
    }

    #[test]
    fn compact_elapsed_picks_the_right_unit() {
        assert_eq!(compact_elapsed(5), "5s");
        assert_eq!(compact_elapsed(125), "2m");
        assert_eq!(compact_elapsed(7_200), "2h");
    }

    // Unix only: the time zones come from zone files.
    #[cfg(unix)]
    #[test]
    fn card_corner_uses_system_local_timezone() {
        const CHILD: &str = "MV_BOARD_CORNER_TEST_CHILD";
        let Ok(zone) = std::env::var(CHILD) else {
            // Re-exec rather than change the environment of parallel tests.
            for zone in ["America/Los_Angeles", "Asia/Kolkata", "UTC0", "EST5"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "commands::board_data::tests::card_corner_uses_system_local_timezone",
                        "--test-threads",
                        "4",
                    ])
                    .env(CHILD, zone)
                    .env("TZ", zone)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "TZ={zone}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };
        assert_eq!(std::env::var("TZ").unwrap(), zone);
        let cases: &[(&str, &str, &str, &str)] = match zone.as_str() {
            "America/Los_Angeles" => &[
                (
                    "2025-01-15T20:04:00Z",
                    "2025-01-15T20:16:00Z",
                    "12:04",
                    "12m",
                ),
                // UTC midnight does not change the local calendar date.
                (
                    "2025-07-15T23:50:00Z",
                    "2025-07-16T00:10:00Z",
                    "16:50",
                    "20m",
                ),
                // Local midnight can fall within a single UTC date.
                (
                    "2025-07-16T06:50:00Z",
                    "2025-07-16T07:10:00Z",
                    "yday 23:50",
                    "20m",
                ),
                (
                    "2025-01-01T00:30:00Z",
                    "2025-01-03T10:00:00Z",
                    "Dec 31 2024",
                    "2d",
                ),
                (
                    "2024-12-29T10:00:00Z",
                    "2025-01-01T04:00:00Z",
                    "Dec 29",
                    "2d",
                ),
                // Each instant uses its own offset across DST transitions.
                (
                    "2025-03-09T09:30:00Z",
                    "2025-03-09T10:30:00Z",
                    "01:30",
                    "1h",
                ),
                (
                    "2025-11-02T07:30:00Z",
                    "2025-11-03T08:15:00Z",
                    "yday 00:30",
                    "1d",
                ),
            ],
            "Asia/Kolkata" => &[
                (
                    "2025-07-15T20:00:00Z",
                    "2025-07-16T00:00:00Z",
                    "01:30",
                    "4h",
                ),
                (
                    "2024-12-31T20:00:00Z",
                    "2025-01-03T00:00:00Z",
                    "Jan 1",
                    "2d",
                ),
                (
                    "2025-01-01T21:00:00+02:00",
                    "2025-01-01T20:00:00Z",
                    "00:30",
                    "1h",
                ),
                (
                    "2025-01-01T18:00:00Z",
                    "2025-01-01T21:00:00+02:00",
                    "yday 23:30",
                    "1h",
                ),
            ],
            "UTC0" => &[
                (
                    "2025-07-15T23:50:00Z",
                    "2025-07-16T00:10:00Z",
                    "yday 23:50",
                    "20m",
                ),
                (
                    "2025-07-15T20:00:00Z",
                    "2025-07-18T00:00:00Z",
                    "Jul 15",
                    "2d",
                ),
            ],
            "EST5" => &[(
                "2025-07-15T20:00:00Z",
                "2025-07-15T21:00:00Z",
                "15:00",
                "1h",
            )],
            other => panic!("unexpected timezone {other}"),
        };
        for &(when, now, clock, age) in cases {
            let now = mv_core::time::parse_flexible(now).unwrap();
            assert_eq!(
                card_corner_from_stamp(when, now),
                (Some(clock.into()), Some(age.into())),
                "TZ={zone}, when={when}, now={now}",
            );
        }
        let now = mv_core::time::parse_flexible("2025-07-16T00:10:00Z").unwrap();
        for unusable in ["", "invalid"] {
            assert_eq!(card_corner_from_stamp(unusable, now), (None, None));
        }
    }

    /// The build host's clock steps back about a second at a time, so a card
    /// written just before a render can be stamped just after it. That used
    /// to drop the corner and leave a bare `+----+` top border.
    #[test]
    fn card_corner_clamps_a_stamp_ahead_of_the_clock_to_zero_age() {
        let now = mv_core::time::parse_flexible("2025-07-15T12:00:30Z").unwrap();
        let (clock, age) = card_corner_from_stamp("2025-07-15T12:00:31Z", now);
        let (clock_at_now, _) = card_corner_from_stamp("2025-07-15T12:00:30Z", now);
        assert!(clock.is_some());
        assert_eq!(clock, clock_at_now);
        assert_eq!(age.as_deref(), Some("0m"));
    }

    /// Reproduces the card's own repro: a board render used to spawn `date`
    /// up to twice per card (once for the card's instant, once for `now`),
    /// so rendering thousands of cards spawned thousands of processes. This
    /// puts a counting stub ahead of the real `date` on `PATH` and renders
    /// 500 cards spanning ~4 years of distinct hours; the stub must see at
    /// most a constant, small number of calls regardless of card count.
    /// Reverting `card_corner_local_time` to spawn `date` per call fails
    /// this (it would record ~1000 calls, one or two per card).
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn card_corner_rendering_does_not_spawn_a_process_per_card() {
        const CHILD: &str = "MV_BOARD_CORNER_SPAWN_TEST_CHILD";
        let Ok(counter_path) = std::env::var(CHILD) else {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().unwrap();
            let counter_path = dir.path().join("date-calls");
            let stub_path = dir.path().join("date");
            std::fs::write(
                &stub_path,
                format!(
                    "#!/bin/sh\necho called >> \"{}\"\nexec /bin/date \"$@\"\n",
                    counter_path.display()
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&stub_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&stub_path, perms).unwrap();

            let path = std::env::var("PATH").unwrap_or_default();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::board_data::tests::card_corner_rendering_does_not_spawn_a_process_per_card",
                    "--test-threads",
                    "4",
                ])
                .env(CHILD, counter_path.to_str().unwrap())
                .env("PATH", format!("{}:{}", dir.path().display(), path))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            let calls = std::fs::read_to_string(&counter_path)
                .map(|text| text.lines().count())
                .unwrap_or(0);
            assert!(
                calls <= 2,
                "expected O(1) process spawns for 500 cards, got {calls}"
            );
            return;
        };
        let counter_path = PathBuf::from(counter_path);

        let start = mv_core::time::parse_flexible("2000-01-01T00:00:00+00:00").unwrap();
        let now = start + time::Duration::hours(500 * 73 + 24);
        for i in 0..500i64 {
            let when = mv_core::time::format_seconds_utc(start + time::Duration::hours(i * 73));
            card_corner_from_stamp(&when, now);
        }
        // Leave the counter file's absence/presence to the parent process
        // to assert on; this child only needs to exit 0 having rendered.
        let _ = counter_path;
    }

    #[test]
    fn format_reset_eta_keeps_hours_and_minutes() {
        assert_eq!(format_reset_eta(0), "under 1m");
        assert_eq!(format_reset_eta(59), "under 1m");
        assert_eq!(format_reset_eta(60), "1m");
        assert_eq!(format_reset_eta(2 * 3_600 + 10 * 60), "2h10m");
        assert_eq!(format_reset_eta(2 * 3_600), "2h");
        assert_eq!(format_reset_eta(5 * 86_400 + 8 * 3_600), "5d8h");
        assert_eq!(format_reset_eta(5 * 86_400), "5d");
    }

    #[test]
    fn fenced_board_detail_matches_python_manual_reset_eta() {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let status = breaker::BreakerStatus {
            open: true,
            reset_at: Some(now + time::Duration::hours(2) + time::Duration::minutes(10)),
            rule: Some("weekly".into()),
            kind: Some("weekly".into()),
            vendor: Some("codex".into()),
            caller: None,
            evidence_path: None,
            manual: true,
            gauge_would_reopen: false,
            half_open: false,
            trial_task_id: None,
        };
        assert_eq!(
            fenced_board_detail(&status, now),
            "(manual) resets in 2h10m"
        );
    }

    #[test]
    fn fenced_board_detail_names_a_budget_trip_as_out_of_credits() {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let reset = now.replace_year(breaker::NO_AUTOMATIC_RESET_YEAR).unwrap();
        let status = breaker::BreakerStatus {
            open: true,
            reset_at: Some(reset),
            rule: None,
            kind: Some("budget".into()),
            vendor: None,
            caller: None,
            evidence_path: None,
            manual: false,
            gauge_would_reopen: false,
            half_open: false,
            trial_task_id: None,
        };
        assert_eq!(
            fenced_board_detail(&status, now),
            "needs human (out of credits)"
        );
    }

    #[test]
    fn format_tokens_24h_picks_the_right_scale() {
        assert_eq!(format_tokens_24h(999), "999");
        assert_eq!(format_tokens_24h(1_500), "1.5K");
        assert_eq!(format_tokens_24h(2_500_000), "2.5M");
    }

    #[test]
    fn claude_tokens_24h_sums_every_jsonl_under_projects_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("projects").join("some-project");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("session.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp_ms":200,"message":{"usage":{"input_tokens":3}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), false),
            Some(18)
        );
    }

    #[test]
    fn claude_tokens_24h_is_none_without_a_projects_directory() {
        let dir = tempfile::tempdir().unwrap();
        let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), false),
            None
        );
    }

    // Unix only: it runs a Unix command.
    #[cfg(unix)]
    #[test]
    fn claude_tokens_24h_skips_jsonl_older_than_24h() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("projects").join("some-project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let path = project_dir.join("session.jsonl");
        let now = now_utc();
        let ts_ms = now.unix_timestamp() * 1000;
        std::fs::write(
            &path,
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}}}\n"
            ),
        )
        .unwrap();
        let status = std::process::Command::new("touch")
            .args(["-t", "202001010000", path.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success(), "touch -t to age the jsonl mtime");
        let state_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), false),
            Some(0)
        );
    }

    #[test]
    fn claude_tokens_24h_reads_from_cache_rather_than_disk_on_an_unchanged_file() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("projects").join("some-project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let path = project_dir.join("session.jsonl");
        let original = concat!(
            r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n",
        );
        std::fs::write(&path, original).unwrap();
        let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
        let state_dir = tempfile::tempdir().unwrap();

        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), false),
            Some(15)
        );
        assert!(claude_token_cache_path(state_dir.path(), dir.path().to_str().unwrap()).is_file());

        // Same byte length, same digit counts, different sum (108, not
        // 15) — then the mtime is forced back to its pre-edit value so the
        // file's `(size, mtime)` identity is unchanged. A correct cache
        // hit answers from the cached pairs and still reports 15; only a
        // cache miss (a full re-read) would see 108.
        let replaced = concat!(
            r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":99,"output_tokens":9}}}"#,
            "\n",
        );
        assert_eq!(original.len(), replaced.len());
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, replaced).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );

        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), false),
            Some(15)
        );
    }

    #[test]
    fn codex_tokens_24h_sums_every_jsonl_under_sessions_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions").join("2026").join("11");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("rollout.jsonl"),
            concat!(
                r#"{"type":"event_msg","payload":{"info":{"total_token_usage":{"input_tokens":10,"output_tokens":2}}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"info":{"total_token_usage":{"input_tokens":40,"output_tokens":9}}}}"#,
                "\n",
            ),
        )
        .unwrap();
        // A freshly written file's mtime is "now," so this exercises the
        // real last-24h window rather than a fixed past instant.
        let now = now_utc();
        assert_eq!(
            codex_tokens_24h(dir.path().to_str().unwrap(), now),
            Some(49)
        );
    }

    #[test]
    fn codex_tokens_24h_is_none_without_a_sessions_directory() {
        let dir = tempfile::tempdir().unwrap();
        let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
        assert_eq!(codex_tokens_24h(dir.path().to_str().unwrap(), now), None);
    }

    #[test]
    fn seats_snapshot_counts_only_recognized_workers() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = crate::commands::load_config_str(
            &format!(
                "[accounts.seat]\nkind = \"codex\"\nshort = \"cx\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = {0:?}\npool = \"codex:test\"\n[projects.sandbox]\npath = {0:?}\n[projects.sandbox.chains]\nscout = [\"seat\"]\n",
                root.to_str().unwrap(),
            ),
            Path::new("config.toml"),
        ).unwrap();
        let source = live_source(config, &root);
        let mut agents = vec![LiveAgent {
            pane_id: "w1:p1".into(),
            name: "sandbox-worker-cx".into(),
            status: "working".into(),
        }];
        let (empty, warning) = source.seats_snapshot(Some(&agents));
        assert_eq!(warning, None);
        assert_eq!(empty.live_agents, Some(0));
        assert_eq!(empty.working, Some(0));
        assert!(empty.unrecognized.is_empty());
        agents.push(LiveAgent {
            pane_id: "w1:p2".into(),
            name: "sandbox-scou-cx".into(),
            status: "working".into(),
        });
        let (snapshot, warning) = source.seats_snapshot(Some(&agents));
        assert_eq!(warning, None);
        assert_eq!(snapshot.live_agents, Some(1));
        assert_eq!(snapshot.working, Some(1));
    }

    #[test]
    fn seat_open_count_matches_a_dedup_suffixed_name() {
        let agents = [
            LiveAgent {
                pane_id: String::new(),
                name: "mv-builder-cx-2".into(),
                status: "working".into(),
            },
            LiveAgent {
                pane_id: String::new(),
                name: "mv-critic-cxl".into(),
                status: "idle".into(),
            },
        ];
        assert_eq!(super::super::fleet_facts::seat_open_count(&agents, "cx"), 1);
        assert_eq!(super::super::fleet_facts::seat_open_count(&agents, "cl"), 0);
    }

    #[test]
    fn terminal_safety_board_scope_header() {
        let dirty = "visible\x1b]52;c;secret\x07\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\x1b[2J\x1b[4A\x07\u{9b}2J\0\nnext";
        let project = Project {
            lane_remote: None,
            production_hosts: Vec::new(),
            name: dirty.into(),
            path: mv_config::placeholder::MaybePlaceholder::parse("/tmp"),
            chains: Default::default(),
            short: None,
            lane_setup: None,
            min_slots: 0,
            max_slots: None,
            autostart: true,
            previous_names: Vec::new(),
        };
        for projects in [vec![project.clone()], vec![project.clone(), project]] {
            let header = scope_header(&projects);
            assert!(header.chars().all(|c| !c.is_control()), "{header:?}");
            assert!(header.contains("visiblelink"), "{header:?}");
            assert!(header.contains("\\nnext"), "{header:?}");
            assert!(!header.contains("secret"), "{header:?}");
        }
    }

    #[test]
    fn scope_header_names_a_single_project_only() {
        let project = Project {
            lane_remote: None,
            production_hosts: Vec::new(),
            name: "sandbox".into(),
            path: mv_config::placeholder::MaybePlaceholder::parse("/tmp/sandbox"),
            chains: Default::default(),
            short: None,
            lane_setup: None,
            min_slots: 0,
            max_slots: None,
            autostart: true,
            previous_names: Vec::new(),
        };
        assert_eq!(
            scope_header(&[project]),
            "project: sandbox only (one-project view; --all for the fleet)"
        );
    }

    #[test]
    fn scope_header_lists_several_projects() {
        let project = |name: &str| Project {
            lane_remote: None,
            production_hosts: Vec::new(),
            name: name.into(),
            path: mv_config::placeholder::MaybePlaceholder::parse("/tmp"),
            chains: Default::default(),
            short: None,
            lane_setup: None,
            min_slots: 0,
            max_slots: None,
            autostart: true,
            previous_names: Vec::new(),
        };
        assert_eq!(
            scope_header(&[project("alpha"), project("bravo")]),
            "projects: alpha, bravo"
        );
    }

    #[test]
    fn project_short_falls_back_to_the_project_name_when_unconfigured() {
        let project = Project {
            lane_remote: None,
            production_hosts: Vec::new(),
            name: "Multi-Word".into(),
            path: mv_config::placeholder::MaybePlaceholder::parse("/tmp"),
            chains: Default::default(),
            short: None,
            lane_setup: None,
            min_slots: 0,
            max_slots: None,
            autostart: true,
            previous_names: Vec::new(),
        };
        assert_eq!(project_short(&project), "Multi-Word");
    }

    #[test]
    fn project_short_prefers_the_configured_value() {
        let mut project = Project {
            lane_remote: None,
            production_hosts: Vec::new(),
            name: "sandbox".into(),
            path: mv_config::placeholder::MaybePlaceholder::parse("/tmp"),
            chains: Default::default(),
            short: None,
            lane_setup: None,
            min_slots: 0,
            max_slots: None,
            autostart: true,
            previous_names: Vec::new(),
        };
        project.short = Some("sbx".into());
        assert_eq!(project_short(&project), "sbx");
    }

    fn task_dir(root: &Path, task_id: &str) -> PathBuf {
        let dir = root.join(".multiverse/tasks").join(task_id);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Removed on drop, including on panic (card `20261115-b-3e0fde`: the
    /// plain `PathBuf` this replaced only cleaned up on each test's own
    /// trailing `remove_dir_all` call, so an earlier assertion failure left
    /// it behind in `TMPDIR`). `Deref`s to `Path` so every existing call
    /// site keeps reading `&root`/`root.join(...)` unchanged.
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

    fn temp_project(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "mv-cli-board-data-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn an_unrecorded_terminal_status_with_no_live_agents_gets_the_generic_note() {
        let root = temp_project("unrecorded-no-herdr");
        let task_id = "20250101-librarian-dddddd";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=librarian\taccount=old-seat\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        // The recorded `role=librarian` is a legacy on-disk key; the card
        // footer shows its current config key, `archivist` — see
        // `display_role_never_title_cases_a_current_config_key`.
        assert_eq!(task.role, "archivist");
        assert_eq!(task.account, "old-seat");
        assert_eq!(
            task.state_note.as_deref(),
            Some("unrecorded, needs --reconcile")
        );
        assert!(task.outcome.is_none());
    }

    /// `conformance/diff_fuzz.py` seed 50034: a herdr listing that is merely
    /// reachable is not "pane gone" — the recorded pane must be missing
    /// *from* that listing. A done-but-unrecorded task whose pane is still
    /// listed (just not `working`, e.g. `done`) is the ordinary "needs
    /// --reconcile" case, same as when Herdr cannot be reached at all; it
    /// must not read as "pane gone, status done" (which also sends its
    /// Nexus to look, `card::placement`) just because *some*
    /// agent list came back.
    #[test]
    fn an_unrecorded_done_task_whose_pane_is_still_listed_needs_reconcile_not_pane_gone() {
        let root = temp_project("unrecorded-pane-still-listed");
        let task_id = "20261105-scout-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat-a\n\
                 2026-11-05T00:00:01Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let parsed = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sandbox-scou-ex","agent_status":"done"}]}}"#,
        )
        .unwrap();

        let tasks = resolve_tasks(&root, Some(&parsed), now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].state_note.as_deref(),
            Some("unrecorded, needs --reconcile")
        );
    }

    /// The pane-confirmed-gone counterpart to the test above: the same
    /// done-but-unrecorded task, but its recorded pane is genuinely absent
    /// from a reachable listing. This is the one case `state_note` must
    /// still call "pane gone", so its Nexus still has to look at it
    /// (`card::placement`, critic finding 6).
    #[test]
    fn an_unrecorded_done_task_whose_pane_is_confirmed_gone_still_reports_pane_gone() {
        let root = temp_project("unrecorded-pane-confirmed-gone");
        let task_id = "20261105-scout-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat-a\n\
                 2026-11-05T00:00:01Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let parsed = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p2","name":"sandbox-other","agent_status":"idle"}]}}"#,
        )
        .unwrap();

        let tasks = resolve_tasks(&root, Some(&parsed), now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].state_note.as_deref(),
            Some("pane gone, status done")
        );
    }

    /// Card `20261117-b-46b159`: `tasks` already flags an unrecognized
    /// status token (card `20261117-b-437eeb`) as `garbled`, but the board
    /// still read the status file through the terminal-only
    /// `read_writer_status` and showed the same task as plain RUNNING. A
    /// corrupted write ("donedone") must never render as running just
    /// because the pane is still reported live and working under its own
    /// dispatched agent name — the exact case neither `--reconcile` nor
    /// `--close-stranded` could ever force a decision on before card
    /// `20261117-b-437eeb`'s fix. Revert check: swap
    /// `read_writer_status_verbose` back for `read_writer_status` in
    /// `resolve_one_task` and this test fails (`live_status` reads
    /// `Running`, not `Garbled`).
    #[test]
    fn a_garbled_status_is_never_shown_as_running_even_with_a_live_same_agent_pane() {
        let root = temp_project("garbled-status-live-pane");
        let task_id = "20261117-builder-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "donedone").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-17T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=builder\tagent=sb-build-cx\n\
                 2026-11-17T00:00:01Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sb-build-cx","agent_status":"working"}]}}"#,
        )
        .unwrap();

        let tasks = resolve_tasks(&root, Some(&agents), now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].live_status, Some(LiveAgentStatus::Garbled));
        assert!(tasks[0].outcome.is_none());
        let note = tasks[0]
            .state_note
            .as_deref()
            .expect("a garbled task always carries a note");
        assert!(note.contains("donedone"), "note was: {note}");

        assert_eq!(
            placement(&tasks[0]),
            Placement::NeedsNexus,
            "garbled must read as needing a look, not running"
        );
    }

    /// Card `20261118-b-c328a3` M2: a kill between pane creation and
    /// `agent start` leaves only `event=pane` recorded, no `event=
    /// started` — but Herdr still lists that pane live under the
    /// dispatched agent. `resolve_one_task` used to read `events.started`
    /// alone for `pane`, so this crash-window lane fell back to AWAITING
    /// even while the agent was live and working. The listing deliberately
    /// has no name for the live agent: the recorded `agent=sb-build-cx`
    /// would let `legacy_owner`'s agent-name fallback (`board_data.rs`'s own
    /// `legacy_live`, which only ever fires when `pane.is_none()`) mask a
    /// missing pane fallback and paper over this test, and any other name
    /// would make it somebody else's pane. Revert check: drop the
    /// `events.pane` fallback in `resolve_one_task` and this fails
    /// (`live_status` reads `Awaiting`, not `Running`).
    #[test]
    fn a_crash_window_lane_with_only_event_pane_reads_as_running_not_awaiting() {
        let root = temp_project("crash-window-event-pane-only");
        let task_id = "20261118-builder-abcdef";
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-18T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=builder\tagent=sb-build-cx\n\
                 2026-11-18T00:00:01Z\tevent=pane\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","agent_status":"working"}]}}"#,
        )
        .unwrap();

        let tasks = resolve_tasks(&root, Some(&agents), now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].live_status, Some(LiveAgentStatus::Running));
    }

    /// `conformance/diff_fuzz.py` seed 50010: a writing role's status file
    /// lands in its own lane worktree (`.multiverse/worktrees/<task_id>/`),
    /// never the main checkout — the one place this file ever wrote before
    /// `read_writer_status`'s lane-first lookup landed, a task whose agent
    /// had already finished and written `done` to its lane still read
    /// STALLED instead of UNRECORDED, because the main checkout's
    /// `.multiverse/tasks/<task_id>/status` was never written at all.
    #[test]
    fn an_unrecorded_status_written_only_to_the_lane_worktree_is_found() {
        let root = temp_project("unrecorded-status-in-lane-worktree");
        let task_id = "20261105-builder-abcdef";
        let lane_status_dir = root
            .join(".multiverse/worktrees")
            .join(task_id)
            .join(".multiverse/tasks")
            .join(task_id);
        init_git_lane(&root.join(".multiverse/worktrees").join(task_id));
        std::fs::create_dir_all(&lane_status_dir).unwrap();
        std::fs::write(lane_status_dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n\
                 2026-11-05T00:00:01Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let parsed = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sandbox-buil-ex","agent_status":"unknown"}]}}"#,
        )
        .unwrap();

        let tasks = resolve_tasks(&root, Some(&parsed), now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].state_note.as_deref(),
            Some("unrecorded, needs --reconcile")
        );
        assert!(tasks[0].outcome.is_none());
    }

    /// `conformance/diff_fuzz.py` seed 50034: Python's `_task_card`/
    /// `_backlog_card` print the stored role verbatim, never title-cased —
    /// so a freshly dispatched task whose log already carries the current,
    /// lowercase config key must render exactly that, not `Role::
    /// display_name()`'s capitalized form. A legacy on-disk key maps to
    /// its current config key instead of rendering verbatim, so the
    /// board never shows a retired role name.
    #[test]
    fn display_role_never_title_cases_a_current_config_key() {
        assert_eq!(display_role("scout"), "scout");
        assert_eq!(display_role("builder"), "builder");
        // Legacy on-disk keys render as their current config key — see
        // `an_unrecorded_terminal_status_with_no_live_agents_gets_the_
        // generic_note` for the end-to-end version of this.
        assert_eq!(display_role("librarian"), "archivist");
        assert_eq!(display_role("fixer"), "builder");
        assert_eq!(display_role("orchestrator"), "nexus");
        // A string that is neither a current nor a legacy key renders
        // verbatim.
        assert_eq!(display_role("archaeologist"), "archaeologist");
    }

    #[test]
    fn a_recorded_done_outcome_drops_the_task_entirely() {
        let root = temp_project("recorded-done");
        let task_id = "20261102-builder-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n\
                 2026-11-02T00:05:00+00:00\tevent=result\ttask={task_id}\tstatus=done\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert!(tasks.is_empty());
    }

    /// Card `20261108-b-9140f8`: `tasks <project> --supersede <id> --status
    /// superseded ...` recorded a blocked task's outcome corrected to the
    /// free-text status `superseded` (not one of the three tokens a
    /// specialist's own status file ever holds). `tasks` read that
    /// correction fine, but the board fell through to its `_ => {}` arm —
    /// no outcome, no live status — and the task reappeared in IN PROGRESS
    /// instead of leaving the active columns the way a recorded `done`/
    /// `failed` outcome already does.
    #[test]
    fn a_superseded_outcome_drops_the_task_like_done_or_failed() {
        let root = temp_project("recorded-superseded");
        let task_id = "20261102-builder-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "blocked").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n\
                 2026-11-02T00:05:00+00:00\tevent=result\ttask={task_id}\tstatus=blocked\n\
                 2026-11-02T00:10:00+00:00\tevent=supersede\ttask={task_id}\tsupersedes=2\t\
                 supersedes_when=2026-11-02T00:05:00+00:00\tstatus=superseded\tstate=recorded\treason=closed\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert!(tasks.is_empty());
    }

    #[test]
    fn a_recorded_blocked_outcome_renders_with_no_note() {
        let root = temp_project("recorded-blocked");
        let task_id = "20261102-builder-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "blocked").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n\
                 2026-11-02T00:05:00+00:00\tevent=result\ttask={task_id}\tstatus=blocked\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].outcome, Some(TaskOutcome::Blocked));
        assert!(tasks[0].state_note.is_none());
    }

    /// `Placement` of the one task whose dispatch, start in `w1:p1` and
    /// further `events` make up the log, with `listed` agents as `(pane,
    /// name, status)`.
    fn placed_with(
        root: &Path,
        status: &str,
        events: &[&str],
        listed: &[(&str, &str, &str)],
    ) -> (Placement, Option<String>) {
        let task_id = "20261102-builder-abcdef";
        std::fs::write(task_dir(root, task_id).join("status"), status).unwrap();
        let mut log = format!(
            "2026-11-02T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat-a\tagent=sb-scou-cx\n\
             2026-11-02T00:00:01Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
        );
        for event in events {
            let event = event.replace("TASK", task_id);
            log.push_str(&format!("2026-11-02T00:05:00Z\tevent={event}\n"));
        }
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();
        let agents: Vec<LiveAgent> = listed
            .iter()
            .map(|(pane_id, name, status)| LiveAgent {
                pane_id: (*pane_id).into(),
                name: (*name).into(),
                status: (*status).into(),
            })
            .collect();
        let tasks = resolve_tasks(root, Some(&agents), now_utc());
        let task = tasks.iter().find(|task| task.task_id == task_id).unwrap();
        (placement(task), task.state_note.clone())
    }

    const BLOCKED_LINE: &str = "result\ttask=TASK\tstatus=blocked";
    /// The first outcome is line 3: dispatch, start, outcome.
    const SEEN_LINE: &str = "acknowledged\ttask=TASK\tacknowledges=3";

    /// Card `20261229-b-2849eb`: from the log to the column. Revert: take any
    /// acknowledgement of the task for one of its newest outcome, and the
    /// third case reads `Acknowledged`.
    #[test]
    fn an_outcome_counts_as_acknowledged_only_until_the_next_one() {
        let root = temp_project("acknowledged-outcomes");
        for (events, expected) in [
            (&[BLOCKED_LINE][..], Placement::NeedsNexus),
            (&[BLOCKED_LINE, SEEN_LINE][..], Placement::Acknowledged),
            (
                &[BLOCKED_LINE, SEEN_LINE, BLOCKED_LINE][..],
                Placement::NeedsNexus,
            ),
        ] {
            let (found, note) = placed_with(&root, "blocked", events, &[]);
            assert_eq!(found, expected, "{events:?}");
            assert_eq!(note, None, "{events:?}");
            let listed = acknowledged_outcomes(&root, Some(&[]));
            assert_eq!(
                listed.len(),
                usize::from(expected == Placement::Acknowledged),
                "`tasks --acknowledged` must list what the board counts: {events:?}"
            );
        }
    }

    /// Revert: skip `apply_ended_pane`, and the first two cases are counted
    /// away while their pane is open; skip the checks in `own_agent`, and a
    /// pane id somebody else has now keeps an old outcome on the board.
    #[test]
    fn an_acknowledged_outcome_keeps_its_card_while_its_own_pane_is_live() {
        let root = temp_project("acknowledged-live-pane");
        let seen = [BLOCKED_LINE, SEEN_LINE];
        let place = |events: &[&str], listed: &[(&str, &str, &str)]| {
            placed_with(&root, "blocked", events, listed)
        };
        assert_eq!(
            place(&seen, &[("w1:p1", "sb-scou-cx", "blocked")]),
            (
                Placement::Blocked,
                Some("blocked on a prompt in its pane".into())
            )
        );
        assert_eq!(
            place(&seen, &[("w1:p1", "sb-scou-cx", "idle")]),
            (Placement::InProgress, Some("its pane is still open".into()))
        );
        let gone = (Placement::Acknowledged, None);
        assert_eq!(place(&seen, &[("w1:p1", "other-scou-cx", "blocked")]), gone);
        assert_eq!(place(&seen, &[("w1:p2", "sb-scou-cx", "blocked")]), gone);
        let reused = [
            BLOCKED_LINE,
            SEEN_LINE,
            "started\ttask=20261103-scout-bbbbbb\tpane=w1:p1",
        ];
        assert_eq!(place(&reused, &[("w1:p1", "sb-scou-cx", "blocked")]), gone);
    }

    /// Card `20261230-b-f84818`. Revert: match by pane id alone in
    /// `resolve_one_task`, and a run without an outcome shows the state of
    /// whoever has its old pane id now.
    #[test]
    fn an_unfinished_run_never_shows_the_state_of_another_agent_in_its_old_pane() {
        const LATER: &str =
            "2026-11-02T01:00:00Z\tevent=started\ttask=20261102-scout-bbbbbb\tpane=w1:p1\n";
        let task_id = "20261102-scout-aaaaaa";
        let resolved = |status: Option<&str>, later: &str, name: &str, state: &str| {
            let root = temp_project("unfinished-reused-pane");
            let dir = task_dir(&root, task_id);
            if let Some(status) = status {
                std::fs::write(dir.join("status"), status).unwrap();
            }
            std::fs::write(
                root.join(".multiverse/routing.log"),
                format!(
                    "2026-11-02T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat-a\tagent=sb-scou-cx\n\
                     2026-11-02T00:00:01Z\tevent=started\ttask={task_id}\tpane=w1:p1\n{later}"
                ),
            )
            .unwrap();
            let agents = [LiveAgent {
                pane_id: "w1:p1".into(),
                name: name.into(),
                status: state.into(),
            }];
            let tasks = resolve_tasks(&root, Some(&agents), now_utc());
            let task = tasks.iter().find(|task| task.task_id == task_id).unwrap();
            (task.live_status, task.state_note.clone())
        };
        let gone = (
            Some(LiveAgentStatus::Awaiting),
            Some("awaiting, no live agent".to_string()),
        );
        let running = (Some(LiveAgentStatus::Running), None);
        assert_eq!(resolved(None, "", "sb-scou-cx", "working"), running);
        assert_eq!(resolved(None, "", "", "working"), running);
        for state in ["working", "idle", "blocked"] {
            assert_eq!(resolved(None, "", "sb-buil-cx", state), gone, "{state}");
            // The same name again: only the later start tells them apart.
            assert_eq!(resolved(None, LATER, "sb-scou-cx", state), gone, "{state}");
        }
        assert_eq!(
            resolved(Some("done"), "", "sb-buil-cx", "working"),
            (
                Some(LiveAgentStatus::Unrecorded),
                Some("pane gone, status done".to_string())
            )
        );
    }

    /// A finished run whose own pane still shows a prompt waits for the
    /// human, and its card keeps the other reason too.
    #[test]
    fn a_prompt_in_the_pane_of_a_finished_run_is_in_blocked() {
        let root = temp_project("ended-at-prompt");
        for (status, reason) in [
            ("done", "unrecorded, needs --reconcile"),
            ("donedone", "unrecognized value"),
        ] {
            let (found, note) =
                placed_with(&root, status, &[], &[("w1:p1", "sb-scou-cx", "blocked")]);
            assert_eq!(found, Placement::Blocked, "{status}");
            let note = note.unwrap();
            assert!(
                note.starts_with("blocked on a prompt in its pane, "),
                "{note}"
            );
            assert!(note.contains(reason), "{note}");
        }
    }

    #[test]
    fn a_still_dispatched_task_with_unreachable_herdr_stays_running() {
        let root = temp_project("awaiting");
        let task_id = "20261102-builder-abcdef";
        task_dir(&root, task_id);
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].state_note, None);
        assert_eq!(tasks[0].live_status, Some(LiveAgentStatus::Running));
    }

    /// Frozen-pane rework (Scout 342332 finding 4): a working agent never
    /// gets "possibly frozen" on age alone, no matter how long it runs —
    /// the bug the original, age-only version of this change had (every
    /// healthy multi-hour Builder lane flagged). Four hours old, still
    /// `working`: plain RUNNING, no note, exactly as a healthy lane always
    /// read before this feature existed.
    #[test]
    fn a_working_pane_four_hours_old_is_not_flagged_possibly_frozen() {
        let root = temp_project("running-working");
        let task_id = "20261105-scout-abcdef";
        task_dir(&root, task_id);
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\tagent=sb-scout-cx\n\
                 2026-11-05T00:00:00Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sb-scout-cx","agent_status":"working"}]}}"#,
        )
        .unwrap();
        let four_hours_later = mv_core::time::parse_flexible("2026-11-05T04:00:00Z").unwrap();
        let found = resolve_tasks(&root, Some(&agents), four_hours_later);
        assert_eq!(found[0].live_status, Some(LiveAgentStatus::Running));
        assert_eq!(found[0].state_note, None);
    }

    /// Signal (a) of the frozen-pane rework: Herdr reports the agent
    /// idle/done (ready for input, not working) while no terminal status
    /// file exists — the host-sleep shape seen on 2026-11-17 (idle prompt,
    /// no status, hours old). Past the shared `STALE_AFTER_MINUTES`
    /// threshold, this is "possibly frozen", naming the signal. Revert
    /// check: drop the `"idle" | "done"` gate above and keep only the
    /// elapsed check, and this test still passes — the gate must be
    /// checked against test
    /// `a_working_pane_four_hours_old_is_not_flagged_possibly_frozen`
    /// instead, which would then fail (flagging a healthy working agent).
    #[test]
    fn an_idle_pane_four_hours_old_is_marked_possibly_frozen() {
        let root = temp_project("idle-frozen");
        let task_id = "20261105-scout-abcdef";
        task_dir(&root, task_id);
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\tagent=sb-scout-cx\n\
                 2026-11-05T00:00:00Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sb-scout-cx","agent_status":"idle"}]}}"#,
        )
        .unwrap();
        let four_hours_later = mv_core::time::parse_flexible("2026-11-05T04:00:00Z").unwrap();
        let found = resolve_tasks(&root, Some(&agents), four_hours_later);
        assert_eq!(found[0].live_status, Some(LiveAgentStatus::Stalled));
        assert_eq!(
            found[0].state_note.as_deref(),
            Some(
                "possibly frozen: agent reports idle with no status file for 4h \u{2014} not \
                 acted on; try `herdr agent prompt sb-scout-cx` or `dispatch --into \
                 20261105-scout-abcdef`"
            )
        );
    }

    /// The threshold side of signal (a): the same idle, no-status-file
    /// pane, but still under `STALE_AFTER_MINUTES`, is not yet "possibly
    /// frozen" — it keeps the plain stalled note every idle/done/blocked/
    /// unknown pane has always carried.
    #[test]
    fn an_idle_pane_under_the_stall_threshold_is_not_flagged_possibly_frozen() {
        let root = temp_project("idle-fresh");
        let task_id = "20261105-scout-abcdef";
        task_dir(&root, task_id);
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task_id}\trole=scout\tagent=sb-scout-cx\n\
                 2026-11-05T00:00:00Z\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sb-scout-cx","agent_status":"idle"}]}}"#,
        )
        .unwrap();
        let just_under = mv_core::time::parse_flexible("2026-11-05T00:29:00Z").unwrap();
        let found = resolve_tasks(&root, Some(&agents), just_under);
        assert_eq!(found[0].live_status, Some(LiveAgentStatus::Stalled));
        assert_eq!(
            found[0].state_note.as_deref(),
            Some("stalled, agent is live but not working")
        );
    }

    #[test]
    fn backlog_snapshot_maps_priority_due_and_asked_state() {
        let root = temp_project("backlog");
        backlog::add(
            &root,
            "fix the thing",
            "claude",
            "it breaks",
            None,
            None,
            None,
            "P1",
            None,
        )
        .unwrap();
        let items = resolve_backlog(&root, now_utc());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "fix the thing");
        assert_eq!(items[0].priority, 1);
        assert_eq!(items[0].status, BacklogStatus::Open);
    }

    /// An unanswered `asked` item (via `backlog::ask` directly — the CLI's
    /// own `backlog ask --recommend` currently refuses a numeric 1-based
    /// index; see this task's `result.md`) resolves to a snapshot that
    /// `mv_board::card::split_backlog` routes to BLOCKED with the "asked"
    /// footer, end to end through this file's own mapping.
    #[test]
    fn an_asked_backlog_item_renders_as_a_blocked_card_with_the_asked_footer() {
        let root = temp_project("backlog-asked");
        backlog::ask(
            &root,
            "which account should we use?",
            &["A".to_string(), "B".to_string()],
            1,
            false,
            "claude",
            "",
            None,
            None,
            "P2",
            None,
        )
        .unwrap();

        let items = resolve_backlog(&root, now_utc());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, BacklogStatus::Asked);
        assert_eq!(items[0].answered, None);

        let (blocked, backlog_cards) = mv_board::card::split_backlog(&items);
        assert_eq!(blocked.len(), 1);
        assert!(backlog_cards.is_empty());
        assert_eq!(blocked[0].role.as_deref(), Some("asked"));
        assert_eq!(blocked[0].title, "which account should we use?");
    }

    /// Card `20261102-b-8fad3e`: the task-id universe comes from
    /// `event=dispatch` records, never from listing `.multiverse/tasks/`.
    /// A task directory with no dispatch line in the log (a leftover from
    /// before structured dispatch logging, or a loose non-task file) must
    /// not become a phantom card — the directory here has a `status` file
    /// and would have passed `is_valid_task_id`, but nothing ever
    /// dispatched it.
    #[test]
    fn a_task_directory_with_no_dispatch_record_is_never_a_phantom_card() {
        let root = temp_project("no-dispatch-record");
        let task_id = "20260906-explorer-279f31";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        // No routing.log at all — the directory predates structured logging.

        let tasks = resolve_tasks(&root, None, now_utc());
        assert!(tasks.is_empty());
    }

    /// The mirror image of the above: a dispatched task discovered purely
    /// from the log, with no `.multiverse/tasks/<id>` directory ever
    /// created on disk (e.g. a role dispatched straight to `main`, or a
    /// task directory a prior cleanup already removed). `tasks.py` never
    /// needed a directory to know a task exists; this must not either.
    #[test]
    fn a_dispatched_task_with_no_task_directory_still_resolves() {
        let root = temp_project("no-task-dir");
        let task_id = "20261102-builder-abcdef";
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].task_id, task_id);
    }

    #[test]
    fn row36_title_prefers_log_then_project_brief_then_owning_lane() {
        let root = temp_project("titles");
        let task = "20261105-scout-abcdef";
        let dir = task_dir(&root, task);
        let log = root.join(".multiverse/routing.log");
        let dispatch = format!("2026-11-05T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\tbranch=multiverse/owner\n");
        std::fs::write(&log, &dispatch).unwrap();
        std::fs::write(
            dir.join("brief.md"),
            "# Task\n## Goal\n\nRecovered goal\n## Constraints\n",
        )
        .unwrap();
        assert_eq!(
            resolve_tasks(&root, None, now_utc())[0].title.as_deref(),
            Some("Recovered goal")
        );
        std::fs::write(
            &log,
            dispatch.replace("\trole=", "\ttitle=\"Logged goal\"\trole="),
        )
        .unwrap();
        assert_eq!(
            resolve_tasks(&root, None, now_utc())[0].title.as_deref(),
            Some("Logged goal")
        );
        std::fs::write(&log, &dispatch).unwrap();
        std::fs::remove_file(dir.join("brief.md")).unwrap();
        let lane = root
            .join(".multiverse/worktrees/owner/.multiverse/tasks")
            .join(task);
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(lane.join("brief.md"), "## Goal\nLane goal\n").unwrap();
        assert_eq!(
            resolve_tasks(&root, None, now_utc())[0].title.as_deref(),
            Some("Lane goal")
        );
        std::fs::write(dir.join("brief.md"), "## Goal\n## Empty\n").unwrap();
        assert_eq!(resolve_tasks(&root, None, now_utc())[0].title, None);
    }

    #[test]
    fn row36_json_title_decodes_non_bmp_and_sanitizes_terminal_controls() {
        let root = temp_project("title-json");
        let task = "20000101-scout-abcdef";
        task_dir(&root, task);
        let title = r#""Goal \ud83d\ude00 \u001b]52;c;payload\u0007safe""#;
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2000-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\ttitle={title}\n"
            ),
        )
        .unwrap();
        let found = resolve_tasks(&root, None, now_utc());
        assert_eq!(found[0].title.as_deref(), Some("Goal 😀 safe"));
    }

    #[test]
    fn row9_started_pane_controls_liveness_even_without_dispatch_agent() {
        let root = temp_project("pane-identity");
        let task = "20261105-scout-abcdef";
        task_dir(&root, task);
        let log = root.join(".multiverse/routing.log");
        let history = format!("2026-11-05T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\n2026-11-05T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n");
        std::fs::write(&log, &history).unwrap();
        // Dispatched 2026-11-05, so against the real wall clock this pane
        // is long past the stall threshold — but "working" is never
        // "possibly frozen" on age alone (frozen-pane rework), so this
        // stays plain RUNNING with no note, same as a freshly dispatched
        // one.
        let parsed = parse_live_agents(r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"reissued","agent_status":"working"}]}}"#).unwrap();
        let found = resolve_tasks(&root, Some(&parsed), now_utc());
        assert_eq!(found[0].live_status, Some(LiveAgentStatus::Running));
        assert_eq!(found[0].state_note, None);
        let parsed = parse_live_agents(r#"{"result":{"agents":[{"pane_id":"w1:p2","name":"reissued","agent_status":"working"}]}}"#).unwrap();
        std::fs::write(&log, history.replace("\trole=", "\tagent=reissued\trole=")).unwrap();
        assert_eq!(
            resolve_tasks(&root, Some(&parsed), now_utc())[0]
                .state_note
                .as_deref(),
            Some("awaiting, no live agent")
        );
        let parsed = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","agent_status":"unknown"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_tasks(&root, Some(&parsed), now_utc())[0]
                .state_note
                .as_deref(),
            Some("stalled, agent is live but not working")
        );
    }

    /// `conformance/diff_fuzz.py` seed 50005: a dispatch line from before
    /// `agent=` was recorded on it (this project's own fixture history is
    /// one such line — no `agent=` field at all) must not be promoted to
    /// BLOCKED just because its live pane now reads `blocked` — Python's
    /// `t.agent and t.agent in herdr_blocked` can never pass with no
    /// recorded name, so the task stays STALLED/IN PROGRESS, same as it
    /// would for `idle`/`done`/`unknown`.
    #[test]
    fn a_herdr_blocked_pane_with_no_recorded_agent_name_stays_stalled() {
        let root = temp_project("blocked-no-agent-name");
        let task = "20261105-scout-abcdef";
        task_dir(&root, task);
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\n2026-11-05T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let parsed = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sandbox-other","agent_status":"blocked"}]}}"#,
        )
        .unwrap();
        let found = resolve_tasks(&root, Some(&parsed), now_utc());
        assert_eq!(found[0].live_status, Some(LiveAgentStatus::Stalled));
        assert_eq!(
            found[0].state_note.as_deref(),
            Some("stalled, agent is live but not working")
        );
    }

    /// The counterpart to the test above: once the dispatch line *does*
    /// carry the `agent=` name that now reads `blocked`, the task is routed
    /// to BLOCKED outright, with no state note (`board.py`'s `_blocked_card`
    /// never calls `_state_note`).
    #[test]
    fn a_herdr_blocked_pane_with_its_recorded_agent_name_lands_in_blocked() {
        let root = temp_project("blocked-with-agent-name");
        let task = "20261105-scout-abcdef";
        task_dir(&root, task);
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-05T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\tagent=sandbox-other\n2026-11-05T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let parsed = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"sandbox-other","agent_status":"blocked"}]}}"#,
        )
        .unwrap();
        let found = resolve_tasks(&root, Some(&parsed), now_utc());
        assert_eq!(found[0].live_status, Some(LiveAgentStatus::HerdrBlocked));
        assert_eq!(found[0].state_note, None);
    }

    #[test]
    fn row34_cwd_selects_longest_configured_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        let child = nested.join("src");
        std::fs::create_dir_all(&child).unwrap();
        let text = format!(
            "[projects.outer]\npath = {:?}\n[projects.inner]\npath = {:?}\n",
            root.path().to_str().unwrap(),
            nested.to_str().unwrap()
        );
        let config = crate::commands::load_config_str(&text, Path::new("config.toml")).unwrap();
        assert_eq!(cwd_project_at(&config, &child).unwrap().name, "inner");
        assert_eq!(cwd_project_at(&config, root.path()).unwrap().name, "outer");
        let neighbor = TempDir(root.path().with_extension("neighbor"));
        std::fs::create_dir_all(&*neighbor).unwrap();
        assert!(cwd_project_at(&config, &neighbor).is_none());
    }

    #[cfg(unix)]
    fn fake_board_herdr(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("herdr-fake");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn row33_active_filters_named_and_all_scopes_by_workspace_labels() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::commands::load_config_str(
            "[projects.one]\npath = '/tmp/one'\n[projects.two]\npath = '/tmp/two'\n",
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, dir.path());
        source.active = true;
        let fake = fake_board_herdr(
            dir.path(),
            r#"printf '%s\n' '{"result":{"workspaces":[{"label":"two"}]}}'"#,
        );
        let resolved = source
            .resolve_scope_with(
                &BoardScope::Named(vec!["one".into()]),
                fake.to_str().unwrap(),
            )
            .unwrap();
        assert!(matches!(resolved, Resolved::Message(lines) if lines == ["no active projects"]));
        let Resolved::Projects(projects, header) = source
            .resolve_scope_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap()
        else {
            panic!("expected projects")
        };
        assert_eq!(
            projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["two"]
        );
        assert_eq!(header.as_deref(), Some("fleet: all 1 project"));
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn row7_default_board_records_settled_tasks_closes_idle_and_expires_awaiting() {
        let root = temp_project("board-reconcile");
        let done = "20000101-scout-aaaaaa";
        let awaiting = "20000101-scout-bbbbbb";
        let dir = task_dir(&root, done);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(dir.join("result.md"), "Useful result\n").unwrap();
        std::fs::write(root.join(".multiverse/routing.log"), format!("2000-01-01T00:00:00Z\tevent=dispatch\ttask={done}\trole=scout\taccount=seat\tagent=scout\n2000-01-01T00:01:00Z\tevent=started\ttask={done}\tpane=w1:p1\n2000-01-01T00:00:00Z\tevent=dispatch\ttask={awaiting}\trole=scout\taccount=seat\n")).unwrap();
        let config = crate::commands::load_config_str(
            &format!("[projects.demo]\npath = {:?}\n", root.to_str().unwrap()),
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, &root.join("state"));
        source.reconcile = true;
        let fake = fake_board_herdr(
            &root,
            r#"case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"scout","agent_status":"idle"}]}}' ;;
'pane close') printf '%s\n' "$3" >> "$(dirname "$0")/closed" ;;
*) exit 1 ;;
esac"#,
        );
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(&format!("event=result\ttask={done}\tstatus=done")),
            "{log}"
        );
        assert!(
            log.contains(&format!("event=result\ttask={awaiting}\tstatus=failed")),
            "{log}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("closed")).unwrap().trim(),
            "w1:p1"
        );
        let BoardView::Project(snapshot) = view else {
            panic!("one project")
        };
        assert!(snapshot.project.tasks.is_empty());
    }

    /// Sibling to the test above, pinned by 47d6342: a legacy dispatch line
    /// with no recorded `agent=` field must leave the pane open rather than
    /// guessing it belongs to the live `scout` agent.
    /// `close_settled_panes`' identity check reads
    /// `current.name != recorded_agent.unwrap_or("")`, and an empty string
    /// never matches a real agent name, so the pane is never closed.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn row7_legacy_dispatch_without_agent_leaves_pane_open() {
        let root = temp_project("board-reconcile-legacy");
        let done = "20000101-scout-aaaaaa";
        let awaiting = "20000101-scout-bbbbbb";
        let dir = task_dir(&root, done);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(dir.join("result.md"), "Useful result\n").unwrap();
        std::fs::write(root.join(".multiverse/routing.log"), format!("2000-01-01T00:00:00Z\tevent=dispatch\ttask={done}\trole=scout\taccount=seat\n2000-01-01T00:01:00Z\tevent=started\ttask={done}\tpane=w1:p1\n2000-01-01T00:00:00Z\tevent=dispatch\ttask={awaiting}\trole=scout\taccount=seat\n")).unwrap();
        let config = crate::commands::load_config_str(
            &format!("[projects.demo]\npath = {:?}\n", root.to_str().unwrap()),
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, &root.join("state"));
        source.reconcile = true;
        let fake = fake_board_herdr(
            &root,
            r#"case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"scout","agent_status":"idle"}]}}' ;;
'pane close') printf '%s\n' "$3" >> "$(dirname "$0")/closed" ;;
*) exit 1 ;;
esac"#,
        );
        source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(&format!("event=result\ttask={done}\tstatus=done")),
            "{log}"
        );
        assert!(
            log.contains(&format!("event=result\ttask={awaiting}\tstatus=failed")),
            "{log}"
        );
        assert!(!root.join("closed").exists());
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn row7_read_modes_and_unreachable_herdr_skip_reconcile() {
        let root = temp_project("board-no-reconcile");
        let task = "20000101-scout-aaaaaa";
        let dir = task_dir(&root, task);
        std::fs::write(dir.join("status"), "failed").unwrap();
        let history = format!("2000-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\n");
        let log = root.join(".multiverse/routing.log");
        std::fs::write(&log, &history).unwrap();
        let config_path = root.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[projects.demo]\npath = {:?}\n", root.to_str().unwrap()),
        )
        .unwrap();
        let fake = fake_board_herdr(&root, r#"printf '%s\n' '{"result":{"agents":[]}}'"#);
        let _state = StateDirEnvGuard::set(&root.join("state"));
        for flag in ["--no-reconcile", "--read-only", "--watch"] {
            let args = crate::args::command()
                .try_get_matches_from([
                    "multiverse",
                    "--config",
                    config_path.to_str().unwrap(),
                    "board",
                    flag,
                ])
                .unwrap();
            let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
            assert!(!source.reconcile, "{flag}");
            source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            assert_eq!(std::fs::read_to_string(&log).unwrap(), history, "{flag}");
            assert!(!root.join(".multiverse/orchestrator-pass").exists());
        }
        let args = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "--config",
                config_path.to_str().unwrap(),
                "board",
            ])
            .unwrap();
        let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
        assert!(source.reconcile);
        let down = fake_board_herdr(&root, "exit 1");
        source
            .snapshot_with(&BoardScope::All, down.to_str().unwrap())
            .unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), history);
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn row37_one_shot_board_stamps_both_orchestrator_pass_legs() {
        let root = temp_project("board-pass");
        let config = crate::commands::load_config_str(
            &format!("[projects.demo]\npath = {:?}\n", root.to_str().unwrap()),
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, &root.join("state"));
        source.reconcile = true;
        let fake = fake_board_herdr(&root, r#"printf '%s\n' '{"result":{"agents":[]}}'"#);
        let before = now_utc();
        source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let (reconcile, backlog) = read_orchestrator_pass(&root.join(".multiverse"));
        assert!(reconcile.is_some());
        assert_eq!(reconcile, backlog);
        let stamp = mv_core::time::parse_flexible(reconcile.as_deref().unwrap()).unwrap();
        assert!(stamp >= before.replace_nanosecond(0).unwrap() && stamp <= now_utc());
    }

    /// A project holding one settled-unrecorded task and one stale
    /// AWAITING dispatch: any reconcile pass appends `event=result` for
    /// both. Returns the routing log's path and its untouched contents.
    #[cfg(unix)]
    fn reconcilable_project(root: &Path) -> (PathBuf, String) {
        let done = "20000101-scout-aaaaaa";
        let awaiting = "20000101-scout-bbbbbb";
        let dir = task_dir(root, done);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(dir.join("result.md"), "Useful result\n").unwrap();
        let history = format!(
            "2000-01-01T00:00:00Z\tevent=dispatch\ttask={done}\trole=scout\taccount=seat\tagent=scout\n\
             2000-01-01T00:01:00Z\tevent=started\ttask={done}\tpane=w1:p1\n\
             2000-01-01T00:00:00Z\tevent=dispatch\ttask={awaiting}\trole=scout\taccount=seat\n"
        );
        let log = root.join(".multiverse/routing.log");
        std::fs::write(&log, &history).unwrap();
        (log, history)
    }

    #[cfg(unix)]
    fn reconciling_source(root: &Path) -> LiveSource {
        let config = crate::commands::load_config_str(
            &format!("[projects.demo]\npath = {:?}\n", root.to_str().unwrap()),
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, &root.join("state"));
        source.reconcile = true;
        source
    }

    /// Card `20261221-b-31fddd`: a parseable but malformed `agent list` is
    /// as untrustworthy as a failed one. The board still renders (exit 0)
    /// with the "herdr unavailable" banner naming the defect, and never
    /// reconciles against that roster. Revert check: let
    /// `parse_herdr_listing` default a missing `agents` to `[]`, or keep a
    /// record without a string `pane_id`, and the routing log gains
    /// `event=result` lines here.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn a_malformed_agent_list_marks_herdr_unavailable_and_skips_reconcile() {
        for (shape, reply, reason) in [
            ("no-agents", r#"{"result":{}}"#, r#"no "agents" array"#),
            (
                "agents-object",
                r#"{"result":{"agents":{}}}"#,
                r#"no "agents" array"#,
            ),
            (
                "record-string",
                r#"{"result":{"agents":["w1:p1"]}}"#,
                "agents[0] is not an object",
            ),
            (
                "no-pane-id",
                r#"{"result":{"agents":[{"name":"scout","agent_status":"idle"}]}}"#,
                r#"agents[0] has no string "pane_id""#,
            ),
            (
                "numeric-pane-id",
                r#"{"result":{"agents":[{"pane_id":"w1:p2","name":"x"},{"pane_id":7,"name":"scout"}]}}"#,
                r#"agents[1] has no string "pane_id""#,
            ),
        ] {
            let root = temp_project(&format!("board-malformed-{shape}"));
            let (log, history) = reconcilable_project(&root);
            let source = reconciling_source(&root);
            let (_dir, fake) = fake_herdr_in_target(&format!("printf '%s\\n' '{reply}'"));

            let (header, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();

            let header = header.unwrap_or_default();
            assert!(
                header.contains("herdr unavailable") && header.contains(reason),
                "{shape}: {header}"
            );
            assert_eq!(std::fs::read_to_string(&log).unwrap(), history, "{shape}");
            assert!(
                !root.join(".multiverse/orchestrator-pass").exists(),
                "{shape}"
            );
            let BoardView::Project(snapshot) = view else {
                panic!("{shape}: one project")
            };
            assert_eq!(snapshot.project.tasks.len(), 2, "{shape}");
        }
    }

    fn target_project(tag: &str) -> TempDir {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/mv-cli-tests")
            .join(format!("board-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    /// Card `20261221-b-75433e`: a routing log that exists but cannot be
    /// read renders the board (exit 0) with a "history unreadable" header
    /// naming the file, and skips reconcile — exactly as a trusted, empty
    /// Herdr roster would otherwise have reconciled the history behind it.
    /// Revert check: drop the `probe_history_for_root` skip and the
    /// symlink target gains `event=result` lines.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn unreadable_routing_history_labels_the_board_and_skips_reconcile() {
        for shape in ["directory", "symlink"] {
            let root = target_project(&format!("unreadable-{shape}"));
            let (log, history) = reconcilable_project(&root);
            let kept = root.join(".multiverse/kept.log");
            std::fs::rename(&log, &kept).unwrap();
            if shape == "directory" {
                std::fs::create_dir(&log).unwrap();
            } else {
                std::os::unix::fs::symlink(&kept, &log).unwrap();
            }
            let source = reconciling_source(&root);
            let (_dir, fake) = fake_herdr_in_target(r#"printf '%s\n' '{"result":{"agents":[]}}'"#);

            let (header, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();

            let header = header.unwrap_or_default();
            assert!(
                header.contains("routing history unreadable")
                    && header.contains(&log.display().to_string())
                    && header.contains("reconcile skipped"),
                "{shape}: {header}"
            );
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), history, "{shape}");
            assert!(
                !root.join(".multiverse/orchestrator-pass").exists(),
                "{shape}"
            );
            let BoardView::Project(snapshot) = view else {
                panic!("{shape}: one project")
            };
            assert!(snapshot.project.tasks.is_empty(), "{shape}");
        }
    }

    /// Card `20261221-b-75433e`: good records around a damaged line, a
    /// newer-schema record and a CRLF line all render; the header counts
    /// the damaged and newer-schema lines apart.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn damaged_and_newer_schema_lines_are_labelled_and_good_records_render() {
        let root = target_project("damaged-future-crlf");
        let first = "20000101-scout-aaaaaa";
        let second = "20000101-scout-bbbbbb";
        task_dir(&root, first);
        task_dir(&root, second);
        let damaged = mv_state::log::encode_versioned(
            "2000-01-01T00:00:00Z",
            1,
            "update",
            &[("project", "demo")],
        )
        .unwrap()
        .replace("project=demo", "project=d3mo");
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2000-01-01T00:00:00Z\tevent=dispatch\ttask={first}\trole=scout\taccount=seat\n\
                 {damaged}\n\
                 2000-01-01T00:00:00Z\tv=2\tseq=5\tevent=update\tcrc32=00000000\n\
                 2000-01-01T00:00:00Z\tevent=dispatch\ttask={second}\trole=scout\taccount=seat\r\n"
            ),
        )
        .unwrap();
        let source = reconciling_source(&root);
        let (_dir, fake) = fake_herdr_in_target("exit 1");

        let (header, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();

        let header = header.unwrap_or_default();
        assert!(
            header.contains("demo: 1 damaged routing line skipped"),
            "{header}"
        );
        assert!(
            header.contains("demo: 1 routing line from a newer schema skipped"),
            "{header}"
        );
        assert!(!header.contains("history unreadable"), "{header}");
        let BoardView::Project(snapshot) = view else {
            panic!("one project")
        };
        assert_eq!(snapshot.project.tasks.len(), 2);
    }

    /// The other side of the test above: only an explicit empty array is
    /// an empty roster, and that one is trusted for reconciliation.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_explicit_empty_agent_list_is_an_empty_roster_and_reconciles() {
        let root = temp_project("board-empty-agents-array");
        let (log, history) = reconcilable_project(&root);
        let source = reconciling_source(&root);
        let (_dir, fake) = fake_herdr_in_target(r#"printf '%s\n' '{"result":{"agents":[]}}'"#);

        let (header, _) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();

        assert!(
            !header.unwrap_or_default().contains("herdr unavailable"),
            "an empty array is a real answer"
        );
        let log = std::fs::read_to_string(&log).unwrap();
        assert_ne!(log, history);
        assert!(
            log.contains("event=result\ttask=20000101-scout-bbbbbb\tstatus=failed"),
            "{log}"
        );
        assert!(root.join(".multiverse/orchestrator-pass").exists());
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn row8_idle_done_unknown_dialogs_are_blocked_without_limit_writes() {
        let root = temp_project("board-dialogs");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        let history = format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cx\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n");
        let log = root.join(".multiverse/routing.log");
        std::fs::write(&log, &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        std::fs::write(
            root.join("pane-text"),
            include_str!("../../../../tests/fixtures/rate-limit/codex-out-of-credits.txt"),
        )
        .unwrap();
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cx","agent_status":"%s"}]}}\n' "$(cat pane-status)" ;;
'agent read') printf '%s\n' "$3" >> reads; cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        for status in ["idle", "done", "unknown"] {
            std::fs::write(root.join("pane-status"), status).unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.project.tasks);
            assert_eq!(blocked.len(), 1, "{status}");
            assert!(progress.is_empty());
            assert!(blocked[0]
                .status_text
                .as_deref()
                .unwrap()
                .contains("blocked on prompt:"));
        }
        assert_eq!(
            std::fs::read_to_string(root.join("reads"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        std::fs::write(root.join("pane-status"), "working").unwrap();
        source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("reads"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        assert_eq!(std::fs::read_to_string(log).unwrap(), history);
        assert!(
            !root.join("state").exists(),
            "prompt inspection must not trip a breaker or write evidence"
        );
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn last_cycle_parked_reaches_end_to_end_from_a_blocked_orchestrator_pane() {
        // Scout 0b79b7 finding 1: `cycling_and_parked` only marks a
        // project parked when a live `-orch-`/`-nexu-` pane for an
        // interactive seat reports `agent_status: "blocked"` — no test
        // ever constructed that fixture. This drives it end to end
        // through `snapshot_with` and checks the `LastCycleEntry` it
        // feeds to `mv_board::status_cards`.
        let root = temp_project("board-parked");
        let config = crate::commands::load_config_str(
            &format!(
                "[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\ninteractive = true\n[projects.demo]\npath = {:?}\n",
                root.join("vendor").to_str().unwrap(),
                root.to_str().unwrap()
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let source = live_source(config, &root.join("state"));
        let fake = fake_board_herdr(
            &root,
            r#"case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"demo-orch-cx","agent_status":"blocked"}]}}' ;;
*) exit 1 ;;
esac"#,
        );
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let BoardView::Project(snapshot) = view else {
            panic!("one project")
        };
        assert_eq!(snapshot.fleet_health.last_cycle.len(), 1);
        assert_eq!(snapshot.fleet_health.last_cycle[0].project, "demo");
        assert!(
            snapshot.fleet_health.last_cycle[0].parked,
            "{:?}",
            snapshot.fleet_health.last_cycle[0]
        );
    }

    /// A Nexus without dispatch history must still show its open picker
    /// as parked. Without the board-only probe, idle/done stays unparked.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn last_cycle_parked_detects_an_idle_or_done_nexus_picker_without_dispatch_history() {
        let root = temp_project("board-nexus-picker");
        let (fake_dir, fake) = fake_herdr_in_target(
            r#"cd "$(dirname "$0")" || exit 1
printf '%s\n' "$*" >> calls
case "$*" in
'agent list') cat agents.json ;;
'agent read w1:p1 --source visible') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let _herdr = HerdrEnvGuard::set(&fake);
        let home = root.join("home");
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        for dir in [&home, &config_dir, &state_dir, &root.join("vendor")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let _home = ScopedEnvVar::set("HOME", &home);
        let _config = ScopedEnvVar::set("HERDR_PLUGIN_CONFIG_DIR", &config_dir);
        let _state = ScopedEnvVar::set("HERDR_PLUGIN_STATE_DIR", &state_dir);
        let picker = "How should I finish?\n❯ 1. Commit it\n  2. Leave it open\nEnter to select · Esc to cancel\n";
        let approval = "How would you like to proceed?\n❯ 1. Commit it\n  2. Leave it open\nEnter to select · Esc to cancel\n";
        for (kind, config_dir_var) in [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")] {
            let config = crate::commands::load_config_str(
                &format!(
                    "[accounts.seat]\nkind = {kind:?}\ncommand = {kind:?}\nconfig_dir_var = {config_dir_var:?}\nconfig_dir = {:?}\nshort = 'ts'\ninteractive = true\n[projects.demo]\npath = {:?}\n",
                    root.join("vendor").to_str().unwrap(),
                    root.to_str().unwrap(),
                ),
                &config_dir.join("config.toml"),
            )
            .unwrap();
            let source = live_source(config, &state_dir);
            for status in ["idle", "done", "working", "blocked"] {
                std::fs::write(
                    fake_dir.path().join("agents.json"),
                    format!(r#"{{"result":{{"agents":[{{"pane_id":"w1:p1","name":"demo-nexu-ts","agent_status":"{status}"}},{{"pane_id":"w2:p1","name":"mv-builder-ts","agent_status":"idle"}}]}}}}"#),
                )
                .unwrap();
                for (text, is_dialog) in [
                    (Some(picker), true),
                    (Some(approval), true),
                    (Some("How should I finish?\n❯\n"), false),
                    (None, false),
                ] {
                    let pane_text = fake_dir.path().join("pane-text");
                    if let Some(text) = text {
                        std::fs::write(&pane_text, text).unwrap();
                    } else {
                        std::fs::remove_file(&pane_text).unwrap();
                    }
                    std::fs::write(fake_dir.path().join("calls"), "").unwrap();
                    let (_, view) = source
                        .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                        .unwrap();
                    let BoardView::Project(snapshot) = view else {
                        panic!("one project")
                    };
                    assert!(snapshot.project.tasks.is_empty());
                    assert!(!root.join(".multiverse/routing.log").exists());
                    let cycles = &snapshot.fleet_health.last_cycle;
                    assert_eq!(cycles.len(), 1);
                    assert_eq!(cycles[0].project, "demo");
                    assert!(!cycles[0].dormant);
                    let probed = matches!(status, "idle" | "done");
                    let expected = status == "blocked" || (probed && is_dialog);
                    assert_eq!(cycles[0].parked, expected, "{kind} {status} {text:?}");
                    let health = &snapshot.fleet_health;
                    let rendered = mv_board::status_cards::render_status_cards(
                        health.seats.as_ref().unwrap(),
                        &health.owed_replies,
                        &health.mail,
                        cycles,
                        &health.accounts,
                        &health.grants,
                        120,
                    )
                    .join("\n");
                    assert_eq!(rendered.contains("✗ parked"), expected, "{rendered}");
                    let calls = if probed {
                        "agent list\nagent read w1:p1 --source visible\n"
                    } else {
                        "agent list\n"
                    };
                    assert_eq!(
                        std::fs::read_to_string(fake_dir.path().join("calls")).unwrap(),
                        calls,
                    );
                }
            }
        }
    }

    /// Card `20261119-b-c1bb46`: the Linux CI flake of the blocked
    /// orchestrator snapshot test.
    /// Holding the fake Herdr open for writing is exactly what makes
    /// Linux's `execve` return `ExecutableFileBusy` — the same condition
    /// another test thread's `fork()` leaves behind by inheriting its
    /// write fd (see `mv_herdr::run`'s own
    /// `run_retries_past_a_transient_executable_file_busy_and_still_succeeds`).
    /// The board's `agent list` must ride that out through the shared
    /// runner's retry rather than render the fleet as unreachable. The
    /// write fd closes on the first retryable spawn error, not on a timer,
    /// so the first attempt always sees the busy binary.
    /// Linux-only: macOS `exec` ignores an open write fd, so this would
    /// pass vacuously there.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    #[cfg(target_os = "linux")]
    fn agent_list_survives_a_transient_executable_file_busy_on_the_herdr_binary() {
        let root = temp_project("board-etxtbsy");
        let config = crate::commands::load_config_str(
            &format!(
                "[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\ninteractive = true\n[projects.demo]\npath = {:?}\n",
                root.join("vendor").to_str().unwrap(),
                root.to_str().unwrap()
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let source = live_source(config, &root.join("state"));
        let fake = fake_board_herdr(
            &root,
            r#"case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"demo-orch-cx","agent_status":"blocked"}]}}' ;;
*) exit 1 ;;
esac"#,
        );
        let held_open = std::fs::OpenOptions::new().write(true).open(&fake).unwrap();
        mv_engine::mv_herdr::run::hold_open_until_spawn_retry(fake.to_str().unwrap(), held_open);

        let snapshot = source.snapshot_with(&BoardScope::All, fake.to_str().unwrap());

        let (header, view) = snapshot.unwrap();
        assert_eq!(header.as_deref(), Some("fleet: all 1 project"));
        let BoardView::Project(snapshot) = view else {
            panic!("one project")
        };
        assert_eq!(
            snapshot.fleet_health.last_cycle.len(),
            1,
            "{:?}",
            snapshot.fleet_health
        );
        assert!(snapshot.fleet_health.last_cycle[0].parked);
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn codex_directory_trust_prompt_is_classified_as_a_blocking_prompt() {
        // Scout 0b79b7 finding 2: `probe_task_prompt`'s codex "trust and
        // continue" special case (distinct from
        // `mv_engine::blocking_prompt::classify_prompt`) had zero test
        // coverage. Pane text comes from
        // `conformance/scenarios/activity-nudge-parked-trust-dialog.json`'s
        // own `trust-banner.txt` ("Trust this folder?\n› 1. Trust and
        // continue\n2. Cancel\n"), the project's existing captured wording
        // for this dialog, copied into
        // `tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt`.
        let root = temp_project("board-trust-prompt");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        let history = format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cx\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n");
        std::fs::write(root.join(".multiverse/routing.log"), &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        std::fs::write(
            root.join("pane-text"),
            include_str!(
                "../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt"
            ),
        )
        .unwrap();
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cx","agent_status":"idle"}]}}' ;;
'agent read') printf '%s\n' "$3" >> reads; cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let BoardView::Project(snapshot) = view else {
            panic!("one project")
        };
        let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.project.tasks);
        assert_eq!(blocked.len(), 1);
        assert!(progress.is_empty());
        assert!(
            blocked[0]
                .status_text
                .as_deref()
                .unwrap()
                .contains("blocked on prompt: codex_directory_trust_prompt"),
            "{:?}",
            blocked[0].status_text
        );
    }

    /// Card `20261226-b-d974d7`: an open picker must reach BLOCKED even
    /// when Herdr reports idle/done. Removing the menu arm from
    /// `probe_task_prompt` leaves these snapshots Stalled instead.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_open_ask_user_question_picker_is_blocked_when_herdr_reports_idle_or_done() {
        let root = temp_project("board-open-picker");
        let task_id = "20000101-scout-aaaaaa";
        task_dir(&root, task_id);
        let stamp = mv_core::time::now_stamp();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!("{stamp}\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat\tagent=mv-scout-test\n{stamp}\tevent=started\ttask={task_id}\tpane=w1:p1\n"),
        )
        .unwrap();
        let (fake_dir, fake) = fake_herdr_in_target(
            r#"cd "$(dirname "$0")" || exit 1
printf '%s\n' "$*" >> calls
case "$*" in
'agent list') cat agents.json ;;
'agent read w1:p1 --source visible') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let _herdr = HerdrEnvGuard::set(&fake);
        let home = root.join("home");
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        for dir in [&home, &config_dir, &state_dir, &root.join("vendor")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let _home = ScopedEnvVar::set("HOME", &home);
        let _config = ScopedEnvVar::set("HERDR_PLUGIN_CONFIG_DIR", &config_dir);
        let _state = ScopedEnvVar::set("HERDR_PLUGIN_STATE_DIR", &state_dir);
        // Same picker wording as sweep-tick-refuses-done-picker.json.
        let picker = "How should I finish?\n❯ 1. Commit it\n  2. Leave it open\nEnter to select · Esc to cancel\n";
        for (kind, config_dir_var) in [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")] {
            let config = crate::commands::load_config_str(
                &format!(
                    "[accounts.seat]\nkind = {kind:?}\nconfig_dir_var = {config_dir_var:?}\nconfig_dir = {:?}\nshort = 'ts'\n[projects.demo]\npath = {:?}\n",
                    root.join("vendor").to_str().unwrap(),
                    root.to_str().unwrap(),
                ),
                &config_dir.join("config.toml"),
            )
            .unwrap();
            let source = live_source(config, &state_dir);
            for status in ["idle", "done"] {
                std::fs::write(
                    fake_dir.path().join("agents.json"),
                    format!(r#"{{"result":{{"agents":[{{"pane_id":"w1:p1","name":"mv-scout-test","agent_status":"{status}"}}]}}}}"#),
                )
                .unwrap();
                for (text, expected) in [
                    (picker, LiveAgentStatus::PromptBlocked),
                    ("How should I finish?\n❯\n", LiveAgentStatus::Stalled),
                ] {
                    std::fs::write(fake_dir.path().join("pane-text"), text).unwrap();
                    std::fs::write(fake_dir.path().join("calls"), "").unwrap();
                    let (_, view) = source
                        .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                        .unwrap();
                    let BoardView::Project(snapshot) = view else {
                        panic!("one project")
                    };
                    assert_eq!(snapshot.project.tasks.len(), 1);
                    let task = &snapshot.project.tasks[0];
                    assert_eq!(task.live_status, Some(expected), "{kind} {status}");
                    let (blocked, progress) =
                        mv_board::card::split_dispatched(&snapshot.project.tasks);
                    if expected == LiveAgentStatus::PromptBlocked {
                        assert_eq!(
                            task.state_note.as_deref(),
                            Some("blocked on prompt: menu (open picker)")
                        );
                        assert_eq!(blocked.len(), 1);
                        assert!(progress.is_empty());
                        assert!(blocked[0]
                            .status_text
                            .as_deref()
                            .unwrap()
                            .contains("blocked on prompt: menu (open picker)"));
                    } else {
                        assert!(blocked.is_empty());
                        assert_eq!(progress.len(), 1);
                    }
                    assert_eq!(
                        std::fs::read_to_string(fake_dir.path().join("calls")).unwrap(),
                        "agent list\nagent read w1:p1 --source visible\n"
                    );
                }
            }
        }
    }

    /// Card `20261229-b-2849eb`: a prompt Herdr calls idle also keeps an
    /// acknowledged outcome in BLOCKED. Revert: return early from
    /// `probe_task_prompt` for every recorded outcome.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_acknowledged_outcome_at_a_prompt_herdr_calls_idle_is_blocked() {
        let root = temp_project("board-acknowledged-prompt");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cx\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n{stamp}\tevent=result\ttask={task}\tstatus=blocked\n{stamp}\tevent=acknowledged\ttask={task}\tacknowledges=3\n"),
        )
        .unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cx","agent_status":"idle"}]}}' ;;
'agent read') printf '%s\n' "$3" >> reads; cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        for (text, expected, note) in [
            (
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt"
                ),
                Placement::Blocked,
                "blocked on prompt: codex_directory_trust_prompt, its pane is still open",
            ),
            (
                "\u{203a} Ask Codex to do anything\n",
                Placement::InProgress,
                "its pane is still open",
            ),
        ] {
            std::fs::write(root.join("pane-text"), text).unwrap();
            std::fs::write(root.join("reads"), "").unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            let task = &snapshot.project.tasks[0];
            assert_eq!(placement(task), expected);
            assert_eq!(task.state_note.as_deref(), Some(note));
            assert_eq!(
                std::fs::read_to_string(root.join("reads")).unwrap(),
                "w1:p1\n",
                "one read of its pane per snapshot"
            );
        }
    }

    /// Card `20261230-b-e5d490`: text a person left in an idle lane's input
    /// line is no prompt. Set `PromptBlocked` for a typed input line in
    /// `probe_task_prompt` and the lane moves to BLOCKED.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_idle_lane_with_a_half_typed_line_is_in_progress() {
        let root = temp_project("board-half-typed-line");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-ts\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n"),
        )
        .unwrap();
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-ts","agent_status":"idle"}]}}' ;;
'agent read') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let rule = "────────────────────────────────────────";
        for (kind, config_dir_var, screen) in [
            (
                "claude",
                "CLAUDE_CONFIG_DIR",
                format!("⏺ Ready.\n\n{rule}\n❯ half a line\n{rule}\n  ? for shortcuts\n"),
            ),
            (
                "codex",
                "CODEX_HOME",
                "• Ready.\n\n› half a line\n\n  sample-model · 90% left\n".to_string(),
            ),
        ] {
            let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = {kind:?}\nconfig_dir_var = {config_dir_var:?}\nconfig_dir = {:?}\nshort = 'ts'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
            let source = live_source(config, &root.join("state"));
            std::fs::write(root.join("pane-text"), &screen).unwrap();
            assert_eq!(
                mv_engine::input_line::input_line(&screen, kind),
                mv_engine::input_line::InputLine::Typed,
                "{kind}"
            );
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            let task = &snapshot.project.tasks[0];
            assert_eq!(placement(task), Placement::InProgress, "{kind}");
            assert_eq!(task.live_status, Some(LiveAgentStatus::Stalled), "{kind}");
        }
    }

    /// Approval wording takes precedence over the generic menu reason.
    /// Accepting only `Some("menu")` leaves this Claude lane Stalled.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_approval_worded_claude_picker_is_blocked_when_herdr_reports_idle_or_done() {
        let root = temp_project("board-approval-picker");
        let task_id = "20000101-scout-aaaaaa";
        task_dir(&root, task_id);
        let stamp = mv_core::time::now_stamp();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!("{stamp}\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat\tagent=mv-scout-test\n{stamp}\tevent=started\ttask={task_id}\tpane=w1:p1\n"),
        )
        .unwrap();
        let (fake_dir, fake) = fake_herdr_in_target(
            r#"cd "$(dirname "$0")" || exit 1
printf '%s\n' "$*" >> calls
case "$*" in
'agent list') cat agents.json ;;
'agent read w1:p1 --source visible') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let _herdr = HerdrEnvGuard::set(&fake);
        let home = root.join("home");
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        for dir in [&home, &config_dir, &state_dir, &root.join("vendor")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let _home = ScopedEnvVar::set("HOME", &home);
        let _config = ScopedEnvVar::set("HERDR_PLUGIN_CONFIG_DIR", &config_dir);
        let _state = ScopedEnvVar::set("HERDR_PLUGIN_STATE_DIR", &state_dir);
        let config = crate::commands::load_config_str(
            &format!(
                "[accounts.seat]\nkind = 'claude'\nconfig_dir_var = 'CLAUDE_CONFIG_DIR'\nconfig_dir = {:?}\nshort = 'ts'\n[projects.demo]\npath = {:?}\n",
                root.join("vendor").to_str().unwrap(),
                root.to_str().unwrap(),
            ),
            &config_dir.join("config.toml"),
        )
        .unwrap();
        let source = live_source(config, &state_dir);
        let text = "How would you like to proceed?\n❯ 1. Commit it\n  2. Leave it open\nEnter to select · Esc to cancel\n";
        assert_eq!(
            mv_engine::runner::attention_reason_for(text, "claude"),
            Some("approval dialog or menu"),
        );
        std::fs::write(fake_dir.path().join("pane-text"), text).unwrap();
        for status in ["idle", "done"] {
            std::fs::write(
                fake_dir.path().join("agents.json"),
                format!(r#"{{"result":{{"agents":[{{"pane_id":"w1:p1","name":"mv-scout-test","agent_status":"{status}"}}]}}}}"#),
            )
            .unwrap();
            std::fs::write(fake_dir.path().join("calls"), "").unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            assert_eq!(snapshot.project.tasks.len(), 1);
            let task = &snapshot.project.tasks[0];
            assert_eq!(task.live_status, Some(LiveAgentStatus::PromptBlocked));
            assert_eq!(
                task.state_note.as_deref(),
                Some("blocked on prompt: approval dialog or menu (open picker)"),
            );
            let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.project.tasks);
            assert_eq!(blocked.len(), 1);
            assert!(progress.is_empty());
            assert_eq!(
                std::fs::read_to_string(fake_dir.path().join("calls")).unwrap(),
                "agent list\nagent read w1:p1 --source visible\n",
            );
        }
    }

    /// Card `20261122-b-97e7c2`: a codex pane that quotes the folder-trust
    /// dialog's "Trust and continue" in report prose above its idle `›`
    /// composer is not blocked on a prompt; the captured dialog itself
    /// still is. Revert check: search the whole pane again in
    /// `probe_task_prompt` and the quoted pane reads as
    /// `codex_directory_trust_prompt`.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn codex_trust_prose_above_an_idle_composer_is_not_a_blocking_prompt() {
        let root = temp_project("board-trust-prose");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        let history = format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cx\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n");
        std::fs::write(root.join(".multiverse/routing.log"), &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cx","agent_status":"idle"}]}}' ;;
'agent read') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let probe = |text: &str| {
            std::fs::write(root.join("pane-text"), text).unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            let task = &snapshot.project.tasks[0];
            (task.live_status, task.state_note.clone())
        };

        let prose = "\u{2022} Closed the trust card. The lane had parked on:\n\n  Trust this folder?\n  \u{203a} 1. Trust and continue\n  2. Cancel\n\n  The seat's folder trust is now pre-written at dispatch.\n\n\u{203a} Ask Codex to do anything\n\n  ? for shortcuts\n";
        assert!(prose.to_lowercase().contains("trust and continue"));
        let (status, note) = probe(prose);
        assert_eq!(status, Some(LiveAgentStatus::Stalled), "{note:?}");
        assert_eq!(
            note.as_deref(),
            Some("stalled, agent is live but not working")
        );

        let (status, note) = probe(include_str!(
            "../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt"
        ));
        assert_eq!(status, Some(LiveAgentStatus::PromptBlocked));
        assert_eq!(
            note.as_deref(),
            Some("blocked on prompt: codex_directory_trust_prompt")
        );
    }

    /// Card `20261122-b-e98304`: a Claude lane Herdr reports `done` whose
    /// footer still shows a background shell running reads as
    /// `waiting-on-shell`, from the same `agent read` the prompt probe
    /// already makes, not as stalled. Revert check: drop the
    /// `waiting_on_shell` arm of `probe_task_prompt` and the card keeps the
    /// plain "stalled, agent is live but not working" note.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn a_claude_pane_with_a_running_shell_footer_reads_as_waiting_on_shell() {
        let root = temp_project("board-waiting-on-shell");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        let history = format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cl\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n");
        std::fs::write(root.join(".multiverse/routing.log"), &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'claude'\nconfig_dir_var = 'CLAUDE_CONFIG_DIR'\nconfig_dir = {:?}\nshort = 'cl'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        let fixture = include_str!(
            "../../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt"
        );
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cl","agent_status":"done"}]}}' ;;
'agent read') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let note_for = |text: &str| {
            std::fs::write(root.join("pane-text"), text).unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.project.tasks);
            assert!(blocked.is_empty());
            assert_eq!(progress.len(), 1);
            let task = &snapshot.project.tasks[0];
            (task.live_status, task.state_note.clone())
        };

        let (status, note) = note_for(fixture);
        assert_eq!(status, Some(LiveAgentStatus::Running));
        assert!(
            note.as_deref()
                .is_some_and(|note| note.starts_with("waiting-on-shell")),
            "{note:?}"
        );

        // The same pane with no running shell in its footer stays stalled.
        let (status, note) = note_for(&fixture.replace(" · 1 shell", ""));
        assert_eq!(status, Some(LiveAgentStatus::Stalled));
        assert_eq!(
            note.as_deref(),
            Some("stalled, agent is live but not working")
        );
    }

    /// Card `20261204-b-967102`: an Antigravity lane Herdr reports `done`
    /// whose screen still shows a running background task reads as
    /// `waiting-on-task`, from the same `agent read` the prompt probe
    /// already makes, not as stalled. Without that screen, plus a done
    /// state and no status, the existing stalled note stays. Revert
    /// check: drop the `waiting_on_agy_task` arm of `probe_task_prompt`
    /// and the card keeps the plain "stalled, agent is live but not
    /// working" note.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_agy_pane_with_a_running_background_task_reads_as_waiting_on_task() {
        let root = temp_project("board-waiting-on-agy-task");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        let history = format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-ag\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n");
        std::fs::write(root.join(".multiverse/routing.log"), &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'antigravity'\nconfig_dir_var = 'ANTIGRAVITY_HOME'\nconfig_dir = {:?}\nshort = 'ag'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        let running =
            include_str!("../../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
        let idle = include_str!("../../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-ag","agent_status":"done"}]}}' ;;
'agent read') cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let note_for = |text: &str| {
            std::fs::write(root.join("pane-text"), text).unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("one project")
            };
            let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.project.tasks);
            assert!(blocked.is_empty());
            assert_eq!(progress.len(), 1);
            let task = &snapshot.project.tasks[0];
            (task.live_status, task.state_note.clone())
        };

        let (status, note) = note_for(running);
        assert_eq!(status, Some(LiveAgentStatus::Running));
        assert!(
            note.as_deref()
                .is_some_and(|note| note.starts_with("waiting-on-task")),
            "{note:?}"
        );

        let (status, note) = note_for(idle);
        assert_eq!(status, Some(LiveAgentStatus::Stalled));
        assert_eq!(
            note.as_deref(),
            Some("stalled, agent is live but not working")
        );
    }

    /// Card `20261118-b-9226e1`: `probe_task_prompt` used to read
    /// `events.started` alone for `pane` (unlike `resolve_one_task`, which
    /// already fell back to `events.pane` for card `20261118-b-c328a3` M2)
    /// — so a task killed between pane creation and `agent start` (only
    /// `event=pane` in the log, no `event=started`) read as live/stalled
    /// (via `resolve_one_task`'s own fallback) but the blocking-prompt
    /// probe silently never ran. Same fixture as
    /// `codex_directory_trust_prompt_is_classified_as_a_blocking_prompt`,
    /// but with `event=pane` instead of `event=started`. Revert check:
    /// read `events.started.and_then(|event| event.fields.get("pane"))`
    /// directly at the top of `probe_task_prompt` instead of
    /// `events.effective_pane()`, and this fails (no `blocked_on_prompt`
    /// text — the probe returns early on a missing pane).
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn probe_task_prompt_falls_back_to_the_pane_event_when_started_never_landed() {
        let root = temp_project("board-trust-prompt-pane-event");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let stamp = mv_core::time::now_stamp();
        let history = format!("{stamp}\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cx\n{stamp}\tevent=pane\ttask={task}\tpane=w1:p1\n");
        std::fs::write(root.join(".multiverse/routing.log"), &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        std::fs::write(
            root.join("pane-text"),
            include_str!(
                "../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt"
            ),
        )
        .unwrap();
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cx","agent_status":"idle"}]}}' ;;
'agent read') printf '%s\n' "$3" >> reads; cat pane-text ;;
*) exit 1 ;;
esac"#,
        );
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let BoardView::Project(snapshot) = view else {
            panic!("one project")
        };
        let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.project.tasks);
        assert_eq!(blocked.len(), 1);
        assert!(progress.is_empty());
        assert!(
            blocked[0]
                .status_text
                .as_deref()
                .unwrap()
                .contains("blocked on prompt: codex_directory_trust_prompt"),
            "{:?}",
            blocked[0].status_text
        );
    }

    // Unix only: it sets or reads Unix modes.
    #[cfg(unix)]
    #[test]
    fn row38_stuck_needs_two_sweeps_and_board_renders_never_write() {
        let root = temp_project("board-stuck");
        let task = "20000101-scout-aaaaaa";
        task_dir(&root, task);
        let history = format!("2000-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent=mv-scout-cx\n2000-01-01T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n");
        let log = root.join(".multiverse/routing.log");
        std::fs::write(&log, &history).unwrap();
        let config = crate::commands::load_config_str(&format!("[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n", root.join("vendor").to_str().unwrap(), root.to_str().unwrap()), Path::new("config.toml")).unwrap();
        let source = live_source(config, &root.join("state"));
        let now = now_utc();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            task,
            &std::collections::BTreeSet::new(),
            now
        ));
        std::fs::write(root.join("pane-text"), "Reconnecting: connection lost").unwrap();
        let fake = fake_board_herdr(
            &root,
            r#"[ "$1 $2" = 'pane read' ] || exit 1
cat "$(dirname "$0")/pane-text""#,
        );
        let live = parse_live_agents(r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"mv-scout-cx","agent_status":"unknown"}]}}"#).unwrap();
        let project = source.config.projects.get("demo").unwrap();
        // Finding B10. Revert: render through the sweep's own `stuck_notes`
        // and the second render confirms, writing the project's memory.
        let project_state = root.join(".multiverse");
        let before = snapshot_tree(&project_state);
        for second in 0..3 {
            let polled = source.project_snapshot(
                project,
                Some(&live),
                now + time::Duration::seconds(second),
                fake.to_str().unwrap(),
            );
            assert!(!polled.tasks[0]
                .state_note
                .as_deref()
                .unwrap_or_default()
                .contains("stuck:"));
        }
        assert_eq!(snapshot_tree(&project_state), before);
        let sweep_pass = |at: OffsetDateTime| {
            mv_engine::sweep_nudges::stuck_notes(
                &root,
                &mv_state::tasks::sweep_tasks(&root),
                &agent_statuses(&live),
                &source.config,
                true,
                at,
                &[],
                &mut BoardReads(fake.to_str().unwrap()),
            )
        };
        assert!(sweep_pass(now - time::Duration::minutes(5)).is_empty());
        let first = source.project_snapshot(project, Some(&live), now, fake.to_str().unwrap());
        assert!(first.tasks[0]
            .state_note
            .as_deref()
            .unwrap_or_default()
            .contains(&format!("nudged: {task}")));
        assert!(!first.tasks[0]
            .state_note
            .as_deref()
            .unwrap_or_default()
            .contains("stuck:"));
        assert_eq!(sweep_pass(now).len(), 1);
        let second = source.project_snapshot(
            project,
            Some(&live),
            now + time::Duration::seconds(1),
            fake.to_str().unwrap(),
        );
        let note = second.tasks[0].state_note.as_deref().unwrap_or_default();
        assert!(note.contains(&format!("stuck: {task} (seat)")), "{note}");
        assert!(note.contains(&format!("nudged: {task}")));
        std::fs::write(root.join("pane-text"), "Normal work").unwrap();
        let third = source.project_snapshot(
            project,
            Some(&live),
            now + time::Duration::seconds(2),
            fake.to_str().unwrap(),
        );
        assert!(!third.tasks[0]
            .state_note
            .as_deref()
            .unwrap_or_default()
            .contains("stuck:"));
        assert_eq!(std::fs::read_to_string(log).unwrap(), history);
    }

    #[test]
    fn row9_legacy_name_fallback_belongs_only_to_its_newest_dispatch() {
        let root = temp_project("legacy-name");
        let older = "20000101-scout-aaaaaa";
        let newer = "20000101-scout-bbbbbb";
        task_dir(&root, older);
        let log = root.join(".multiverse/routing.log");
        std::fs::write(&log, format!("2000-01-01T00:00:00Z\tevent=dispatch\ttask={older}\trole=scout\tagent=shared\n2000-01-01T00:00:01Z\tevent=dispatch\ttask={newer}\trole=scout\tagent=shared\n")).unwrap();
        let live = parse_live_agents(
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"shared","agent_status":"idle"}]}}"#,
        )
        .unwrap();
        let found = resolve_tasks(&root, Some(&live), now_utc());
        assert_eq!(
            found
                .iter()
                .find(|task| task.task_id == older)
                .unwrap()
                .state_note
                .as_deref(),
            Some("awaiting, no live agent")
        );
        assert_eq!(
            found
                .iter()
                .find(|task| task.task_id == newer)
                .unwrap()
                .state_note,
            None
        );
    }

    fn init_git_lane(lane_root: &Path) {
        std::fs::create_dir_all(lane_root).unwrap();
        let git = |args: &[&str]| {
            assert!(mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(lane_root)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(lane_root.join("README.md"), "hello\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "init"]);
    }

    /// Card `20261102-b-...` / critic finding 6: a writing role's status
    /// file says `done` with no `event=result` confirming it, and its own
    /// lane still holds an uncommitted change — `dirty_done_detail` must
    /// be populated (and the task not dropped as finished), so
    /// `mv_board::card::placement` has its Nexus look at it instead of
    /// silently finishing it.
    #[test]
    fn a_done_status_with_an_uncommitted_lane_is_dirty_done_not_finished() {
        let root = temp_project("dirty-done");
        let task_id = "20261102-builder-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\tbranch=multiverse/{task_id}\n"
            ),
        )
        .unwrap();
        let lane_root = root.join(".multiverse/worktrees").join(task_id);
        init_git_lane(&lane_root);
        std::fs::write(lane_root.join("uncommitted.txt"), "oops\n").unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        assert_eq!(
            task.dirty_done_detail,
            Some(DirtyDone::Uncommitted(
                "0 modified + 1 untracked: uncommitted.txt".into()
            ))
        );
        assert_eq!(placement(task), Placement::NeedsNexus);
    }

    /// The same status/role/branch shape, but a clean lane: `_dirty_done`
    /// never fires, and the task is dropped as genuinely finished — same
    /// as any other RECORDED-free `done` status with a clean tree.
    #[test]
    fn a_done_status_with_a_clean_lane_is_not_dirty_done() {
        let root = temp_project("clean-done-lane");
        let task_id = "20261102-builder-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\tbranch=multiverse/{task_id}\n"
            ),
        )
        .unwrap();
        let lane_root = root.join(".multiverse/worktrees").join(task_id);
        init_git_lane(&lane_root);

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].dirty_done_detail.is_none());
        assert_eq!(
            tasks[0].state_note.as_deref(),
            Some("unrecorded, needs --reconcile")
        );
    }

    /// Card `20261229-b-b74759`: a `done` lane whose `git status` fails or
    /// hangs says so on the board for its Nexus, for the one probe it
    /// always cost. Its card does not say it has uncommitted changes (card
    /// `20261229-b-bb7267`). A lane whose directory is gone shows nothing.
    /// Revert: answer `None`, or `Uncommitted`, from `dirty_lane_detail` when
    /// the probe answers `None`.
    // Unix only: the stand-in for git is a shell script.
    #[cfg(unix)]
    #[test]
    fn a_done_lane_git_cannot_read_says_so_on_the_board() {
        use mv_state::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            let path = module_path!();
            let name = format!(
                "{}::a_done_lane_git_cannot_read_says_so_on_the_board",
                path.split_once("::").map_or(path, |(_, rest)| rest)
            );
            test_support::rerun_with_hangable_git(&name, dir.path());
            return;
        };
        let root = temp_project("unreadable-done-lane");
        let task_id = "20261102-builder-abcdef";
        std::fs::write(task_dir(&root, task_id).join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\tbranch=multiverse/{task_id}\n"
            ),
        )
        .unwrap();
        let lane_root = root.join(".multiverse/worktrees").join(task_id);
        init_git_lane(&lane_root);

        let status = "* --no-optional-locks status --porcelain";
        let board = || {
            reset_lane_git_probe_count();
            let tasks = resolve_tasks(&root, None, now_utc());
            assert_eq!(lane_git_probe_count(), 1);
            tasks
        };
        assert_eq!(board()[0].dirty_done_detail, None);
        let failed = test_support::while_git_fails(&fake, status, board);
        set_lane_git_timeout(Duration::from_millis(500));
        let hung = test_support::while_git_hangs(&fake, status, board);
        for tasks in [failed, hung] {
            assert_eq!(tasks[0].dirty_done_detail, Some(DirtyDone::Unreadable));
            let (blocked, in_progress) = mv_board::card::split_dispatched(&tasks);
            assert_eq!((blocked.len(), in_progress.len()), (0, 1));
            let card = in_progress[0].status_text.as_deref().unwrap();
            assert!(card.contains("git could not read the lane"), "{card}");
            assert!(!card.contains("has uncommitted changes"), "{card}");
        }

        std::fs::remove_dir_all(&lane_root).unwrap();
        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks[0].dirty_done_detail, None);
    }

    /// Card `20261219-b-1288cd`: the board agrees with `tasks --reconcile`'s
    /// gate (`mv_state::tasks::without_lane_state`). A lane with no ignore
    /// rule for `.multiverse/`, holding its own brief/result/status there,
    /// is not dirty-done; one more untracked `notes.txt` is, and the
    /// detail names that file, never `.multiverse`.
    #[test]
    fn a_lanes_own_multiverse_state_is_not_dirty_done_but_real_work_is() {
        let root = temp_project("lane-own-state");
        let task_id = "20261102-builder-5ta7e0";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\tbranch=multiverse/{task_id}\n"
            ),
        )
        .unwrap();
        let lane_root = root.join(".multiverse/worktrees").join(task_id);
        init_git_lane(&lane_root);
        let state = lane_root.join(".multiverse/tasks").join(task_id);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("brief.md"), "# Task\n").unwrap();
        std::fs::write(state.join("result.md"), "# Result\ndone.\n").unwrap();
        std::fs::write(state.join("status"), "done\n").unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].dirty_done_detail.is_none(), "{:?}", tasks[0]);
        assert_eq!(
            tasks[0].state_note.as_deref(),
            Some("unrecorded, needs --reconcile")
        );

        std::fs::write(lane_root.join("notes.txt"), "scratch\n").unwrap();
        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(
            tasks[0].dirty_done_detail,
            Some(DirtyDone::Uncommitted(
                "0 modified + 1 untracked: notes.txt".into()
            ))
        );
    }

    /// A non-writing role (no lane of its own) never asks git anything,
    /// even with a `done` status and no result event — `is_writing_role`
    /// gates `dirty_lane_detail` before it ever touches disk.
    #[test]
    fn a_non_writing_role_is_never_checked_for_a_dirty_lane() {
        let root = temp_project("non-writing-done");
        let task_id = "20261102-scout-abcdef";
        let dir = task_dir(&root, task_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=scout\taccount=seat-a\n"
            ),
        )
        .unwrap();

        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].dirty_done_detail.is_none());
    }

    /// Card `20261109-b-c0091b`: a project with several lanes whose
    /// outcome is already recorded (`event=result`) must cost zero live
    /// `git` spawns for them, even though their worktrees are real and
    /// dirty — only the one lane still genuinely unsettled (`done`, no
    /// `event=result` yet) may be probed. `a_recorded_done_outcome_drops_
    /// the_task_entirely` already proves the *resolution*; this is the
    /// same shape with a real, dirty lane directory behind each recorded
    /// task, so a regression that started probing them would be caught
    /// here, not just inferred from the task disappearing.
    #[test]
    fn recorded_done_lanes_cost_no_live_git_probe() {
        let root = temp_project("recorded-done-no-probe");
        let mut log = String::new();
        for n in 0..3 {
            let task_id = format!("20261102-builder-recorded{n}");
            let lane_root = root.join(".multiverse/worktrees").join(&task_id);
            init_git_lane(&lane_root);
            std::fs::write(lane_root.join("uncommitted.txt"), "oops\n").unwrap();
            log.push_str(&format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\tbranch=multiverse/{task_id}\n\
                 2026-11-02T00:05:00+00:00\tevent=result\ttask={task_id}\tstatus=done\n"
            ));
        }
        let unsettled_id = "20261102-builder-unsettled";
        let dir = task_dir(&root, unsettled_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        let lane_root = root.join(".multiverse/worktrees").join(unsettled_id);
        init_git_lane(&lane_root);
        log.push_str(&format!(
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={unsettled_id}\trole=builder\taccount=seat-a\tbranch=multiverse/{unsettled_id}\n"
        ));
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();

        reset_lane_git_probe_count();
        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 1, "{tasks:?}");
        assert_eq!(tasks[0].task_id, unsettled_id);
        assert_eq!(
            lane_git_probe_count(),
            1,
            "only the unsettled lane should spawn git"
        );
    }

    /// Card `20261117-b-18fd71` item 1: a task whose outcome is already
    /// recorded (`event=result`) must cost zero `read_writer_status`
    /// probes — the recorded status alone decides its fate (`"blocked"`
    /// stays, every other value drops the task), so the lane/main-checkout
    /// status-file read below it in `resolve_one_task` is dead work. Only
    /// the one task with no `event=result` yet may be probed. Same fixture
    /// shape as `recorded_done_lanes_cost_no_live_git_probe`, instrumented
    /// at the status-file read instead of the git spawn.
    #[test]
    fn recorded_outcomes_cost_no_status_file_probe() {
        let root = temp_project("recorded-outcome-no-status-probe");
        let mut log = String::new();
        for (n, outcome) in ["done", "failed", "blocked"].into_iter().enumerate() {
            let task_id = format!("20261102-builder-recorded{n}");
            task_dir(&root, &task_id);
            log.push_str(&format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=builder\taccount=seat-a\n\
                 2026-11-02T00:05:00+00:00\tevent=result\ttask={task_id}\tstatus={outcome}\n"
            ));
        }
        let unsettled_id = "20261102-builder-unsettled";
        let dir = task_dir(&root, unsettled_id);
        std::fs::write(dir.join("status"), "done").unwrap();
        log.push_str(&format!(
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={unsettled_id}\trole=builder\taccount=seat-a\n"
        ));
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();

        reset_status_file_probe_count();
        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 2, "{tasks:?}");
        assert_eq!(
            status_file_probe_count(),
            1,
            "only the unsettled task should read a status file"
        );
    }

    /// A lane revisited by a later `--into` dispatch (two task ids, one
    /// branch) used to cost one `git status --porcelain` spawn per task id
    /// reaching the UNRECORDED-done check, even though both ask about the
    /// identical worktree directory in the same board build.
    /// `lane_probe_cache` collapses that to one spawn per project.
    #[test]
    fn a_lane_shared_by_two_unrecorded_done_tasks_is_probed_once() {
        let root = temp_project("shared-lane-one-probe");
        let lane_id = "20261102-builder-shared";
        let lane_root = root.join(".multiverse/worktrees").join(lane_id);
        init_git_lane(&lane_root);
        let first = lane_id.to_string();
        let second = "20261103-builder-followup".to_string();
        for task_id in [&first, &second] {
            std::fs::write(task_dir(&root, task_id).join("status"), "done").unwrap();
        }
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={first}\trole=builder\taccount=seat-a\tbranch=multiverse/{lane_id}\n\
                 2026-11-03T00:00:00+00:00\tevent=dispatch\ttask={second}\trole=builder\taccount=seat-a\tbranch=multiverse/{lane_id}\n"
            ),
        )
        .unwrap();

        reset_lane_git_probe_count();
        let tasks = resolve_tasks(&root, None, now_utc());
        assert_eq!(tasks.len(), 2, "{tasks:?}");
        for task in &tasks {
            assert!(task.dirty_done_detail.is_none(), "{task:?}");
        }
        assert_eq!(
            lane_git_probe_count(),
            1,
            "both task ids name the same lane; it should be probed once per project"
        );
    }

    fn one_account_config(toml_extra: &str) -> Config {
        let content = format!(
            r#"
[accounts.anthropic-main]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"
short = "cl"
{toml_extra}
"#
        );
        crate::commands::load_config_str(&content, Path::new("config.toml")).expect("valid fixture")
    }

    fn live_source(config: Config, state_dir: &Path) -> LiveSource {
        LiveSource {
            config,
            state_dir: state_dir.to_path_buf(),
            active: false,
            reconcile: false,
            read_only: false,
            watch_tick: None,
            agent_fingerprint: std::cell::Cell::new(0),
            tokens_24h_cache: std::cell::RefCell::new(HashMap::new()),
            frame_cache: std::cell::RefCell::new(FrameCache::new()),
        }
    }

    fn queued_ticket(task_id: &str, project: &str, role: &str) -> mv_state::queue_store::Ticket {
        mv_state::queue_store::Ticket {
            schema_version: mv_state::queue_store::SCHEMA_VERSION,
            task_id: task_id.to_string(),
            project: project.to_string(),
            card: String::new(),
            role: role.to_string(),
            priority: 0,
            enqueued_at: "2026-12-09T00:00:00Z".to_string(),
            seat_chain: vec!["seat-a".to_string()],
            prefer: Vec::new(),
            pin: "unpinned".to_string(),
            pool: "fleet".to_string(),
            reviewing: Vec::new(),
            into: None,
            exclude_vendor: Vec::new(),
            commits: Vec::new(),
            scope: Vec::new(),
            input: Vec::new(),
            title: Some("Queued work".to_string()),
            column: None,
            full: false,
            from_revise: None,
        }
    }

    fn enqueue_queued(state_dir: &Path, task_id: &str, project: &str, role: &str) {
        mv_state::queue_store::QueueStore::new(state_dir)
            .enqueue(
                &queued_ticket(task_id, project, role),
                &format!("# Task {task_id}\n"),
                &serde_json::json!({ "task": task_id }),
            )
            .unwrap();
    }

    /// Slice 5: two queued tickets for the shown project land in IN
    /// PROGRESS with fleet positions; a ticket for another project does
    /// not; missing and empty queues leave the same empty task list.
    #[test]
    fn queued_tickets_appear_in_progress_and_empty_queue_is_unchanged() {
        let root = temp_project("queued-board");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let config = crate::commands::load_config_str(
            &format!("[projects.local]\npath = {:?}\n", root.to_str().unwrap()),
            Path::new("config.toml"),
        )
        .unwrap();
        let source = live_source(config, &state_dir);
        let project = source.config.projects.get("local").unwrap();
        let now = OffsetDateTime::parse(
            "2026-12-09T00:12:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();

        let missing = source.project_snapshot(project, None, now, "-");
        assert!(missing.tasks.is_empty(), "{:?}", missing.tasks);
        std::fs::create_dir_all(mv_state::queue_store::tickets_dir(&state_dir)).unwrap();
        let empty = source.project_snapshot(project, None, now, "-");
        assert!(empty.tasks.is_empty(), "{:?}", empty.tasks);
        let (blocked_empty, progress_empty) = mv_board::card::split_dispatched(&empty.tasks);
        assert!(blocked_empty.is_empty());
        assert!(progress_empty.is_empty());

        enqueue_queued(&state_dir, "20261209-builder-aaaaaa", "local", "builder");
        enqueue_queued(&state_dir, "20261209-scout-bbbbbb", "local", "scout");
        enqueue_queued(&state_dir, "20261209-builder-cccccc", "shared", "builder");
        let snapshot = source.project_snapshot(project, None, now, "-");
        assert_eq!(
            snapshot
                .tasks
                .iter()
                .map(|task| (task.task_id.as_str(), task.state_note.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("20261209-builder-aaaaaa", Some("queued, position 1")),
                ("20261209-scout-bbbbbb", Some("queued, position 2")),
            ]
        );
        assert_eq!(snapshot.tasks[0].elapsed_seconds, Some(720));
        assert_eq!(snapshot.tasks[0].elapsed_text, "12m");
        assert_eq!(snapshot.tasks[0].account, "seat-a");
        assert_eq!(snapshot.tasks[0].role, "builder");
        let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.tasks);
        assert!(blocked.is_empty());
        assert_eq!(progress.len(), 2);
        assert!(progress[0]
            .status_text
            .as_ref()
            .unwrap()
            .contains("queued, position 1"));
        assert!(progress[1]
            .status_text
            .as_ref()
            .unwrap()
            .contains("queued, position 2"));
    }

    /// Revert: `queued_task_snapshots` treating snapshot `Err` as empty,
    /// and the board looks like a missing queue.
    #[test]
    fn a_corrupt_ticket_is_an_unreadable_card_not_an_empty_queue() {
        let root = temp_project("unreadable-queue-board");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let state_dir = root.join("state");
        let tickets = mv_state::queue_store::tickets_dir(&state_dir);
        std::fs::create_dir_all(&tickets).unwrap();
        let task_id = "20261209-builder-aaaaaa";
        let file = format!("000000000003-{task_id}.json");
        std::fs::write(tickets.join(&file), "{").unwrap();
        let config = crate::commands::load_config_str(
            &format!("[projects.local]\npath = {:?}\n", root.to_str().unwrap()),
            Path::new("config.toml"),
        )
        .unwrap();
        let source = live_source(config, &state_dir);
        let project = source.config.projects.get("local").unwrap();
        let now = OffsetDateTime::parse(
            "2026-12-09T00:12:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let snapshot = source.project_snapshot(project, None, now, "-");
        assert_eq!(snapshot.tasks.len(), 1, "{:?}", snapshot.tasks);
        assert_eq!(snapshot.tasks[0].task_id, task_id);
        let note = snapshot.tasks[0].state_note.as_deref().unwrap();
        assert!(note.contains(&format!("corrupt ticket {file}")), "{note}");
        assert!(
            note.contains(&format!("multiverse queue cancel {task_id}")),
            "{note}"
        );
        assert!(
            !note.contains(state_dir.to_str().unwrap()),
            "board copy must not leak the state dir: {note}"
        );
        let (blocked, progress) = mv_board::card::split_dispatched(&snapshot.tasks);
        assert!(blocked.is_empty());
        assert_eq!(progress.len(), 1);
        assert!(
            progress[0]
                .status_text
                .as_ref()
                .unwrap()
                .contains("queue: unreadable"),
            "{:?}",
            progress[0].status_text
        );
    }

    /// Slice 6 falsifier: the board must show grants from the store only,
    /// and an unreadable store as unknown — never as zero reserved lanes.
    #[test]
    fn fleet_health_grants_come_from_the_store_and_unreadable_state_is_unknown() {
        use mv_state::grant_store::{store_path, with_locked, NewGrant};
        let dir = tempfile::tempdir().unwrap();
        let source = live_source(one_account_config(""), dir.path());
        let now = now_utc();
        let at = now.unix_timestamp();
        let busy = [LiveAgent {
            pane_id: "w1:p1".into(),
            name: "alpha-buil-cl".into(),
            status: "working".into(),
        }];

        // Absent store: readable and empty, even with a live worker on the seat.
        let health = source.fleet_health(&[], Some(&busy), now);
        assert_eq!(health.grants, GrantsSnapshot::Known(vec![]));
        assert_eq!(health.accounts[0].grants, GrantsSnapshot::Known(vec![]));
        assert!(!store_path(dir.path()).exists());
        assert!(!mv_state::grant_store::lock_path(dir.path()).exists());

        with_locked(dir.path(), |store| {
            for (id, seat) in [("grant-a", Some("anthropic-main")), ("grant-b", None)] {
                store.create(
                    NewGrant {
                        id: id.into(),
                        project: "alpha".into(),
                        lanes: 3,
                        expires_at: at + 5_400,
                        seat: seat.map(str::to_owned),
                        role: Some("builder".into()),
                        operator: "private-operator".into(),
                        reason: "private-reason".into(),
                        card: None,
                        brief: None,
                    },
                    at - 60,
                )?;
            }
            assert!(store
                .consume(
                    "grant-a",
                    "alpha",
                    Some("anthropic-main"),
                    Some("builder"),
                    at
                )
                .is_some());
            Ok(())
        })
        .unwrap();
        let seat_grant = GrantEntry {
            id: "grant-a".into(),
            project: "alpha".into(),
            remaining: 2,
            used: 1,
            total: 3,
            expires_in: "1h30m".into(),
            seat: Some("anthropic-main".into()),
            role: Some("builder".into()),
        };
        let project_grant = GrantEntry {
            id: "grant-b".into(),
            remaining: 3,
            used: 0,
            seat: None,
            ..seat_grant.clone()
        };
        let health = source.fleet_health(&[], None, now);
        assert_eq!(
            health.grants,
            GrantsSnapshot::Known(vec![seat_grant.clone(), project_grant])
        );
        assert_eq!(
            health.accounts[0].grants,
            GrantsSnapshot::Known(vec![seat_grant])
        );

        for bytes in [
            "{broken",
            r#"{"schema_version":2,"active":{},"history":[]}"#,
        ] {
            std::fs::write(store_path(dir.path()), bytes).unwrap();
            let health = source.fleet_health(&[], Some(&busy), now);
            assert_eq!(health.grants, GrantsSnapshot::Unknown, "{bytes}");
            assert_eq!(
                health.accounts[0].grants,
                GrantsSnapshot::Unknown,
                "{bytes}"
            );
            assert_eq!(
                std::fs::read_to_string(store_path(dir.path())).unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn config_board_color_becomes_force_color() {
        let dir = tempfile::tempdir().unwrap();
        let off = live_source(one_account_config(""), dir.path());
        assert!(!off.force_color());
        let on = live_source(one_account_config("[board]\ncolor = true\n"), dir.path());
        assert!(on.force_color());
    }

    /// Critic finding 6: a seat's cap/lend are written keyed by its
    /// *name* (`accounts limit`/`accounts lend`, via
    /// `commands::accounts::LiveConfig::seat_name`), not its `short`
    /// abbreviation. Reading either back by `short` silently missed every
    /// cap/lend a human actually set — this seat's `short` ("cl") is
    /// deliberately different from its `name` ("anthropic-main") so the
    /// old bug would show up as AVAILABLE/uncapped here instead of AT CAP.
    #[test]
    fn account_snapshot_reads_cap_by_the_accounts_own_name_not_its_short() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = one_account_config("");
        let projects = crate::commands::load_config_str(
            &format!("[projects.sandbox]\npath = '{}'\n", dir.path().display()),
            Path::new("config.toml"),
        )
        .unwrap();
        config.projects = projects.projects;
        std::fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        std::fs::write(dir.path().join(".multiverse/routing.log"), "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261218-builder-aaaaaa\trole=builder\taccount=anthropic-main\tagent=sandbox-buil-cl\n").unwrap();
        mv_engine::seatstate::set_cap(dir.path(), "anthropic-main", Some(1)).unwrap();
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let agents = [LiveAgent {
            pane_id: String::new(),
            name: "sandbox-buil-cl".into(),
            status: "working".into(),
        }];
        let snapshot = source.account_snapshot(&account, Some(&agents), "12:00", now_utc());
        assert_eq!(snapshot.seats_total, Some(1));
        assert_eq!(snapshot.state, AccountState::AtCap);
    }

    /// A capped seat whose open-agent count is unreadable (Herdr
    /// unreachable, `agents: None`) reads AT CAP, the same fail-closed
    /// posture `selector::availability`'s own cap check takes — not
    /// AVAILABLE, which would read as uncapped. An uncapped seat is
    /// unaffected (`account_snapshot_falls_back_to_a_window_placeholder_
    /// with_no_recorded_gauge` above covers that case, implicitly, by
    /// asserting `Available` with no cap configured at all).
    #[test]
    fn account_snapshot_reads_at_cap_when_the_open_count_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_account_config("");
        mv_engine::seatstate::set_cap(dir.path(), "anthropic-main", Some(1)).unwrap();
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.state, AccountState::AtCap);
        assert_eq!(snapshot.seats_total, Some(1));
        assert_eq!(snapshot.seats_free, None);
    }

    /// A seat still scheduled `unavailable_until` a future time reads
    /// FENCED, matching `selector::availability`'s check 2 — `board.py`'s
    /// own `account_states` applies the identical check.
    #[test]
    fn account_snapshot_fences_a_seat_still_unavailable_until_the_future() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_account_config("unavailable_until = \"2999-01-01T00:00:00+00:00\"");
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.state, AccountState::Fenced);
    }

    /// A seat lent off (`accounts lend <seat> off`) reads FENCED even
    /// though `available = true` and no breaker is tripped — check 3 of
    /// `selector::availability`, a human's own switch.
    #[test]
    fn account_snapshot_fences_a_seat_lent_off() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_account_config("");
        mv_engine::seatstate::set_lend(dir.path(), "anthropic-main", false).unwrap();
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.state, AccountState::Fenced);
        assert!(snapshot.detail.as_deref().unwrap().contains("lent off"));
    }

    /// A claude seat with nothing recorded in the shared gauge store still
    /// gets a window line — the literal `board.py`-style fallback, not a
    /// blank card (card `20261102-b-c1a2e5`).
    #[test]
    fn account_snapshot_falls_back_to_a_window_placeholder_with_no_recorded_gauge() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_account_config("");
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);
        assert!(
            !snapshot
                .quota_windows
                .iter()
                .any(|line| line.contains("API billing")),
            "{:?}",
            snapshot.quota_windows
        );
    }

    /// A claude seat whose pool already has a recorded gauge (written by
    /// some other probe, e.g. a classified pane banner) shows that
    /// reading — the same `mv_state::gauge` store `breaker::pool_status`
    /// already reads, so no new dependency is needed for this (card
    /// `20261102-b-c1a2e5`'s own worry).
    #[test]
    fn account_snapshot_reads_a_recorded_gauge_for_a_non_codex_seat() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_account_config("");
        let pool = source_pool(&config, "anthropic-main");
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.entry(pool.clone()).or_default().percent_left = Some(40.0);
        })
        .unwrap();
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.quota_windows, vec!["primary: 40% left"]);
    }

    /// Card `20261204-b-3dbed8`: an antigravity seat reads Home's
    /// `antigravity.json` as the board gauge (lowest `left_pct`). A
    /// missing file is `"window: n/a (no usage gauge)"`, never an error.
    #[test]
    fn account_snapshot_reads_antigravity_seat_usage_as_the_quota_window() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"
[accounts.agy]
kind = "antigravity"
config_dir_var = "ANTIGRAVITY_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "antigravity"
vendor = "antigravity"
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        let missing = live_source(config.clone(), dir.path());
        let account = missing.config.accounts.get("agy").unwrap().clone();
        let snapshot = missing.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);

        let reset = now_utc() + time::Duration::hours(2);
        let reset_utc = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            reset.year(),
            u8::from(reset.month()),
            reset.day(),
            reset.hour(),
            reset.minute(),
            reset.second()
        );
        let path = usage::antigravity_usage_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"seat":"antigravity","plan":"Pro","prompt_credits":500,"flow_credits":100,"models":[{{"model":"Gemini 4 Neon (High)","left_pct":89,"reset_utc":"{reset_utc}"}},{{"model":"Gemini 4 Flash","left_pct":12,"reset_utc":"{reset_utc}"}}]}}"#
            ),
        )
        .unwrap();
        let source = live_source(config, dir.path());
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.quota_windows, vec!["primary: 12% left"]);
    }

    /// Card `20261204-b-0fe31d`: a grok seat reads Home's `grok.json` (or
    /// configured `usage_file`) as the board gauge, and honours staleness
    /// (past reset or >= 6h old returns `"window: n/a (no usage gauge)"` and
    /// does not mark DRAINING).
    #[test]
    fn account_snapshot_reads_grok_seat_usage_and_honors_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"
dispatch_min_quota_percent = 10

[accounts.grok-seat]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "grok"
vendor = "grok"
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        let missing = live_source(config.clone(), dir.path());
        let account = missing.config.accounts.get("grok-seat").unwrap().clone();
        let snapshot = missing.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);

        let now = now_utc();
        let observed = mv_core::time::format_seconds_utc(now - time::Duration::minutes(10));
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(24));
        let path = usage::grok_usage_path(dir.path(), None);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"seat":"grok","plan":"SuperGrok Plus","used_pct":14,"left_pct":86,"resets_at":"{reset}","checked_utc":"{observed}"}}"#
            ),
        )
        .unwrap();
        let fresh = live_source(config.clone(), dir.path());
        let snapshot = fresh.account_snapshot(&account, None, "12:00", now);
        assert_eq!(snapshot.quota_windows, vec!["primary: 86% left"]);
        assert_eq!(snapshot.state, AccountState::Available);

        // Stale reading (7h old, 1% left): ignored on the board and never DRAINING.
        let stale_obs = mv_core::time::format_seconds_utc(now - time::Duration::hours(7));
        std::fs::write(
            &path,
            format!(
                r#"{{"seat":"grok","left_pct":1,"resets_at":"{reset}","checked_utc":"{stale_obs}"}}"#
            ),
        )
        .unwrap();
        let stale = live_source(config, dir.path());
        let snapshot = stale.account_snapshot(&account, None, "12:00", now);
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);
        assert_eq!(snapshot.state, AccountState::Available);
    }

    /// Card `20261204-b-f8e69e`: a claude seat reads Home's `claude.json` as
    /// the board summary, never leaks `source`, falls back to `"window: n/a
    /// (no usage gauge)"` when missing/malformed/stale, and marks DRAINING
    /// only on fresh exhausted/low readings.
    #[test]
    fn account_snapshot_reads_claude_seat_usage_summary_and_honors_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"
dispatch_min_quota_percent = 10

[accounts.claude-seat]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"
pool = "claude"
vendor = "claude"
"#;
        let mut config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        config.accounts.get_mut("claude-seat").unwrap().usage_file = Some(
            crate::commands::accounts::claude_seat_usage_path(dir.path(), None)
                .to_str()
                .unwrap()
                .to_owned(),
        );
        let now = now_utc();

        let missing = live_source(config.clone(), dir.path());
        let account = missing.config.accounts.get("claude-seat").unwrap().clone();
        let snapshot = missing.account_snapshot(&account, None, "12:00", now);
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);
        assert_eq!(snapshot.state, AccountState::Available);

        let path = crate::commands::accounts::claude_seat_usage_path(dir.path(), None);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ truncated").unwrap();
        let malformed = live_source(config.clone(), dir.path());
        let snapshot = malformed.account_snapshot(&account, None, "12:00", now);
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);
        assert_eq!(snapshot.state, AccountState::Available);

        let observed = now - time::Duration::minutes(5);
        let observed_min = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}Z",
            observed.year(),
            u8::from(observed.month()),
            observed.day(),
            observed.hour(),
            observed.minute()
        );
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(48));
        std::fs::write(
            &path,
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/board-secret","state":"available","accounts":2,"with_room":2,"next_capacity_at":null,"per_account":[{{"account":"account 1","five_hour_used":0.33,"weekly_used":0.43,"threshold":0.6,"weekly_resets":"{reset}"}}],"checked_utc":"{observed_min}"}}"#
            ),
        )
        .unwrap();
        let fresh = live_source(config.clone(), dir.path());
        let snapshot = fresh.account_snapshot(&account, None, "12:00", now);
        assert_eq!(
            snapshot.quota_windows,
            vec!["pacing: 2/2 seats with room before reset · ~57% weekly left · worst 72% used (43%/60% weekly)"]
        );
        assert_eq!(snapshot.state, AccountState::Available);
        assert!(snapshot.quota_windows.iter().all(|line| !line
            .contains("internal.example.invalid")
            && !line.contains("board-secret")));

        // Exhausted fresh reading drains the seat on the board.
        std::fs::write(
            &path,
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/board-secret","state":"exhausted","accounts":2,"with_room":0,"next_capacity_at":"{reset}","per_account":[{{"account":"account 1","five_hour_used":0.5,"weekly_used":0.62,"threshold":0.6,"weekly_resets":"{reset}"}}],"checked_utc":"{observed_min}"}}"#
            ),
        )
        .unwrap();
        let exhausted = live_source(config.clone(), dir.path());
        let snapshot = exhausted.account_snapshot(&account, None, "12:00", now);
        assert_eq!(
            snapshot.quota_windows,
            vec!["pacing: 0/2 seats with room before reset · ~38% weekly left · worst 100% used (62%/60% weekly)"]
        );
        assert_eq!(snapshot.state, AccountState::Draining);

        // Stale reading (7h old, exhausted): ignored on the board and never DRAINING.
        let stale_obs = now - time::Duration::hours(7);
        let stale_min = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}Z",
            stale_obs.year(),
            u8::from(stale_obs.month()),
            stale_obs.day(),
            stale_obs.hour(),
            stale_obs.minute()
        );
        std::fs::write(
            &path,
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/board-secret","state":"exhausted","accounts":2,"with_room":0,"next_capacity_at":"{reset}","per_account":[{{"account":"account 1","five_hour_used":0.5,"weekly_used":0.62,"threshold":0.6,"weekly_resets":"{reset}"}}],"checked_utc":"{stale_min}"}}"#
            ),
        )
        .unwrap();
        let stale = live_source(config, dir.path());
        let snapshot = stale.account_snapshot(&account, None, "12:00", now);
        assert_eq!(snapshot.quota_windows, vec!["window: n/a (no usage gauge)"]);
        assert_eq!(snapshot.state, AccountState::Available);
    }

    #[test]
    fn claude_board_pool_opt_in_preserves_an_independent_sidecar_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::commands::accounts::claude_seat_usage_path(dir.path(), None);
        let content = format!(
            r#"
dispatch_min_quota_percent = 10
[accounts.gateway]
kind = "claude"
vendor = "claude"
pool = "claude:gateway"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = {:?}
usage_file = {:?}
[accounts.independent]
kind = "claude"
vendor = "claude"
pool = "claude:independent"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = {:?}
"#,
            dir.path().join("gateway-config"),
            path,
            dir.path().join("independent-config"),
        );
        let config = crate::commands::load_config_str(&content, Path::new("config.toml")).unwrap();
        let now = now_utc();
        let reset = now + time::Duration::hours(48);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!(
            r#"{{"version":1,"seat":"claude","source":"private-source-sentinel","state":"available","accounts":5,"with_room":3,"observed_at":"{}","per_account":[{{"weekly_used":0.57,"threshold":0.6,"weekly_resets":"{}"}}]}}"#,
            mv_core::time::format_seconds_utc(now),
            mv_core::time::format_seconds_utc(reset),
        )).unwrap();
        let sidecar = usage::parse_claude_statusline(
            &format!(
                r#"{{"rate_limits":{{"seven_day":{{"used_percentage":42,"resets_at":{}}}}}}}"#,
                reset.unix_timestamp()
            ),
            "claude:independent",
            now - time::Duration::minutes(1),
        )
        .unwrap();
        usage::write_claude_usage_sidecar(dir.path(), &sidecar).unwrap();
        // An old release's newer gateway observation must not hide the sidecar.
        mv_state::gauge::with_locked(dir.path(), |gauges| {
            gauges.insert(
                "claude:independent".into(),
                mv_state::gauge::GaugeEntry {
                    vendor: Some("claude".into()),
                    percent_left: Some(5.0),
                    label: Some("3/5 with room · 57%/60% weekly".into()),
                    observed_at: Some(mv_core::time::format_seconds_utc(now)),
                    resets_at: Some(mv_core::time::format_seconds_utc(reset)),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let store = mv_state::gauge::store_path(dir.path());
        let before = std::fs::read(&store).unwrap();
        let mut source = live_source(config, dir.path());
        source.read_only = true;
        let gateway =
            source.account_snapshot(&source.config.accounts["gateway"], None, "12:00", now);
        assert_eq!(
            gateway.quota_windows,
            vec!["pacing: 3/5 seats with room before reset · ~43% weekly left · worst 95% used (57%/60% weekly)"]
        );
        assert_eq!(gateway.state, AccountState::Available);
        let independent =
            source.account_snapshot(&source.config.accounts["independent"], None, "12:00", now);
        assert_eq!(independent.quota_windows, vec!["primary: 58% left"]);
        assert_eq!(independent.state, AccountState::Available);
        assert_eq!(
            std::fs::read(&store).unwrap(),
            before,
            "board must not persist gauges"
        );

        std::fs::remove_file(usage::claude_usage_sidecar_path(
            dir.path(),
            "claude:independent",
        ))
        .unwrap();
        let unknown =
            source.account_snapshot(&source.config.accounts["independent"], None, "12:00", now);
        assert_eq!(unknown.quota_windows, vec!["window: n/a (no usage gauge)"]);
    }

    fn source_pool(config: &Config, name: &str) -> String {
        config.accounts.get(name).unwrap().pool.clone()
    }

    /// A seat otherwise usable but at or below the fleet-wide quota floor
    /// reads DRAINING, not AVAILABLE — `board.py`'s `is_draining` check,
    /// gated on `dispatch_min_quota_percent` (0 disables it, so this test
    /// sets one explicitly).
    #[test]
    fn account_snapshot_marks_a_usable_seat_draining_at_or_below_the_fleet_floor() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_account_config("");
        let mut config = config;
        config.dispatch_min_quota_percent = 10;
        let pool = source_pool(&config, "anthropic-main");
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.entry(pool.clone()).or_default().percent_left = Some(5.0);
        })
        .unwrap();
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.state, AccountState::Draining);
    }

    /// Card `20261105-b-901769`: `QuotaReading::at_or_below` used to
    /// compare raw percents, so a gauge whose own window had already
    /// reset still read DRAINING on the board. `board.py`'s `is_draining`
    /// ignores that window; this reuses `accounts::gauge_is_stale` so
    /// the two surfaces agree.
    #[test]
    fn account_snapshot_does_not_mark_draining_from_a_stale_gauge() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = one_account_config("");
        config.dispatch_min_quota_percent = 10;
        let pool = source_pool(&config, "anthropic-main");
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                pool.clone(),
                mv_state::gauge::GaugeEntry {
                    percent_left: Some(5.0),
                    observed_at: Some("2020-01-01T00:00:00Z".to_owned()),
                    resets_at: Some("2020-01-01T05:00:00Z".to_owned()),
                    window_minutes: Some(300),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let source = live_source(config, dir.path());
        let account = source
            .config
            .accounts
            .get("anthropic-main")
            .unwrap()
            .clone();
        let snapshot = source.account_snapshot(&account, None, "12:00", now_utc());
        assert_eq!(snapshot.state, AccountState::Available);
    }

    /// A stale primary must not hide a still-live, still-critical
    /// secondary — the same per-window split `accounts::draining_detail`
    /// already applies through `gauge_is_stale`.
    #[test]
    fn at_or_below_uses_each_window_observation_time() {
        let now = time::macros::datetime!(2026-12-04 07:00:00 UTC);
        let mut entry: mv_state::gauge::GaugeEntry = serde_json::from_value(serde_json::json!({
            "percent_left": 58,
            "observed_at": "2026-12-04T07:00:00+00:00",
            "secondary_percent_left": 1,
            "observed_at_secondary": "2026-12-04T00:00:00+00:00"
        }))
        .unwrap();
        let reading = |entry: &mv_state::gauge::GaugeEntry| {
            QuotaReading {
                primary: entry.percent_left,
                secondary: entry.percent_left_secondary,
                ..Default::default()
            }
            .with_clocks(entry)
        };
        assert!(
            !reading(&entry).at_or_below(10.0, now),
            "a fresh primary must not revive a stale, low secondary"
        );
        entry.extra.remove("observed_at_secondary");
        assert!(
            reading(&entry).at_or_below(10.0, now),
            "legacy entries share the primary observation time"
        );
        entry.observed_at = Some("2026-12-04T00:00:00+00:00".into());
        entry.extra.insert(
            "observed_at_secondary".into(),
            serde_json::json!("2026-12-04T07:00:00+00:00"),
        );
        assert!(
            reading(&entry).at_or_below(10.0, now),
            "a stale primary must not hide a fresh, low secondary"
        );
        entry.percent_left = Some(1.0);
        entry.percent_left_secondary = Some(58.0);
        assert!(
            !reading(&entry).at_or_below(10.0, now),
            "a fresh secondary must not revive a stale, low primary"
        );
    }

    #[test]
    fn at_or_below_ignores_a_stale_primary_but_still_sees_a_live_secondary() {
        // One hour after observation, well inside GAUGE_MAX_AGE, so only
        // a window whose own reset clock is already past is stale.
        let now = time::macros::datetime!(2020-01-01 01:00:00 UTC);
        let reading = QuotaReading {
            primary: Some(1.0),
            secondary: Some(5.0),
            summary: None,
            observed_at: breaker::parse_stored_timestamp("2020-01-01T00:00:00Z"),
            observed_at_secondary: breaker::parse_stored_timestamp("2020-01-01T00:00:00Z"),
            resets_at: breaker::parse_stored_timestamp("2020-01-01T00:30:00Z"),
            resets_at_secondary: breaker::parse_stored_timestamp("2020-01-08T00:00:00Z"),
            window_minutes: Some(300),
            window_minutes_secondary: Some(10080),
        };
        assert!(
            reading.at_or_below(10.0, now),
            "a live secondary at or below the floor is still draining"
        );
        let both_stale = QuotaReading {
            resets_at_secondary: breaker::parse_stored_timestamp("2020-01-01T00:30:00Z"),
            window_minutes_secondary: Some(300),
            ..reading
        };
        assert!(
            !both_stale.at_or_below(10.0, now),
            "once every window is past its own reset, the reading is not draining"
        );
    }

    /// Card `20261102-b-624f17`'s ordering gap, hit from the board's own
    /// `--all` scope this time: `config.projects` is a `BTreeMap`, so
    /// resolving `BoardScope::All` by calling `.values()` on it lists
    /// `alpha` before `zeta` regardless of which one `config.toml`
    /// declared first. Python's board walks `config.projects` in file
    /// order, so this must too.
    #[test]
    fn board_scope_all_lists_projects_in_declaration_order_not_alphabetical_order() {
        let content = r#"
[accounts.seat]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"
short = "cl"

[projects.zeta]
path = "/tmp/zeta"

[projects.zeta.chains]
scout = ["seat"]

[projects.alpha]
path = "/tmp/alpha"

[projects.alpha.chains]
scout = ["seat"]
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        let dir = tempfile::tempdir().unwrap();
        let source = live_source(config, dir.path());
        let resolved = source.resolve_scope(&BoardScope::All).unwrap();
        let Resolved::Projects(projects, _) = resolved else {
            panic!("expected BoardScope::All to resolve to a project list");
        };
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["zeta", "alpha"]);
    }

    #[test]
    fn task_event_index_matches_per_task_last_write_scans() {
        let root = temp_project("task-event-index");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let a = "20261102-builder-aaaaaa";
        let b = "20261102-scout-bbbbbb";
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask={a}\trole=builder\taccount=first\n\
                 2026-11-02T00:01:00+00:00\tevent=dispatch\ttask={a}\trole=builder\taccount=second\n\
                 2026-11-02T00:02:00+00:00\tevent=started\ttask={a}\n\
                 2026-11-02T00:03:00+00:00\tevent=limit\ttask={a}\n\
                 2026-11-02T00:04:00+00:00\tevent=limit\ttask={a}\n\
                 2026-11-02T00:05:00+00:00\tevent=result\ttask={a}\tstatus=none\n\
                 2026-11-02T00:06:00+00:00\tevent=result\ttask={a}\tstatus=blocked\n\
                 2026-11-02T00:07:00+00:00\tevent=acknowledged\ttask={a}\n\
                 2026-11-02T00:08:00+00:00\tevent=dispatch\ttask={b}\trole=scout\taccount=seat-b\n"
            ),
        )
        .unwrap();
        let records: Vec<LogRecord> =
            index_records(&root.join(".multiverse/routing.log"), Selector::Tasks)
                .unwrap()
                .iter()
                .filter_map(|r| r.parse().ok())
                .collect();
        let events = index_task_events(&records);
        for (task_id, entry) in &events {
            assert_eq!(
                entry.dispatch,
                latest_matching(&records, "dispatch", task_id)
            );
            assert_eq!(entry.started, latest_matching(&records, "started", task_id));
            assert_eq!(entry.outcome, latest_outcome(&records, task_id));
            let limited = records
                .iter()
                .filter(|r| {
                    r.event() == "limit"
                        && r.fields.get("task").map(String::as_str) == Some(*task_id)
                })
                .count() as u32;
            assert_eq!(entry.limited_count, limited);
        }
        assert_eq!(
            events
                .get(a)
                .unwrap()
                .dispatch
                .unwrap()
                .fields
                .get("account"),
            Some(&"second".to_string())
        );
        assert_eq!(events.get(a).unwrap().limited_count, 2);
        assert_eq!(
            events.get(a).unwrap().outcome.unwrap().fields.get("status"),
            Some(&"blocked".to_string())
        );
    }

    /// Card `20261225-b-d9cf34`: a lane adopted after a failed-to-start
    /// outcome is shown running, not failed. No other outcome is cleared.
    #[test]
    fn a_started_after_a_failed_start_clears_the_indexed_outcome() {
        let index = |state: &str| {
            let records: Vec<LogRecord> = [
                "event=dispatch\ttask=a".to_string(),
                format!("event=result\ttask=a\tstatus=failed\tstate={state}"),
                "event=started\ttask=a\tpane=w1:p1".to_string(),
            ]
            .iter()
            .map(|line| {
                mv_state::log::parse(&format!("2026-12-20T00:00:00+00:00\t{line}")).unwrap()
            })
            .collect();
            let events = index_task_events(&records);
            events["a"].outcome.is_some()
        };
        assert!(!index("failed-to-start"));
        assert!(index("lane-setup-failed"));
    }

    #[cfg(unix)]
    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl ScopedEnvVar {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    #[cfg(unix)]
    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// Recursive snapshot of every directory and file under `root` (including
    /// `root` itself): relative path, raw bytes (for files), and
    /// `(mtime, mtime_nsec)` so any create, rewrite, or touch is detected.
    #[cfg(unix)]
    fn snapshot_tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>, i64, i64)> {
        use std::os::unix::fs::MetadataExt;
        fn walk(base: &Path, current: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>, i64, i64)>) {
            let meta = std::fs::symlink_metadata(current).unwrap();
            let rel = current.strip_prefix(base).unwrap().to_path_buf();
            let bytes = if meta.is_file() {
                Some(std::fs::read(current).unwrap())
            } else {
                None
            };
            out.push((rel, bytes, meta.mtime(), meta.mtime_nsec()));
            if meta.is_dir() {
                let mut entries: Vec<PathBuf> = std::fs::read_dir(current)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                entries.sort();
                for entry in entries {
                    walk(base, &entry, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn set_file_mtime_past(path: &Path, seconds_ago: u64) {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }

    #[cfg(unix)]
    fn write_sentinel_grok_script(dir: &Path, sentinel: &Path, payload: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-grok");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'invoked\\n' > '{}'\nprintf '%s\\n' '{}'\n",
                sentinel.display(),
                payload.replace('\'', "'\\''"),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    /// Card `20261204-b-9f89d4` (R1): in read-only mode, `claude_tokens_24h`
    /// reads an existing cache if present and never creates or updates
    /// `claude-token-scan-cache.tsv`.
    // Unix only: it sets or reads Unix modes.
    #[cfg(unix)]
    #[test]
    fn claude_tokens_24h_read_only_reads_existing_cache_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("projects").join("demo");
        std::fs::create_dir_all(&project_dir).unwrap();
        let path = project_dir.join("session.jsonl");
        let original = concat!(
            r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n",
        );
        std::fs::write(&path, original).unwrap();
        let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let cache_path = claude_token_cache_path(state_dir.path(), dir.path().to_str().unwrap());

        // Cold cache in read-only mode computes the total without creating the cache file.
        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), true),
            Some(15)
        );
        assert!(
            !cache_path.exists(),
            "read-only scan must not create claude-token-scan-cache.tsv"
        );

        // Warm the cache in writable mode, then replace bytes while keeping
        // identical size+mtime so only a cache hit still reports 15.
        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), false),
            Some(15)
        );
        assert!(cache_path.is_file());
        set_file_mtime_past(&cache_path, 30);

        let replaced = concat!(
            r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":99,"output_tokens":9}}}"#,
            "\n",
        );
        assert_eq!(original.len(), replaced.len());
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, replaced).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        // Add a second uncached file so `cache_changed` is true and an ungated
        // save would rewrite `claude-token-scan-cache.tsv`.
        std::fs::write(
            project_dir.join("second.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp_ms":200,"message":{"usage":{"input_tokens":7}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let before = snapshot_tree(state_dir.path());
        assert_eq!(
            claude_tokens_24h(dir.path().to_str().unwrap(), now, state_dir.path(), true),
            Some(22)
        );
        assert_eq!(
            snapshot_tree(state_dir.path()),
            before,
            "read-only scan must keep cache file bytes and mtime unchanged"
        );
    }

    /// Card `20261204-b-9f89d4` (R1): running the real `LiveSource` board
    /// producer in read-only mode (`--read-only` or `MULTIVERSE_READ_ONLY=1`)
    /// leaves the entire temp `state_dir` tree (files, bytes, mtimes) unchanged
    /// across both empty and pre-seeded state dirs, even with live Claude and
    /// Codex transcripts present.
    // Unix only: it sets or reads Unix modes.
    #[cfg(unix)]
    #[test]
    fn board_read_only_leaves_state_dir_tree_unchanged() {
        let root = temp_project("board-ro-tree");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let claude_home = root.join("claude-home");
        let claude_projects = claude_home.join("projects").join("demo");
        std::fs::create_dir_all(&claude_projects).unwrap();
        let now = now_utc();
        let ts_ms = now.unix_timestamp() * 1000;
        let session_path = claude_projects.join("s1.jsonl");
        std::fs::write(
            &session_path,
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":1000,\"output_tokens\":250}}}}}}\n"
            ),
        )
        .unwrap();

        let codex_home = root.join("codex-home");
        let codex_sessions = codex_home.join("sessions/2026/12/05");
        std::fs::create_dir_all(&codex_sessions).unwrap();
        std::fs::write(
            codex_sessions.join("rollout.jsonl"),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":35}}}}\n",
        )
        .unwrap();

        let config_path = root.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.demo]\npath = {:?}\n\n\
                 [accounts.claude-main]\nkind = \"claude\"\nvendor = \"claude\"\npool = \"claude\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\n\n\
                 [accounts.codex-main]\nkind = \"codex\"\nvendor = \"codex\"\npool = \"codex\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n\n\
                 [accounts.grok-main]\nkind = \"grok\"\nvendor = \"grok\"\npool = \"grok\"\n\
                 config_dir_var = \"GROK_HOME\"\nconfig_dir = \"<<PLACEHOLDER: path>>\"\n",
                root.to_str().unwrap(),
                claude_home.to_str().unwrap(),
                codex_home.to_str().unwrap(),
            ),
        )
        .unwrap();
        let fake = fake_board_herdr(&root, r#"printf '%s\n' '{"result":{"agents":[]}}'"#);

        let _state = StateDirEnvGuard::set(&state_dir);

        let assert_snapshot_accounts = |view: BoardView, expected_grok: &str| {
            let BoardView::Project(snapshot) = view else {
                panic!("expected single-project board view");
            };
            let accounts = &snapshot.fleet_health.accounts;
            let claude = accounts.iter().find(|a| a.name == "claude-main").unwrap();
            assert_eq!(claude.tokens_24h.as_deref(), Some("1.2K"));
            let codex = accounts.iter().find(|a| a.name == "codex-main").unwrap();
            assert_eq!(codex.quota_windows, vec!["primary: 65% left"]);
            let grok = accounts.iter().find(|a| a.name == "grok-main").unwrap();
            assert_eq!(grok.quota_windows, vec![expected_grok]);
        };

        // 1. Empty state dir with explicit `--read-only` flag.
        {
            let _ro = ScopedEnvVar::remove("MULTIVERSE_READ_ONLY");
            let before = snapshot_tree(&state_dir);
            let args = crate::args::command()
                .try_get_matches_from([
                    "multiverse",
                    "--config",
                    config_path.to_str().unwrap(),
                    "board",
                    "--read-only",
                ])
                .unwrap();
            let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
            assert!(source.read_only);
            assert!(!source.reconcile);
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            assert_snapshot_accounts(view, "window: n/a (no usage gauge)");
            assert_eq!(
                snapshot_tree(&state_dir),
                before,
                "--read-only must leave empty state_dir tree unchanged"
            );
        }

        // 2. Empty state dir with `MULTIVERSE_READ_ONLY=1` and no CLI flag.
        {
            let _ro = ScopedEnvVar::set("MULTIVERSE_READ_ONLY", "1");
            let before = snapshot_tree(&state_dir);
            let args = crate::args::command()
                .try_get_matches_from([
                    "multiverse",
                    "--config",
                    config_path.to_str().unwrap(),
                    "board",
                ])
                .unwrap();
            let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
            assert!(source.read_only);
            assert!(!source.reconcile);
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            assert_snapshot_accounts(view, "window: n/a (no usage gauge)");
            assert_eq!(
                snapshot_tree(&state_dir),
                before,
                "MULTIVERSE_READ_ONLY=1 must leave empty state_dir tree unchanged"
            );
        }

        // 3. Pre-seeded state dir (existing cache + existing gauge-state.json +
        // a newly added uncached transcript so a writable pass would rewrite
        // both files): verify files, bytes, and mtimes stay unchanged.
        assert_eq!(
            claude_tokens_24h(claude_home.to_str().unwrap(), now, &state_dir, false),
            Some(1250)
        );
        mv_state::gauge::with_locked(&state_dir, |map| {
            map.insert(
                "grok".to_owned(),
                mv_state::gauge::GaugeEntry {
                    vendor: Some("grok".to_owned()),
                    percent_left: Some(82.0),
                    label: Some("weekly limit".to_owned()),
                    observed_at: Some(mv_core::time::format_seconds_utc(
                        now - time::Duration::minutes(5),
                    )),
                    resets_at: Some(mv_core::time::format_seconds_utc(
                        now + time::Duration::hours(24),
                    )),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let cache_path = claude_token_cache_path(&state_dir, claude_home.to_str().unwrap());
        let gauge_path = mv_state::gauge::store_path(&state_dir);
        set_file_mtime_past(&cache_path, 30);
        set_file_mtime_past(&gauge_path, 30);

        // Add a second transcript file so the cache is stale relative to disk.
        std::fs::write(
            claude_projects.join("s2.jsonl"),
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":500}}}}}}\n"
            ),
        )
        .unwrap();

        let before = snapshot_tree(&state_dir);
        for (env_ro, extra_flags) in [(false, vec!["--read-only"]), (true, vec![])] {
            let _ro = if env_ro {
                ScopedEnvVar::set("MULTIVERSE_READ_ONLY", "1")
            } else {
                ScopedEnvVar::remove("MULTIVERSE_READ_ONLY")
            };
            let mut argv = vec![
                "multiverse",
                "--config",
                config_path.to_str().unwrap(),
                "board",
            ];
            argv.extend(extra_flags);
            let args = crate::args::command().try_get_matches_from(argv).unwrap();
            let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("expected single-project board view");
            };
            let claude = snapshot
                .fleet_health
                .accounts
                .iter()
                .find(|a| a.name == "claude-main")
                .unwrap();
            assert_eq!(claude.tokens_24h.as_deref(), Some("1.8K"));
            let grok = snapshot
                .fleet_health
                .accounts
                .iter()
                .find(|a| a.name == "grok-main")
                .unwrap();
            assert_eq!(grok.quota_windows, vec!["primary: 82% left"]);
            assert_eq!(
                snapshot_tree(&state_dir),
                before,
                "pre-seeded state_dir tree (files, bytes, mtimes) must stay unchanged (env_ro={env_ro})"
            );
        }
    }

    /// Card `20261204-b-a2324e` (R2): `board` (both default and `--read-only`)
    /// must never spawn `MULTIVERSE_GROK_BIN` (`grok usage --json`); it reads
    /// passively from `gauge-state.json` and Home's seat-usage file.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn board_never_spawns_grok_bin_and_uses_stored_or_file_gauge() {
        let root = temp_project("board-no-grok-spawn");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sentinel = root.join("grok-invoked");
        let now = now_utc();
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(24));
        let live_payload = format!(r#"{{"left_pct":91,"resets_at":"{reset}"}}"#);
        let grok_bin = write_sentinel_grok_script(&root, &sentinel, &live_payload);

        mv_state::gauge::with_locked(&state_dir, |map| {
            map.insert(
                "grok".to_owned(),
                mv_state::gauge::GaugeEntry {
                    vendor: Some("grok".to_owned()),
                    percent_left: Some(77.0),
                    label: Some("weekly limit".to_owned()),
                    observed_at: Some(mv_core::time::format_seconds_utc(
                        now - time::Duration::minutes(10),
                    )),
                    resets_at: Some(reset.clone()),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        let config_path = root.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.demo]\npath = {:?}\n\n\
                 [accounts.grok-seat]\nkind = \"grok\"\nvendor = \"grok\"\npool = \"grok\"\n\
                 config_dir_var = \"GROK_HOME\"\nconfig_dir = \"<<PLACEHOLDER: path>>\"\n",
                root.to_str().unwrap()
            ),
        )
        .unwrap();
        let fake = fake_board_herdr(&root, r#"printf '%s\n' '{"result":{"agents":[]}}'"#);

        let _state = StateDirEnvGuard::set(&state_dir);
        let _grok = ScopedEnvVar::set(usage::GROK_BIN_ENV, &grok_bin);
        let _ro = ScopedEnvVar::remove("MULTIVERSE_READ_ONLY");

        for extra_flags in [vec!["--no-reconcile"], vec!["--read-only"]] {
            let mut argv = vec![
                "multiverse",
                "--config",
                config_path.to_str().unwrap(),
                "board",
            ];
            argv.extend(extra_flags);
            let args = crate::args::command().try_get_matches_from(argv).unwrap();
            let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("expected single-project board view");
            };
            let grok = snapshot
                .fleet_health
                .accounts
                .iter()
                .find(|a| a.name == "grok-seat")
                .unwrap();
            assert_eq!(grok.quota_windows, vec!["primary: 77% left"]);
            assert!(
                !sentinel.exists(),
                "board must never spawn MULTIVERSE_GROK_BIN"
            );
        }

        // A newer seat-usage file supersedes the older stored gauge, still
        // without spawning `MULTIVERSE_GROK_BIN`.
        let file_path = usage::grok_usage_path(&state_dir, None);
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        let newer_obs = mv_core::time::format_seconds_utc(now - time::Duration::minutes(2));
        std::fs::write(
            &file_path,
            format!(
                r#"{{"seat":"grok","left_pct":86,"resets_at":"{reset}","checked_utc":"{newer_obs}"}}"#
            ),
        )
        .unwrap();
        let args = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "--config",
                config_path.to_str().unwrap(),
                "board",
                "--read-only",
            ])
            .unwrap();
        let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let BoardView::Project(snapshot) = view else {
            panic!("expected single-project board view");
        };
        let grok = snapshot
            .fleet_health
            .accounts
            .iter()
            .find(|a| a.name == "grok-seat")
            .unwrap();
        assert_eq!(grok.quota_windows, vec!["primary: 86% left"]);
        assert!(
            !sentinel.exists(),
            "board with seat-usage file must never spawn MULTIVERSE_GROK_BIN"
        );
    }

    #[cfg(unix)]
    #[test]
    fn board_watch_poll_loop_never_spawns_provider_or_writes_gauge_state() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let project = dir.path().join("alpha");
        std::fs::create_dir_all(&project).unwrap();
        let codex_home = dir.path().join("codex-home");
        let sessions = codex_home.join("sessions/2026/12/06");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-1.jsonl"),
            r#"{"type":"token_count","payload":{"rate_limits":{"primary":{"used_percent":40}}}}"#,
        )
        .unwrap();

        let sentinel = dir.path().join("provider-ran");
        let provider = dir.path().join("fake-provider");
        std::fs::write(
            &provider,
            format!(
                "#!/bin/sh\necho ran > '{}'\nprintf '%s\\n' '{{\"left\":11}}'\n",
                sentinel.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();

        let fake_herdr = dir.path().join("fake-herdr");
        std::fs::write(
            &fake_herdr,
            "#!/bin/sh\nprintf '%s\\n' '{\"result\":{\"agents\":[]}}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_herdr, std::fs::Permissions::from_mode(0o700)).unwrap();

        let config_path = state_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
[accounts.provider-seat]
kind = "claude"
vendor = "claude"
pool = "claude:provider"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"

[accounts.provider-seat.usage]
kind = "command"
argv = ["{}"]
min_interval_s = 0

[accounts.provider-seat.usage.map]
pct_left = "/left"
scale = "percent"

[accounts.codex-seat]
kind = "codex"
vendor = "codex"
pool = "codex:seat"
config_dir_var = "CODEX_HOME"
config_dir = "{}"

[projects.alpha]
path = "{}"
"#,
                provider.display(),
                codex_home.display(),
                project.display(),
            ),
        )
        .unwrap();

        let _state = StateDirEnvGuard::set(&state_dir);
        let _ro = ScopedEnvVar::remove("MULTIVERSE_READ_ONLY");

        // Repeated non-read-only snapshots (identical to `board --watch`'s
        // poll loop) must never spawn the provider or create gauge-state.json.
        let args = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "--config",
                config_path.to_str().unwrap(),
                "board",
            ])
            .unwrap();
        let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
        assert!(!source.read_only);
        for _ in 0..3 {
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake_herdr.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("expected project view");
            };
            let codex = snapshot
                .fleet_health
                .accounts
                .iter()
                .find(|a| a.name == "codex-seat")
                .unwrap();
            assert_eq!(codex.quota_windows, vec!["primary: 60% left"]);
            let prov = snapshot
                .fleet_health
                .accounts
                .iter()
                .find(|a| a.name == "provider-seat")
                .unwrap();
            assert_eq!(prov.quota_windows, vec!["window: n/a (no usage gauge)"]);
        }
        assert!(
            !sentinel.exists(),
            "board --watch poll loop must never spawn configured provider"
        );
        assert!(
            !mv_state::gauge::store_path(&state_dir).exists(),
            "board --watch poll loop must never write gauge-state.json"
        );

        // Once a write path refreshes the normalized gauge, every board poll
        // displays the exact normalized percent without modifying gauge-state.json.
        let now = now_utc();
        mv_state::gauge::with_locked(&state_dir, |map| {
            map.insert(
                "claude:provider".into(),
                mv_state::gauge::GaugeEntry {
                    vendor: Some("claude".into()),
                    percent_left: Some(62.0),
                    observed_at: Some(mv_core::time::format_seconds_utc(now)),
                    resets_at: Some(mv_core::time::format_seconds_utc(
                        now + time::Duration::hours(2),
                    )),
                    window_minutes: Some(300),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let before = std::fs::read(mv_state::gauge::store_path(&state_dir)).unwrap();
        for _ in 0..2 {
            let (_, view) = source
                .snapshot_with(&BoardScope::All, fake_herdr.to_str().unwrap())
                .unwrap();
            let BoardView::Project(snapshot) = view else {
                panic!("expected project view");
            };
            let prov = snapshot
                .fleet_health
                .accounts
                .iter()
                .find(|a| a.name == "provider-seat")
                .unwrap();
            assert_eq!(prov.quota_windows, vec!["primary: 62% left"]);
            assert_eq!(prov.provider_error, None);
            let card = mv_board::accounts::render_account_cards(std::slice::from_ref(prov), 60);
            assert!(
                !card.iter().any(|line| line.contains("provider error")),
                "{card:?}"
            );
        }
        assert!(!sentinel.exists());
        assert_eq!(
            std::fs::read(mv_state::gauge::store_path(&state_dir)).unwrap(),
            before
        );

        // Card `20261206-b-cf7898`: a later failed refresh keeps the old
        // percent and stores only the error kind; the seat card marks it
        // (read through the same `read_seat_gauge` view as `accounts
        // usage`) and the builtin seat stays unmarked.
        mv_state::gauge::with_locked(&state_dir, |map| {
            map.get_mut("claude:provider")
                .unwrap()
                .extra
                .insert("last_error".into(), "http_status".into());
        })
        .unwrap();
        let before = std::fs::read(mv_state::gauge::store_path(&state_dir)).unwrap();
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake_herdr.to_str().unwrap())
            .unwrap();
        let BoardView::Project(snapshot) = view else {
            panic!("expected project view");
        };
        let accounts = &snapshot.fleet_health.accounts;
        let prov = accounts.iter().find(|a| a.name == "provider-seat").unwrap();
        assert_eq!(prov.quota_windows, vec!["primary: 62% left"]);
        assert_eq!(prov.provider_error.as_deref(), Some("http_status"));
        let codex = accounts.iter().find(|a| a.name == "codex-seat").unwrap();
        assert_eq!(codex.provider_error, None);
        let card = mv_board::accounts::render_account_cards(accounts, 120).join("\n");
        assert_eq!(
            card.matches("provider error: http_status").count(),
            1,
            "{card}"
        );
        assert!(!sentinel.exists());
        assert_eq!(
            std::fs::read(mv_state::gauge::store_path(&state_dir)).unwrap(),
            before
        );
    }

    /// Slice 5 falsifier (Seer `20261207-seer-66336f`): two Claude accounts
    /// pointing at different config dirs keep separate per-dir cache files
    /// instead of evicting one another, so the second round re-parses 0 files
    /// and matches an uncached scan.
    #[test]
    fn claude_tokens_24h_per_dir_cache_avoids_thrash_across_accounts() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let uncached_state = tempfile::tempdir().unwrap();
        let now = now_utc();
        let ts_ms = now.unix_timestamp() * 1000;

        let proj_a = dir_a.path().join("projects").join("p1");
        let proj_b = dir_b.path().join("projects").join("p2");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        for (idx, tokens) in [20u64, 50, 80].into_iter().enumerate() {
            std::fs::write(
                proj_a.join(format!("s{idx}.jsonl")),
                format!(
                    "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":{tokens}}}}}}}\n"
                ),
            )
            .unwrap();
        }
        // Include an aged-out transcript (>24h) to verify it does not force
        // unnecessary cache rewrites on warm runs.
        let old_path = proj_a.join("old.jsonl");
        std::fs::write(
            &old_path,
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":999}}}}}}\n"
            ),
        )
        .unwrap();
        set_file_mtime_past(&old_path, 48 * 3600);

        for (idx, tokens) in [100u64, 120, 200].into_iter().enumerate() {
            std::fs::write(
                proj_b.join(format!("s{idx}.jsonl")),
                format!(
                    "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":{tokens}}}}}}}\n"
                ),
            )
            .unwrap();
        }

        let dir_a_str = dir_a.path().to_str().unwrap();
        let dir_b_str = dir_b.path().to_str().unwrap();
        let expected_a = claude_tokens_24h(dir_a_str, now, uncached_state.path(), true);
        let expected_b = claude_tokens_24h(dir_b_str, now, uncached_state.path(), true);
        assert_eq!(expected_a, Some(150));
        assert_eq!(expected_b, Some(420));

        // Round 1: cold per-dir caches parse each of the 6 recent files once.
        reset_claude_transcript_parse_count();
        assert_eq!(
            claude_tokens_24h(dir_a_str, now, state_dir.path(), false),
            expected_a
        );
        assert_eq!(
            claude_tokens_24h(dir_b_str, now, state_dir.path(), false),
            expected_b
        );
        assert_eq!(claude_transcript_parse_count(), 6);

        // Round 2: both caches remain warm -> 0 re-parses and identical totals.
        reset_claude_transcript_parse_count();
        assert_eq!(
            claude_tokens_24h(dir_a_str, now, state_dir.path(), false),
            expected_a
        );
        assert_eq!(
            claude_tokens_24h(dir_b_str, now, state_dir.path(), false),
            expected_b
        );
        assert_eq!(
            claude_transcript_parse_count(),
            0,
            "second round must re-parse 0 files across both Claude config dirs"
        );

        let cache_a = claude_token_cache_path(state_dir.path(), dir_a_str);
        let cache_b = claude_token_cache_path(state_dir.path(), dir_b_str);
        assert_ne!(cache_a, cache_b);
        assert!(cache_a.is_file());
        assert!(cache_b.is_file());
    }

    /// Slice 5: within one poll, `gauge::load` runs once (not once per
    /// account) and accounts sharing `(kind, config_dir)` share a single
    /// `tokens_24h` computation.
    #[test]
    fn fleet_health_loads_gauge_once_and_deduplicates_shared_token_dirs_per_poll() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now = now_utc();
        let ts_ms = now.unix_timestamp() * 1000;

        let claude_a = root.path().join("claude-a");
        let claude_b = root.path().join("claude-b");
        let codex_a = root.path().join("codex-a");
        std::fs::create_dir_all(claude_a.join("projects/p1")).unwrap();
        std::fs::create_dir_all(claude_b.join("projects/p2")).unwrap();
        std::fs::create_dir_all(codex_a.join("sessions/2026/12")).unwrap();

        std::fs::write(
            claude_a.join("projects/p1/s1.jsonl"),
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":1200}}}}}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            claude_b.join("projects/p2/s1.jsonl"),
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":3400}}}}}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            codex_a.join("sessions/2026/12/rollout.jsonl"),
            "{\"type\":\"event_msg\",\"payload\":{\"info\":{\"total_token_usage\":{\"input_tokens\":2000,\"output_tokens\":500}}}}\n",
        )
        .unwrap();

        let claude_a_slash = format!("{}/", claude_a.display());
        let config = crate::commands::load_config_str(
            &format!(
                "[projects.demo]\npath = {:?}\n\n\
                 [accounts.claude-a]\nkind = \"claude\"\nvendor = \"claude\"\nshort = \"ca\"\npool = \"claude:a\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\n\n\
                 [accounts.claude-a-alias]\nkind = \"claude\"\nvendor = \"claude\"\nshort = \"cb\"\npool = \"claude:a-alias\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\n\n\
                 [accounts.claude-b]\nkind = \"claude\"\nvendor = \"claude\"\nshort = \"cc\"\npool = \"claude:b\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\n\n\
                 [accounts.codex-a]\nkind = \"codex\"\nvendor = \"codex\"\nshort = \"cx\"\npool = \"codex:a\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n",
                root.path().to_str().unwrap(),
                claude_a.to_str().unwrap(),
                claude_a_slash,
                claude_b.to_str().unwrap(),
                codex_a.to_str().unwrap(),
            ),
            Path::new("config.toml"),
        )
        .unwrap();

        let source = live_source(config, &state_dir);
        reset_gauge_load_count();
        reset_token_24h_read_count();
        let health = source.fleet_health(&[], None, now);

        assert_eq!(
            gauge_load_count(),
            1,
            "gauge::load must run once per poll across all 4 accounts"
        );
        assert_eq!(
            token_24h_read_count(),
            3,
            "4 accounts across 3 unique (kind, config_dir) keys must perform 3 token reads"
        );

        let by_name = |name: &str| {
            health
                .accounts
                .iter()
                .find(|a| a.name == name)
                .unwrap()
                .tokens_24h
                .as_deref()
        };
        assert_eq!(by_name("claude-a"), Some("1.2K"));
        assert_eq!(by_name("claude-a-alias"), Some("1.2K"));
        assert_eq!(by_name("claude-b"), Some("3.4K"));
        assert_eq!(by_name("codex-a"), Some("2.5K"));
    }

    /// Slice 5: in watch mode, `tokens_24h` is read once per unique
    /// `(kind, config_dir)` per watch tick (0 reads on intermediate polls),
    /// `gauge::load` stays once per poll, and live Herdr agent state is never
    /// cached across polls.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn watch_mode_caches_tokens_24h_per_tick_without_caching_herdr_state() {
        let root = temp_project("board-watch-tokens");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now = now_utc();
        let ts_ms = now.unix_timestamp() * 1000;

        let claude_dir = root.join("claude-home");
        let codex_dir = root.join("codex-home");
        std::fs::create_dir_all(claude_dir.join("projects/demo")).unwrap();
        std::fs::create_dir_all(codex_dir.join("sessions/2026/12")).unwrap();

        std::fs::write(
            claude_dir.join("projects/demo/s1.jsonl"),
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":1000}}}}}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            codex_dir.join("sessions/2026/12/rollout.jsonl"),
            "{\"type\":\"event_msg\",\"payload\":{\"info\":{\"total_token_usage\":{\"input_tokens\":400,\"output_tokens\":100}}}}\n",
        )
        .unwrap();

        let config_path = root.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.demo]\npath = {:?}\n\n\
                 [projects.demo.chains]\nbuilder = [\"claude-1\"]\n\n\
                 [accounts.claude-1]\nkind = \"claude\"\nvendor = \"claude\"\nshort = \"cl\"\npool = \"claude:1\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\n\n\
                 [accounts.claude-2]\nkind = \"claude\"\nvendor = \"claude\"\nshort = \"c2\"\npool = \"claude:2\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\n\n\
                 [accounts.codex-1]\nkind = \"codex\"\nvendor = \"codex\"\nshort = \"cx\"\npool = \"codex:1\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n",
                root.to_str().unwrap(),
                claude_dir.to_str().unwrap(),
                claude_dir.to_str().unwrap(),
                codex_dir.to_str().unwrap(),
            ),
        )
        .unwrap();

        let herdr_payload = root.join("herdr-agents.json");
        std::fs::write(&herdr_payload, r#"{"result":{"agents":[]}}"#).unwrap();
        let fake = fake_board_herdr(&root, &format!("cat {:?}", herdr_payload.to_str().unwrap()));

        let _state = StateDirEnvGuard::set(&state_dir);
        let args = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "--config",
                config_path.to_str().unwrap(),
                "board",
                "--watch",
                "300",
            ])
            .unwrap();
        let source = LiveSource::load(args.subcommand_matches("board").unwrap()).unwrap();
        assert_eq!(source.watch_tick, Some(std::time::Duration::from_secs(300)));

        // Poll 1: 1 gauge load, 2 token reads (1 for shared claude dir, 1 for codex).
        reset_gauge_load_count();
        reset_token_24h_read_count();
        let (_, view1) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        assert_eq!(gauge_load_count(), 1);
        assert_eq!(token_24h_read_count(), 2);
        let BoardView::Project(snap1) = view1 else {
            panic!("expected single-project board view");
        };
        assert_eq!(snap1.fleet_health.accounts_running, Some(0));
        let cl1 = snap1
            .fleet_health
            .accounts
            .iter()
            .find(|a| a.name == "claude-1")
            .unwrap();
        assert_eq!(cl1.tokens_24h.as_deref(), Some("1.0K"));
        assert_eq!(cl1.seats_open, Some(0));

        // Poll 2 inside the same 300s watch tick, with updated live Herdr state:
        // 0 token reads, 1 gauge load, and live Herdr state reflects immediately.
        std::fs::write(
            &herdr_payload,
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"demo-buil-cl","agent_status":"working"}]}}"#,
        )
        .unwrap();
        reset_gauge_load_count();
        reset_token_24h_read_count();
        let (_, view2) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        assert_eq!(gauge_load_count(), 1);
        assert_eq!(
            token_24h_read_count(),
            0,
            "intermediate watch poll inside the tick must not re-read transcripts"
        );
        let BoardView::Project(snap2) = view2 else {
            panic!("expected single-project board view");
        };
        assert_eq!(snap2.fleet_health.accounts_running, Some(1));
        let cl1 = snap2
            .fleet_health
            .accounts
            .iter()
            .find(|a| a.name == "claude-1")
            .unwrap();
        assert_eq!(
            cl1.seats_open,
            Some(0),
            "a hand-started pane does not consume the account cap"
        );
        assert_eq!(cl1.tokens_24h.as_deref(), Some("1.0K"));

        // Add a new transcript and advance past the 300s watch tick:
        // exactly 1 token read per unique (kind, config_dir), and only the new
        // Claude transcript is parsed (the unchanged s1.jsonl hits disk cache).
        // Anchor `after_tick` to the cache's own `computed_at` (and the
        // post-snapshot clock) rather than the pre-setup `now` so any stall
        // between setup and `snapshot_with` cannot pull `after_tick` back
        // inside the 300s watch tick.
        let cached_at = source
            .tokens_24h_cache
            .borrow()
            .values()
            .map(|entry| entry.computed_at)
            .max()
            .expect("watch poll must populate tokens_24h_cache");
        let after_tick = cached_at.max(now_utc()) + time::Duration::seconds(305);
        let after_ts_ms = after_tick.unix_timestamp() * 1000;
        std::fs::write(
            claude_dir.join("projects/demo/s2.jsonl"),
            format!(
                "{{\"type\":\"assistant\",\"timestamp_ms\":{after_ts_ms},\"message\":{{\"usage\":{{\"input_tokens\":500}}}}}}\n"
            ),
        )
        .unwrap();
        reset_gauge_load_count();
        reset_token_24h_read_count();
        reset_claude_transcript_parse_count();
        let health3 = source.fleet_health(&[], None, after_tick);
        assert_eq!(gauge_load_count(), 1);
        assert_eq!(token_24h_read_count(), 2);
        assert_eq!(claude_transcript_parse_count(), 1);
        let cl1 = health3
            .accounts
            .iter()
            .find(|a| a.name == "claude-1")
            .unwrap();
        let cl2 = health3
            .accounts
            .iter()
            .find(|a| a.name == "claude-2")
            .unwrap();
        assert_eq!(cl1.tokens_24h.as_deref(), Some("1.5K"));
        assert_eq!(cl2.tokens_24h.as_deref(), Some("1.5K"));

        // Another poll inside the new tick does 0 token reads again.
        reset_gauge_load_count();
        reset_token_24h_read_count();
        let _ = source.fleet_health(&[], None, after_tick + time::Duration::seconds(10));
        assert_eq!(gauge_load_count(), 1);
        assert_eq!(token_24h_read_count(), 0);
    }

    #[cfg(unix)]
    struct FrameCacheFixture {
        _root: TempDir,
        _herdr: HerdrEnvGuard,
        source: LiveSource,
        fake: PathBuf,
        alpha: PathBuf,
        beta: PathBuf,
        gamma: PathBuf,
        alpha_task: String,
    }

    #[cfg(unix)]
    fn frame_cache_fixture(tag: &str) -> FrameCacheFixture {
        let root = temp_project(tag);
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let alpha = root.join("alpha");
        let beta = root.join("beta");
        let gamma = root.join("gamma");
        for dir in [&alpha, &beta, &gamma] {
            std::fs::create_dir_all(dir.join(".multiverse")).unwrap();
            std::fs::write(dir.join(".multiverse/routing.log"), "").unwrap();
        }
        let alpha_task = "20261211-builder-aaaaaa";
        std::fs::write(
            alpha.join(".multiverse/routing.log"),
            format!(
                "2026-12-11T00:00:00+00:00\tevent=dispatch\ttask={alpha_task}\trole=builder\taccount=seat-a\n"
            ),
        )
        .unwrap();
        task_dir(&alpha, alpha_task);
        let config = crate::commands::load_config_str(
            &format!(
                "[projects.alpha]\npath = {:?}\n[projects.beta]\npath = {:?}\n[projects.gamma]\npath = {:?}\n",
                alpha.to_str().unwrap(),
                beta.to_str().unwrap(),
                gamma.to_str().unwrap(),
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, &state_dir);
        source.watch_tick = Some(Duration::from_secs(300));
        let fake = fake_board_herdr(&root, r#"printf '%s\n' '{"result":{"agents":[]}}'"#);
        let herdr = HerdrEnvGuard::set(&fake);
        source.set_frame_clock(Instant::now());
        FrameCacheFixture {
            _root: root,
            _herdr: herdr,
            source,
            fake,
            alpha,
            beta,
            gamma,
            alpha_task: alpha_task.to_string(),
        }
    }

    #[cfg(unix)]
    fn poll_board(fixture: &FrameCacheFixture) -> BoardView {
        fixture
            .source
            .snapshot_with(&BoardScope::All, fixture.fake.to_str().unwrap())
            .unwrap()
            .1
    }

    #[cfg(unix)]
    fn fleet_projects(view: &BoardView) -> &[ProjectSnapshot] {
        match view {
            BoardView::Fleet(snapshot) => snapshot.projects.as_slice(),
            BoardView::Project(snapshot) => std::slice::from_ref(&snapshot.project),
            BoardView::Message(_) => &[],
        }
    }

    #[cfg(unix)]
    fn fleet_health_of(view: &BoardView) -> &FleetHealth {
        match view {
            BoardView::Fleet(snapshot) => &snapshot.fleet_health,
            BoardView::Project(snapshot) => &snapshot.fleet_health,
            BoardView::Message(_) => panic!("message view has no fleet health"),
        }
    }

    /// (i) First poll: 1 load per project.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn frame_cache_first_poll_loads_each_project_log_once() {
        let fixture = frame_cache_fixture("frame-cache-i");
        reset_log_load_count();
        let view = poll_board(&fixture);
        assert_eq!(log_load_count(), 3, "one LogSnapshot::read per project");
        assert_eq!(fleet_projects(&view).len(), 3);
    }

    /// (ii) An unchanged second poll: 0 loads.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn frame_cache_unchanged_poll_loads_nothing() {
        let fixture = frame_cache_fixture("frame-cache-ii");
        let _ = poll_board(&fixture);
        reset_log_load_count();
        let _ = poll_board(&fixture);
        assert_eq!(log_load_count(), 0);
    }

    /// (iii) After a `ProjectLog::append` adds a dispatch to one project:
    /// that project loads 1, the others 0, and the new task shows.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn frame_cache_append_reloads_only_the_changed_project_and_shows_the_task() {
        let fixture = frame_cache_fixture("frame-cache-iii");
        let _ = poll_board(&fixture);
        reset_log_load_count();
        let new_id = "20261211-builder-cccccc";
        mv_state::log::ProjectLog::new(&fixture.gamma)
            .append(&format!(
                "2026-12-11T00:00:00+00:00\tevent=dispatch\ttask={new_id}\trole=builder\taccount=seat-a"
            ))
            .unwrap();
        let view = poll_board(&fixture);
        assert_eq!(log_load_count(), 1, "only the appended project reloads");
        let seen: Vec<&str> = fleet_projects(&view)
            .iter()
            .flat_map(|project| project.tasks.iter().map(|task| task.task_id.as_str()))
            .collect();
        assert!(
            seen.contains(&new_id),
            "new dispatch must appear in the view, got {seen:?}"
        );
    }

    /// (iv) Writing a status file with no log change: the task card changes
    /// on the next poll.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn frame_cache_status_file_change_without_log_write_updates_the_card() {
        let fixture = frame_cache_fixture("frame-cache-iv");
        let view1 = poll_board(&fixture);
        let before = fleet_projects(&view1)
            .iter()
            .find(|project| project.name == "alpha")
            .unwrap()
            .tasks
            .iter()
            .find(|task| task.task_id == fixture.alpha_task)
            .cloned()
            .unwrap();
        assert_eq!(before.live_status, Some(LiveAgentStatus::Awaiting));
        std::fs::write(
            fixture
                .alpha
                .join(".multiverse/tasks")
                .join(&fixture.alpha_task)
                .join("status"),
            "done",
        )
        .unwrap();
        reset_log_load_count();
        let view2 = poll_board(&fixture);
        assert_eq!(log_load_count(), 0);
        let after = fleet_projects(&view2)
            .iter()
            .find(|project| project.name == "alpha")
            .unwrap()
            .tasks
            .iter()
            .find(|task| task.task_id == fixture.alpha_task)
            .cloned()
            .unwrap();
        assert_eq!(after.live_status, Some(LiveAgentStatus::Unrecorded));
        assert_ne!(before.state_note, after.state_note);
    }

    /// (v) Advancing the injected clock past the tick: every entry reloads.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn frame_cache_advancing_the_clock_past_the_tick_reloads_every_entry() {
        let fixture = frame_cache_fixture("frame-cache-v");
        let _ = poll_board(&fixture);
        reset_log_load_count();
        fixture.source.advance_frame_clock(Duration::from_secs(301));
        let _ = poll_board(&fixture);
        assert_eq!(log_load_count(), 3);
    }

    /// (vi) An open ask with a damaged close record still shows as owed.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn frame_cache_damaged_close_leaves_the_ask_owed() {
        let fixture = frame_cache_fixture("frame-cache-vi");
        let ask = mv_state::log::encode_versioned(
            "2026-12-11T00:00:00+00:00",
            1,
            "message",
            &[
                ("id", "ask-1"),
                ("from", "alpha"),
                ("to", "beta"),
                ("body", "\"please look\""),
                ("ask", "1"),
            ],
        )
        .unwrap();
        let damaged = mv_state::log::encode_versioned(
            "2026-12-11T00:00:01+00:00",
            2,
            "close",
            &[("re", "notanumber"), ("reason", "\"x\"")],
        )
        .unwrap();
        std::fs::write(
            fixture.beta.join(".multiverse/routing.log"),
            format!("{ask}\n{damaged}\n"),
        )
        .unwrap();
        let view = poll_board(&fixture);
        let owed = &fleet_health_of(&view).owed_replies;
        assert!(
            owed.iter()
                .any(|reply| reply.project == "beta" && reply.sender == "alpha" && reply.seq == 1),
            "damaged close must keep the ask owed, got {owed:?}"
        );
    }

    #[cfg(unix)]
    fn board_header(fixture: &FrameCacheFixture) -> String {
        fixture
            .source
            .snapshot_with(&BoardScope::All, fixture.fake.to_str().unwrap())
            .unwrap()
            .0
            .unwrap_or_default()
    }

    /// Card `20261218-b-79595e`: damaged routing lines and a pending sweep
    /// retry marker each get one header line per project; a healthy fleet
    /// gets none.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn header_labels_damaged_lines_and_a_pending_retry_only_when_present() {
        let fixture = frame_cache_fixture("degraded-header");
        let healthy = board_header(&fixture);
        assert!(!healthy.contains("damaged"), "{healthy}");
        assert!(!healthy.contains("retry"), "{healthy}");
        assert!(!healthy.contains("degraded"), "{healthy}");

        let good = mv_state::log::encode_versioned(
            "2026-12-11T00:00:00+00:00",
            1,
            "update",
            &[("project", "beta")],
        )
        .unwrap();
        let bad = good.replace("project=beta", "project=betb");
        std::fs::write(
            fixture.beta.join(".multiverse/routing.log"),
            format!("{good}\n{bad}\n{bad}\n{bad}\n"),
        )
        .unwrap();
        mv_state::tasks::write_routing_retry(
            &fixture.source.state_dir,
            "gamma",
            &["20261211-builder-gggggg".to_string()],
            "No space left on device (os error 28)",
            time::macros::datetime!(2026-12-11 01:00:00 UTC),
        )
        .unwrap();
        let header = board_header(&fixture);
        assert!(
            header
                .lines()
                .any(|line| line == "beta: 3 damaged routing lines skipped"),
            "{header}"
        );
        assert!(
            header.lines().any(|line| line
                == "gamma: routing retry pending since 2026-12-11T01:00:00+00:00 (1 outcome not recorded)"),
            "{header}"
        );
        assert!(!header.contains("alpha:"), "{header}");
    }

    /// Card `20261218-b-79595e`: a one-shot board whose own reconcile
    /// append fails says so in the header instead of rendering the task as
    /// if nothing were owed.
    #[cfg(unix)]
    #[test]
    fn header_names_a_reconcile_append_this_frame_could_not_make() {
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = frame_cache_fixture("degraded-reconcile");
        let dir = task_dir(&fixture.alpha, &fixture.alpha_task);
        std::fs::write(dir.join("status"), "done\n").unwrap();
        std::fs::write(dir.join("result.md"), "# Result\ndone.\n").unwrap();
        let log = fixture.alpha.join(".multiverse/routing.log");
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().append(true).open(&log).is_ok() {
            // Running with privileges that ignore file modes: the append
            // cannot be made to fail this way, so there is nothing to show.
            return;
        }
        fixture.source.reconcile = true;
        let header = board_header(&fixture);
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            header.lines().any(|line| line
                == "alpha: degraded: routing append failed; 1 outcome not recorded; next sweep retries"),
            "{header}"
        );
    }

    /// The index answers exactly what the slice scans it replaced did: the
    /// first agent on a shared pane, any agent's name, and a name only
    /// while some agent carrying it reads `blocked`.
    #[test]
    fn live_agent_index_keeps_first_pane_match_and_any_name_semantics() {
        let agent = |pane: &str, name: &str, status: &str| LiveAgent {
            pane_id: pane.into(),
            name: name.into(),
            status: status.into(),
        };
        let agents = [
            agent("w1:p1", "first", "working"),
            agent("w1:p1", "second", "blocked"),
            agent("w2:p1", "first", "idle"),
        ];
        let index = LiveAgentIndex::new(&agents);
        assert_eq!(
            index.by_pane("w1:p1").map(|a| a.name.as_str()),
            Some("first")
        );
        assert_eq!(
            index.by_pane("w2:p1").map(|a| a.status.as_str()),
            Some("idle")
        );
        assert!(index.by_pane("w3:p1").is_none());
        assert!(index.has_name("first") && index.has_name("second"));
        assert!(!index.has_name("third"));
        assert!(index.has_blocked_name("second"));
        assert!(!index.has_blocked_name("first"));
    }

    /// 200 projects, 5000 dispatched tasks and 5000 live agents through the
    /// real snapshot path, then the merged render: every task resolves
    /// against its own pane, the rendered output stays bounded by the column
    /// card limit, and the whole frame finishes inside a generous hang guard
    /// (per-task scans of the agent listing made this O(tasks × agents)).
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn large_fleet_snapshot_resolves_every_task_and_renders_bounded_output() {
        let root = temp_project("board-large-fleet");
        let mut config = String::new();
        let mut agents = Vec::new();
        for p in 0..200 {
            let project = root.join(format!("p{p:03}"));
            std::fs::create_dir_all(project.join(".multiverse")).unwrap();
            let mut log = String::new();
            for t in 0..25 {
                let task = format!("20000101-scout-{p:03}{t:03}");
                let pane = format!("w{p}:p{t}");
                let agent = format!("p{p:03}-scou-{t}");
                log.push_str(&format!(
                    "2000-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\taccount=seat\tagent={agent}\n\
                     2000-01-01T00:00:01Z\tevent=started\ttask={task}\tpane={pane}\n"
                ));
                agents.push(format!(
                    r#"{{"pane_id":"{pane}","name":"{agent}","agent_status":"working"}}"#
                ));
            }
            std::fs::write(project.join(".multiverse/routing.log"), log).unwrap();
            config.push_str(&format!(
                "[projects.p{p:03}]\npath = {:?}\n",
                project.to_str().unwrap()
            ));
        }
        std::fs::write(
            root.join("agents.json"),
            format!(r#"{{"result":{{"agents":[{}]}}}}"#, agents.join(",")),
        )
        .unwrap();
        let config = crate::commands::load_config_str(&config, Path::new("config.toml")).unwrap();
        let mut source = live_source(config, &root.join("state"));
        source.read_only = true;
        let fake = fake_board_herdr(
            &root,
            r#"cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'agent list') cat agents.json ;;
*) exit 1 ;;
esac"#,
        );
        let started = std::time::Instant::now();
        let (_, view) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        let BoardView::Fleet(fleet) = view else {
            panic!("expected the fleet view");
        };
        assert_eq!(fleet.projects.len(), 200);
        let tasks: Vec<_> = fleet.projects.iter().flat_map(|p| &p.tasks).collect();
        assert_eq!(tasks.len(), 5000);
        assert!(
            tasks
                .iter()
                .all(|task| task.live_status == Some(LiveAgentStatus::Running)),
            "every task should match its own live pane"
        );
        let options = mv_board::render::RenderOptions {
            width: 160,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: mv_board::render::CardsPerRow::Auto,
            statuses: mv_board::render::StatusFilter::all(),
        };
        let lines = mv_board::render::render_merged(&fleet, &options);
        assert!(
            lines.iter().any(|line| line.contains("+4990 more")),
            "{}",
            lines.join("\n")
        );
        assert!(lines.len() < 400, "{} lines", lines.len());
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "snapshot and render of 5000 tasks took {:?}",
            started.elapsed()
        );
    }

    /// Card `20261221-b-35c372`: one project with one seat, whose state dir
    /// holds `gauge` as `gauge-state.json` when `Some`. Returns one frame's
    /// header, how many gauge reads that poll made, and the store path.
    #[cfg(unix)]
    fn gauge_frame_header(tag: &str, gauge: Option<&[u8]>) -> (String, u32, PathBuf) {
        store_frame_header(tag, "gauge-state.json", gauge, false)
    }

    #[cfg(unix)]
    fn store_frame_header(
        tag: &str,
        filename: &str,
        bytes: Option<&[u8]>,
        directory: bool,
    ) -> (String, u32, PathBuf) {
        let root = target_project(tag);
        let project = root.join("demo");
        std::fs::create_dir_all(project.join(".multiverse")).unwrap();
        std::fs::write(project.join(".multiverse/routing.log"), "").unwrap();
        let codex_home = root.join("codex-home");
        std::fs::create_dir_all(&codex_home).unwrap();
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let store = state_dir.join(filename);
        if directory {
            std::fs::create_dir(&store).unwrap();
        }
        if let Some(bytes) = bytes {
            std::fs::write(&store, bytes).unwrap();
        }
        let config = crate::commands::load_config_str(
            &format!(
                "[projects.demo]\npath = {:?}\n\n\
                 [accounts.codex-a]\nkind = \"codex\"\nvendor = \"codex\"\nshort = \"cx\"\npool = \"codex:a\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n",
                project.to_str().unwrap(),
                codex_home.to_str().unwrap(),
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let mut source = live_source(config, &state_dir);
        source.read_only = true;
        let (_fake_dir, fake) = fake_herdr_in_target(r#"printf '%s\n' '{"result":{"agents":[]}}'"#);
        let _herdr = HerdrEnvGuard::set(&fake);
        reset_gauge_load_count();
        let (header, _) = source
            .snapshot_with(&BoardScope::All, fake.to_str().unwrap())
            .unwrap();
        if filename != "gauge-state.json" {
            if directory {
                assert!(store.is_dir());
            } else if let Some(bytes) = bytes {
                assert_eq!(std::fs::read(&store).unwrap(), bytes);
            } else {
                assert!(!store.exists());
            }
        }
        (header.unwrap_or_default(), gauge_load_count(), store)
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn board_frame_names_damaged_and_directory_admission_stores_in_header() {
        for filename in ["breaker-state.json", "seat-state.json"] {
            for directory in [false, true] {
                let tag = format!("admission-{filename}-{directory}");
                let bytes: Option<&[u8]> = if directory { None } else { Some(b"{not json") };
                let (header, _, store) = store_frame_header(&tag, filename, bytes, directory);
                let note = header
                    .lines()
                    .find(|line| line.starts_with("degraded: admission state unreadable:"))
                    .expect("in-frame degraded note");
                assert!(note.contains(&store.display().to_string()), "{header}");
                assert!(note.contains("aside to reset"), "{header}");
                assert_eq!(note, mv_board::layout::sanitize_field(note));
            }
            let (header, _, _) = store_frame_header(
                &format!("admission-missing-{filename}"),
                filename,
                None,
                false,
            );
            assert!(!header.contains("admission state unreadable"), "{header}");
        }
    }

    /// Card `20261221-b-35c372`: a damaged `gauge-state.json` is one
    /// sanitized `degraded:` header line naming the file, from the poll's
    /// single gauge read; a missing store adds none. Revert check: read
    /// through `gauge::load` in `load_gauges` again and the line is gone.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn damaged_gauge_store_is_one_header_line_from_one_read_per_poll() {
        let (healthy, reads, _) = gauge_frame_header("gauge-missing", None);
        assert_eq!(reads, 1, "one gauge read per poll");
        assert!(!healthy.contains("gauge store"), "{healthy}");

        let (header, reads, store) = gauge_frame_header("gauge-damaged", Some(b"{not json"));
        assert_eq!(reads, 1, "still one gauge read per poll when damaged");
        let lines: Vec<&str> = header
            .lines()
            .filter(|line| line.contains("gauge store"))
            .collect();
        assert_eq!(lines.len(), 1, "{header}");
        assert!(
            lines[0].starts_with(&format!(
                "degraded: gauge store {} did not parse (",
                store.display()
            )),
            "{header}"
        );
        assert!(
            lines[0].ends_with("; quota gauges show as unknown"),
            "{header}"
        );
        assert_eq!(lines[0], mv_board::layout::sanitize_field(lines[0]));
    }

    /// Card `20261221-b-35c372`: `board --watch` draws in the alternate
    /// screen, so a frame over a damaged gauge store prints nothing on
    /// stderr — neither from `load_gauges` nor from the breaker view
    /// (`breaker::pool_status` re-reads the store through the printing
    /// `gauge::load`). libtest captures `eprintln!`, so the frame runs in a
    /// child copy of this test binary with `--nocapture`, and the parent
    /// reads the child's real stderr. Revert check: put
    /// `breaker::pool_status` back in `account_snapshot_with` and the
    /// child's stderr carries the gauge warning.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn board_frame_over_a_damaged_gauge_store_writes_nothing_to_stderr() {
        const CHILD: &str = "MV_CLI_BOARD_STDERR_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (header, _, _) = gauge_frame_header("gauge-stderr-child", Some(b"[1, 2"));
            assert!(header.contains("degraded: gauge store "), "{header}");
            return;
        }
        let path = module_path!();
        let name = format!(
            "{}::board_frame_over_a_damaged_gauge_store_writes_nothing_to_stderr",
            path.split_once("::").map_or(path, |(_, rest)| rest)
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed"),
            "the child must have run exactly this test:\n{stdout}"
        );
        assert!(stderr.is_empty(), "board wrote to stderr:\n{stderr}");
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn board_frame_over_damaged_admission_stores_writes_nothing_to_stderr() {
        const CHILD: &str = "MV_CLI_BOARD_ADMISSION_STDERR_CHILD";
        if std::env::var_os(CHILD).is_some() {
            for filename in ["breaker-state.json", "seat-state.json"] {
                let (header, _, _) = store_frame_header(
                    &format!("admission-stderr-{filename}"),
                    filename,
                    Some(b"{not json"),
                    false,
                );
                assert!(
                    header.contains("degraded: admission state unreadable:"),
                    "{header}"
                );
            }
            return;
        }
        let path = module_path!();
        let name = format!(
            "{}::board_frame_over_damaged_admission_stores_writes_nothing_to_stderr",
            path.split_once("::").map_or(path, |(_, rest)| rest)
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Capacity reads cover the whole fleet even in a one-project view.
    /// Neither the worker reader nor the account-cap reader may print a
    /// history error over the watch screen or turn it into a zero count.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn board_frame_over_unavailable_capacity_history_writes_nothing_to_stderr() {
        const CHILD: &str = "MV_CLI_BOARD_CAPACITY_STDERR_CHILD";
        if std::env::var_os(CHILD).is_some() {
            for shape in ["missing", "directory"] {
                let dir = tempfile::tempdir().unwrap();
                let root = crate::commands::canonical(dir.path()).unwrap();
                let demo = root.join("demo");
                // Exercise header sanitization as well as path reporting.
                let gone = root.join("gone\npath");
                let codex_home = root.join("codex-home");
                for path in [&demo, &gone, &codex_home] {
                    std::fs::create_dir_all(path).unwrap();
                }
                let demo = demo.canonicalize().unwrap();
                let gone = gone.canonicalize().unwrap();
                let codex_home = codex_home.canonicalize().unwrap();
                let state_dir = root.join("state");
                let config = crate::commands::load_config_str(
                    &format!(
                        "[projects.demo]\npath = {:?}\n[projects.gone]\npath = {:?}\n\
                         [accounts.seat]\nkind = \"codex\"\nshort = \"cx\"\npool = \"codex:test\"\n\
                         config_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n",
                        demo.to_str().unwrap(),
                        gone.to_str().unwrap(),
                        codex_home.to_str().unwrap(),
                    ),
                    Path::new("config.toml"),
                )
                .unwrap();
                mv_engine::seatstate::set_cap(&state_dir, "seat", Some(2)).unwrap();
                let mut source = live_source(config, &state_dir);
                source.read_only = true;
                let (_fake_dir, fake) =
                    fake_herdr_in_target(r#"printf '%s\n' '{"result":{"agents":[]}}'"#);
                let _herdr = HerdrEnvGuard::set(&fake);
                let scope = BoardScope::Named(vec!["demo".to_string()]);
                // A real project with no routing.log is known empty.
                let (header, view) = source
                    .snapshot_with(&scope, fake.to_str().unwrap())
                    .unwrap();
                assert!(!header.unwrap_or_default().contains("degraded:"));
                assert_eq!(fleet_health_of(&view).accounts_running, Some(0));

                let failed_path = if shape == "missing" {
                    std::fs::remove_dir(&gone).unwrap();
                    gone.clone()
                } else {
                    let log = gone.join(".multiverse/routing.log");
                    std::fs::create_dir_all(&log).unwrap();
                    log
                };
                for scope in [scope, BoardScope::All] {
                    let (header, view) = source
                        .snapshot_with(&scope, fake.to_str().unwrap())
                        .unwrap();
                    let header = header.unwrap();
                    let notes: Vec<_> = header
                        .lines()
                        .filter(|line| line.contains("worker and seat counts unknown"))
                        .collect();
                    assert_eq!(notes.len(), 1, "{shape}: {header}");
                    assert!(notes[0].starts_with("degraded: routing history unreadable:"));
                    assert!(
                        notes[0].contains(&mv_board::layout::sanitize_field(
                            &failed_path.display().to_string()
                        )),
                        "{shape}: {header}"
                    );
                    assert_eq!(notes[0], mv_board::layout::sanitize_field(notes[0]));
                    let health = fleet_health_of(&view);
                    assert_eq!(health.accounts_running, None);
                    assert_eq!(health.accounts_capacity, Some(source.config.max_concurrent));
                    let seats = health.seats.as_ref().unwrap();
                    assert_eq!(seats.live_agents, None);
                    assert_eq!(seats.working, None);
                    assert_eq!(seats.open_seats, None);
                    assert_eq!(seats.seat_cap, source.config.max_concurrent);
                    assert_eq!(health.accounts[0].seats_open, None);
                    assert_eq!(health.accounts[0].seats_free, None);
                    assert_eq!(health.accounts[0].seats_total, Some(2));
                    assert!(!demo.join(".multiverse").exists());
                    if shape == "missing" {
                        assert!(!gone.exists());
                    }
                }
            }
            return;
        }
        // As in the gauge regression above, libtest capture must be
        // disabled in a child to observe real eprintln! writes.
        let path = module_path!();
        let name = format!(
            "{}::board_frame_over_unavailable_capacity_history_writes_nothing_to_stderr",
            path.split_once("::").map_or(path, |(_, rest)| rest)
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed"),
            "child did not run this test:\n{stdout}"
        );
        assert!(stderr.is_empty(), "board wrote to stderr:\n{stderr}");
    }

    /// Card `20261221-b-558966`: a `routing.log` that is not UTF-8, with no
    /// cursor, is `mail unreadable` on the MAIL card, never an empty inbox;
    /// a UTF-8 sibling with no cursor still reads normally. Revert check:
    /// fold the non-UTF-8 log to high-water `0` again and `bad` reads as
    /// `offline (no live Nexus)` with 0 unread.
    #[test]
    fn non_utf8_routing_log_without_a_cursor_is_mail_unreadable_not_empty() {
        let root = target_project("mail-non-utf8");
        let good = root.join("good");
        let bad = root.join("bad");
        let line = "2026-12-21T00:00:00Z\tevent=dispatch\ttask=20261221-scout-aaaaaa\trole=scout\taccount=seat\n";
        for dir in [&good, &bad] {
            std::fs::create_dir_all(dir.join(".multiverse")).unwrap();
        }
        std::fs::write(good.join(".multiverse/routing.log"), line).unwrap();
        let mut bytes = line.as_bytes().to_vec();
        bytes.extend_from_slice(b"2026-12-21T00:00:01Z\tevent=note\tbody=\xff\n");
        std::fs::write(bad.join(".multiverse/routing.log"), bytes).unwrap();
        for dir in [&good, &bad] {
            assert!(!dir.join(".multiverse/activity.cursor").exists());
        }
        let config = crate::commands::load_config_str(
            &format!(
                "[projects.bad]\npath = {:?}\n[projects.good]\npath = {:?}\n",
                bad.to_str().unwrap(),
                good.to_str().unwrap(),
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let _herdr = HerdrEnvGuard::unreachable();
        let source = live_source(config, &root.join("state"));
        let view = projects_in_declaration_order(&source.config);
        let health = source.fleet_health(&view, None, now_utc());
        let entry = |project: &str| {
            health
                .mail
                .iter()
                .find(|entry| entry.project == project)
                .unwrap_or_else(|| panic!("{project}: {:?}", health.mail))
        };
        assert_eq!(
            entry("good").last_look_age.as_deref(),
            Some("offline (no live Nexus)")
        );
        assert_eq!(
            entry("bad").last_look_age.as_deref(),
            Some("mail unreadable")
        );
        assert_eq!(entry("bad").unread, 0);
    }
}
