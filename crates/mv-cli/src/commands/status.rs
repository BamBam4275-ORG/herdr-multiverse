//! `multiverse status`: the versioned fleet status feed and snapshot writer,
//! schema v1 (`docs/proposals/status-feed.md` §4, slices 1–3 of §6; card
//! `20261204-b-b04f14`).
//!
//! One line of JSON built from the typed structs below, so only declared
//! fields can ever appear: `fleet` (with `halt`), `seats`, `projects`, and
//! `blocked`.
//!
//! Plain `status` (neither `--json` nor `--write`) prints a short text view
//! instead: each project's queue, seat pin, single-vendor-review flag, and
//! borrowed Critics, read from config and routing logs only. When the
//! dispatch queue has waiting tickets it adds one line,
//! `queue: N waiting (oldest 12m)`; an empty or missing queue prints
//! nothing extra. An unreadable store prints `queue: unreadable
//! (corrupt ticket <file>); multiverse queue cancel <id>` instead of
//! looking like an empty queue. It never asks Herdr and never writes.
//!
//! `--json` reads only; `--write` refreshes configured `[accounts.<name>.usage]`
//! providers (throttled by `min_interval_s`), re-probes stale GitHub
//! freshness entries, and atomically replaces
//! `<state>/status/status.json` at mode 0600, using the same serialized
//! document. `--json` alone never probes GitHub. Concurrent writers take a monotonic collection-start generation
//! from `<state>/status/status.generation` and sample `generated_at` while
//! holding `<state>/status/status.lock` before collecting. They reacquire
//! that lock for compare-and-replace, advancing the published generation
//! sidecar before replacing the snapshot. A crash between those writes
//! leaves the sidecar ahead, so older writers still skip with exit 0.
//! The lock is never held across collection.
//! `--write` is refused under `MULTIVERSE_READ_ONLY=1` before any
//! provider runs or anything is written; a periodic writer passes the
//! hidden `--interval-seconds N`, recorded as `producer.interval_s`.
//! Neither mode reconciles, stamps `orchestrator-pass`, spawns `grok`, or
//! touches the Claude token cache. `--json` alone never runs a
//! seat-usage provider or writes `gauge-state.json`. Seat usage comes from
//! the stored gauge (`<state>/gauge-state.json`) only. Herdr is asked `agent list`, plus
//! exactly one visible pane read per agent Herdr reports `blocked` (never
//! for non-blocked panes); each read is classified through the shared
//! vendor-aware classifiers (`blocking_prompt::classify_prompt`, then
//! `runner::attention_reason_for`) and the pane text and quote are
//! discarded in memory, never emitted. When `agent list` fails,
//! `producer.herdr_ok` is `false` and every Herdr-derived field
//! (`fleet.workers`, `fleet.working`, `fleet.unrecognized`, `seats[].open`,
//! `projects[].nexus.*`, `projects[].lanes.*`, `blocked`) is `null`, never
//! `0` or `[]`.
//!
//! `fleet.heavy_slots` (§4b, D4) is likewise a state-file fact, read from
//! `heavy_store::snapshot` without taking `heavy.lock` or creating anything
//! under `<state>/heavy/`. Each configured pool (`local` always, `remote` only
//! with `[heavy] build_host`) reports capacity, held, holders and waiters;
//! no `heavy/` directory reads as an idle pool, while an unreadable or
//! corrupt heavy store is `null`, never an idle pool. An external holder of
//! the configured `[heavy] host_lock` is `external`, not `orphaned`. Each
//! orphaned slot is listed in `orphans[]` with its last admission's identity
//! and recorded `pgid`, plus a signal-0 liveness probe of that group.
//!
//! `fleet.grants` (§4a) is a state-file fact, so Herdr being down never
//! nulls it. Grants are read from an atomic snapshot without taking or
//! creating `dispatch.lock`, even while dispatch holds it. A missing
//! `grant-state.json` is an empty object; corrupt or unsupported state or
//! an I/O error is `null`, never zero reservations. Grant `reason`,
//! `operator` and notice state are never emitted.
//!
//! `fleet.dispatch_queue` is likewise a state-file fact, read from the
//! lock-free dispatch-queue snapshot plus `telemetry.jsonl`. `null` only
//! when the store is unreadable (the existing unknown-store convention,
//! same as `fleet.grants` / `fleet.heavy_slots`); a missing or empty
//! queue is `{ waiting: 0, by_project: [] }`. `schema_version` stays 1.
//! Herdr being down never nulls it. When `null`, plain `status` still
//! prints the unreadable line so the wedge is visible.
//!
//! `projects[].degraded` (card `20261218-b-79595e`) is likewise a
//! state-file fact, added only when the project's history is incomplete and
//! absent otherwise: `unrecorded_outcomes` and `retry_since` from sweep's
//! `<state>/routing-retry/<project>.json` marker (outcomes a routing-log
//! append refused, retried by the next sweep), and `damaged_routing_lines`,
//! the lines every reader skips. Plain `status` prints a `degraded:` line
//! under the project for each. A Herdr listing the status cycle could not
//! get is `producer.herdr_ok: false`, as before.
//!
//! A project whose `routing.log` exists but cannot be read (a directory, a
//! symlink, another non-regular file, a failed open) gets an `error`
//! string, `routing history unreadable: <project-relative file>: <fixed
//! reason>`, and every history-derived field is `null`: `lanes.*`,
//! `owed_replies`, `unread_mail`, `p1_open`, `seat_lanes`,
//! `borrowed_critics`, `degraded.damaged_routing_lines`, and its
//! `fleet.own_queues[].used`. Never the `0` or `[]` an empty fold would
//! give. The `error` key is absent for a readable history, so existing
//! documents are unchanged; plain `status` prints it as a `degraded:` line.
//! A `routing.log` that is not UTF-8 is likewise unknown mail:
//! `unread_mail` is `null`, never the `0` a missing cursor would count
//! over an empty inbox (card `20261221-b-558966`).
//!
//! `fleet.degraded` (card `20261221-b-35c372`) is the fleet-level
//! counterpart for damaged fleet state files, added only when one is
//! damaged and absent otherwise: `gauge_store` (`"unparseable"` or
//! `"unreadable"` when `gauge-state.json` exists but was ignored, so seat
//! `usage` reads as unknown; `null` otherwise) and
//! `damaged_telemetry_lines` (dispatch-queue `telemetry.jsonl` lines the
//! wait roll-up skipped; `0` when none, `null` when the file cannot be read
//! at all). Both stores are read through their checked readers
//! (`mv_state::gauge::read`, `QueueStore::read_telemetry_checked`), once per
//! collection, and nothing is printed on stderr. Plain `status` prints one
//! `degraded:` line per damaged file, naming it and, for telemetry, the
//! skipped-line count.
//!
//! No-secrets rule (§5): the document carries names, counts, percentages,
//! enums and UTC timestamps only. No path, URL, host, credential, account
//! identity, pane/dialog/brief/mail text, `BlockingPrompt.quote`, free-text
//! config field, breaker `evidence_path`, or gauge label is ever copied in.
//! A halt reason is redacted with [`mv_core::redact::redact`] and cut to
//! 120 characters. Stored timestamps are re-parsed and re-emitted as RFC
//! 3339 UTC with `Z`; an unparsable one becomes `null` rather than being
//! echoed.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use serde::{Deserialize, Serialize, Serializer};
use time::OffsetDateTime;

#[cfg(test)]
use mv_board::card::{placement, DispatchedTaskSnapshot, LiveAgentStatus, Placement};
use mv_board::layout::sanitize_field;
use mv_config::load::{Account, Config, Project};
use mv_config::roles::Role;
use mv_engine::breaker;
use mv_engine::queue::{status_view, wait_seconds_since, QueueStatusView};
use mv_state::gauge::{GaugeEntry, GaugeMap, GaugeRead};
use mv_state::github_freshness::{self, GithubFreshness};
use mv_state::grant_store;
use mv_state::heavy_store;
use mv_state::index::{LogSnapshot, Selector};
use mv_state::log::LogRecord;
use mv_state::pane_watch_store::PaneMap;
use mv_state::paths::is_valid_task_id;
use mv_state::queue_store;
use mv_state::tasks::{StatusRead, SweepTask, TaskRef, TaskStatus};

use super::board_data::{
    dirty_lane_detail, fetch_live_agents, herdr_binary, index_task_events, LaneProbeCache,
    TaskEvents,
};
use super::doctor::state_dir_from_config;
use super::fleet_facts::{
    configured_projects, cycle_stamps, cycling_and_parked, mail_state_from, owed_asks_from,
    project_short, projects_in_declaration_order, seat_open_count, DamagedFold, LiveAgent,
    MailState, ProjectMailFold, WorkerCounts,
};
use super::workers::GrantReservations;
use crate::exit::Failure;

/// Bumped only on a removal, rename, or change of meaning (§4 Versioning).
const SCHEMA_VERSION: u32 = 1;
const KIND: &str = "multiverse.status";
const STATUS_SNAPSHOT_FILENAME: &str = "status.json";
const STATUS_GENERATION_FILENAME: &str = "status.generation";
const STATUS_LOCK_FILENAME: &str = "status.lock";
/// `read_halt_state`'s own fail-closed placeholder reason.
const UNREADABLE_HALT_REASON: &str = "halt state is unreadable";
/// The reason prefixes `down` and `upgrade-prep` write (`lifecycle.rs`).
const FLEET_DOWN_PREFIXES: &[&str] = &["fleet down: ", "fleet upgrade-prep: "];
const HALT_REASON_MAX_CHARS: usize = 120;
const PASSDOWN_VALUES: &[&str] = &["up", "pending", "wrapped", "quota-pending", "quota-wrapped"];
/// Reason string [`mv_engine::runner::attention_reason_for`] returns for a
/// folder/workspace trust dialog (`runner/screens.rs` `TRUST_DIALOG`).
const TRUST_DIALOG_REASON: &str = "trust dialog";
/// Normalized rule identifier emitted in `blocked[].rule` when the shared
/// trust-dialog detector matches.
const TRUST_DIALOG_RULE: &str = "trust_dialog";

#[derive(Debug, Serialize)]
struct StatusDoc {
    schema_version: u32,
    kind: &'static str,
    generated_at: String,
    producer: Producer,
    fleet: Fleet,
    seats: Vec<Seat>,
    projects: Vec<ProjectStatus>,
    blocked: Option<Vec<BlockedEntry>>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct BlockedEntry {
    project: Option<String>,
    task: Option<String>,
    role: Option<String>,
    seat: Option<String>,
    dialog_kind: &'static str,
    rule: Option<String>,
    since: Option<String>,
    age_s: Option<u64>,
}

#[derive(Debug, Serialize)]
struct Producer {
    version: &'static str,
    trigger: &'static str,
    /// `null` for an on-demand `command` run; a periodic writer sets it.
    interval_s: Option<u32>,
    herdr_ok: bool,
}

#[derive(Debug, Serialize)]
struct Fleet {
    max_concurrent: u32,
    workers: Option<u32>,
    working: Option<u32>,
    unrecognized: Option<u32>,
    halt: Halt,
    /// `null` when the heavy-slot state is unknown (§4b), never idle.
    heavy_slots: Option<HeavySlots>,
    /// `null` when the grant state is unknown (§4a), never zero.
    grants: Option<Grants>,
    /// Own-queue projects' lanes against their own `max_lanes` (§4c); these
    /// lanes never count toward `max_concurrent`.
    own_queues: Vec<OwnQueue>,
    /// Live dispatch-queue tickets; `null` only when the store is
    /// unreadable, never an empty object. An empty queue is
    /// `{ waiting: 0, by_project: [] }`.
    dispatch_queue: Option<QueueStatusView>,
    /// Damaged fleet state files (card `20261221-b-35c372`); the key is
    /// absent when every one is healthy or missing, so existing documents
    /// are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded: Option<FleetDegraded>,
}

/// A fleet state file exists but could not be (fully) used, so the fields
/// it feeds read as unknown or incomplete. Fixed enums and counts only —
/// never a path or error text (the no-secrets rule).
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct FleetDegraded {
    /// `gauge-state.json` was ignored: `"unparseable"` (empty, corrupt or
    /// wrongly typed) or `"unreadable"` (a symlink, a directory, or a failed
    /// read). Every seat `usage` it would feed is then `null`. `null` for a
    /// healthy or missing store.
    gauge_store: Option<&'static str>,
    /// Dispatch-queue `telemetry.jsonl` lines skipped as unparseable, so
    /// `dispatch_queue` wait figures may be incomplete; `0` when none,
    /// `null` when the file cannot be read at all.
    damaged_telemetry_lines: Option<u32>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct OwnQueue {
    project: String,
    /// Open worker lanes; `null` when the project's history is unreadable.
    used: Option<u32>,
    max_lanes: u32,
    seat: Option<String>,
}

/// One seat's lanes in one project against that project's own cap (§4c).
#[derive(Debug, PartialEq, Eq, Serialize)]
struct ProjectSeatLanes {
    seat: String,
    used: u32,
    /// `seat_caps[seat]`; `null` when the project sets no cap on it.
    cap: Option<u32>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Grants {
    reserved: u64,
    entries: Vec<GrantEntry>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct GrantEntry {
    id: String,
    project: String,
    seat: Option<String>,
    role: Option<String>,
    lanes: u32,
    used: u32,
    remaining: u32,
    created_at: Option<String>,
    expires_at: Option<String>,
    state: &'static str,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct HeavySlots {
    pools: Vec<HeavyPool>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct HeavyPool {
    pool: &'static str,
    capacity: u32,
    held: u32,
    /// At least one slot is held with no live admitted ticket: a descendant
    /// that outlived its wrapper.
    orphaned: bool,
    /// The configured `[heavy] host_lock` is held by something outside this
    /// fleet's queue while every slot is free.
    external: bool,
    holders: Vec<HeavyHolder>,
    waiting: Vec<HeavyWaiter>,
    /// One entry per orphaned slot, attributed by the slot's last holder
    /// record; empty unless `orphaned`.
    orphans: Vec<HeavyOrphan>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct HeavyHolder {
    request_id: String,
    project: Option<String>,
    task: Option<String>,
    role: Option<String>,
    label: String,
    since: Option<String>,
    age_s: Option<u64>,
}

/// Every identity field is `null` when the slot has no holder record, and
/// all but `request_id` and `since` are `null` for a record written before
/// attribution existed.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct HeavyOrphan {
    slot: u32,
    request_id: Option<String>,
    project: Option<String>,
    task: Option<String>,
    role: Option<String>,
    label: Option<String>,
    since: Option<String>,
    age_s: Option<u64>,
    /// The wrapped command's recorded process group.
    pgid: Option<u32>,
    /// `kill(-pgid, 0)`: whether any process is still in that group.
    pgid_alive: Option<bool>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct HeavyWaiter {
    request_id: String,
    project: Option<String>,
    task: Option<String>,
    role: Option<String>,
    label: String,
    queued_at: Option<String>,
    position: usize,
}

#[derive(Debug, Serialize)]
struct Halt {
    halted: bool,
    kind: Option<&'static str>,
    reason: Option<String>,
    since: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    projects: Vec<ProjectHalt>,
}

#[derive(Debug, Serialize)]
struct ProjectHalt {
    name: String,
    #[serde(flatten)]
    halt: Halt,
}

#[derive(Debug, Serialize)]
struct Seat {
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded: Option<String>,
    name: String,
    vendor: String,
    pool: String,
    usage: Option<Usage>,
    open: Option<u32>,
    cap: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cap_unknown: Option<bool>,
    preferred: bool,
    available: bool,
    breaker: Breaker,
    /// `[seats.<seat>] max_lanes`, the operator ceiling (§4c).
    max_lanes: Option<u32>,
    /// The cap dispatch enforces across every project: the lower of `cap`
    /// and `max_lanes`; `null` when neither is set.
    effective_cap: Option<u32>,
}

#[derive(Debug, Serialize)]
struct Usage {
    source: String,
    #[serde(serialize_with = "serialize_percent")]
    pct_left: Option<f64>,
    window: Option<String>,
    window_minutes: Option<u32>,
    resets_at: Option<String>,
    observed_at: Option<String>,
    stale: bool,
    /// Fixed error kind from a configured usage provider's last failed refresh.
    last_error: Option<&'static str>,
    secondary: Option<SecondaryUsage>,
}

#[derive(Debug, Serialize)]
struct SecondaryUsage {
    #[serde(serialize_with = "serialize_percent")]
    pct_left: Option<f64>,
    window: Option<String>,
    resets_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct Breaker {
    state: &'static str,
    kind: Option<String>,
    rule: Option<String>,
    reset_at: Option<String>,
    manual: bool,
}

#[derive(Debug, Serialize)]
struct BorrowedCritic {
    task: String,
    borrowed_critic: bool,
}

#[derive(Debug, Serialize)]
struct ProjectStatus {
    name: String,
    short: String,
    nexus: Nexus,
    passdown_state: Option<&'static str>,
    lanes: Lanes,
    owed_replies: Option<u32>,
    unread_mail: Option<u32>,
    p1_open: Option<u32>,
    last_cycle_at: Option<String>,
    /// The project's `seat` pin (§4c).
    seat: Option<String>,
    /// `"own"` or `"fleet"`.
    queue: &'static str,
    /// Own-queue lane ceiling; `null` on the fleet queue.
    max_lanes: Option<u32>,
    seat_caps: BTreeMap<String, u32>,
    /// A pinned project whose Critic reviews on the pinned seat's vendor.
    single_vendor_review: bool,
    /// Dispatch records that used the explicit cross-vendor Critic exception;
    /// `null` when the project's history is unreadable.
    borrowed_critics: Option<Vec<BorrowedCritic>>,
    /// This project's lanes per capped or pinned seat; `null` when the
    /// project's history cannot be read (placeholder path).
    seat_lanes: Option<Vec<ProjectSeatLanes>>,
    /// Cached GitHub freshness, or `null` when no cache file exists.
    github: Option<GithubFreshness>,
    /// Degraded routing state (card `20261218-b-79595e`); the key is
    /// absent for a healthy project, so existing documents are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded: Option<Degraded>,
    /// Why the project's routing history could not be read
    /// (`routing history unreadable: <path>: <reason>`). Every
    /// history-derived field is then `null`, never `0` or `[]`. The key is
    /// absent for a readable history, so existing documents are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// A project's routing history is incomplete: outcomes a sweep could not
/// append (its retry marker is pending), damaged lines every reader skips,
/// or both. Counts and a timestamp only — never task ids or error text.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Degraded {
    /// Settled outcomes still owed to the routing log; `0` when none.
    unrecorded_outcomes: u32,
    /// When the pending sweep retry began; `null` when none is pending.
    retry_since: Option<String>,
    /// Routing lines that failed to parse and were skipped; `0` when none,
    /// `null` when the history cannot be read at all.
    damaged_routing_lines: Option<u32>,
}

#[derive(Debug, Default, Serialize)]
struct Nexus {
    alive: Option<bool>,
    parked: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Lanes {
    running: Option<u32>,
    /// Lanes at a prompt that only the human may answer.
    blocked: Option<u32>,
    awaiting: Option<u32>,
    /// Lanes their Nexus has to look at: the board's first IN PROGRESS cards.
    needs_nexus: Option<u32>,
    /// Acknowledged blocked outcomes without a live pane: no card.
    acknowledged: Option<u32>,
}

/// A whole percent serializes as an integer (`62`, not `62.0`), the same
/// shape `gauge-state.json` stores; a non-finite value is `null`.
fn serialize_percent<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) if v.is_finite() && v.fract() == 0.0 => serializer.serialize_i64(*v as i64),
        Some(v) if v.is_finite() => serializer.serialize_f64(*v),
        _ => serializer.serialize_none(),
    }
}

pub(super) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let write = args.get_flag("write");
    let text = !args.get_flag("json") && !write;
    // Refused before any config read, provider refresh, or write: a
    // read-only shell may still read the feed with `--json` alone.
    if write && std::env::var("MULTIVERSE_READ_ONLY").is_ok_and(|value| value == "1") {
        return Err(Failure::Operation(
            "status --write refreshes usage providers and writes the status snapshot; \
             refused under MULTIVERSE_READ_ONLY=1 (use --json to read)"
                .to_owned(),
        ));
    }
    let path = mv_config::load::resolve_config_path_from_env(
        args.get_one::<String>("config").map(Path::new),
    )
    .map_err(|error| Failure::Config(format!("could not resolve the config path: {error}")))?;
    super::doctor::check_state_dir(&path)?;
    let config =
        mv_config::load::load_config(&path).map_err(|error| Failure::Config(error.to_string()))?;
    if text {
        let state_dir = state_dir_from_config(&path);
        let now = mv_core::time::now_utc();
        for (name, state) in
            mv_state::halt::read_project_halt_states(&state_dir).map_err(|error| {
                Failure::Operation(format!("could not read project halt states: {error}"))
            })?
        {
            println!("{}", halt_text_line(&name, &state));
        }
        let histories = load_histories(&config);
        let mut projects = projects_from_histories(&config, None, &histories);
        attach_github(&mut projects, &state_dir);
        attach_degraded(&mut projects, &histories, &state_dir);
        print!(
            "{}",
            render_text(&projects, queue_text_line(&state_dir, now).as_deref(), now,)
        );
        for line in super::board_data::admission_degraded_lines(&state_dir) {
            println!("{line}");
        }
        let telemetry = queue_store::QueueStore::new(&state_dir).read_telemetry_checked();
        for line in fleet_degraded_text_lines(&mv_state::gauge::read(&state_dir), &telemetry) {
            println!("{line}");
        }
        return Ok(());
    }
    let state_dir = state_dir_from_config(&path);
    let (generation, now) = if write {
        mv_engine::usage::refresh_configured_usage_providers(
            config.accounts.values(),
            &state_dir,
            mv_core::time::now_utc(),
        );
        let (generation, now) = next_generation(&state_dir)?;
        github_freshness::refresh_if_stale(&config, &state_dir, now, github_freshness::DEFAULT_TTL);
        (Some(generation), now)
    } else {
        (None, mv_core::time::now_utc())
    };
    let mut doc = collect(&config, &state_dir, now);
    doc.producer.trigger = match args.get_one::<String>("trigger").map(String::as_str) {
        Some("event") => "event",
        Some("tick") => "tick",
        Some("timer") => "timer",
        _ => "command",
    };
    doc.producer.interval_s = args.get_one::<u32>("interval-seconds").copied();
    let line = encode(&doc)?;
    if let Some(generation) = generation {
        write_snapshot(&state_dir, generation, &line)?;
    }
    if args.get_flag("json") {
        print!("{line}");
    }
    Ok(())
}

/// One plain-status halt line. The project name comes from a decoded file
/// name and the reason is free text, so the whole line goes through
/// [`sanitize_field`]: no raw control reaches the terminal and an embedded
/// newline shows as a visible `\n`.
fn halt_text_line(name: &str, state: &mv_state::halt::HaltState) -> String {
    sanitize_field(&mv_state::halt::format_project_halt_line(name, state))
}

/// Plain `status`: each configured project's placement, its Critic-review
/// policy, and any borrowed Critics, in declaration order. Config and
/// routing logs only — Herdr is never asked, and nothing is written; the
/// full feed stays `--json`. `queue_line` is appended when the dispatch
/// queue has waiting tickets or is unreadable. Every untrusted field (seat,
/// project name, history error, borrowed task, GitHub label, retry stamp,
/// queue line) goes through [`sanitize_field`] before formatting, so only
/// the structural newlines written here end a line; `--json` stays raw.
fn render_text(
    projects: &[ProjectStatus],
    queue_line: Option<&str>,
    now: OffsetDateTime,
) -> String {
    let mut out = if projects.is_empty() {
        String::from("projects: (none)\n")
    } else {
        let mut out = String::from("projects:\n");
        for project in projects {
            let mut parts = Vec::new();
            if let Some(seat) = &project.seat {
                parts.push(format!("seat {}", sanitize_field(seat)));
            }
            parts.push(match project.max_lanes {
                Some(max) => format!("{} queue (max {max} lanes)", project.queue),
                None => format!("{} queue", project.queue),
            });
            if project.single_vendor_review {
                parts.push("single-vendor review".to_owned());
            } else if project.seat.is_some() {
                parts.push("critic may borrow".to_owned());
            }
            out.push_str(&format!(
                "  {}  {}\n",
                sanitize_field(&project.name),
                parts.join(" · ")
            ));
            if let Some(error) = &project.error {
                out.push_str(&format!("    degraded: {}\n", sanitize_field(error)));
            }
            for borrowed in project.borrowed_critics.iter().flatten() {
                out.push_str(&format!(
                    "    borrowed critic: {}\n",
                    sanitize_field(&borrowed.task)
                ));
            }
            if let Some(entry) = &project.github {
                out.push_str(&format!(
                    "    github: {}\n",
                    sanitize_field(&github_freshness::status_label(entry, now))
                ));
            }
            if let Some(degraded) = &project.degraded {
                if degraded.unrecorded_outcomes > 0 {
                    out.push_str(&format!(
                        "    degraded: {} not recorded (routing append failed); retry pending since {}\n",
                        super::sweep::outcomes(degraded.unrecorded_outcomes as usize),
                        sanitize_field(degraded.retry_since.as_deref().unwrap_or("unknown")),
                    ));
                }
                if let Some(damaged) = degraded.damaged_routing_lines.filter(|n| *n > 0) {
                    out.push_str(&format!(
                        "    degraded: {}\n",
                        super::board_data::damaged_lines_skipped(damaged as usize),
                    ));
                }
            }
        }
        out
    };
    if let Some(line) = queue_line {
        out.push_str(&sanitize_field(line));
        out.push('\n');
    }
    out
}

/// One text line when the dispatch queue has live tickets or is
/// unreadable; `None` when it is empty or missing, so today's empty
/// output is unchanged.
fn queue_text_line(state_dir: &Path, now: OffsetDateTime) -> Option<String> {
    match queue_store::QueueStore::new(state_dir).snapshot() {
        Ok(snapshot) => {
            let waiting = snapshot.waiting.len();
            if waiting == 0 {
                return None;
            }
            let oldest = snapshot
                .waiting
                .iter()
                .map(|entry| wait_seconds_since(&entry.ticket.enqueued_at, now))
                .max()
                .unwrap_or(0);
            Some(format!(
                "queue: {waiting} waiting (oldest {})",
                compact_wait(oldest)
            ))
        }
        Err(error) => Some(super::queue::unreadable_queue_line(&error)),
    }
}

/// Plain `status`'s fleet `degraded:` lines (card `20261221-b-35c372`):
/// one for a damaged gauge store and one for dispatch-queue telemetry with
/// skipped lines or that cannot be read, each naming its file, through
/// [`sanitize_field`]. Empty when both are healthy or missing, so today's
/// output is unchanged. `--json` carries the same facts in
/// [`FleetDegraded`].
fn fleet_degraded_text_lines(
    gauge: &GaugeRead,
    telemetry: &Result<queue_store::TelemetryRead, queue_store::StoreError>,
) -> Vec<String> {
    let telemetry_line = match telemetry {
        Ok(read) => read.warning().map(|warning| {
            format!(
                "degraded: {}",
                warning.strip_prefix("warning: ").unwrap_or(&warning)
            )
        }),
        Err(error) => Some(format!(
            "degraded: {error}; wait and ETA figures may be incomplete"
        )),
    };
    gauge
        .warning
        .as_deref()
        .map(super::board_data::gauge_degraded_line)
        .into_iter()
        .chain(telemetry_line)
        .map(|line| sanitize_field(&line))
        .collect()
}

/// `fleet.degraded`: `None` when the gauge store and the telemetry file are
/// both healthy or missing, so the key is absent.
fn fleet_degraded(
    gauge: &GaugeRead,
    telemetry: &Result<queue_store::TelemetryRead, queue_store::StoreError>,
) -> Option<FleetDegraded> {
    // `gauge::read`'s two warnings: "... did not parse (...)" for bytes
    // that are not a gauge map, "... is unreadable (...)" otherwise.
    let gauge_store = gauge.warning.as_deref().map(|warning| {
        if warning.contains(" did not parse (") {
            "unparseable"
        } else {
            "unreadable"
        }
    });
    let damaged_telemetry_lines = telemetry
        .as_ref()
        .ok()
        .map(|read| read.skipped_lines.len() as u32);
    if gauge_store.is_none() && damaged_telemetry_lines == Some(0) {
        return None;
    }
    Some(FleetDegraded {
        gauge_store,
        damaged_telemetry_lines,
    })
}

fn compact_wait(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3_600)
    }
}

fn collect(config: &Config, state_dir: &Path, now: OffsetDateTime) -> StatusDoc {
    let binary = herdr_binary();
    let agents = fetch_live_agents(&binary).ok();
    build(config, state_dir, agents.as_deref(), now, |agent| {
        read_blocked_pane(&binary, agent)
    })
}

fn encode(doc: &StatusDoc) -> Result<String, Failure> {
    serde_json::to_string(doc)
        .map(|line| line + "\n")
        .map_err(|error| Failure::Operation(format!("could not encode status: {error}")))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct GenerationSidecar {
    allocated: u64,
    published: u64,
}

/// Refresh the status snapshot after sweep's writes (including configured
/// usage-provider refreshes), including during a halt.
pub(super) fn write_tick(config: &Config, state_dir: &Path) -> Result<(), Failure> {
    let (generation, now) = next_generation(state_dir)?;
    github_freshness::refresh_if_stale(config, state_dir, now, github_freshness::DEFAULT_TTL);
    let mut doc = collect(config, state_dir, now);
    doc.producer.trigger = "tick";
    write_snapshot(state_dir, generation, &encode(&doc)?)
}

fn ensure_status_dir(state_dir: &Path) -> std::io::Result<PathBuf> {
    let dir = state_dir.join("status");
    std::fs::create_dir_all(state_dir)?;
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    // Do not follow a pre-existing status-directory symlink outside state.
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "status snapshot directory must be a real directory",
        ));
    }
    Ok(dir)
}

fn acquire_status_lock(dir: &Path) -> std::io::Result<mv_core::lock::LockGuard> {
    mv_core::lock::acquire_default(&dir.join(STATUS_LOCK_FILENAME), "status").map_err(|error| {
        match error {
            mv_core::lock::LockError::Timeout(timeout) => {
                std::io::Error::new(std::io::ErrorKind::TimedOut, timeout.to_string())
            }
            mv_core::lock::LockError::Io(io_err) => io_err,
        }
    })
}

fn read_generation_sidecar(path: &Path) -> std::io::Result<GenerationSidecar> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(GenerationSidecar::default());
        }
        Err(error) => return Err(error),
    };
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "status generation sidecar must be a regular file",
        ));
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            Ok(GenerationSidecar::default())
        }
        Err(error) => Err(error),
    }
}

fn write_generation_sidecar(path: &Path, state: GenerationSidecar) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(&state)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    bytes.push(b'\n');
    mv_core::atomic::write_atomic(path, &bytes)
}

/// Allocate a strictly monotonic collection-start generation and sample its
/// timestamp under the same lock, so concurrent writers order their publishes
/// without holding the status-writer lock across collection.
fn next_generation(state_dir: &Path) -> Result<(u64, OffsetDateTime), Failure> {
    let allocate = || -> std::io::Result<(u64, OffsetDateTime)> {
        let dir = ensure_status_dir(state_dir)?;
        let _lock = acquire_status_lock(&dir)?;
        let sidecar_path = dir.join(STATUS_GENERATION_FILENAME);
        let mut state = read_generation_sidecar(&sidecar_path)?;
        let generation = state
            .allocated
            .max(state.published)
            .checked_add(1)
            .ok_or_else(|| {
                std::io::Error::other("status snapshot generation counter overflowed")
            })?;
        state.allocated = generation;
        write_generation_sidecar(&sidecar_path, state)?;
        let now = mv_core::time::now_utc();
        Ok((generation, now))
    };
    // Same CLI contract as `write_snapshot`: allocation is part of writing.
    allocate()
        .map_err(|error| Failure::Operation(format!("could not write status snapshot: {error}")))
}

fn write_snapshot(state_dir: &Path, generation: u64, line: &str) -> Result<(), Failure> {
    let write = || -> std::io::Result<()> {
        let dir = ensure_status_dir(state_dir)?;
        let _lock = acquire_status_lock(&dir)?;
        let sidecar_path = dir.join(STATUS_GENERATION_FILENAME);
        let mut state = read_generation_sidecar(&sidecar_path)?;
        if state.published > generation {
            return Ok(());
        }
        state.allocated = state.allocated.max(generation);
        state.published = generation;
        // Reserve publication first: a crash or failed snapshot write must
        // still prevent an older collection from publishing afterward.
        write_generation_sidecar(&sidecar_path, state)?;
        mv_core::atomic::write_atomic(&dir.join(STATUS_SNAPSHOT_FILENAME), line.as_bytes())
    };
    write().map_err(|error| Failure::Operation(format!("could not write status snapshot: {error}")))
}

type Histories = HashMap<String, Result<LogSnapshot, mv_state::log::HistoryUnreadable>>;

fn load_histories(config: &Config) -> Histories {
    load_histories_with(config, |root| {
        mv_state::log::read_history_for_root(root).map(|(_, snapshot)| snapshot)
    })
}

fn load_histories_with(
    config: &Config,
    mut read: impl FnMut(&Path) -> Result<LogSnapshot, mv_state::log::HistoryUnreadable>,
) -> Histories {
    configured_projects(config)
        .into_iter()
        .map(|(project, root)| (project.name.clone(), read(&root)))
        .collect()
}

fn history_snapshot<'a>(histories: &'a Histories, project: &Project) -> Option<&'a LogSnapshot> {
    histories.get(&project.name)?.as_ref().ok()
}

/// The project's inbox and closes folds, plus the log's highest mail
/// `seq`; `None` when `routing.log` is not UTF-8 and no `seq` could be
/// read, so the caller reports unknown mail rather than counting a
/// cursor against an empty inbox (card `20261221-b-558966`).
fn project_mail_fold(project: &Project, snapshot: &LogSnapshot) -> (ProjectMailFold, Option<u64>) {
    let log = mv_state::activity::ProjectLog::open_with_aliases(
        &project.name,
        &project.previous_names,
        Path::new(project.path.value().unwrap()),
    );
    let (inbox, closes, high_water) = match std::str::from_utf8(&snapshot.bytes) {
        Ok(text) => (
            log.inbox_and_closes_from_text(text)
                .map(|(inbox, _)| inbox)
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
    (ProjectMailFold { inbox, closes }, high_water)
}

fn build(
    config: &Config,
    state_dir: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
    read_pane: impl FnMut(&LiveAgent) -> Option<String>,
) -> StatusDoc {
    let histories = load_histories(config);
    build_from_histories(config, state_dir, agents, now, read_pane, &histories)
}

fn build_from_histories(
    config: &Config,
    state_dir: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
    read_pane: impl FnMut(&LiveAgent) -> Option<String>,
    histories: &Histories,
) -> StatusDoc {
    let task_histories: Vec<_> = configured_projects(config)
        .into_iter()
        .filter_map(|(project, root)| {
            Some((
                crate::commands::canonical(root).ok()?,
                project_tasks(project, histories)?,
            ))
        })
        .fold(Vec::new(), |mut distinct, (root, tasks)| {
            if !distinct.iter().any(|(seen, _)| *seen == root) {
                distinct.push((root, tasks));
            }
            distinct
        });
    let statuses = agents.map(listed_statuses);
    let counts = agents.zip(statuses.as_ref()).map(|(live, statuses)| {
        let working = listed_statuses(live.iter().filter(|agent| agent.status == "working"));
        WorkerCounts {
            live: super::dispatch::fleet_worker_count_from_tagged(
                config,
                task_histories.iter().flat_map(|(root, tasks)| {
                    tasks.iter().map(move |task| (root.as_path(), task, true))
                }),
                Some(statuses),
            ),
            working: super::dispatch::fleet_worker_count_from_tagged(
                config,
                task_histories.iter().flat_map(|(root, tasks)| {
                    tasks
                        .iter()
                        .filter(|task| {
                            super::dispatch::live_status_for_task(task, &working).is_some()
                        })
                        .map(move |task| (root.as_path(), task, true))
                }),
                Some(&working),
            ),
        }
    });
    let unrecognized = agents.map(|live| {
        live.iter()
            .filter(|agent| {
                !super::workers::is_dispatched_name(config, &agent.name)
                    && !super::workers::is_nexus_session_name(config, &agent.name)
            })
            .count() as u32
    });
    // One checked read of each display store per collection; a damaged
    // one is reported in `fleet.degraded`, never on stderr.
    let gauge = mv_state::gauge::read(state_dir);
    let telemetry = queue_store::QueueStore::new(state_dir).read_telemetry_checked();
    let telemetry_events: &[queue_store::TelemetryEvent] = match &telemetry {
        Ok(read) => &read.events,
        Err(_) => &[],
    };
    StatusDoc {
        schema_version: SCHEMA_VERSION,
        kind: KIND,
        generated_at: rfc3339_z(now),
        producer: Producer {
            version: env!("CARGO_PKG_VERSION"),
            trigger: "command",
            interval_s: None,
            herdr_ok: agents.is_some(),
        },
        fleet: Fleet {
            max_concurrent: config.max_concurrent,
            workers: counts.map(|WorkerCounts { live, .. }| live),
            working: counts.map(|WorkerCounts { working, .. }| working),
            unrecognized,
            halt: halt(state_dir),
            heavy_slots: heavy_slots(config, state_dir, now),
            grants: grants(state_dir, now),
            own_queues: own_queues(config, statuses.as_ref(), histories),
            dispatch_queue: dispatch_queue(state_dir, telemetry_events, now),
            degraded: fleet_degraded(&gauge, &telemetry),
        },
        seats: seats(config, state_dir, &gauge.map, agents, now),
        projects: {
            let mut list = projects_from_histories(config, agents, histories);
            attach_github(&mut list, state_dir);
            attach_degraded(&mut list, histories, state_dir);
            list
        },
        blocked: agents.map(|live| blocked(config, state_dir, live, now, read_pane, histories)),
    }
}

/// Each listed agent's status, keyed by name and by pane id, the way
/// [`super::dispatch::live_status_for_task`] looks a task up.
fn listed_statuses<'a>(agents: impl IntoIterator<Item = &'a LiveAgent>) -> HashMap<String, String> {
    let mut statuses = HashMap::new();
    for agent in agents {
        for key in [&agent.name, &agent.pane_id]
            .into_iter()
            .filter(|key| !key.is_empty())
        {
            statuses.insert(key.clone(), agent.status.clone());
        }
    }
    statuses
}

fn rfc3339_z(instant: OffsetDateTime) -> String {
    let utc = instant.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
    )
}

/// A stored stamp, re-emitted in the feed's one timestamp shape; never
/// echoed verbatim.
fn normalized_stamp(value: Option<&str>) -> Option<String> {
    value
        .and_then(breaker::parse_stored_timestamp)
        .map(rfc3339_z)
}

fn halt(state_dir: &Path) -> Halt {
    let mut view = halt_view(mv_state::halt::read_halt_state(state_dir));
    if let Ok(states) = mv_state::halt::read_project_halt_states(state_dir) {
        view.projects = states
            .into_iter()
            .map(|(name, state)| ProjectHalt {
                name,
                halt: halt_view(state),
            })
            .collect();
    }
    view
}

fn halt_view(state: mv_state::halt::HaltState) -> Halt {
    if !state.halted {
        return Halt {
            halted: false,
            kind: None,
            reason: None,
            since: None,
            projects: Vec::new(),
        };
    }
    let reason = state.reason.as_deref().unwrap_or("");
    let kind = if reason == UNREADABLE_HALT_REASON {
        "unreadable"
    } else if FLEET_DOWN_PREFIXES
        .iter()
        .any(|prefix| reason.starts_with(prefix))
    {
        "fleet_down"
    } else {
        "manual"
    };
    let redacted = mv_core::redact::redact(reason);
    Halt {
        halted: true,
        kind: Some(kind),
        reason: (!redacted.is_empty())
            .then(|| redacted.chars().take(HALT_REASON_MAX_CHARS).collect()),
        since: normalized_stamp(state.at.as_deref()),
        projects: Vec::new(),
    }
}

/// D4 `fleet.heavy_slots`: one entry per configured pool, from the
/// lock-free store snapshot plus a read-only probe of `[heavy] host_lock`.
/// Any store or probe error is `None`: a broken store must never read as an
/// idle pool. Labels are redacted and cut like a halt reason; no path or
/// build-host alias is emitted, and no pid except an orphaned slot's
/// recorded `pgid` (probed with signal 0 only, never signalled).
fn heavy_slots(config: &Config, state_dir: &Path, now: OffsetDateTime) -> Option<HeavySlots> {
    let projected = heavy_store::project_pools(state_dir, &config.heavy).ok()?;
    let label = |raw: &str| {
        mv_core::redact::redact(raw)
            .chars()
            .take(HALT_REASON_MAX_CHARS)
            .collect::<String>()
    };
    let role = |raw: Option<&String>| {
        raw.and_then(|key| Role::from_any_config_key(key).ok())
            .map(|role| role.config_key().to_owned())
    };
    let pools = projected
        .into_iter()
        .map(|pool| {
            let holders = pool
                .holders
                .into_iter()
                .map(|holder| {
                    let since = breaker::parse_stored_timestamp(&holder.admitted_at);
                    HeavyHolder {
                        request_id: holder.ticket.request_id,
                        project: holder.ticket.project,
                        task: holder.ticket.task_id,
                        role: role(holder.ticket.role.as_ref()),
                        label: label(&holder.ticket.label),
                        since: since.map(rfc3339_z),
                        age_s: since.map(|then| (now - then).whole_seconds().max(0) as u64),
                    }
                })
                .collect();
            let waiting = pool
                .waiting
                .into_iter()
                .map(|waiter| HeavyWaiter {
                    request_id: waiter.ticket.request_id,
                    project: waiter.ticket.project,
                    task: waiter.ticket.task_id,
                    role: role(waiter.ticket.role.as_ref()),
                    label: label(&waiter.ticket.label),
                    queued_at: normalized_stamp(Some(&waiter.ticket.queued_at)),
                    position: waiter.position,
                })
                .collect();
            let orphans = pool
                .orphans
                .into_iter()
                .map(|orphan| {
                    let holder = orphan.holder;
                    let since = holder
                        .as_ref()
                        .and_then(|holder| breaker::parse_stored_timestamp(&holder.admitted_at));
                    let pgid = holder.as_ref().and_then(|holder| holder.pgid);
                    HeavyOrphan {
                        slot: orphan.slot,
                        role: holder
                            .as_ref()
                            .and_then(|holder| role(holder.role.as_ref())),
                        label: holder
                            .as_ref()
                            .and_then(|holder| holder.label.as_deref())
                            .map(label),
                        request_id: holder.as_ref().map(|holder| holder.request_id.clone()),
                        project: holder.as_ref().and_then(|holder| holder.project.clone()),
                        task: holder.and_then(|holder| holder.task_id),
                        since: since.map(rfc3339_z),
                        age_s: since.map(|then| (now - then).whole_seconds().max(0) as u64),
                        pgid,
                        pgid_alive: pgid.and_then(super::heavy::process_group_alive),
                    }
                })
                .collect();
            HeavyPool {
                pool: pool.pool,
                capacity: pool.capacity,
                held: pool.held,
                orphaned: pool.orphaned,
                external: pool.external,
                holders,
                waiting,
                orphans,
            }
        })
        .collect();
    Some(HeavySlots { pools })
}

/// §4a `fleet.grants`: every entry still in the store's `active` map, in ID
/// order, judged at `now`. `reserved` is the workers/accounts projection's
/// own sum ([`GrantReservations`]), so an entry already past its exclusive
/// expiry but awaiting sweep shows `expired` and reserves nothing.
fn grants(state_dir: &Path, now: OffsetDateTime) -> Option<Grants> {
    let state = grant_store::load_snapshot(state_dir).ok()?;
    let now = now.unix_timestamp();
    let stamp = |seconds: i64| {
        OffsetDateTime::from_unix_timestamp(seconds)
            .ok()
            .map(rfc3339_z)
    };
    Some(Grants {
        reserved: GrantReservations::from_state(&state, now).reserved_lanes(),
        entries: state
            .active
            .values()
            .map(|grant| GrantEntry {
                id: grant.id.clone(),
                project: grant.project.clone(),
                seat: grant.seat.clone(),
                role: grant.role.clone(),
                lanes: grant.total_lanes,
                used: grant.consumed_lanes,
                remaining: grant.remaining_lanes,
                created_at: stamp(grant.created_at),
                expires_at: stamp(grant.expires_at),
                state: if grant.is_active(now) {
                    "active"
                } else {
                    "expired"
                },
            })
            .collect(),
    })
}

/// `5h`, `weekly`, `2d`, `90m` — the window's length, derived from its
/// minute count rather than the gauge's free-text label.
fn window_name(minutes: Option<u32>) -> Option<String> {
    let minutes = minutes.filter(|m| *m > 0)?;
    Some(if minutes == 7 * 24 * 60 {
        "weekly".to_owned()
    } else if minutes % (24 * 60) == 0 {
        format!("{}d", minutes / (24 * 60))
    } else if minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    })
}

fn usage(account: &Account, gauges: &GaugeMap, now: OffsetDateTime) -> Option<Usage> {
    let entry: &GaugeEntry = gauges.get(&account.pool)?;
    // The board and `accounts` drop a stale gateway summary left on an
    // independent Claude subscription; the feed must not show it either.
    if account.usage.is_none()
        && (account.kind == "claude" || account.vendor == "claude")
        && !super::accounts::claude_gauge_matches_account(account, entry)
    {
        return None;
    }
    let parse = |value: Option<&str>| value.and_then(breaker::parse_stored_timestamp);
    let resets_at = parse(entry.resets_at.as_deref());
    let observed_at = parse(entry.observed_at.as_deref());
    let secondary = (entry.percent_left_secondary.is_some() || entry.resets_at_secondary.is_some())
        .then(|| SecondaryUsage {
            pct_left: entry.percent_left_secondary,
            window: window_name(entry.window_minutes_secondary),
            resets_at: normalized_stamp(entry.resets_at_secondary.as_deref()),
        });
    Some(Usage {
        source: mv_engine::usage::usage_provider_source(account),
        pct_left: entry.percent_left,
        window: window_name(entry.window_minutes),
        window_minutes: entry.window_minutes,
        resets_at: resets_at.map(rfc3339_z),
        observed_at: observed_at.map(rfc3339_z),
        stale: super::accounts::gauge_is_stale(resets_at, observed_at, entry.window_minutes, now),
        last_error: mv_engine::usage::usage_provider_last_error(entry),
        secondary,
    })
}

fn breaker_view(status: &breaker::BreakerStatus) -> Breaker {
    let state = if status.half_open {
        "half_open"
    } else if status.open {
        "open"
    } else {
        "closed"
    };
    Breaker {
        state,
        kind: status.kind.clone(),
        rule: status.rule.clone(),
        reset_at: status.reset_at.map(rfc3339_z),
        manual: status.manual,
    }
}

fn seats(
    config: &Config,
    state_dir: &Path,
    gauges: &GaugeMap,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
) -> Vec<Seat> {
    let fleet_prefer = mv_engine::selector::load_fleet_prefer(state_dir);
    let mut accounts: Vec<&Account> = config.accounts.values().collect();
    accounts.sort_by(|a, b| a.name.cmp(&b.name));
    accounts
        .into_iter()
        .map(|account| {
            let seat_state = mv_state::seatstate_store::load(state_dir);
            let status =
                super::board_data::pool_status_with_gauges(state_dir, &account.pool, gauges);
            let degraded = seat_state
                .as_ref()
                .err()
                .or_else(|| status.as_ref().err())
                .map(super::board_data::admission_degraded_line);
            let entry = seat_state
                .as_ref()
                .ok()
                .and_then(|map| map.get(&account.name));
            let cap = entry.and_then(|entry| entry.cap).filter(|cap| *cap >= 1);
            // Same precedence as `accounts`' prefer line: a fleet-wide
            // ordered preference, when set, replaces the per-seat flag.
            let preferred = if fleet_prefer.is_empty() {
                entry.and_then(|entry| entry.prefer).unwrap_or(false)
            } else {
                fleet_prefer.contains(&account.name)
            };
            // The human-owned gates only (config `available`, a still-future
            // `unavailable_until`, `accounts lend`); breaker and cap are
            // reported in their own fields.
            let unavailable_until_future = account
                .unavailable_until
                .as_deref()
                .and_then(|value| mv_core::time::parse_flexible(value).ok())
                .is_some_and(|until| until > now);
            let available = account.available
                && !unavailable_until_future
                && degraded.is_none()
                && entry.and_then(|entry| entry.lend).unwrap_or(true);
            Seat {
                name: account.name.clone(),
                vendor: account.vendor.clone(),
                pool: account.pool.clone(),
                usage: usage(account, gauges, now),
                open: agents.map(|live| seat_open_count(live, &account.short)),
                cap,
                cap_unknown: seat_state.is_err().then_some(true),
                degraded,
                preferred,
                available,
                breaker: match status {
                    Ok(status) => breaker_view(&status),
                    Err(_) => Breaker {
                        state: "unknown",
                        kind: None,
                        rule: None,
                        reset_at: None,
                        manual: false,
                    },
                },
                max_lanes: config.seat_max_lanes(&account.name),
                effective_cap: mv_engine::dispatch::seat_limit(
                    cap,
                    config.seat_max_lanes(&account.name),
                ),
            }
        })
        .collect()
}

/// Where one dispatched task lands in [`Lanes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Running,
    Blocked,
    Awaiting,
    NeedsNexus,
    Acknowledged,
}

impl Lanes {
    /// Every count known, and zero.
    fn zero() -> Self {
        Self {
            running: Some(0),
            blocked: Some(0),
            awaiting: Some(0),
            needs_nexus: Some(0),
            acknowledged: Some(0),
        }
    }

    fn add(&mut self, lane: Lane) {
        let count = match lane {
            Lane::Running => &mut self.running,
            Lane::Blocked => &mut self.blocked,
            Lane::Awaiting => &mut self.awaiting,
            Lane::NeedsNexus => &mut self.needs_nexus,
            Lane::Acknowledged => &mut self.acknowledged,
        };
        *count = count.map(|count| count + 1);
    }
}

/// A project's lane counts, straight from its
/// `routing.log` index and status files — the counts `lane_counts` would
/// give over `board_data::resolve_tasks_with(root, Some(agents), now, None)`,
/// without building a board snapshot per task: no `brief.md` title read, no
/// card corner, elapsed text or state note (card `20261206-b-725202`).
///
/// The one subprocess left is the dirty-lane `git --no-optional-locks status
/// --porcelain`, and only where it can change the count: an unrecorded
/// `done` writing-role lane whose pane is neither still working nor
/// confirmed gone (a dirty lane, or one `git` could not read, is one its
/// Nexus has to look at, a clean one is running). With a
/// confirmed-gone pane it is that either way, so it is checked first and
/// never probed; the board probes before it checks, since its card also
/// shows the dirty detail. [`LaneProbeCache`] keeps the probe to one per
/// distinct lane, so `--into` tasks sharing a worktree ask git once.
#[cfg(test)]
fn project_lane_counts(root: &Path, agents: &[LiveAgent]) -> Lanes {
    let (_, snapshot) = mv_state::log::read_history_for_root(root).unwrap();
    project_lane_counts_from(root, agents, &snapshot)
}

fn project_lane_counts_from(root: &Path, agents: &[LiveAgent], snapshot: &LogSnapshot) -> Lanes {
    let indexed = snapshot.records(Selector::Tasks);
    let records: Vec<LogRecord> = indexed.iter().filter_map(|r| r.parse().ok()).collect();
    let acknowledged = mv_state::tasks::acknowledged_tasks(&indexed);
    let events = index_task_events(&records);
    let mut newest_name = HashMap::new();
    for record in &records {
        if record.event() == "dispatch" {
            if let (Some(name), Some(task)) =
                (record.fields.get("agent"), record.fields.get("task"))
            {
                newest_name.insert(name.as_str(), task.as_str());
            }
        }
    }
    let mut lane_probe_cache: LaneProbeCache = HashMap::new();
    let mut lanes = Lanes::zero();
    for (task_id, event) in &events {
        let Some(dispatch) = event.dispatch else {
            continue;
        };
        if !is_valid_task_id(task_id) {
            continue;
        }
        let legacy_owner = dispatch
            .fields
            .get("agent")
            .is_some_and(|name| newest_name.get(name.as_str()) == Some(task_id));
        if let Some(lane) = task_lane(
            task_id,
            root,
            event,
            agents,
            legacy_owner,
            acknowledged.contains(*task_id),
            &mut lane_probe_cache,
        ) {
            lanes.add(lane);
        }
    }
    lanes
}

/// The board's resolve (with a reachable Herdr listing and no prompt probe)
/// followed by `mv_board::card::placement`, reduced to the branch each
/// task's count depends on. `None` for a task the board drops: a recorded
/// outcome other than `blocked`.
fn task_lane(
    task_id: &str,
    root: &Path,
    event: &TaskEvents<'_>,
    agents: &[LiveAgent],
    legacy_owner: bool,
    acknowledged: bool,
    lane_probe_cache: &mut LaneProbeCache,
) -> Option<Lane> {
    let dispatch = event.dispatch?;
    let pane = event.effective_pane().filter(|p| !p.is_empty());
    let listed = pane.and_then(|pane| agents.iter().find(|agent| &agent.pane_id == pane));
    let matched = event.run_agent(listed);
    let own = event.own_agent(listed);
    let at_prompt = own.is_some_and(|agent| agent.status == "blocked");
    if let Some(recorded) = event.outcome.and_then(|r| r.fields.get("status")) {
        return match recorded.as_str() {
            "blocked" if at_prompt => Some(Lane::Blocked),
            "blocked" if !acknowledged => Some(Lane::NeedsNexus),
            "blocked" if own.is_some() => Some(Lane::Running),
            "blocked" => Some(Lane::Acknowledged),
            _ => None,
        };
    }
    let branch = dispatch.fields.get("branch").map(String::as_str);
    let lane_task_id = branch
        .and_then(|b| b.strip_prefix("multiverse/"))
        .unwrap_or(task_id);
    let dispatched_at = mv_core::time::parse_flexible(&dispatch.when).ok();
    let started_at = event
        .started
        .and_then(|r| mv_core::time::parse_flexible(&r.when).ok());
    match mv_state::tasks::read_writer_status_verbose(
        root,
        TaskRef {
            task_id,
            lane_task_id,
            launch_id: dispatch.fields.get("launch_id").map(String::as_str),
        },
        started_at.or(dispatched_at),
    ) {
        StatusRead::Unrecognized(_) | StatusRead::Terminal(_) if at_prompt => Some(Lane::Blocked),
        StatusRead::Unrecognized(_) => Some(Lane::NeedsNexus),
        StatusRead::Terminal(status) => {
            if matched.is_some_and(|agent| agent.status == "working") {
                return Some(Lane::Running);
            }
            if pane.is_some() && matched.is_none() {
                return Some(Lane::NeedsNexus);
            }
            let role = dispatch.fields.get("role").map_or("", String::as_str);
            let dirty = status == TaskStatus::Done
                && dirty_lane_detail(root, role, branch, task_id, lane_probe_cache).is_some();
            Some(if dirty {
                Lane::NeedsNexus
            } else {
                Lane::Running
            })
        }
        StatusRead::Absent => {
            let recorded_agent = dispatch.fields.get("agent");
            let legacy_live = pane.is_none()
                && legacy_owner
                && recorded_agent.is_some_and(|name| agents.iter().any(|a| &a.name == name));
            if matched.is_none() && !legacy_live {
                return Some(Lane::Awaiting);
            }
            let herdr_blocked = recorded_agent.is_some_and(|name| {
                agents
                    .iter()
                    .any(|agent| agent.status == "blocked" && &agent.name == name)
            });
            Some(if herdr_blocked {
                Lane::Blocked
            } else {
                Lane::Running
            })
        }
    }
}

/// The board's own rule ([`placement`]) over its task snapshots, with IN
/// PROGRESS split into awaiting and running. The reference
/// [`project_lane_counts`] is tested against.
#[cfg(test)]
fn lane_counts(tasks: &[DispatchedTaskSnapshot]) -> Lanes {
    let mut lanes = Lanes::zero();
    for task in tasks {
        lanes.add(match placement(task) {
            Placement::Settled => continue,
            Placement::Blocked => Lane::Blocked,
            Placement::NeedsNexus => Lane::NeedsNexus,
            Placement::Acknowledged => Lane::Acknowledged,
            Placement::InProgress if task.live_status == Some(LiveAgentStatus::Awaiting) => {
                Lane::Awaiting
            }
            Placement::InProgress => Lane::Running,
        });
    }
    lanes
}

/// `.multiverse/passdown.state`, as one of the §4 enum values: `absent`
/// when there is no sidecar, `unreadable` for an unreadable file, a symlink,
/// or an unknown value (the sidecar contract fails closed).
fn passdown_state(root: &Path) -> &'static str {
    match mv_engine::nexus_seed::read_passdown_state(root) {
        Ok(Some(text)) => {
            let value = text.trim();
            PASSDOWN_VALUES
                .iter()
                .find(|known| **known == value)
                .copied()
                .unwrap_or("unreadable")
        }
        Ok(None) => "absent",
        Err(_) => "unreadable",
    }
}

/// The oldest of the three cycle legs — a cycle is only as fresh as its
/// stalest leg, the board's LAST CYCLE `overdue` rule — or `null` when any
/// leg is missing or unparsable.
fn last_cycle_at(root: &Path) -> Option<String> {
    let stamps = cycle_stamps(root);
    [stamps.mail, stamps.reconcile, stamps.backlog]
        .iter()
        .map(|stamp| stamp.as_deref().and_then(breaker::parse_stored_timestamp))
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min()
        .map(rfc3339_z)
}

fn attach_github(projects: &mut [ProjectStatus], state_dir: &Path) {
    for project in projects {
        project.github = github_freshness::load(state_dir, &project.name);
    }
}

/// Card `20261218-b-79595e`: fill `degraded` from sweep's retry marker and
/// the project's damaged routing-line count; left `None` when both are
/// clear, so a healthy project's JSON and text are unchanged.
fn attach_degraded(projects: &mut [ProjectStatus], histories: &Histories, state_dir: &Path) {
    for status in projects {
        let marker = mv_state::tasks::read_routing_retry(state_dir, &status.name);
        // An unreadable history has no damaged-line count to give; its
        // `error` already says why.
        let damaged = match histories.get(&status.name) {
            Some(Ok(snapshot)) => Some(mv_state::tasks::count_damaged_records(
                &snapshot.records(Selector::All),
            )),
            Some(Err(_)) => None,
            None => Some(0),
        };
        if marker.is_none() && damaged == Some(0) {
            continue;
        }
        status.degraded = Some(Degraded {
            unrecorded_outcomes: marker
                .as_ref()
                .map(|marker| marker.tasks.len() as u32)
                .unwrap_or(0),
            retry_since: marker.and_then(|marker| normalized_stamp(Some(&marker.since))),
            damaged_routing_lines: damaged.map(|count| count as u32),
        });
    }
}

#[cfg(test)]
fn projects(config: &Config, agents: Option<&[LiveAgent]>) -> Vec<ProjectStatus> {
    projects_from_histories(config, agents, &load_histories(config))
}

fn projects_from_histories(
    config: &Config,
    agents: Option<&[LiveAgent]>,
    histories: &Histories,
) -> Vec<ProjectStatus> {
    let view = projects_in_declaration_order(config);
    let statuses = agents.map(listed_statuses);
    let (cycling, parked) = cycling_and_parked(config, &view, agents);
    let mut owed: HashMap<String, u32> = HashMap::new();
    let folds = view
        .iter()
        .filter_map(|project| {
            let snapshot = history_snapshot(histories, project)?;
            Some((project.name.clone(), project_mail_fold(project, snapshot).0))
        })
        .collect();
    for ask in owed_asks_from(config, &view, &folds) {
        *owed.entry(ask.project).or_default() += 1;
    }
    view.iter()
        .map(|project| {
            let mut status = project_status(project, agents, &cycling, &parked, &owed, histories);
            fill_placement(config, project, &mut status, statuses.as_ref(), histories);
            status
        })
        .collect()
}

/// Why `project`'s routing history cannot be read, through the checked
/// reader's own refusal; `None` for a readable or missing log and for a
/// placeholder path. The no-secrets rule holds: the file is named relative
/// to the project (`.multiverse/routing.log`, or the hub's
/// `.multiverse/mail/routing.log`), and the reason is one fixed phrase,
/// never the OS error text or an absolute path.
fn history_error(project: &Project, histories: &Histories) -> Option<String> {
    let root = Path::new(project.path.value()?);
    let error = histories.get(&project.name)?.as_ref().err()?;
    Some(history_error_text(root, error))
}

/// [`history_error`]'s wording for one refusal.
fn history_error_text(root: &Path, error: &mv_state::log::HistoryUnreadable) -> String {
    let file = error
        .path
        .strip_prefix(root)
        .ok()
        .filter(|relative| relative.starts_with(".multiverse"))
        .map(|relative| relative.display().to_string())
        .unwrap_or_else(|| ".multiverse/routing.log".to_string());
    let reason = &error.reason;
    let reason = if reason.starts_with("is a directory") {
        "is a directory"
    } else if reason.starts_with("is a symlink") {
        "is a symlink"
    } else if reason.starts_with("is not a regular file") {
        "is not a regular file"
    } else if reason.contains("ermission denied") {
        "permission denied"
    } else {
        "could not be read"
    };
    format!("routing history unreadable: {file}: {reason}")
}

/// A project's routing-log history, or `None` for a placeholder path.
fn project_tasks(project: &Project, histories: &Histories) -> Option<Vec<SweepTask>> {
    let snapshot = history_snapshot(histories, project)?;
    Some(mv_state::tasks::sweep_tasks_from(
        Path::new(project.path.value()?),
        &snapshot.records(Selector::Tasks),
    ))
}

/// §4c: the project's placement keys and its own lanes per capped or
/// pinned seat, counted the way dispatch enforces `seat_caps`.
fn fill_placement(
    config: &Config,
    project: &Project,
    status: &mut ProjectStatus,
    live_statuses: Option<&HashMap<String, String>>,
    histories: &Histories,
) {
    let placement = config.placement(&project.name);
    let mut seats: Vec<String> = placement.seat_caps.keys().cloned().collect();
    if let Some(pinned) = &placement.seat {
        if !seats.contains(pinned) {
            seats.push(pinned.clone());
        }
    }
    seats.sort();
    status.seat_lanes = if status.error.is_some() {
        None
    } else if seats.is_empty() {
        Some(Vec::new())
    } else {
        project_tasks(project, histories).map(|tasks| {
            let root = Path::new(project.path.value().unwrap_or(""));
            let lanes = super::dispatch::project_seat_lanes(root, config, &tasks, live_statuses);
            seats
                .iter()
                .map(|seat| ProjectSeatLanes {
                    seat: seat.clone(),
                    used: lanes.get(seat).copied().unwrap_or(0),
                    cap: placement.seat_caps.get(seat).copied(),
                })
                .collect()
        })
    };
    status.borrowed_critics = status.error.is_none().then(|| {
        borrowed_critic_tasks_from(history_snapshot(histories, project))
            .into_iter()
            .map(|task| BorrowedCritic {
                task,
                borrowed_critic: true,
            })
            .collect()
    });
    status.single_vendor_review = placement.single_vendor_review();
    status.queue = placement.queue.as_str();
    status.max_lanes = placement.max_lanes;
    status.seat = placement.seat;
    status.seat_caps = placement.seat_caps;
}

/// Every task `project`'s routing log records as dispatched under the
/// explicit cross-vendor Critic exception (`borrowed_critic=true`), oldest
/// first; empty for a placeholder path or an unreadable log. A `task` that
/// is not a valid task id is dropped, so no free text from the log reaches
/// the feed or a terminal. Shared with the board's REVIEW card so both
/// read the same records.
pub(super) fn borrowed_critic_tasks(project: &Project) -> Vec<String> {
    let snapshot = project
        .path
        .value()
        .and_then(|root| mv_state::log::read_history_for_root(Path::new(root)).ok())
        .map(|(_, snapshot)| snapshot);
    borrowed_critic_tasks_from(snapshot.as_ref())
}

fn borrowed_critic_tasks_from(snapshot: Option<&LogSnapshot>) -> Vec<String> {
    snapshot
        .map(|snapshot| {
            snapshot
                .records(Selector::Tasks)
                .iter()
                .filter_map(|indexed| {
                    let record = indexed.parse().ok()?;
                    if record.event() != "dispatch"
                        || record
                            .fields
                            .get("borrowed_critic")
                            .is_none_or(|v| v != "true")
                    {
                        return None;
                    }
                    record
                        .fields
                        .get("task")
                        .filter(|task| is_valid_task_id(task))
                        .cloned()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `fleet.dispatch_queue`: live tickets plus slice 4 wait roll-up over
/// the `telemetry` events the collection's one checked read parsed (its
/// skipped lines are reported in `fleet.degraded`). `None` only when the
/// store is unreadable (`null`, never an empty `{ waiting: 0 }` object).
fn dispatch_queue(
    state_dir: &Path,
    telemetry: &[queue_store::TelemetryEvent],
    now: OffsetDateTime,
) -> Option<QueueStatusView> {
    let snapshot = queue_store::QueueStore::new(state_dir).snapshot().ok()?;
    Some(status_view(&snapshot, telemetry, now))
}

/// §4c `fleet.own_queues`, in declaration order.
fn own_queues(
    config: &Config,
    live_statuses: Option<&HashMap<String, String>>,
    histories: &Histories,
) -> Vec<OwnQueue> {
    projects_in_declaration_order(config)
        .iter()
        .filter_map(|project| {
            let placement = config.placement(&project.name);
            let max_lanes = placement.max_lanes?;
            let used = if history_error(project, histories).is_some() {
                None
            } else {
                Some(
                    project_tasks(project, histories)
                        .map(|tasks| {
                            let root = Path::new(project.path.value().unwrap_or(""));
                            super::dispatch::worker_lane_count(root, config, &tasks, live_statuses)
                        })
                        .unwrap_or(0),
                )
            };
            Some(OwnQueue {
                project: project.name.clone(),
                used,
                max_lanes,
                seat: placement.seat,
            })
        })
        .collect()
}

fn project_status(
    project: &Project,
    agents: Option<&[LiveAgent]>,
    cycling: &[&Project],
    parked: &std::collections::HashSet<String>,
    owed: &HashMap<String, u32>,
    histories: &Histories,
) -> ProjectStatus {
    let nexus = match agents {
        None => Nexus::default(),
        Some(_) => {
            let alive = cycling.iter().any(|p| p.name == project.name);
            Nexus {
                alive: Some(alive),
                parked: Some(alive && parked.contains(&project.name)),
            }
        }
    };
    let mut status = ProjectStatus {
        name: project.name.clone(),
        short: project_short(project),
        nexus,
        passdown_state: None,
        lanes: Lanes::default(),
        owed_replies: None,
        unread_mail: None,
        p1_open: None,
        last_cycle_at: None,
        seat: None,
        queue: "fleet",
        max_lanes: None,
        seat_caps: BTreeMap::new(),
        single_vendor_review: false,
        borrowed_critics: Some(Vec::new()),
        seat_lanes: None,
        github: None,
        degraded: None,
        error: None,
    };
    let Some(raw_path) = project.path.value() else {
        return status;
    };
    let root = Path::new(raw_path);
    status.passdown_state = Some(passdown_state(root));
    status.last_cycle_at = last_cycle_at(root);
    // Lanes, owed replies, unread mail and P1 backlog all fold the routing
    // log. When it exists but cannot be read, they stay `null` beside an
    // `error` naming the file, never the `0` an empty fold would give.
    if let Some(error) = history_error(project, histories) {
        status.error = Some(error);
        return status;
    }
    if let Some(live) = agents {
        // Counts only, never a pane read; Herdr-`blocked` panes are read
        // once in `blocked()`.
        status.lanes =
            project_lane_counts_from(root, live, history_snapshot(histories, project).unwrap());
    }
    status.owed_replies = Some(owed.get(&project.name).copied().unwrap_or(0));
    let snapshot = history_snapshot(histories, project).unwrap();
    let (mail, high_water) = project_mail_fold(project, snapshot);
    // A log that is not UTF-8 has no readable mail at all: unknown, never
    // the `0` a missing cursor would count over the empty fold.
    let mail_state = match high_water {
        Some(high_water) => mail_state_from(root, &mail.inbox.unwrap_or_default(), high_water),
        None => MailState::Unreadable,
    };
    status.unread_mail = match mail_state {
        MailState::Unread(count) => Some(count),
        MailState::CursorAhead { .. } | MailState::Unreadable => None,
    };
    status.p1_open = Some(
        mv_state::backlog::read_items_from(
            &snapshot
                .records(Selector::All)
                .iter()
                .filter_map(|r| r.parse().ok())
                .collect::<Vec<_>>(),
            true,
        )
        .iter()
        .filter(|item| item.priority == "P1")
        .count() as u32,
    );
    status
}

/// One visible pane read for a Herdr-`blocked` agent, through the shared
/// runner so `ExecutableFileBusy` retries still apply. Prefer `pane read`
/// by `pane_id` (no server-side name resolution needed), falling back to
/// `agent read` only if `pane_id` is empty.
fn read_blocked_pane(binary: &str, agent: &LiveAgent) -> Option<String> {
    let command = if !agent.pane_id.is_empty() {
        mv_engine::mv_herdr::argv::pane_read(&agent.pane_id, Some("visible"), None)
    } else if !agent.name.is_empty() {
        mv_engine::mv_herdr::argv::agent_read(&agent.name, Some("visible"), None)
    } else {
        return None;
    };
    let output = super::run_herdr(command, binary).ok()?;
    output.ok().then_some(output.stdout)
}

/// Map a matched classifier rule name to the §4 `dialog_kind` enum.
///
/// `identity` stays unreachable until a login/identity detector exists
/// (decision D8).
fn dialog_kind_for_rule(rule: &str) -> &'static str {
    if rule.ends_with("_usage_limit_reached")
        || rule.ends_with("_weekly_limit_reached")
        || rule == "codex_model_switch_offer"
    {
        "money"
    } else if rule.ends_with("_sandbox_permission_request") {
        "permission"
    } else if rule == "codex_cli_update_prompt" {
        "update"
    } else if rule == TRUST_DIALOG_RULE {
        "trust"
    } else {
        "other"
    }
}

/// Classify one blocked pane's visible text with the shared vendor-aware
/// classifiers (`blocking_prompt::classify_prompt`, then
/// `runner::attention_reason_for`), returning `(dialog_kind, rule)`.
///
/// Pane text and `BlockingPrompt.quote` are discarded immediately and never
/// returned or stored.
fn classify_blocked_pane(text: Option<&str>, kind: &str) -> (&'static str, Option<String>) {
    let Some(text) = text else {
        return ("other", None);
    };
    if let Some(prompt) = mv_engine::blocking_prompt::classify_prompt(text, kind) {
        let dialog_kind = dialog_kind_for_rule(&prompt.rule);
        return (dialog_kind, Some(prompt.rule));
    }
    if mv_engine::runner::attention_reason_for(text, kind) == Some(TRUST_DIALOG_REASON) {
        return (
            dialog_kind_for_rule(TRUST_DIALOG_RULE),
            Some(TRUST_DIALOG_RULE.to_owned()),
        );
    }
    ("other", None)
}

struct BlockedIdentity {
    project: Option<String>,
    task: Option<String>,
    role: Option<String>,
    seat: Option<String>,
    kind: String,
    task_base_at: Option<OffsetDateTime>,
}

fn resolve_nexus_identity(config: &Config, name: &str) -> Option<BlockedIdentity> {
    if name.is_empty() {
        return None;
    }
    let view = projects_in_declaration_order(config);
    // Card `20261207-b-be6aa4`: each project's own Nexus seat — its `seat`
    // pin, else the interactive account.
    for project in &view {
        let short = project.short.as_deref().unwrap_or("");
        if let Some(account) = config.nexus_account(&project.name) {
            let matches = [
                mv_engine::fleet_start::nexus_agent_name(&project.name, &account.short, short),
                mv_engine::fleet_start::nexus_legacy_agent_name(
                    &project.name,
                    &account.short,
                    short,
                ),
            ]
            .into_iter()
            .filter_map(Result::ok)
            .any(|expected| expected == name);
            if matches {
                return Some(BlockedIdentity {
                    project: Some(project.name.clone()),
                    task: None,
                    role: Some(Role::Nexus.config_key().to_owned()),
                    seat: Some(account.name.clone()),
                    kind: account.kind.clone(),
                    task_base_at: None,
                });
            }
        }
    }
    let is_orch = name.contains("-orch-") || name.contains("-nexu-");
    if is_orch {
        for project in &view {
            let Some(seat) = config.nexus_account(&project.name) else {
                continue;
            };
            let short = project_short(project);
            if name.ends_with(&format!("-{}", seat.short))
                && (name.starts_with(&format!("{short}-"))
                    || name.starts_with(&format!("{}-", project.name)))
            {
                return Some(BlockedIdentity {
                    project: Some(project.name.clone()),
                    task: None,
                    role: Some(Role::Nexus.config_key().to_owned()),
                    seat: Some(seat.name.clone()),
                    kind: seat.kind.clone(),
                    task_base_at: None,
                });
            }
        }
    }
    if let Some(project) = config.projects.get(name) {
        let seat = config.nexus_account(name);
        return Some(BlockedIdentity {
            project: Some(project.name.clone()),
            task: None,
            role: Some(Role::Nexus.config_key().to_owned()),
            seat: seat.map(|a| a.name.clone()),
            kind: seat.map(|a| a.kind.clone()).unwrap_or_default(),
            task_base_at: None,
        });
    }
    None
}

fn match_blocked_task<'a>(
    agent: &LiveAgent,
    history: &'a [(&'a Project, SweepTask)],
) -> Option<(&'a Project, &'a SweepTask)> {
    let rank = |task: &SweepTask| {
        (
            !task.recorded,
            task.started_at.or(task.dispatched_at),
            task.dispatch_ordinal,
        )
    };
    if !agent.pane_id.is_empty() && !agent.name.is_empty() {
        if let Some((project, task)) = history
            .iter()
            .filter(|(_, task)| {
                !task.pane_reused
                    && task.pane.as_deref() == Some(agent.pane_id.as_str())
                    && task.agent.as_deref() == Some(agent.name.as_str())
            })
            .max_by_key(|(_, task)| rank(task))
        {
            return Some((*project, task));
        }
    }
    if !agent.name.is_empty() {
        if let Some((project, task)) = history
            .iter()
            .filter(|(_, task)| {
                task.agent.as_deref() == Some(agent.name.as_str())
                    && (task.pane.is_none() || agent.pane_id.is_empty() || !task.recorded)
            })
            .max_by_key(|(_, task)| rank(task))
        {
            return Some((*project, task));
        }
    }
    if !agent.pane_id.is_empty() && agent.name.is_empty() {
        if let Some((project, task)) = history
            .iter()
            .filter(|(_, task)| {
                !task.recorded
                    && !task.pane_reused
                    && task.pane.as_deref() == Some(agent.pane_id.as_str())
            })
            .max_by_key(|(_, task)| rank(task))
        {
            return Some((*project, task));
        }
    }
    None
}

fn resolve_blocked_identity(
    config: &Config,
    agent: &LiveAgent,
    history: &[(&Project, SweepTask)],
) -> BlockedIdentity {
    if let Some(nexus) = resolve_nexus_identity(config, &agent.name) {
        return nexus;
    }
    let recognized = super::workers::recognize(config, &agent.name);
    if let Some((project, task)) = match_blocked_task(agent, history) {
        let role = Role::from_any_config_key(&task.role).map_or_else(
            |_| (!task.role.is_empty()).then(|| task.role.clone()),
            |role| Some(role.config_key().to_owned()),
        );
        let seat = task
            .account
            .as_deref()
            .filter(|s| !s.is_empty() && *s != "-")
            .map(str::to_owned)
            .or_else(|| recognized.as_ref().map(|(_, r)| r.seat.to_owned()));
        let kind = seat
            .as_deref()
            .and_then(|name| config.accounts.get(name))
            .map(|account| account.kind.clone())
            .unwrap_or_default();
        return BlockedIdentity {
            project: Some(project.name.clone()),
            task: Some(task.task_id.clone()),
            role,
            seat,
            kind,
            task_base_at: task.started_at.or(task.dispatched_at),
        };
    }
    if let Some((project_name, recognized)) = recognized {
        let kind = config
            .accounts
            .get(recognized.seat)
            .map(|account| account.kind.clone())
            .unwrap_or_default();
        return BlockedIdentity {
            project: Some(project_name.to_owned()),
            task: None,
            role: Some(recognized.role.config_key().to_owned()),
            seat: Some(recognized.seat.to_owned()),
            kind,
            task_base_at: None,
        };
    }
    BlockedIdentity {
        project: None,
        task: None,
        role: None,
        seat: None,
        kind: String::new(),
        task_base_at: None,
    }
}

fn blocked_since(
    pane_id: &str,
    pane_watch: &PaneMap,
    task_base_at: Option<OffsetDateTime>,
) -> Option<OffsetDateTime> {
    let watched = (!pane_id.is_empty())
        .then(|| pane_watch.get(pane_id))
        .flatten()
        .and_then(|obs| breaker::parse_stored_timestamp(&obs.last_changed_at));
    match (watched, task_base_at) {
        (Some(w), Some(t)) => Some(w.max(t)),
        (Some(w), None) => Some(w),
        (None, Some(t)) => Some(t),
        (None, None) => None,
    }
}

fn blocked(
    config: &Config,
    state_dir: &Path,
    agents: &[LiveAgent],
    now: OffsetDateTime,
    mut read_pane: impl FnMut(&LiveAgent) -> Option<String>,
    histories: &Histories,
) -> Vec<BlockedEntry> {
    let blocked_agents: Vec<&LiveAgent> = agents
        .iter()
        .filter(|agent| agent.status == "blocked")
        .collect();
    if blocked_agents.is_empty() {
        return Vec::new();
    }
    let pane_watch = mv_state::pane_watch_store::load(state_dir);
    let needs_history = blocked_agents
        .iter()
        .any(|agent| resolve_nexus_identity(config, &agent.name).is_none());
    let history: Vec<(&Project, SweepTask)> = if needs_history {
        configured_projects(config)
            .into_iter()
            .flat_map(|(project, _)| {
                project_tasks(project, histories)
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |task| (project, task))
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut entries: Vec<BlockedEntry> = blocked_agents
        .into_iter()
        .map(|agent| {
            let identity = resolve_blocked_identity(config, agent, &history);
            // Exactly one pane read per Herdr-`blocked` agent; text is
            // classified immediately and dropped at the end of this scope.
            let (dialog_kind, rule) = {
                let pane_text = read_pane(agent);
                classify_blocked_pane(pane_text.as_deref(), &identity.kind)
            };
            let since_at = blocked_since(&agent.pane_id, &pane_watch, identity.task_base_at);
            let since = since_at.map(rfc3339_z);
            let age_s = since_at.map(|at| (now - at).whole_seconds().max(0) as u64);
            BlockedEntry {
                project: identity.project,
                task: identity.task,
                role: identity.role,
                seat: identity.seat,
                dialog_kind,
                rule,
                since,
                age_s,
            }
        })
        .collect();

    entries.sort_by(cmp_blocked_entries);
    entries
}

fn cmp_blocked_entries(a: &BlockedEntry, b: &BlockedEntry) -> std::cmp::Ordering {
    (
        a.project.is_none(),
        a.project.as_deref(),
        a.task.is_none(),
        a.task.as_deref(),
        a.role.as_deref(),
        a.seat.as_deref(),
        a.dialog_kind,
        a.rule.as_deref(),
    )
        .cmp(&(
            b.project.is_none(),
            b.project.as_deref(),
            b.task.is_none(),
            b.task.as_deref(),
            b.role.as_deref(),
            b.seat.as_deref(),
            b.dialog_kind,
            b.rule.as_deref(),
        ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mv_board::card::{DirtyDone, TaskOutcome};

    use super::*;

    #[test]
    fn snapshot_bytes_differ_from_command_only_in_trigger() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        std::fs::write(&config_path, "max_concurrent = 4\n").unwrap();
        let config = mv_config::load::load_config(&config_path).unwrap();
        let mut doc = build(
            &config,
            temp.path(),
            None,
            time::macros::datetime!(2026-12-06 00:00:00 UTC),
            |_| panic!("Herdr is down"),
        );
        let command = encode(&doc).unwrap();
        for trigger in ["command", "event", "tick", "timer"] {
            doc.producer.trigger = trigger;
            let (generation, _) = next_generation(temp.path()).unwrap();
            write_snapshot(temp.path(), generation, &encode(&doc).unwrap()).unwrap();
            let snapshot = std::fs::read_to_string(temp.path().join("status/status.json")).unwrap();
            assert_eq!(
                snapshot.replace(
                    &format!("\"trigger\":\"{trigger}\""),
                    "\"trigger\":\"command\"",
                ),
                command,
            );
        }
    }

    fn task(
        outcome: Option<TaskOutcome>,
        live_status: Option<LiveAgentStatus>,
    ) -> DispatchedTaskSnapshot {
        DispatchedTaskSnapshot {
            task_id: "20261204-builder-abc123".into(),
            title: None,
            role: "builder".into(),
            account: "seat".into(),
            elapsed_text: String::new(),
            elapsed_seconds: None,
            limited_count: 0,
            outcome,
            live_status,
            state_note: None,
            stale_pane_note: None,
            dirty_done_detail: None,
            acknowledged: false,
            corner_clock: None,
            corner_age: None,
            agent: None,
        }
    }

    /// `lane_counts` must agree with the board's own BLOCKED/IN PROGRESS
    /// split over every outcome and live status, so a lane never reads
    /// blocked in one surface and running in the other.
    #[test]
    fn lane_counts_agree_with_the_boards_split() {
        let outcomes = [
            None,
            Some(TaskOutcome::Done),
            Some(TaskOutcome::Blocked),
            Some(TaskOutcome::Failed),
        ];
        let statuses = [
            None,
            Some(LiveAgentStatus::Running),
            Some(LiveAgentStatus::Awaiting),
            Some(LiveAgentStatus::Unrecorded),
            Some(LiveAgentStatus::Stalled),
            Some(LiveAgentStatus::HerdrBlocked),
            Some(LiveAgentStatus::PromptBlocked),
            Some(LiveAgentStatus::Garbled),
        ];
        let mut tasks = Vec::new();
        for outcome in outcomes {
            for status in statuses {
                tasks.push(task(outcome, status));
            }
        }
        let mut dirty = task(Some(TaskOutcome::Done), None);
        dirty.dirty_done_detail = Some(DirtyDone::Uncommitted("1 modified".into()));
        tasks.push(dirty);
        let mut unreadable = task(Some(TaskOutcome::Done), None);
        unreadable.dirty_done_detail = Some(DirtyDone::Unreadable);
        tasks.push(unreadable);
        let mut gone = task(None, Some(LiveAgentStatus::Running));
        gone.state_note = Some("pane gone, status done".into());
        tasks.push(gone);
        let mut queued = task(None, None);
        queued.state_note = Some("queued, position 1".into());
        tasks.push(queued);

        let mut seen = task(Some(TaskOutcome::Blocked), None);
        seen.acknowledged = true;
        tasks.push(seen);

        let (blocked, in_progress) = mv_board::card::split_dispatched(&tasks);
        let lanes = lane_counts(&tasks);
        assert_eq!(lanes.acknowledged, Some(1));
        assert_eq!(lanes.blocked, Some(blocked.len() as u32));
        assert_eq!(
            lanes.running.unwrap() + lanes.awaiting.unwrap() + lanes.needs_nexus.unwrap(),
            in_progress.len() as u32
        );
        // Only the unrecorded row Herdr leaves awaiting counts as awaiting.
        assert_eq!(lanes.awaiting, Some(1));
    }

    fn init_git_lane(lane_root: &Path, dirty: bool) {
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
        if dirty {
            std::fs::write(lane_root.join("uncommitted.txt"), "oops\n").unwrap();
        }
    }

    /// One dispatched task in a lane-count fixture. `status` is written to
    /// the task's own status file; `lane` is the worktree (with git state)
    /// its `branch=` names; `result` is a recorded `event=result` outcome.
    struct LaneTask {
        id: &'static str,
        role: &'static str,
        agent: Option<&'static str>,
        pane: Option<&'static str>,
        status: Option<&'static str>,
        result: Option<&'static str>,
        lane: Option<(&'static str, bool)>,
    }

    fn lane_task(id: &'static str, role: &'static str) -> LaneTask {
        LaneTask {
            id,
            role,
            agent: None,
            pane: None,
            status: None,
            result: None,
            lane: None,
        }
    }

    fn lane_fixture(root: &Path, tasks: &[LaneTask]) {
        let mut log = String::new();
        for task in tasks {
            let id = task.id;
            let mut dispatch = format!(
                "2026-11-02T00:00:00Z\tevent=dispatch\ttask={id}\trole={}\taccount=seat-a",
                task.role
            );
            if let Some(agent) = task.agent {
                dispatch.push_str(&format!("\tagent={agent}"));
            }
            if let Some((lane, dirty)) = task.lane {
                dispatch.push_str(&format!("\tbranch=multiverse/{lane}"));
                let lane_root = root.join(".multiverse/worktrees").join(lane);
                if !lane_root.exists() {
                    init_git_lane(&lane_root, dirty);
                }
            }
            log.push_str(&dispatch);
            log.push('\n');
            if let Some(pane) = task.pane {
                log.push_str(&format!(
                    "2026-11-02T00:00:01Z\tevent=started\ttask={id}\tpane={pane}\n"
                ));
            }
            if let Some(result) = task.result {
                log.push_str(&format!(
                    "2026-11-02T00:05:00Z\tevent=result\ttask={id}\tstatus={result}\n"
                ));
            }
            let dir = root.join(".multiverse/tasks").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("brief.md"), "# Task\n\n## Goal\nA title\n").unwrap();
            if let Some(status) = task.status {
                std::fs::write(dir.join("status"), status).unwrap();
            }
        }
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();
    }

    fn live(pane_id: &str, name: &str, status: &str) -> LiveAgent {
        LiveAgent {
            pane_id: pane_id.into(),
            name: name.into(),
            status: status.into(),
        }
    }

    /// Card `20261230-b-f84818`. Revert: use `listed` for `matched` in
    /// `task_lane`, and the two older runs count as running and blocked.
    #[test]
    fn a_lane_whose_pane_id_is_another_agents_now_counts_as_awaiting() {
        let temp = mv_core::test_support::private_tempdir();
        let root = temp.path();
        let lane = |id, agent, pane| LaneTask {
            agent: Some(agent),
            pane: Some(pane),
            ..lane_task(id, "scout")
        };
        lane_fixture(
            root,
            &[
                // Another name in the pane, then the same name started again.
                lane("20261102-scout-aaaaaa", "w-old", "p:1"),
                lane("20261102-scout-bbbbbb", "w-same", "p:2"),
                lane("20261103-scout-cccccc", "w-new", "p:1"),
                lane("20261103-scout-dddddd", "w-same", "p:2"),
            ],
        );
        let agents = [
            live("p:1", "w-new", "working"),
            live("p:2", "w-same", "blocked"),
        ];
        let expected = Lanes {
            running: Some(1),
            blocked: Some(1),
            awaiting: Some(2),
            ..Lanes::zero()
        };
        assert_eq!(counts_only(root, &agents).0, expected);
        assert_eq!(board_lane_counts(root, &agents).0, expected);
    }

    /// Card `20261230-b-f84818`: `blocked[]` names the run that has the pane
    /// now, not an older one that never got an outcome. Revert: drop the
    /// `pane_reused` checks from `match_blocked_task`.
    #[test]
    fn a_blocked_agent_is_not_attributed_to_an_older_run_of_its_pane() {
        let temp = mv_core::test_support::private_tempdir();
        let root = temp.path();
        let newer = "20261103-scout-bbbbbb";
        lane_fixture(
            root,
            &[
                LaneTask {
                    agent: Some("w-same"),
                    pane: Some("p:1"),
                    ..lane_task("20261102-scout-aaaaaa", "scout")
                },
                LaneTask {
                    agent: Some("w-same"),
                    pane: Some("p:1"),
                    result: Some("blocked"),
                    ..lane_task(newer, "scout")
                },
            ],
        );
        let config = one_project_config(root);
        let project = config.projects.values().next().unwrap();
        let history: Vec<(&Project, SweepTask)> = mv_state::tasks::sweep_tasks(root)
            .into_iter()
            .map(|task| (project, task))
            .collect();
        assert_eq!(history.len(), 2);
        let named = match_blocked_task(&live("p:1", "w-same", "blocked"), &history);
        assert_eq!(named.map(|(_, task)| task.task_id.as_str()), Some(newer));
        let unnamed = match_blocked_task(&live("p:1", "", "blocked"), &history);
        assert!(unnamed.is_none(), "only an unfinished run is named by pane");
    }

    /// The board path `project_lane_counts` replaced: every task resolved
    /// into a full board snapshot, then counted. Returns its counts and
    /// the lane `git` probes it cost.
    fn board_lane_counts(root: &Path, agents: &[LiveAgent]) -> (Lanes, u32) {
        super::super::board_data::reset_lane_git_probe_count();
        let tasks = super::super::board_data::resolve_tasks_with(
            root,
            Some(agents),
            time::macros::datetime!(2026-12-06 00:00:00 UTC),
            None,
        );
        let lanes = lane_counts(&tasks);
        let (blocked, in_progress) = mv_board::card::split_dispatched(&tasks);
        assert_eq!(lanes.blocked, Some(blocked.len() as u32));
        assert_eq!(
            lanes.running.unwrap() + lanes.awaiting.unwrap() + lanes.needs_nexus.unwrap(),
            in_progress.len() as u32
        );
        (lanes, super::super::board_data::lane_git_probe_count())
    }

    fn counts_only(root: &Path, agents: &[LiveAgent]) -> (Lanes, u32) {
        super::super::board_data::reset_lane_git_probe_count();
        let lanes = project_lane_counts(root, agents);
        (lanes, super::super::board_data::lane_git_probe_count())
    }

    // Unix only: it runs a Unix command.
    #[cfg(unix)]
    #[test]
    fn counts_only_ignores_done_lane_state_but_not_untracked_work() {
        let _herdr =
            super::super::worktrees::herdr_env::HerdrEnvGuard::set(Path::new("/usr/bin/false"));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let id = "20261219-builder-aaaaaa";
        lane_fixture(
            root,
            &[LaneTask {
                agent: Some("w-done"),
                pane: Some("p:done"),
                status: Some("done"),
                lane: Some((id, false)),
                ..lane_task(id, "builder")
            }],
        );
        let lane = root.join(".multiverse/worktrees").join(id);
        let task_dir = lane.join(".multiverse/tasks").join(id);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done").unwrap();
        assert_eq!(
            super::super::board_data::cached_lane_porcelain(root, id, &mut LaneProbeCache::new())
                .as_deref(),
            Some("?? .multiverse/\n"),
        );
        let agents = [live("p:done", "w-done", "done")];
        assert_eq!(counts_only(root, &agents).0.needs_nexus, Some(0));

        std::fs::write(lane.join("untracked.rs"), "// unfinished\n").unwrap();
        assert_eq!(counts_only(root, &agents).0.needs_nexus, Some(1));
    }

    /// Card `20261229-b-b74759`: a `done` lane whose `git status` fails or
    /// hangs needs its Nexus, as on the board, for the one probe it always
    /// cost; once its directory is gone it counts running again. Revert:
    /// count a lane without a porcelain answer as clean in `task_lane`.
    // Unix only: the stand-in for git is a shell script.
    #[cfg(unix)]
    #[test]
    fn counts_only_flags_a_done_lane_git_cannot_read() {
        use mv_state::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            let path = module_path!();
            let name = format!(
                "{}::counts_only_flags_a_done_lane_git_cannot_read",
                path.split_once("::").map_or(path, |(_, rest)| rest)
            );
            test_support::rerun_with_hangable_git(&name, dir.path());
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let id = "20261229-builder-aaaaaa";
        lane_fixture(
            root,
            &[LaneTask {
                agent: Some("w-done"),
                pane: Some("p:done"),
                status: Some("done"),
                lane: Some((id, false)),
                ..lane_task(id, "builder")
            }],
        );
        let agents = [live("p:done", "w-done", "done")];
        let lanes = |running, needs_nexus| Lanes {
            running: Some(running),
            needs_nexus: Some(needs_nexus),
            ..Lanes::zero()
        };
        let both = || [counts_only(root, &agents), board_lane_counts(root, &agents)];
        for counted in both() {
            assert_eq!(counted, (lanes(1, 0), 1));
        }
        let status = "* --no-optional-locks status --porcelain";
        let failed = test_support::while_git_fails(&fake, status, both);
        super::super::board_data::set_lane_git_timeout(Duration::from_millis(500));
        let hung = test_support::while_git_hangs(&fake, status, both);
        for counted in failed.into_iter().chain(hung) {
            assert_eq!(counted, (lanes(0, 1), 1));
        }

        std::fs::remove_dir_all(root.join(".multiverse/worktrees").join(id)).unwrap();
        for counted in both() {
            assert_eq!(counted, (lanes(1, 0), 0));
        }
    }

    #[test]
    fn a_launch_id_keeps_an_early_stamped_status_in_both_lane_counts() {
        // Revert mutation: pass `launch_id: None` in `task_lane` or in
        // `board_data::resolve_one_task`.
        let id = "20261102-scout-aaaaaa";
        for logged in [true, false] {
            let temp = mv_core::test_support::private_tempdir();
            let root = temp.path();
            let dir = root.join(".multiverse/tasks").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            mv_state::tasks::write_launch_id(&dir).unwrap();
            let launch_id = mv_state::tasks::read_launch_id(&dir).unwrap();
            let field = if logged {
                format!("\tlaunch_id={launch_id}")
            } else {
                String::new()
            };
            std::fs::write(
                root.join(".multiverse/routing.log"),
                format!(
                    "2026-11-02T00:00:00Z\tevent=dispatch\ttask={id}\trole=scout\taccount=seat-a{field}\n\
                     2026-11-02T00:00:01Z\tevent=started\ttask={id}\tpane=p:gone\n"
                ),
            )
            .unwrap();
            let status = dir.join("status");
            std::fs::write(&status, "done").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&status)
                .unwrap()
                .set_modified(time::macros::datetime!(2026-11-01 23:59:51 UTC).into())
                .unwrap();
            // Read, a finished task whose pane is gone needs a look;
            // dropped, it reads as still awaiting.
            let expected = Lanes {
                needs_nexus: Some(u32::from(logged)),
                awaiting: Some(u32::from(!logged)),
                ..Lanes::zero()
            };
            assert_eq!(counts_only(root, &[]).0, expected, "logged {logged}");
            assert_eq!(board_lane_counts(root, &[]).0, expected, "logged {logged}");
        }
    }

    /// Card `20261206-b-725202`: the counts-only path gives the board's
    /// counts over every lane shape that decides one, and asks `git` only
    /// for an unrecorded-done writing lane whose pane is neither working
    /// nor confirmed gone — once per distinct lane, so the `--into` pair
    /// sharing a worktree costs one probe. The board path still probes the
    /// confirmed-gone dirty lane (it shows the dirty detail); this path
    /// must not. Falsifier: moving the confirmed-gone check after the probe
    /// makes this path's probe count 4.
    #[test]
    fn counts_only_lanes_match_the_board_and_probe_only_irreducible_lanes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let tasks = [
            // Running: no status file, pane working.
            LaneTask {
                agent: Some("w-run"),
                pane: Some("p:run"),
                ..lane_task("20261102-builder-run001", "builder")
            },
            // Awaiting: no status file, pane absent from the listing.
            LaneTask {
                agent: Some("w-await"),
                pane: Some("p:await"),
                ..lane_task("20261102-scout-await1", "scout")
            },
            // Stalled (idle pane, no status file): counts running.
            LaneTask {
                agent: Some("w-idle"),
                pane: Some("p:idle"),
                ..lane_task("20261102-scout-stall1", "scout")
            },
            // Herdr-blocked recorded agent: blocked.
            LaneTask {
                agent: Some("w-hblk"),
                pane: Some("p:hblk"),
                ..lane_task("20261102-scout-hblk01", "scout")
            },
            // Legacy dispatch with no pane, agent still listed: running.
            LaneTask {
                agent: Some("w-legacy"),
                ..lane_task("20261102-scout-legacy", "scout")
            },
            // Recorded blocked: needs its Nexus.
            LaneTask {
                result: Some("blocked"),
                ..lane_task("20261102-scout-recblk", "scout")
            },
            // Recorded blocked, but its own pane is at a prompt: blocked.
            LaneTask {
                agent: Some("w-recprm"),
                pane: Some("p:recprm"),
                result: Some("blocked"),
                ..lane_task("20261102-scout-recprm", "scout")
            },
            // Unrecorded done, but its own pane is at a prompt: blocked.
            LaneTask {
                agent: Some("w-donprm"),
                pane: Some("p:donprm"),
                status: Some("done"),
                ..lane_task("20261102-scout-donprm", "scout")
            },
            // Recorded done on a dirty lane: dropped, never probed.
            LaneTask {
                result: Some("done"),
                lane: Some(("20261102-builder-recdon", true)),
                ..lane_task("20261102-builder-recdon", "builder")
            },
            // Garbled status file: needs its Nexus.
            LaneTask {
                status: Some("donedone"),
                ..lane_task("20261102-scout-garbl1", "scout")
            },
            // Unrecorded done, clean lane, pane listed idle: running, 1 probe.
            LaneTask {
                agent: Some("w-clean"),
                pane: Some("p:clean"),
                status: Some("done"),
                lane: Some(("20261102-builder-clean1", false)),
                ..lane_task("20261102-builder-clean1", "builder")
            },
            // Unrecorded done, dirty lane, pane listed idle: needs its Nexus,
            // 1 probe.
            LaneTask {
                agent: Some("w-dirty"),
                pane: Some("p:dirty"),
                status: Some("done"),
                lane: Some(("20261102-builder-dirty1", true)),
                ..lane_task("20261102-builder-dirty1", "builder")
            },
            // Unrecorded done, dirty lane, pane confirmed gone: needs its
            // Nexus, no probe.
            LaneTask {
                agent: Some("w-gone"),
                pane: Some("p:gone"),
                status: Some("done"),
                lane: Some(("20261102-builder-gone01", true)),
                ..lane_task("20261102-builder-gone01", "builder")
            },
            // Unrecorded failed, pane confirmed gone: needs its Nexus.
            LaneTask {
                pane: Some("p:gone2"),
                status: Some("failed"),
                ..lane_task("20261102-scout-gone02", "scout")
            },
            // Unrecorded done, dirty lane, pane still working: running, no probe.
            LaneTask {
                agent: Some("w-work"),
                pane: Some("p:work"),
                status: Some("done"),
                lane: Some(("20261102-builder-work01", true)),
                ..lane_task("20261102-builder-work01", "builder")
            },
            // `--into` pair sharing one dirty lane, panes listed idle:
            // both need their Nexus, one probe between them.
            LaneTask {
                agent: Some("w-into1"),
                pane: Some("p:into1"),
                status: Some("done"),
                lane: Some(("20261102-builder-shared", true)),
                ..lane_task("20261102-builder-shared", "builder")
            },
            LaneTask {
                agent: Some("w-into2"),
                pane: Some("p:into2"),
                status: Some("done"),
                lane: Some(("20261102-builder-shared", true)),
                ..lane_task("20261103-builder-into02", "builder")
            },
        ];
        lane_fixture(root, &tasks);
        let agents = [
            live("p:run", "w-run", "working"),
            live("p:idle", "w-idle", "idle"),
            live("p:hblk", "w-hblk", "blocked"),
            live("p:recprm", "w-recprm", "blocked"),
            live("p:donprm", "w-donprm", "blocked"),
            live("p:legacy", "w-legacy", "working"),
            live("p:clean", "w-clean", "idle"),
            live("p:dirty", "w-dirty", "done"),
            live("p:work", "w-work", "working"),
            live("p:into1", "w-into1", "idle"),
            live("p:into2", "w-into2", "idle"),
        ];

        let (board, board_probes) = board_lane_counts(root, &agents);
        let (counts, probes) = counts_only(root, &agents);
        assert_eq!(counts, board);
        assert_eq!(
            counts,
            Lanes {
                running: Some(5),
                blocked: Some(3),
                awaiting: Some(1),
                needs_nexus: Some(7),
                acknowledged: Some(0),
            }
        );
        assert_eq!(board_probes, 4, "the board also probes the gone lane");
        assert_eq!(
            probes, 3,
            "one probe per irreducible lane, none for the gone one"
        );
    }

    /// Card `20261229-b-2849eb`: the JSON counts an acknowledged outcome as
    /// the board does, until its task is blocked again or while its own pane
    /// is live. Revert: ignore `acknowledged`, or `own`, in `task_lane`.
    #[test]
    fn counts_only_agrees_with_the_board_on_acknowledged_outcomes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        lane_fixture(
            root,
            &[LaneTask {
                agent: Some("w-seen"),
                pane: Some("p:seen"),
                result: Some("blocked"),
                ..lane_task("20261102-scout-seen01", "scout")
            }],
        );
        let log = root.join(".multiverse/routing.log");
        let first = std::fs::read_to_string(&log).unwrap();
        let outcome = first.lines().last().unwrap();
        let seen = format!(
            "{first}2026-11-02T00:06:00Z\tevent=acknowledged\ttask=20261102-scout-seen01\t\
             acknowledges=3\n"
        );
        let again = format!("{seen}{outcome}\n");
        let needs_nexus = Lanes {
            needs_nexus: Some(1),
            ..Lanes::zero()
        };
        let acknowledged = Lanes {
            acknowledged: Some(1),
            ..Lanes::zero()
        };
        let running = Lanes {
            running: Some(1),
            ..Lanes::zero()
        };
        let blocked = Lanes {
            blocked: Some(1),
            ..Lanes::zero()
        };
        for (text, status, expected) in [
            (&first, None, &needs_nexus),
            (&seen, None, &acknowledged),
            (&again, None, &needs_nexus),
            (&seen, Some("idle"), &running),
            (&seen, Some("blocked"), &blocked),
        ] {
            std::fs::write(&log, text).unwrap();
            let agents: Vec<LiveAgent> = status
                .map(|status| live("p:seen", "w-seen", status))
                .into_iter()
                .collect();
            assert_eq!(&counts_only(root, &agents).0, expected, "{text} {status:?}");
            assert_eq!(&board_lane_counts(root, &agents).0, expected, "{text}");
        }
    }

    /// Lanes whose count no `git` answer can change — recorded, confirmed
    /// gone, still working, non-writing — cost the counts-only path zero
    /// `git` spawns, even with real, dirty worktrees behind them.
    #[test]
    fn counts_only_lanes_probe_nothing_outside_the_irreducible_case() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let tasks = [
            LaneTask {
                result: Some("done"),
                lane: Some(("20261102-builder-recdon", true)),
                ..lane_task("20261102-builder-recdon", "builder")
            },
            LaneTask {
                result: Some("blocked"),
                lane: Some(("20261102-builder-recblk", true)),
                ..lane_task("20261102-builder-recblk", "builder")
            },
            LaneTask {
                pane: Some("p:gone"),
                status: Some("done"),
                lane: Some(("20261102-builder-gone01", true)),
                ..lane_task("20261102-builder-gone01", "builder")
            },
            LaneTask {
                agent: Some("w-work"),
                pane: Some("p:work"),
                status: Some("done"),
                lane: Some(("20261102-builder-work01", true)),
                ..lane_task("20261102-builder-work01", "builder")
            },
            LaneTask {
                agent: Some("w-scout"),
                pane: Some("p:scout"),
                status: Some("done"),
                lane: Some(("20261102-scout-done01", true)),
                ..lane_task("20261102-scout-done01", "scout")
            },
            LaneTask {
                agent: Some("w-fail"),
                pane: Some("p:fail"),
                status: Some("failed"),
                lane: Some(("20261102-builder-fail01", true)),
                ..lane_task("20261102-builder-fail01", "builder")
            },
        ];
        lane_fixture(root, &tasks);
        let agents = [
            live("p:work", "w-work", "working"),
            live("p:scout", "w-scout", "idle"),
            live("p:fail", "w-fail", "idle"),
        ];

        let (board, _) = board_lane_counts(root, &agents);
        let (counts, probes) = counts_only(root, &agents);
        assert_eq!(counts, board);
        assert_eq!(probes, 0);
    }

    /// Dirty worktrees cannot block non-writing roles. Falsifier: removing
    /// the role check from `dirty_lane_detail` must change both the counts
    /// and the probe count for each of these unrecorded-done, idle lanes.
    #[test]
    fn dirty_non_writing_lanes_are_running_in_status_json_and_board_without_git_probes() {
        for (id, role) in [
            ("20261102-critic-dirty1", "critic"),
            ("20261102-scout-dirty1", "scout"),
            ("20261102-seer-dirty01", "seer"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            lane_fixture(
                root,
                &[LaneTask {
                    agent: Some("w-idle"),
                    pane: Some("p:idle"),
                    status: Some("done"),
                    lane: Some((id, true)),
                    ..lane_task(id, role)
                }],
            );
            let lane_root = root.join(".multiverse/worktrees").join(id);
            let porcelain = mv_state::worktrees::test_support::git()
                .arg("--no-optional-locks")
                .arg("-C")
                .arg(&lane_root)
                .args(["status", "--porcelain"])
                .output()
                .unwrap();
            assert!(porcelain.status.success(), "role={role}");
            assert!(
                !porcelain.stdout.is_empty(),
                "fixture must be dirty: {role}"
            );
            let agents = [live("p:idle", "w-idle", "idle")];
            let expected = Lanes {
                running: Some(1),
                ..Lanes::zero()
            };

            let (counts, probes) = counts_only(root, &agents);
            assert_eq!(probes, 0, "status must not probe a {role} lane");
            assert_eq!(counts, expected, "role={role}");

            let config = crate::commands::load_config_str(
                &format!("max_concurrent = 4\n[projects.alpha]\npath = {root:?}\n"),
                &root.join("config.toml"),
            )
            .unwrap();
            super::super::board_data::reset_lane_git_probe_count();
            // The same builder and encoder used by `status --json`, with
            // the live listing injected so no real Herdr can be reached.
            let doc = build(
                &config,
                &root.join("runtime"),
                Some(&agents),
                time::macros::datetime!(2026-12-06 00:00:00 UTC),
                |_| panic!("an idle non-writing lane must not read a pane"),
            );
            let json: serde_json::Value = serde_json::from_str(&encode(&doc).unwrap()).unwrap();
            assert_eq!(
                super::super::board_data::lane_git_probe_count(),
                0,
                "role={role}"
            );
            assert_eq!(json["projects"].as_array().unwrap().len(), 1);
            assert_eq!(json["projects"][0]["name"], "alpha");
            assert_eq!(
                json["projects"][0]["lanes"],
                serde_json::json!({
                    "running": 1, "blocked": 0, "awaiting": 0,
                    "needs_nexus": 0, "acknowledged": 0,
                }),
                "role={role}"
            );

            let (board, board_probes) = board_lane_counts(root, &agents);
            assert_eq!(board_probes, 0, "board must not probe a {role} lane");
            assert_eq!(board, expected, "role={role}");
        }
    }

    #[test]
    fn window_names_come_from_minutes_not_labels() {
        assert_eq!(window_name(Some(300)).as_deref(), Some("5h"));
        assert_eq!(window_name(Some(10_080)).as_deref(), Some("weekly"));
        assert_eq!(window_name(Some(2_880)).as_deref(), Some("2d"));
        assert_eq!(window_name(Some(90)).as_deref(), Some("90m"));
        assert_eq!(window_name(Some(0)), None);
        assert_eq!(window_name(None), None);
    }

    #[test]
    fn percents_serialize_as_integers_when_whole() {
        let usage = SecondaryUsage {
            pct_left: Some(62.0),
            window: None,
            resets_at: None,
        };
        assert_eq!(
            serde_json::to_string(&usage).unwrap(),
            r#"{"pct_left":62,"window":null,"resets_at":null}"#
        );
        let usage = SecondaryUsage {
            pct_left: Some(62.5),
            window: None,
            resets_at: None,
        };
        assert!(serde_json::to_string(&usage)
            .unwrap()
            .contains(r#""pct_left":62.5"#));
    }

    #[test]
    fn halt_kinds_follow_the_reason_written_by_each_writer() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!halt(dir.path()).halted);
        for (reason, kind) in [
            ("fleet down: operator requested", "fleet_down"),
            ("fleet upgrade-prep: host upgrade", "fleet_down"),
            ("maintenance", "manual"),
        ] {
            mv_state::halt::write_halt_state(
                dir.path(),
                &mv_state::halt::HaltState {
                    halted: true,
                    reason: Some(reason.into()),
                    at: Some("2026-12-04T18:00:05+00:00".into()),
                },
            )
            .unwrap();
            let view = halt(dir.path());
            assert_eq!(view.kind, Some(kind), "{reason}");
            assert_eq!(view.since.as_deref(), Some("2026-12-04T18:00:05Z"));
        }
        std::fs::write(dir.path().join("halt"), "not json").unwrap();
        let view = halt(dir.path());
        assert!(view.halted);
        assert_eq!(view.kind, Some("unreadable"));
    }

    #[test]
    fn a_long_halt_reason_is_redacted_and_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let reason = format!(
            "maintenance token=sk-ant-api03-{} {}",
            "A".repeat(40),
            "x".repeat(300)
        );
        mv_state::halt::write_halt_state(
            dir.path(),
            &mv_state::halt::HaltState {
                halted: true,
                reason: Some(reason),
                at: None,
            },
        )
        .unwrap();
        let view = halt(dir.path());
        let text = view.reason.unwrap();
        assert!(text.chars().count() <= HALT_REASON_MAX_CHARS, "{text}");
        assert!(!text.contains("sk-ant-api03-AAAA"), "{text}");
    }

    #[test]
    fn passdown_state_maps_every_sidecar_value() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(passdown_state(dir.path()), "absent");
        std::fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        for value in PASSDOWN_VALUES {
            std::fs::write(
                dir.path().join(".multiverse/passdown.state"),
                format!("{value}\n"),
            )
            .unwrap();
            assert_eq!(passdown_state(dir.path()), *value);
        }
        std::fs::write(dir.path().join(".multiverse/passdown.state"), "upp\n").unwrap();
        assert_eq!(passdown_state(dir.path()), "unreadable");
    }

    #[cfg(unix)]
    #[test]
    fn passdown_state_refuses_a_symlink_to_a_known_value() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let sidecar = root.join(mv_engine::nexus_seed::PASSDOWN_STATE_FILE);
        let target = root.join("passdown-target");
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&target, "up\n").unwrap();
        std::os::unix::fs::symlink(&target, &sidecar).unwrap();
        assert_eq!(passdown_state(&root), "unreadable");
        assert_eq!(std::fs::read_link(&sidecar).unwrap(), target);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "up\n");
    }

    const FIXTURE_CODEX_SANDBOX: &str = include_str!(
        "../../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
    );
    const FIXTURE_GROK_SANDBOX: &str =
        include_str!("../../../../tests/fixtures/sandbox-dialog/grok-reviewer-tool-approval.txt");
    const FIXTURE_CODEX_TRUST: &str =
        include_str!("../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt");
    const FIXTURE_GROK_TRUST: &str =
        include_str!("../../../../tests/fixtures/sandbox-dialog/grok-trust-directory.txt");
    const FIXTURE_CLAUDE_IDLE_SCROLLBACK: &str = include_str!(
        "../../../../tests/fixtures/sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt"
    );
    const FIXTURE_CODEX_UPDATE: &str =
        include_str!("../../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt");
    const FIXTURE_AGY_BG_RUNNING: &str =
        include_str!("../../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
    const FIXTURE_AGY_IDLE_NO_TASK: &str =
        include_str!("../../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");
    const FIXTURE_CLAUDE_BG_DONE: &str = include_str!(
        "../../../../tests/fixtures/stall-cause/claude-background-command-completed-idle.txt"
    );
    const FIXTURE_CLAUDE_SHELL_RUNNING: &str =
        include_str!("../../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
    const FIXTURE_CLAUDE_API_RETRY: &str = include_str!(
        "../../../../tests/fixtures/stall-cause/claude-waiting-for-api-response-retry.txt"
    );
    const FIXTURE_CODEX_OUT_OF_CREDITS: &str =
        include_str!("../../../../tests/fixtures/rate-limit/codex-out-of-credits.txt");
    const FIXTURE_GROK_WEEKLY_LIMIT: &str =
        include_str!("../../../../tests/fixtures/rate-limit/grok-weekly-limit-reached.txt");
    const FIXTURE_CODEX_MODEL_SWITCH: &str =
        include_str!("../../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt");

    #[test]
    fn rule_to_dialog_kind_table_matches_proposal_schema() {
        for (rule, expected) in [
            ("codex_usage_limit_reached", "money"),
            ("claude_usage_limit_reached", "money"),
            ("grok_weekly_limit_reached", "money"),
            ("codex_model_switch_offer", "money"),
            ("codex_sandbox_permission_request", "permission"),
            ("grok_sandbox_permission_request", "permission"),
            ("codex_cli_update_prompt", "update"),
            (TRUST_DIALOG_RULE, "trust"),
            ("unrecognized_future_rule", "other"),
        ] {
            assert_eq!(dialog_kind_for_rule(rule), expected, "rule={rule}");
        }
    }

    /// Falsifier: no checked-in fixture dialog with an existing rule may map
    /// to `other`, and non-dialog/scrollback captures must stay `other`.
    #[test]
    fn dialog_fixtures_classify_to_their_expected_dialog_kind() {
        let dialog_cases = [
            (
                "sandbox-dialog/codex-reviewer-loopback-approval.txt",
                FIXTURE_CODEX_SANDBOX,
                "codex",
                "permission",
                Some("codex_sandbox_permission_request"),
            ),
            (
                "sandbox-dialog/grok-reviewer-tool-approval.txt",
                FIXTURE_GROK_SANDBOX,
                "grok",
                "permission",
                Some("grok_sandbox_permission_request"),
            ),
            (
                "sandbox-dialog/codex-directory-trust-prompt.txt",
                FIXTURE_CODEX_TRUST,
                "codex",
                "trust",
                Some(TRUST_DIALOG_RULE),
            ),
            (
                "sandbox-dialog/grok-trust-directory.txt",
                FIXTURE_GROK_TRUST,
                "grok",
                "trust",
                Some(TRUST_DIALOG_RULE),
            ),
            (
                "stall-cause/codex-cli-update-prompt.txt",
                FIXTURE_CODEX_UPDATE,
                "codex",
                "update",
                Some("codex_cli_update_prompt"),
            ),
            (
                "rate-limit/codex-out-of-credits.txt",
                FIXTURE_CODEX_OUT_OF_CREDITS,
                "codex",
                "money",
                Some("codex_usage_limit_reached"),
            ),
            (
                "rate-limit/grok-weekly-limit-reached.txt",
                FIXTURE_GROK_WEEKLY_LIMIT,
                "grok",
                "money",
                Some("grok_weekly_limit_reached"),
            ),
            (
                "rate-limit/codex-model-switch-offer.txt",
                FIXTURE_CODEX_MODEL_SWITCH,
                "codex",
                "money",
                Some("codex_model_switch_offer"),
            ),
        ];
        for (label, text, vendor_kind, want_kind, want_rule) in dialog_cases {
            let (got_kind, got_rule) = classify_blocked_pane(Some(text), vendor_kind);
            assert_eq!(got_kind, want_kind, "{label}");
            assert_eq!(got_rule.as_deref(), want_rule, "{label}");
        }

        // Scrollback prose and non-dialog stall captures must not misfire.
        let non_dialog_cases = [
            (
                "sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt (claude)",
                FIXTURE_CLAUDE_IDLE_SCROLLBACK,
                "claude",
            ),
            (
                "sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt (codex)",
                FIXTURE_CLAUDE_IDLE_SCROLLBACK,
                "codex",
            ),
            (
                "stall-cause/agy-background-task-running.txt",
                FIXTURE_AGY_BG_RUNNING,
                "antigravity",
            ),
            (
                "stall-cause/agy-idle-done-no-task.txt",
                FIXTURE_AGY_IDLE_NO_TASK,
                "antigravity",
            ),
            (
                "stall-cause/claude-background-command-completed-idle.txt",
                FIXTURE_CLAUDE_BG_DONE,
                "claude",
            ),
            (
                "stall-cause/claude-shell-still-running-idle.txt",
                FIXTURE_CLAUDE_SHELL_RUNNING,
                "claude",
            ),
            (
                "stall-cause/claude-waiting-for-api-response-retry.txt",
                FIXTURE_CLAUDE_API_RETRY,
                "claude",
            ),
        ];
        for (label, text, vendor_kind) in non_dialog_cases {
            assert_eq!(
                classify_blocked_pane(Some(text), vendor_kind),
                ("other", None),
                "{label}"
            );
        }

        // Unreadable pane fails open to `other` with no rule.
        assert_eq!(classify_blocked_pane(None, "codex"), ("other", None));

        // Vendor-awareness: vendor-specific rules never fire on the wrong
        // vendor, and Antigravity's trust dialog matches while its generating
        // footer does not.
        assert_eq!(
            classify_blocked_pane(Some(FIXTURE_CODEX_SANDBOX), "grok"),
            ("other", None)
        );
        assert_eq!(
            classify_blocked_pane(Some(FIXTURE_GROK_SANDBOX), "codex"),
            ("other", None)
        );
        let agy_generating =
            "⣾  Running checks ... 4s\nesc to cancel                                  auto · AI Credits: 2000\n";
        assert_eq!(
            classify_blocked_pane(Some(agy_generating), "antigravity"),
            ("other", None)
        );
        let agy_trust = "Do you trust the contents of this workspace?\n1. Yes\n2. No\n";
        assert_eq!(
            classify_blocked_pane(Some(agy_trust), "antigravity"),
            ("trust", Some(TRUST_DIALOG_RULE.to_owned()))
        );
    }

    #[test]
    fn blocked_since_uses_pane_watch_when_newer_and_falls_back_to_task_time() {
        let earlier = breaker::parse_stored_timestamp("2026-12-04T17:40:00Z").unwrap();
        let started = breaker::parse_stored_timestamp("2026-12-04T17:50:00Z").unwrap();
        let watched = breaker::parse_stored_timestamp("2026-12-04T17:54:25Z").unwrap();

        let mut map = PaneMap::new();
        map.insert(
            "w1:p2".into(),
            mv_state::pane_watch_store::PaneObservation {
                content_hash: Some("abc".into()),
                last_changed_at: "2026-12-04T17:54:25+00:00".into(),
            },
        );
        assert_eq!(blocked_since("w1:p2", &map, Some(started)), Some(watched));
        assert_eq!(blocked_since("w1:p2", &map, None), Some(watched));

        // A stale pane-watch entry predating the current task is ignored in
        // favor of the newer task start.
        map.insert(
            "w1:p2".into(),
            mv_state::pane_watch_store::PaneObservation {
                content_hash: Some("old".into()),
                last_changed_at: "2026-12-04T17:40:00+00:00".into(),
            },
        );
        assert_eq!(blocked_since("w1:p2", &map, Some(started)), Some(started));
        assert_eq!(blocked_since("w1:p2", &map, None), Some(earlier));

        // No pane-watch entry: falls back to task start, or None for Nexus.
        assert_eq!(blocked_since("w1:p9", &map, Some(started)), Some(started));
        assert_eq!(blocked_since("w1:p9", &map, None), None);
    }

    // --- fleet.grants (§4a) ----------------------------------------------

    fn at(unix: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(unix).unwrap()
    }

    /// Seeds through the store's own API at Unix 500: `grant-a` (3 lanes,
    /// 1 used, expires 2_000), `grant-b` (2 lanes, expires 1_000),
    /// `grant-c` (seat- and role-targeted, expires 3_000), and `grant-d`,
    /// revoked into history.
    fn seed_grants(state_dir: &Path) {
        use mv_state::grant_store::{with_locked, NewGrant};
        let request =
            |id: &str, lanes, expires_at, seat: Option<&str>, role: Option<&str>| NewGrant {
                id: id.into(),
                project: "alpha".into(),
                lanes,
                expires_at,
                seat: seat.map(Into::into),
                role: role.map(Into::into),
                operator: "operator-identity".into(),
                reason: "free-text reason".into(),
                card: None,
                brief: None,
            };
        with_locked(state_dir, |store| {
            store.create(request("grant-a", 3, 2_000, None, None), 500)?;
            store.create(request("grant-b", 2, 1_000, None, None), 500)?;
            store.create(
                request("grant-c", 1, 3_000, Some("seat-b"), Some("builder")),
                500,
            )?;
            store.create(request("grant-d", 1, 3_000, None, None), 500)?;
            assert!(store.consume("grant-a", "alpha", None, None, 600).is_some());
            assert!(store.revoke("grant-d", 600).is_some());
            Ok(())
        })
        .unwrap();
    }

    /// Falsifier: at exactly `grant-b`'s `expires_at`, it is still listed
    /// (awaiting sweep) but `expired` and outside `reserved`; terminal
    /// history is omitted; no reason/operator/notice field appears; the
    /// read rewrites nothing.
    #[test]
    fn fleet_grants_judge_every_active_map_entry_at_generated_at() {
        let dir = tempfile::tempdir().unwrap();
        seed_grants(dir.path());
        let path = grant_store::store_path(dir.path());
        let before = std::fs::read(&path).unwrap();

        let grants = grants(dir.path(), at(1_000)).expect("readable store");
        assert_eq!(grants.reserved, 3, "grant-a's 2 + grant-c's 1");
        let entry = |id: &str, lanes, used, remaining, expires_at: &str, state| GrantEntry {
            id: id.into(),
            project: "alpha".into(),
            seat: None,
            role: None,
            lanes,
            used,
            remaining,
            created_at: Some("1970-01-01T00:08:20Z".into()),
            expires_at: Some(expires_at.into()),
            state,
        };
        let mut targeted = entry("grant-c", 1, 0, 1, "1970-01-01T00:50:00Z", "active");
        targeted.seat = Some("seat-b".into());
        targeted.role = Some("builder".into());
        assert_eq!(
            grants.entries,
            [
                entry("grant-a", 3, 1, 2, "1970-01-01T00:33:20Z", "active"),
                entry("grant-b", 2, 0, 2, "1970-01-01T00:16:40Z", "expired"),
                targeted,
            ]
        );
        let json = serde_json::to_string(&grants).unwrap();
        for leaked in ["reason", "operator", "notice", "free-text", "identity"] {
            assert!(!json.contains(leaked), "{leaked} in {json}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // One second earlier `grant-b` still reserves its lanes.
        assert_eq!(grants_reserved(dir.path(), 999), 5);
    }

    fn grants_reserved(state_dir: &Path, now: i64) -> u64 {
        grants(state_dir, at(now)).unwrap().reserved
    }

    #[test]
    fn fleet_grants_missing_store_is_empty_and_creates_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            grants(dir.path(), at(1_000)),
            Some(Grants {
                reserved: 0,
                entries: Vec::new()
            })
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn fleet_grants_existing_store_creates_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        seed_grants(dir.path());
        std::fs::remove_file(grant_store::lock_path(dir.path())).unwrap();
        let path = grant_store::store_path(dir.path());
        let before = std::fs::read(&path).unwrap();

        assert_eq!(grants(dir.path(), at(1_000)).unwrap().reserved, 3);
        assert!(!grant_store::lock_path(dir.path()).exists());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn fleet_grants_unreadable_store_is_null_never_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = grant_store::store_path(dir.path());
        for body in [
            "{not json",
            r#"{"schema_version": 99, "active": {}, "history": []}"#,
        ] {
            std::fs::write(&path, body).unwrap();
            assert_eq!(grants(dir.path(), at(1_000)), None, "{body}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
        // An I/O error reading the store is unknown too.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(grants(dir.path(), at(1_000)), None);
    }

    /// A dispatch holding the fleet lock must not hide committed grants
    /// or stall either the JSON feed or its written snapshot.
    ///
    /// Revert: switch [`grants`] from [`grant_store::load_snapshot`] to
    /// [`grant_store::load`] (takes `dispatch.lock`) and this test fails.
    #[test]
    fn fleet_grants_busy_fleet_lock_stays_readable_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        seed_grants(dir.path());
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "max_concurrent = 4\n").unwrap();
        let config = mv_config::load::load_config(&config_path).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let lock_path = grant_store::lock_path(dir.path());
        let holder = std::thread::spawn(move || {
            let _guard = mv_core::lock::acquire_default(&lock_path, "fleet").unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let state_dir = dir.path().to_path_buf();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let (generation, _) = next_generation(&state_dir).unwrap();
            let snapshot = build(&config, &state_dir, None, at(1_000), |_| {
                panic!("Herdr is down")
            });
            let line = encode(&snapshot).unwrap();
            write_snapshot(&state_dir, generation, &line).unwrap();
            done_tx.send((snapshot, line)).unwrap();
        });
        // T is half of acquire_default's wait (`LOCK_ACQUIRE_TIMEOUT` = 30s).
        // A read that took the held fleet lock would poll until that deadline,
        // so 15s fails the wait clearly. A slow but lock-free snapshot (707ms
        // under load vs the old 500ms wall-clock bound) still finishes in time.
        let (snapshot, line) = done_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 2)
            .expect("status snapshot waited on the held fleet lock");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        reader.join().unwrap();
        assert_eq!(snapshot.fleet.grants.unwrap().reserved, 3);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap()["fleet"]["grants"]["entries"]
                .as_array()
                .unwrap()
                .len(),
            3,
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("status/status.json")).unwrap(),
            line,
        );
    }

    #[test]
    fn write_snapshot_skips_older_generation_and_accepts_newer_generation() {
        let dir = tempfile::tempdir().unwrap();
        let (gen_a, _) = next_generation(dir.path()).unwrap();
        let (gen_b, _) = next_generation(dir.path()).unwrap();
        assert!(gen_a < gen_b);

        let line_a = "{\"writer\":\"a\"}\n";
        let line_b = "{\"writer\":\"b\"}\n";
        let line_c = "{\"writer\":\"c\"}\n";

        write_snapshot(dir.path(), gen_b, line_b).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("status/status.json")).unwrap(),
            line_b,
        );

        // Older writer A finishes later and skips without error.
        write_snapshot(dir.path(), gen_a, line_a).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("status/status.json")).unwrap(),
            line_b,
        );
        assert_eq!(
            read_generation_sidecar(&dir.path().join("status/status.generation")).unwrap(),
            GenerationSidecar {
                allocated: gen_b,
                published: gen_b,
            }
        );

        // A newer writer C still replaces B's snapshot.
        let (gen_c, _) = next_generation(dir.path()).unwrap();
        assert!(gen_b < gen_c);
        write_snapshot(dir.path(), gen_c, line_c).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("status/status.json")).unwrap(),
            line_c,
        );
        assert_eq!(
            read_generation_sidecar(&dir.path().join("status/status.generation")).unwrap(),
            GenerationSidecar {
                allocated: gen_c,
                published: gen_c,
            }
        );
    }

    #[test]
    fn write_snapshot_sidecar_ahead_of_snapshot_blocks_older_generation() {
        let dir = tempfile::tempdir().unwrap();
        let status_dir = dir.path().join("status");
        std::fs::create_dir(&status_dir).unwrap();
        let snapshot_path = status_dir.join("status.json");
        let sidecar_path = status_dir.join("status.generation");

        // Force replacement to fail, exposing the state between the two
        // writes. Reversing their order leaves published at 0 and fails here.
        std::fs::write(&sidecar_path, r#"{"allocated":7,"published":0}"#).unwrap();
        std::fs::create_dir(&snapshot_path).unwrap();
        assert!(write_snapshot(dir.path(), 5, "{\"writer\":\"newer\"}\n").is_err());
        assert_eq!(
            read_generation_sidecar(&sidecar_path).unwrap(),
            GenerationSidecar {
                allocated: 7,
                published: 5,
            }
        );
        std::fs::remove_dir(&snapshot_path).unwrap();

        // Seed the crash window by hand, with the snapshot either absent
        // or still containing an older document. Generation 4 must skip both.
        for original in [None, Some("{\"writer\":\"previous\"}\n")] {
            std::fs::write(&sidecar_path, r#"{"allocated":5,"published":5}"#).unwrap();
            if let Some(line) = original {
                std::fs::write(&snapshot_path, line).unwrap();
            }
            write_snapshot(dir.path(), 4, "{\"writer\":\"older\"}\n").unwrap();
            match original {
                Some(line) => assert_eq!(std::fs::read_to_string(&snapshot_path).unwrap(), line),
                None => assert!(!snapshot_path.exists()),
            }
            assert_eq!(
                read_generation_sidecar(&sidecar_path).unwrap(),
                GenerationSidecar {
                    allocated: 5,
                    published: 5,
                }
            );
        }
    }

    #[test]
    fn write_snapshot_recovers_from_corrupt_generation_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let status_dir = dir.path().join("status");
        std::fs::create_dir(&status_dir).unwrap();
        std::fs::write(status_dir.join("status.generation"), "{corrupt").unwrap();

        let (generation, _) = next_generation(dir.path()).unwrap();
        assert_eq!(generation, 1);
        write_snapshot(dir.path(), generation, "{\"ok\":true}\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(status_dir.join("status.json")).unwrap(),
            "{\"ok\":true}\n",
        );
        assert_eq!(
            read_generation_sidecar(&status_dir.join("status.generation")).unwrap(),
            GenerationSidecar {
                allocated: 1,
                published: 1,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn next_generation_refuses_symlinked_generation_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let status_dir = dir.path().join("status");
        std::fs::create_dir(&status_dir).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "keep me\n").unwrap();
        std::os::unix::fs::symlink(&outside, status_dir.join("status.generation")).unwrap();

        assert!(next_generation(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me\n");
    }

    fn queue_ticket(task_id: &str, project: &str) -> queue_store::Ticket {
        queue_store::Ticket {
            schema_version: queue_store::SCHEMA_VERSION,
            task_id: task_id.to_string(),
            project: project.to_string(),
            card: String::new(),
            role: "builder".to_string(),
            priority: 0,
            enqueued_at: "2026-12-08T00:00:00Z".to_string(),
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

    fn enqueue_status_ticket(state_dir: &Path, task_id: &str, project: &str) {
        queue_store::QueueStore::new(state_dir)
            .enqueue(
                &queue_ticket(task_id, project),
                &format!("# Task {task_id}\n"),
                &serde_json::json!({ "task": task_id }),
            )
            .unwrap();
    }

    fn empty_config(dir: &Path) -> Config {
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "max_concurrent = 4\n").unwrap();
        mv_config::load::load_config(&config_path).unwrap()
    }

    /// Slice 5: empty queue is waiting 0 and []; tickets reuse slice 4
    /// p50/max; an unreadable store is null; schema_version stays 1.
    #[test]
    fn fleet_dispatch_queue_empty_tickets_and_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let config = empty_config(dir.path());
        let now = time::macros::datetime!(2026-12-08 00:02:00 UTC);

        let empty = build(&config, dir.path(), None, now, |_| panic!("Herdr is down"));
        assert_eq!(empty.schema_version, 1);
        let empty_queue = empty.fleet.dispatch_queue.as_ref().expect("readable");
        assert_eq!(empty_queue.waiting, 0);
        assert!(empty_queue.by_project.is_empty());
        let empty_json = encode(&empty).unwrap();
        assert!(empty_json.contains("\"schema_version\":1"), "{empty_json}");
        let own = empty_json.find("\"own_queues\"").expect("own_queues");
        let dispatch = empty_json
            .find("\"dispatch_queue\"")
            .expect("dispatch_queue");
        assert!(own < dispatch, "{empty_json}");
        let parsed: serde_json::Value = serde_json::from_str(&empty_json).unwrap();
        assert_eq!(parsed["fleet"]["dispatch_queue"]["waiting"], 0);
        assert_eq!(
            parsed["fleet"]["dispatch_queue"]["by_project"],
            serde_json::json!([])
        );

        enqueue_status_ticket(dir.path(), "20261209-builder-aaaaaa", "local");
        enqueue_status_ticket(dir.path(), "20261209-scout-bbbbbb", "shared");
        queue_store::QueueStore::new(dir.path())
            .append_telemetry(&queue_store::TelemetryEvent {
                at: "2026-12-08T00:01:00Z".into(),
                task_id: "20261209-builder-zzzzzz".into(),
                project: "local".into(),
                event: queue_store::TelemetryKind::Start,
                wait_seconds: 10,
                reason: None,
            })
            .unwrap();
        queue_store::QueueStore::new(dir.path())
            .append_telemetry(&queue_store::TelemetryEvent {
                at: "2026-12-08T00:01:00Z".into(),
                task_id: "20261209-builder-yyyyyy".into(),
                project: "local".into(),
                event: queue_store::TelemetryKind::Start,
                wait_seconds: 50,
                reason: None,
            })
            .unwrap();
        queue_store::QueueStore::new(dir.path())
            .append_telemetry(&queue_store::TelemetryEvent {
                at: "2026-12-08T00:01:00Z".into(),
                task_id: "20261209-builder-xxxxxx".into(),
                project: "local".into(),
                event: queue_store::TelemetryKind::Start,
                wait_seconds: 30,
                reason: None,
            })
            .unwrap();
        let with_tickets = build(&config, dir.path(), None, now, |_| panic!("Herdr is down"));
        assert_eq!(with_tickets.schema_version, 1);
        let queue = with_tickets.fleet.dispatch_queue.as_ref().unwrap();
        assert_eq!(queue.waiting, 2);
        assert_eq!(queue.by_project.len(), 2);
        assert_eq!(queue.by_project[0].project, "local");
        assert_eq!(queue.by_project[0].waiting, 1);
        assert_eq!(queue.by_project[0].wait_seconds_p50, 30);
        assert_eq!(queue.by_project[0].wait_seconds_max, 120);
        assert_eq!(queue.by_project[1].project, "shared");
        assert_eq!(queue.by_project[1].waiting, 1);
        assert_eq!(queue.by_project[1].wait_seconds_p50, 120);
        assert_eq!(queue.by_project[1].wait_seconds_max, 120);

        let unreadable = tempfile::tempdir().unwrap();
        let tickets = queue_store::tickets_dir(unreadable.path());
        std::fs::create_dir_all(&tickets).unwrap();
        std::fs::write(
            tickets.join("000000000001-20261209-builder-aaaaaa.json"),
            "not-json\n",
        )
        .unwrap();
        let config = empty_config(unreadable.path());
        let broken = build(&config, unreadable.path(), None, now, |_| {
            panic!("Herdr is down")
        });
        assert_eq!(broken.schema_version, 1);
        assert!(broken.fleet.dispatch_queue.is_none());
        let broken_json = encode(&broken).unwrap();
        assert!(
            broken_json.contains("\"dispatch_queue\":null"),
            "{broken_json}"
        );
        assert!(
            !broken_json.contains("dispatch_queue_error"),
            "readable-case JSON shape is unchanged; unreadable stays null: {broken_json}"
        );
        let line = queue_text_line(unreadable.path(), now);
        assert_eq!(
            line.as_deref(),
            Some(
                "queue: unreadable (corrupt ticket 000000000001-20261209-builder-aaaaaa.json); \
                 multiverse queue cancel 20261209-builder-aaaaaa"
            )
        );
    }

    #[test]
    fn plain_status_queue_line_only_when_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let config = empty_config(dir.path());
        let now = time::macros::datetime!(2026-12-08 00:12:00 UTC);
        let projects = projects(&config, None);
        let without = render_text(&projects, queue_text_line(dir.path(), now).as_deref(), now);
        assert_eq!(without, "projects: (none)\n");
        assert!(!without.contains("queue:"), "{without}");

        enqueue_status_ticket(dir.path(), "20261209-builder-aaaaaa", "local");
        enqueue_status_ticket(dir.path(), "20261209-scout-bbbbbb", "shared");
        let line = queue_text_line(dir.path(), now);
        assert_eq!(line.as_deref(), Some("queue: 2 waiting (oldest 12m)"));
        let with = render_text(&projects, line.as_deref(), now);
        assert!(with.ends_with("queue: 2 waiting (oldest 12m)\n"), "{with}");
        assert!(with.starts_with("projects: (none)\n"), "{with}");
    }

    #[test]
    fn plain_status_unreadable_queue_is_not_an_empty_queue() {
        let dir = tempfile::tempdir().unwrap();
        let config = empty_config(dir.path());
        let now = time::macros::datetime!(2026-12-08 00:12:00 UTC);
        let projects = projects(&config, None);
        let tickets = queue_store::tickets_dir(dir.path());
        std::fs::create_dir_all(&tickets).unwrap();
        std::fs::write(
            tickets.join("000000000003-20261209-builder-aaaaaa.json"),
            "{",
        )
        .unwrap();
        let line = queue_text_line(dir.path(), now);
        assert_eq!(
            line.as_deref(),
            Some(
                "queue: unreadable (corrupt ticket 000000000003-20261209-builder-aaaaaa.json); \
                 multiverse queue cancel 20261209-builder-aaaaaa"
            )
        );
        let text = render_text(&projects, line.as_deref(), now);
        assert!(
            text.ends_with(
                "queue: unreadable (corrupt ticket 000000000003-20261209-builder-aaaaaa.json); \
                 multiverse queue cancel 20261209-builder-aaaaaa\n"
            ),
            "{text}"
        );
        assert!(!text.contains("waiting"), "{text}");
    }

    fn github_entry(
        kind: github_freshness::GithubKind,
        target: &str,
        behind: Option<u64>,
        error: Option<&str>,
    ) -> GithubFreshness {
        GithubFreshness {
            kind,
            target: target.into(),
            local_sha: None,
            remote_sha: None,
            behind,
            ahead: None,
            last_push_at: Some("2026-01-01T00:00:00+00:00".into()),
            last_export_at: Some("2026-01-01T00:00:00+00:00".into()),
            checked_at: "2026-01-01T00:00:00+00:00".into(),
            error: error.map(str::to_string),
        }
    }

    fn one_project_config(dir: &Path) -> Config {
        let project = dir.join("project-a");
        std::fs::create_dir_all(&project).unwrap();
        let toml = format!(
            r#"
[accounts.seat-one]
kind = "codex"
short = "s1"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[projects.alpha]
path = {project:?}
"#,
            project = project.display(),
        );
        crate::commands::load_config_str(&toml, &dir.join("config.toml")).unwrap()
    }

    #[test]
    fn plain_status_renders_each_github_kind_from_cache() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_project_config(dir.path());
        let now = time::macros::datetime!(2026-01-02 00:00:00 UTC);
        let mut projects = projects(&config, None);
        let cases = [
            (
                github_entry(
                    github_freshness::GithubKind::Mirror,
                    "origin/main",
                    Some(3),
                    None,
                ),
                "    github: GitHub 3 commits behind local (unpushed; origin/main, pushed 1d ago)\n",
            ),
            (
                github_entry(
                    github_freshness::GithubKind::Export,
                    "origin/main",
                    Some(5),
                    None,
                ),
                "    github: GitHub export 5 source commits behind local (exported 1d ago)\n",
            ),
            (
                github_entry(
                    github_freshness::GithubKind::Mirror,
                    "origin/main",
                    Some(0),
                    None,
                ),
                "    github: up to date\n",
            ),
            (
                github_entry(github_freshness::GithubKind::None, "", None, None),
                "    github: no GitHub target\n",
            ),
            (
                github_entry(
                    github_freshness::GithubKind::Mirror,
                    "origin/main",
                    Some(3),
                    Some("timed out"),
                ),
                "    github: unknown (timed out)\n",
            ),
        ];
        for (entry, want) in cases {
            projects[0].github = Some(entry);
            let text = render_text(&projects, None, now);
            assert!(text.contains(want), "missing {want:?} in {text}");
        }
        projects[0].github = None;
        let text = render_text(&projects, None, now);
        assert!(!text.contains("github:"), "{text}");
    }

    #[test]
    fn status_json_github_is_object_or_null_and_does_not_probe() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_project_config(dir.path());
        let now = time::macros::datetime!(2026-01-02 00:00:00 UTC);
        github_freshness::reset_probe_count();
        let empty = build(&config, dir.path(), None, now, |_| panic!("Herdr is down"));
        assert_eq!(github_freshness::probe_count(), 0);
        assert!(empty.projects[0].github.is_none());
        let encoded = encode(&empty).unwrap();
        assert!(encoded.contains("\"github\":null"), "{encoded}");

        let entry = github_entry(
            github_freshness::GithubKind::Mirror,
            "origin/main",
            Some(3),
            None,
        );
        github_freshness::write_cache_for_test(dir.path(), "alpha", &entry).unwrap();
        github_freshness::reset_probe_count();
        let filled = build(&config, dir.path(), None, now, |_| panic!("Herdr is down"));
        assert_eq!(github_freshness::probe_count(), 0);
        let github = filled.projects[0].github.as_ref().expect("cache");
        assert_eq!(github.kind, github_freshness::GithubKind::Mirror);
        assert_eq!(github.behind, Some(3));
    }

    // Unix only: it runs a Unix command.
    #[cfg(unix)]
    #[test]
    fn status_uses_one_checked_snapshot_after_a_routing_log_swap() {
        for replacement in ["symlink", "fifo"] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = one_project_config(dir.path());
            let project = &config.projects["alpha"];
            let root = PathBuf::from(project.path.value().unwrap());
            config.placements.insert(
                "alpha".into(),
                mv_config::load::ProjectPlacement {
                    queue: mv_config::load::ProjectQueue::Own,
                    max_lanes: Some(2),
                    ..Default::default()
                },
            );
            let log = root.join(".multiverse/routing.log");
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            let task = "20261221-scout-aaaaaa";
            std::fs::write(&log, format!(
                "2026-12-21T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\taccount=seat-one\tagent=alpha-scou-s1\tborrowed_critic=true\n\
                 2026-12-21T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n"
            )).unwrap();
            let activity = mv_state::activity::ProjectLog::open("alpha", &root);
            mv_state::activity::send_message(
                &activity,
                "ask",
                "peer",
                "alpha",
                "question",
                true,
                None,
                true,
                &str::to_string,
            )
            .unwrap();
            let mut reads = 0;
            let histories = load_histories_with(&config, |root| {
                reads += 1;
                let (_, snapshot) = mv_state::log::read_history_for_root(root)?;
                std::fs::remove_file(&log).unwrap();
                if replacement == "symlink" {
                    let other = root.join("other.log");
                    std::fs::write(&other, "").unwrap();
                    std::os::unix::fs::symlink(other, &log).unwrap();
                } else {
                    assert!(std::process::Command::new("mkfifo")
                        .arg(&log)
                        .status()
                        .unwrap()
                        .success());
                }
                Ok(snapshot)
            });
            let agents = [live("w1:p1", "alpha-scou-s1", "blocked")];
            let doc = build_from_histories(
                &config,
                dir.path(),
                Some(&agents),
                time::macros::datetime!(2026-12-21 00:05:00 UTC),
                |_| None,
                &histories,
            );
            let json = serde_json::to_value(doc).unwrap();
            let project = &json["projects"][0];
            assert_eq!(reads, 1);
            assert!(project.get("error").is_none(), "{replacement}: {json}");
            assert_eq!(project["owed_replies"], 1, "{replacement}: {json}");
            assert_eq!(project["unread_mail"], 1, "{replacement}: {json}");
            assert_eq!(project["lanes"]["blocked"], 1, "{replacement}: {json}");
            assert_eq!(
                project["borrowed_critics"][0]["task"], task,
                "{replacement}: {json}"
            );
            assert_eq!(
                json["fleet"]["own_queues"][0]["used"], 1,
                "{replacement}: {json}"
            );
            assert_eq!(json["blocked"][0]["task"], task, "{replacement}: {json}");
            assert!(project.get("degraded").is_none(), "{replacement}: {json}");
        }
    }

    /// Card `20261221-b-1996b4`: a routing log that exists but cannot be
    /// read nulls every history-derived field of that project and names
    /// the file in `error`, while a healthy sibling keeps its counts and
    /// gets no `error` key. Revert check: drop the `history_error` early
    /// return in `project_status` (or the gates in `fill_placement` and
    /// `own_queues`) and the unreadable project reads `0`/`[]` again.
    #[test]
    fn unreadable_routing_history_is_null_with_an_error_never_zero() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mv-cli-status-tests");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(&base).unwrap();
        let broken = dir.path().join("broken");
        let healthy = dir.path().join("healthy");
        for root in [&broken, &healthy] {
            std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        }
        // A directory where the log should be: exists, cannot be read.
        std::fs::create_dir(broken.join(".multiverse/routing.log")).unwrap();
        std::fs::write(healthy.join(".multiverse/routing.log"), "").unwrap();
        let toml = format!(
            r#"
[accounts.seat-one]
kind = "codex"
short = "s1"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[projects.broken]
path = {broken:?}
seat = "seat-one"
queue = "own"
max_lanes = 2

[projects.healthy]
path = {healthy:?}
seat = "seat-one"
queue = "own"
max_lanes = 2
"#,
            broken = broken.display(),
            healthy = healthy.display(),
        );
        let config = crate::commands::load_config_str(&toml, &dir.path().join("config.toml"))
            .expect("fixture config");
        let state = dir.path().join("state");
        let now = time::macros::datetime!(2026-12-21 00:00:00 UTC);
        let doc = build(&config, &state, Some(&[][..]), now, |_| None);
        let json: serde_json::Value = serde_json::from_str(&encode(&doc).unwrap()).unwrap();
        let project = |name: &str| {
            json["projects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|project| project["name"] == name)
                .unwrap()
                .clone()
        };
        let broken_json = project("broken");
        assert_eq!(
            broken_json["error"],
            format!(
                "routing history unreadable: {}: is a directory",
                Path::new(".multiverse").join("routing.log").display()
            ),
            "{json}"
        );
        for field in [
            "owed_replies",
            "unread_mail",
            "p1_open",
            "seat_lanes",
            "borrowed_critics",
        ] {
            assert!(broken_json[field].is_null(), "{field}: {broken_json}");
        }
        for lane in [
            "running",
            "blocked",
            "awaiting",
            "needs_nexus",
            "acknowledged",
        ] {
            assert!(
                broken_json["lanes"][lane].is_null(),
                "{lane}: {broken_json}"
            );
        }
        assert!(
            !encode(&doc)
                .unwrap()
                .contains(&broken.display().to_string()),
            "no absolute path in the feed: {json}"
        );
        assert!(broken_json["degraded"].is_object(), "{json}");
        assert!(
            broken_json["degraded"]["damaged_routing_lines"].is_null(),
            "{json}"
        );
        let healthy_json = project("healthy");
        assert!(healthy_json.get("error").is_none(), "{healthy_json}");
        assert_eq!(healthy_json["lanes"]["running"], 0, "{healthy_json}");
        assert_eq!(healthy_json["p1_open"], 0, "{healthy_json}");
        assert_eq!(healthy_json["borrowed_critics"], serde_json::json!([]));
        let own = json["fleet"]["own_queues"].as_array().unwrap();
        let used = |name: &str| {
            own.iter()
                .find(|queue| queue["project"] == name)
                .map(|queue| queue["used"].clone())
                .unwrap()
        };
        assert!(used("broken").is_null(), "{json}");
        assert_eq!(used("healthy"), 0, "{json}");

        // A retry marker still shows, but the damaged-line count is
        // unknown, not zero.
        mv_state::tasks::write_routing_retry(
            &state,
            "broken",
            &["20261221-builder-aaaaaa".to_string()],
            "append failed",
            now,
        )
        .unwrap();
        let mut listed = projects(&config, None);
        attach_degraded(&mut listed, &load_histories(&config), &state);
        let broken_status = listed.iter().find(|p| p.name == "broken").unwrap();
        assert_eq!(
            broken_status
                .degraded
                .as_ref()
                .unwrap()
                .damaged_routing_lines,
            None
        );
        let rendered = render_text(&listed, None, now);
        assert!(
            rendered.contains(&format!(
                "    degraded: routing history unreadable: {}: is a directory\n",
                Path::new(".multiverse").join("routing.log").display()
            )),
            "{rendered}"
        );
    }

    /// Card `20261218-b-79595e`: a pending sweep retry marker and damaged
    /// routing lines both show in `--json` (`projects[].degraded`) and in
    /// plain text; a healthy project has neither the key nor a line, and
    /// task ids and error text never leave the marker.
    #[test]
    fn degraded_routing_state_is_added_only_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_project_config(dir.path());
        let state = dir.path().join("state");
        let root = dir.path().join("project-a");
        let now = time::macros::datetime!(2026-12-18 00:00:00 UTC);
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            "2026-12-17T00:00:00+00:00\tevent=dispatch\ttask=20261217-builder-aaaaaa\tproject=alpha\n",
        )
        .unwrap();

        let healthy = build(&config, &state, None, now, |_| panic!("Herdr is down"));
        let healthy_json = encode(&healthy).unwrap();
        assert!(!healthy_json.contains("degraded"), "{healthy_json}");
        let mut listed = projects(&config, None);
        attach_degraded(&mut listed, &load_histories(&config), &state);
        assert!(!render_text(&listed, None, now).contains("degraded"));

        let good = mv_state::log::encode_versioned(
            "2026-12-17T00:01:00Z",
            1,
            "update",
            &[("project", "alpha")],
        )
        .unwrap();
        let bad = good.replace("project=alpha", "project=alphb");
        let mut text = std::fs::read_to_string(&log).unwrap();
        text.push_str(&format!("{bad}\n{bad}\n{bad}\n"));
        std::fs::write(&log, text).unwrap();
        mv_state::tasks::write_routing_retry(
            &state,
            "alpha",
            &[
                "20261217-builder-aaaaaa".to_string(),
                "20261217-builder-bbbbbb".to_string(),
            ],
            "No space left on device (os error 28) at /secret/path",
            time::macros::datetime!(2026-12-17 23:00:00 UTC),
        )
        .unwrap();

        let doc = build(&config, &state, None, now, |_| panic!("Herdr is down"));
        assert_eq!(
            doc.projects[0].degraded,
            Some(Degraded {
                unrecorded_outcomes: 2,
                retry_since: Some("2026-12-17T23:00:00Z".to_string()),
                damaged_routing_lines: Some(3),
            })
        );
        let json = encode(&doc).unwrap();
        assert!(
            json.contains(
                "\"degraded\":{\"unrecorded_outcomes\":2,\"retry_since\":\"2026-12-17T23:00:00Z\",\"damaged_routing_lines\":3}"
            ),
            "{json}"
        );
        assert!(!json.contains("bbbbbb"), "task ids stay out: {json}");
        assert!(!json.contains("secret"), "error text stays out: {json}");
        assert!(json.contains("\"herdr_ok\":false"), "{json}");

        let mut listed = projects(&config, None);
        attach_degraded(&mut listed, &load_histories(&config), &state);
        let rendered = render_text(&listed, None, now);
        assert!(
            rendered.contains(
                "    degraded: 2 outcomes not recorded (routing append failed); \
                 retry pending since 2026-12-17T23:00:00Z\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("    degraded: 3 damaged routing lines skipped\n"),
            "{rendered}"
        );

        mv_state::tasks::clear_routing_retry(&state, "alpha").unwrap();
        let doc = build(&config, &state, None, now, |_| panic!("Herdr is down"));
        assert_eq!(
            doc.projects[0].degraded,
            Some(Degraded {
                unrecorded_outcomes: 0,
                retry_since: None,
                damaged_routing_lines: Some(3),
            })
        );
    }

    /// ESC (a CSI clear), CR, LF, BEL and a C1 CSI introducer.
    const DIRTY: &str = "\x1b[2J\r\nX\x07\u{9b}31m";

    fn taint(projects: &mut [ProjectStatus], suffix: &str, github: GithubFreshness) {
        let project = &mut projects[0];
        project.name = format!("alpha{suffix}");
        project.seat = Some(format!("seat-one{suffix}"));
        project.error = Some(format!(
            "routing history unreadable: /p{suffix}: open failed"
        ));
        project.borrowed_critics = Some(vec![BorrowedCritic {
            task: format!("20261221-critic-aaaaaa{suffix}"),
            borrowed_critic: true,
        }]);
        project.github = Some(github);
        project.degraded = Some(Degraded {
            unrecorded_outcomes: 1,
            retry_since: Some(format!("2026-12-21T00:00:00Z{suffix}")),
            damaged_routing_lines: Some(2),
        });
    }

    fn github(target: &str, error: Option<&str>) -> GithubFreshness {
        GithubFreshness {
            kind: github_freshness::GithubKind::Mirror,
            target: target.into(),
            local_sha: None,
            remote_sha: None,
            behind: Some(3),
            ahead: None,
            last_push_at: None,
            last_export_at: None,
            checked_at: "2026-12-21T00:00:00+00:00".into(),
            error: error.map(str::to_string),
        }
    }

    fn assert_clean(text: &str) {
        assert!(
            text.chars().all(|c| c == '\n' || !c.is_control()),
            "raw control in plain status: {text:?}"
        );
        assert!(!text.contains('\u{9b}'), "{text:?}");
    }

    /// Card `20261221-b-3a99e4`: every untrusted field in plain `status`
    /// (seat, project name, history error, borrowed task, GitHub error and
    /// target, retry stamp, queue line, halt line) goes through
    /// `sanitize_field`, so no raw control byte reaches the terminal and a
    /// field newline is a visible `\n`, never a new line. `--json` keeps the
    /// raw values.
    #[test]
    fn plain_status_sanitizes_every_untrusted_field_and_json_stays_raw() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_project_config(dir.path());
        let now = time::macros::datetime!(2026-12-21 00:00:00 UTC);
        let queue_clean = "queue: unreadable (/state/queue/t.json: bad)";
        let queue_dirty = format!("queue: unreadable (/state/queue/t{DIRTY}.json: bad)");

        for (clean_gh, dirty_gh) in [
            (
                github("origin/main", Some("timed out")),
                github("origin/main", Some(&format!("timed out{DIRTY}"))),
            ),
            (
                github("origin/main", None),
                github(&format!("origin/main{DIRTY}"), None),
            ),
        ] {
            let mut clean = projects(&config, None);
            taint(&mut clean, "", clean_gh);
            let mut dirty = projects(&config, None);
            taint(&mut dirty, DIRTY, dirty_gh);

            let clean_text = render_text(&clean, Some(queue_clean), now);
            let dirty_text = render_text(&dirty, Some(&queue_dirty), now);
            assert_clean(&dirty_text);
            assert_eq!(
                dirty_text.lines().count(),
                clean_text.lines().count(),
                "a field newline added a line:\n{dirty_text}"
            );
            let visible = "\\nX ";
            for want in [
                format!("  alpha{visible}  seat seat-one{visible} · "),
                format!("    degraded: routing history unreadable: /p{visible}: open failed\n"),
                format!("    borrowed critic: 20261221-critic-aaaaaa{visible}\n"),
                format!("retry pending since 2026-12-21T00:00:00Z{visible}\n"),
                format!("queue: unreadable (/state/queue/t{visible}.json: bad)\n"),
            ] {
                assert!(
                    dirty_text.contains(&want),
                    "missing {want:?} in {dirty_text:?}"
                );
            }
            let github_line = dirty_text
                .lines()
                .find(|line| line.starts_with("    github: "))
                .expect("github line");
            assert!(github_line.contains(visible), "{github_line:?}");

            // `--json` serializes the same structs untouched: raw, escaped
            // only by JSON itself.
            let json = serde_json::to_string(&dirty[0]).unwrap();
            let raw = "\\u001b[2J\\r\\nX\\u0007\u{9b}31m";
            for want in [
                format!("\"name\":\"alpha{raw}\""),
                format!("\"seat\":\"seat-one{raw}\""),
                format!("\"task\":\"20261221-critic-aaaaaa{raw}\""),
                format!("\"retry_since\":\"2026-12-21T00:00:00Z{raw}\""),
                format!("\"error\":\"routing history unreadable: /p{raw}: open failed\""),
            ] {
                assert!(json.contains(&want), "missing {want:?} in {json}");
            }
        }
    }

    #[test]
    fn plain_status_halt_line_is_sanitized() {
        let state = mv_state::halt::HaltState {
            halted: true,
            reason: Some(format!("maintenance{DIRTY}")),
            at: None,
        };
        let line = halt_text_line(&format!("sandbox{DIRTY}"), &state);
        assert_clean(&line);
        assert!(!line.contains('\n'), "{line:?}");
        assert_eq!(line, "halted project sandbox\\nX : maintenance\\nX ");
    }

    /// Card `20261221-b-35c372`: a damaged gauge store and telemetry lines
    /// that do not parse become `fleet.degraded` (fixed enums and counts,
    /// never a path) and one plain `degraded:` line each, naming the file
    /// and the skipped count; a healthy fleet has neither, and a file that
    /// cannot be read at all is `"unreadable"` / `null`. Revert check: read
    /// through `gauge::load` and `read_telemetry().unwrap_or_default()`
    /// again and both damaged stores read as a healthy, empty fleet.
    #[test]
    fn damaged_gauge_and_telemetry_are_fleet_degraded_in_json_and_plain_lines() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let config = empty_config(state);
        let now = time::macros::datetime!(2026-12-08 00:02:00 UTC);
        let plain = |state: &Path| {
            fleet_degraded_text_lines(
                &mv_state::gauge::read(state),
                &queue_store::QueueStore::new(state).read_telemetry_checked(),
            )
        };

        let healthy = build(&config, state, None, now, |_| panic!("Herdr is down"));
        assert!(healthy.fleet.degraded.is_none());
        let healthy_json = encode(&healthy).unwrap();
        assert!(!healthy_json.contains("degraded"), "{healthy_json}");
        assert!(plain(state).is_empty());

        let start = |task_id: &str, wait_seconds| {
            serde_json::to_string(&queue_store::TelemetryEvent {
                at: "2026-12-08T00:01:00Z".into(),
                task_id: task_id.into(),
                project: "local".into(),
                event: queue_store::TelemetryKind::Start,
                wait_seconds,
                reason: None,
            })
            .unwrap()
        };
        let telemetry = queue_store::telemetry_path(state);
        std::fs::create_dir_all(telemetry.parent().unwrap()).unwrap();
        std::fs::write(
            &telemetry,
            format!(
                "{}\n{{torn\n{}\n",
                start("20261209-builder-zzzzzz", 10),
                start("20261209-builder-yyyyyy", 50)
            ),
        )
        .unwrap();
        let gauge = mv_state::gauge::store_path(state);
        std::fs::write(&gauge, "{not json").unwrap();

        let damaged = build(&config, state, None, now, |_| panic!("Herdr is down"));
        assert_eq!(
            damaged.fleet.degraded,
            Some(FleetDegraded {
                gauge_store: Some("unparseable"),
                damaged_telemetry_lines: Some(1),
            })
        );
        assert!(
            damaged.fleet.dispatch_queue.is_some(),
            "skipped telemetry lines never null the queue"
        );
        let json = encode(&damaged).unwrap();
        assert!(
            json.contains(
                "\"degraded\":{\"gauge_store\":\"unparseable\",\"damaged_telemetry_lines\":1}"
            ),
            "{json}"
        );
        assert!(
            !json.contains("gauge-state.json") && !json.contains("telemetry.jsonl"),
            "no path in the feed: {json}"
        );
        let lines = plain(state);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with(&format!(
                "degraded: gauge store {} did not parse (",
                gauge.display()
            )),
            "{lines:?}"
        );
        assert!(
            lines[0].ends_with("; quota gauges show as unknown"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!(
                "degraded: dispatch-queue telemetry {}: skipped 1 unreadable line(s) (line 2); \
                 wait and ETA figures may be incomplete",
                telemetry.display()
            )
        );

        // A file that cannot be read at all: `"unreadable"` and `null`.
        std::fs::remove_file(&gauge).unwrap();
        std::fs::create_dir(&gauge).unwrap();
        std::fs::remove_file(&telemetry).unwrap();
        std::fs::create_dir(&telemetry).unwrap();
        let unreadable = build(&config, state, None, now, |_| panic!("Herdr is down"));
        assert_eq!(
            unreadable.fleet.degraded,
            Some(FleetDegraded {
                gauge_store: Some("unreadable"),
                damaged_telemetry_lines: None,
            })
        );
        let json = encode(&unreadable).unwrap();
        assert!(
            json.contains(
                "\"degraded\":{\"gauge_store\":\"unreadable\",\"damaged_telemetry_lines\":null}"
            ),
            "{json}"
        );
        let lines = plain(state);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains(" is unreadable ("), "{lines:?}");
        assert!(
            lines[1].starts_with(&format!(
                "degraded: cannot read dispatch-queue path {}: ",
                telemetry.display()
            )),
            "{lines:?}"
        );
        assert!(
            lines[1].ends_with("; wait and ETA figures may be incomplete"),
            "{lines:?}"
        );

        // The named file is untrusted text: one sanitized line each. Windows
        // allows no control character in a name.
        #[cfg(unix)]
        {
            let dirty = dir.path().join(format!("state{DIRTY}"));
            std::fs::create_dir_all(&dirty).unwrap();
            std::fs::write(mv_state::gauge::store_path(&dirty), "[").unwrap();
            let lines = plain(&dirty);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_clean(&lines[0]);
            assert!(!lines[0].contains('\n'), "{lines:?}");
        }
    }

    /// Card `20261221-b-558966`: a regular `routing.log` holding one
    /// non-UTF-8 byte, with no cursor, is unknown mail (`unread_mail:
    /// null`), not an empty inbox; the history is still readable, so there
    /// is no `error`. Revert check: fold it to high-water `0` again and
    /// `unread_mail` reads `0`.
    #[test]
    fn non_utf8_routing_log_without_a_cursor_is_null_unread_mail_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        let config = one_project_config(dir.path());
        let root = PathBuf::from(config.projects["alpha"].path.value().unwrap());
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let line = "2026-12-21T00:00:00Z\tevent=dispatch\ttask=20261221-scout-aaaaaa\trole=scout\taccount=seat-one\n";
        std::fs::write(&log, line).unwrap();
        assert!(!root.join(".multiverse/activity.cursor").exists());
        let now = time::macros::datetime!(2026-12-21 00:05:00 UTC);
        let project = || {
            let doc = build(&config, dir.path(), None, now, |_| None);
            serde_json::to_value(doc).unwrap()["projects"][0].clone()
        };

        let healthy = project();
        assert_eq!(healthy["unread_mail"], 0, "{healthy}");

        let mut bytes = line.as_bytes().to_vec();
        bytes.extend_from_slice(b"2026-12-21T00:00:01Z\tevent=note\tbody=\xff\n");
        std::fs::write(&log, bytes).unwrap();
        let damaged = project();
        assert!(damaged["unread_mail"].is_null(), "{damaged}");
        assert!(damaged.get("error").is_none(), "{damaged}");
        assert_eq!(damaged["owed_replies"], 0, "{damaged}");
    }
}
