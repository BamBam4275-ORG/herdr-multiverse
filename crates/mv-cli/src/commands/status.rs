//! `multiverse status`: the versioned fleet status feed and snapshot writer,
//! schema v1 (`docs/proposals/status-feed.md` §4, slices 1–3 of §6; card
//! `20261204-b-b04f14`).
//!
//! One line of JSON built from the typed structs below, so only declared
//! fields can ever appear: `fleet` (with `halt`), `seats`, `projects`, and
//! `blocked`.
//!
//! `--json` reads only; `--write` atomically replaces `<state>/status/status.json`
//! at mode 0600, using the same serialized document. Neither mode reconciles, stamps
//! `orchestrator-pass`, runs a seat-usage provider, spawns `grok`, or touches
//! the Claude token cache. Seat usage comes from the stored gauge
//! (`<state>/gauge-state.json`) only. Herdr is asked `agent list`, plus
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
//! `fleet.grants` (§4a) is a state-file fact, so Herdr being down never
//! nulls it. Grants are read from an atomic snapshot without taking or
//! creating `dispatch.lock`, even while dispatch holds it. A missing
//! `grant-state.json` is an empty object; corrupt or unsupported state or
//! an I/O error is `null`, never zero reservations. Grant `reason`,
//! `operator` and notice state are never emitted.
//!
//! No-secrets rule (§5): the document carries names, counts, percentages,
//! enums and UTC timestamps only. No path, URL, host, credential, account
//! identity, pane/dialog/brief/mail text, `BlockingPrompt.quote`, free-text
//! config field, breaker `evidence_path`, or gauge label is ever copied in.
//! A halt reason is redacted with [`mv_core::redact::redact`] and cut to
//! 120 characters. Stored timestamps are re-parsed and re-emitted as RFC
//! 3339 UTC with `Z`; an unparsable one becomes `null` rather than being
//! echoed.

use std::collections::HashMap;
use std::path::Path;

use clap::ArgMatches;
use serde::{Serialize, Serializer};
use time::OffsetDateTime;

use mv_board::card::{DispatchedTaskSnapshot, LiveAgentStatus, TaskOutcome};
use mv_config::load::{Account, Config, Project};
use mv_config::roles::Role;
use mv_engine::breaker;
use mv_state::gauge::{GaugeEntry, GaugeMap};
use mv_state::grant_store;
use mv_state::pane_watch_store::PaneMap;
use mv_state::tasks::SweepTask;

use super::board_data::{fetch_live_agents, herdr_binary, resolve_tasks_with};
use super::doctor::state_dir_from_config;
use super::fleet_facts::{
    configured_projects, cycle_stamps, cycling_and_parked, interactive_account, mail_state,
    owed_asks, project_short, projects_in_declaration_order, seat_open_count, worker_counts,
    LiveAgent, MailState, WorkerCounts,
};
use super::workers::GrantReservations;
use crate::exit::Failure;

/// Bumped only on a removal, rename, or change of meaning (§4 Versioning).
const SCHEMA_VERSION: u32 = 1;
const KIND: &str = "multiverse.status";
/// `read_halt_state`'s own fail-closed placeholder reason.
const UNREADABLE_HALT_REASON: &str = "halt state is unreadable";
/// The reason prefixes `down` and `upgrade-prep` write (`lifecycle.rs`).
const FLEET_DOWN_PREFIXES: &[&str] = &["fleet down: ", "fleet upgrade-prep: "];
const HALT_REASON_MAX_CHARS: usize = 120;
const PASSDOWN_VALUES: &[&str] = &["up", "pending", "wrapped", "quota-pending", "quota-wrapped"];
/// Reason string [`mv_engine::runner::attention_reason_for`] returns for a
/// folder/workspace trust dialog (`runner.rs` `TRUST_DIALOG`).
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
    /// Reserved: no runtime source yet (§4, decision D4).
    heavy_slots: Option<u32>,
    /// `null` when the grant state is unknown (§4a), never zero.
    grants: Option<Grants>,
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

#[derive(Debug, Serialize)]
struct Halt {
    halted: bool,
    kind: Option<&'static str>,
    reason: Option<String>,
    since: Option<String>,
}

#[derive(Debug, Serialize)]
struct Seat {
    name: String,
    vendor: String,
    pool: String,
    usage: Option<Usage>,
    open: Option<u32>,
    cap: Option<u32>,
    preferred: bool,
    available: bool,
    breaker: Breaker,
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
    /// Always `null` until slice 5's providers exist.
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
}

#[derive(Debug, Default, Serialize)]
struct Nexus {
    alive: Option<bool>,
    parked: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Lanes {
    running: Option<u32>,
    blocked: Option<u32>,
    awaiting: Option<u32>,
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
    if !args.get_flag("json") && !write {
        return Err(Failure::Operation(
            "status has no text view yet; pass --json or --write".to_owned(),
        ));
    }
    let path = mv_config::load::resolve_config_path_from_env(
        args.get_one::<String>("config").map(Path::new),
    )
    .map_err(|error| Failure::Config(format!("could not resolve the config path: {error}")))?;
    let config =
        mv_config::load::load_config(&path).map_err(|error| Failure::Config(error.to_string()))?;
    let state_dir = state_dir_from_config(&path);
    let mut doc = collect(&config, &state_dir);
    doc.producer.trigger = match args.get_one::<String>("trigger").map(String::as_str) {
        Some("event") => "event",
        Some("tick") => "tick",
        Some("timer") => "timer",
        _ => "command",
    };
    let line = encode(&doc)?;
    if write {
        write_snapshot(&state_dir, &line)?;
    }
    if args.get_flag("json") {
        print!("{line}");
    }
    Ok(())
}

fn collect(config: &Config, state_dir: &Path) -> StatusDoc {
    let binary = herdr_binary();
    let agents = fetch_live_agents(&binary).ok();
    build(
        config,
        state_dir,
        agents.as_deref(),
        mv_core::time::now_utc(),
        |agent| read_blocked_pane(&binary, agent),
    )
}

fn encode(doc: &StatusDoc) -> Result<String, Failure> {
    serde_json::to_string(doc)
        .map(|line| line + "\n")
        .map_err(|error| Failure::Operation(format!("could not encode status: {error}")))
}

/// Refresh after sweep's writes, including during a halt. No provider runs.
pub(super) fn write_tick(config: &Config, state_dir: &Path) -> Result<(), Failure> {
    let mut doc = collect(config, state_dir);
    doc.producer.trigger = "tick";
    write_snapshot(state_dir, &encode(&doc)?)
}

fn write_snapshot(state_dir: &Path, line: &str) -> Result<(), Failure> {
    let dir = state_dir.join("status");
    let write = || -> std::io::Result<()> {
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
        mv_core::atomic::write_atomic(&dir.join("status.json"), line.as_bytes())
    };
    write().map_err(|error| Failure::Operation(format!("could not write status snapshot: {error}")))
}

fn build(
    config: &Config,
    state_dir: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
    read_pane: impl FnMut(&LiveAgent) -> Option<String>,
) -> StatusDoc {
    let counts = agents.map(|live| worker_counts(config, live));
    let unrecognized = agents.map(|live| {
        live.iter()
            .filter(|agent| {
                !super::workers::is_dispatched_name(config, &agent.name)
                    && !super::workers::is_nexus_session_name(config, &agent.name)
            })
            .count() as u32
    });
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
            heavy_slots: None,
            grants: grants(state_dir, now),
        },
        seats: seats(config, state_dir, agents, now),
        projects: projects(config, agents, now),
        blocked: agents.map(|live| blocked(config, state_dir, live, now, read_pane)),
    }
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
    let state = mv_state::halt::read_halt_state(state_dir);
    if !state.halted {
        return Halt {
            halted: false,
            kind: None,
            reason: None,
            since: None,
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
    }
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
    if (account.kind == "claude" || account.vendor == "claude")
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
        source: format!("builtin:{}", account.vendor),
        pct_left: entry.percent_left,
        window: window_name(entry.window_minutes),
        window_minutes: entry.window_minutes,
        resets_at: resets_at.map(rfc3339_z),
        observed_at: observed_at.map(rfc3339_z),
        stale: super::accounts::gauge_is_stale(resets_at, observed_at, entry.window_minutes, now),
        last_error: None,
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
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
) -> Vec<Seat> {
    let gauges = mv_state::gauge::load(state_dir);
    let fleet_prefer = mv_engine::selector::load_fleet_prefer(state_dir);
    let mut accounts: Vec<&Account> = config.accounts.values().collect();
    accounts.sort_by(|a, b| a.name.cmp(&b.name));
    accounts
        .into_iter()
        .map(|account| {
            // Same precedence as `accounts`' prefer line: a fleet-wide
            // ordered preference, when set, replaces the per-seat flag.
            let preferred = if fleet_prefer.is_empty() {
                mv_engine::seatstate::is_preferred(state_dir, &account.name)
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
                && mv_engine::seatstate::is_lent(state_dir, &account.name);
            Seat {
                name: account.name.clone(),
                vendor: account.vendor.clone(),
                pool: account.pool.clone(),
                usage: usage(account, &gauges, now),
                open: agents.map(|live| seat_open_count(live, &account.short)),
                cap: mv_engine::seatstate::get_cap(state_dir, &account.name),
                preferred,
                available,
                breaker: breaker_view(&breaker::pool_status(state_dir, &account.pool)),
            }
        })
        .collect()
}

/// `split_dispatched`'s BLOCKED/IN PROGRESS rule (`mv_board::card`), with
/// IN PROGRESS split into awaiting and running. Recorded `done`/`failed`
/// tasks count nowhere.
fn lane_counts(tasks: &[DispatchedTaskSnapshot]) -> Lanes {
    let (mut running, mut blocked, mut awaiting) = (0, 0, 0);
    for task in tasks {
        let pane_confirmed_gone = task
            .state_note
            .as_deref()
            .is_some_and(|note| note.starts_with("pane gone, status "));
        if task.dirty_done_detail.is_some() || pane_confirmed_gone {
            blocked += 1;
            continue;
        }
        match task.outcome {
            Some(TaskOutcome::Done | TaskOutcome::Failed) => continue,
            Some(TaskOutcome::Blocked) => {
                blocked += 1;
                continue;
            }
            None => {}
        }
        match task.live_status {
            Some(
                LiveAgentStatus::HerdrBlocked
                | LiveAgentStatus::PromptBlocked
                | LiveAgentStatus::Garbled,
            ) => blocked += 1,
            Some(LiveAgentStatus::Awaiting) => awaiting += 1,
            _ => running += 1,
        }
    }
    Lanes {
        running: Some(running),
        blocked: Some(blocked),
        awaiting: Some(awaiting),
    }
}

/// `.multiverse/passdown.state`, as one of the §4 enum values: `absent`
/// when there is no sidecar, `unreadable` for an unreadable file or an
/// unknown value (the sidecar contract fails closed on both).
fn passdown_state(root: &Path) -> &'static str {
    match std::fs::read_to_string(root.join(mv_engine::nexus_seed::PASSDOWN_STATE_FILE)) {
        Ok(text) => {
            let value = text.trim();
            PASSDOWN_VALUES
                .iter()
                .find(|known| **known == value)
                .copied()
                .unwrap_or("unreadable")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "absent",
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

fn projects(
    config: &Config,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
) -> Vec<ProjectStatus> {
    let view = projects_in_declaration_order(config);
    let (cycling, parked) = cycling_and_parked(&view, agents, interactive_account(config));
    let mut owed: HashMap<String, u32> = HashMap::new();
    for ask in owed_asks(config, &view) {
        *owed.entry(ask.project).or_default() += 1;
    }
    view.iter()
        .map(|project| project_status(project, agents, &cycling, &parked, &owed, now))
        .collect()
}

fn project_status(
    project: &Project,
    agents: Option<&[LiveAgent]>,
    cycling: &[&Project],
    parked: &std::collections::HashSet<String>,
    owed: &HashMap<String, u32>,
    now: OffsetDateTime,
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
    };
    let Some(raw_path) = project.path.value() else {
        return status;
    };
    let root = Path::new(raw_path);
    status.passdown_state = Some(passdown_state(root));
    if let Some(live) = agents {
        // `None` context: non-blocked lanes never trigger a pane read;
        // Herdr-`blocked` panes are read once in `blocked()`.
        status.lanes = lane_counts(&resolve_tasks_with(root, Some(live), now, None));
    }
    status.owed_replies = Some(owed.get(&project.name).copied().unwrap_or(0));
    status.unread_mail = match mail_state(project, root) {
        MailState::Unread(count) => Some(count),
        MailState::CursorAhead { .. } | MailState::Unreadable => None,
    };
    status.p1_open = Some(
        mv_state::backlog::read_items(root, true)
            .iter()
            .filter(|item| item.priority == "P1")
            .count() as u32,
    );
    status.last_cycle_at = last_cycle_at(root);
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
    for project in &view {
        let short = project.short.as_deref().unwrap_or("");
        for account in config.accounts.values().filter(|a| a.interactive) {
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
    if let Some(seat) = interactive_account(config) {
        let is_orch = name.contains("-orch-") || name.contains("-nexu-");
        if is_orch && name.ends_with(&format!("-{}", seat.short)) {
            for project in &view {
                let short = project_short(project);
                if name.starts_with(&format!("{short}-"))
                    || name.starts_with(&format!("{}-", project.name))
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
    }
    if let Some(project) = config.projects.get(name) {
        let seat = interactive_account(config);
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
                task.pane.as_deref() == Some(agent.pane_id.as_str())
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
                !task.recorded && task.pane.as_deref() == Some(agent.pane_id.as_str())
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
            .flat_map(|(project, root)| {
                mv_state::tasks::sweep_tasks(&root)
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
            write_snapshot(temp.path(), &encode(&doc).unwrap()).unwrap();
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
        dirty.dirty_done_detail = Some("1 modified".into());
        tasks.push(dirty);
        let mut gone = task(None, Some(LiveAgentStatus::Running));
        gone.state_note = Some("pane gone, status done".into());
        tasks.push(gone);

        let (blocked, in_progress) = mv_board::card::split_dispatched(&tasks);
        let lanes = lane_counts(&tasks);
        assert_eq!(lanes.blocked, Some(blocked.len() as u32));
        assert_eq!(
            lanes.running.unwrap() + lanes.awaiting.unwrap(),
            in_progress.len() as u32
        );
        // Only the unrecorded row Herdr leaves awaiting counts as awaiting.
        assert_eq!(lanes.awaiting, Some(1));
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

        let started = std::time::Instant::now();
        let snapshot = build(&config, dir.path(), None, at(1_000), |_| {
            panic!("Herdr is down")
        });
        let line = encode(&snapshot).unwrap();
        write_snapshot(dir.path(), &line).unwrap();
        let waited = started.elapsed();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(waited < Duration::from_millis(500), "waited {waited:?}");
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
}
