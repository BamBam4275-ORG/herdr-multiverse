//! `multiverse status --json`: the versioned, read-only fleet status feed,
//! schema v1 core (`docs/proposals/status-feed.md` §4, slice 1 of §6; card
//! `20261204-b-b04f14`).
//!
//! One line of JSON built from the typed structs below, so only declared
//! fields can ever appear: `fleet` (with `halt`), `seats`, and `projects`.
//! `blocked[]` is slice 2 and is not emitted yet; consumers ignore unknown
//! fields and an additive field does not bump `schema_version`.
//!
//! This command never writes. It does not reconcile, stamp
//! `orchestrator-pass`, run a seat-usage provider, spawn `grok`, touch the
//! Claude token cache, or read pane text. Seat usage comes from the stored
//! gauge (`<state>/gauge-state.json`) only. Herdr is asked one question,
//! `agent list`; when that fails, `producer.herdr_ok` is `false` and every
//! Herdr-derived field (`fleet.workers`, `fleet.working`,
//! `fleet.unrecognized`, `seats[].open`, `projects[].nexus.*`,
//! `projects[].lanes.*`) is `null`, never `0`.
//!
//! No-secrets rule (§5): the document carries names, counts, percentages,
//! enums and UTC timestamps only. No path, URL, host, credential, account
//! identity, pane/brief/mail text, free-text config field, breaker
//! `evidence_path`, or gauge label is ever copied in. A halt reason is
//! redacted with [`mv_core::redact::redact`] and cut to 120 characters.
//! Stored timestamps are re-parsed and re-emitted as RFC 3339 UTC with `Z`;
//! an unparsable one becomes `null` rather than being echoed.

use std::collections::HashMap;
use std::path::Path;

use clap::ArgMatches;
use serde::{Serialize, Serializer};
use time::OffsetDateTime;

use mv_board::card::{DispatchedTaskSnapshot, LiveAgentStatus, TaskOutcome};
use mv_config::load::{Account, Config, Project};
use mv_engine::breaker;
use mv_state::gauge::{GaugeEntry, GaugeMap};

use super::board_data::{fetch_live_agents, herdr_binary, resolve_tasks_with};
use super::doctor::state_dir_from_config;
use super::fleet_facts::{
    cycle_stamps, cycling_and_parked, interactive_account, mail_state, owed_asks, project_short,
    projects_in_declaration_order, seat_open_count, worker_counts, LiveAgent, MailState,
    WorkerCounts,
};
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

#[derive(Debug, Serialize)]
struct StatusDoc {
    schema_version: u32,
    kind: &'static str,
    generated_at: String,
    producer: Producer,
    fleet: Fleet,
    seats: Vec<Seat>,
    projects: Vec<ProjectStatus>,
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
    if !args.get_flag("json") {
        return Err(Failure::Operation(
            "status has no text view yet; pass --json".to_owned(),
        ));
    }
    let path = mv_config::load::resolve_config_path_from_env(
        args.get_one::<String>("config").map(Path::new),
    )
    .map_err(|error| Failure::Config(format!("could not resolve the config path: {error}")))?;
    let config =
        mv_config::load::load_config(&path).map_err(|error| Failure::Config(error.to_string()))?;
    let state_dir = state_dir_from_config(&path);
    let agents = fetch_live_agents(&herdr_binary()).ok();
    let doc = build(
        &config,
        &state_dir,
        agents.as_deref(),
        mv_core::time::now_utc(),
    );
    let line = serde_json::to_string(&doc)
        .map_err(|error| Failure::Operation(format!("could not encode status: {error}")))?;
    println!("{line}");
    Ok(())
}

fn build(
    config: &Config,
    state_dir: &Path,
    agents: Option<&[LiveAgent]>,
    now: OffsetDateTime,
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
        },
        seats: seats(config, state_dir, agents, now),
        projects: projects(config, agents, now),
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
        // `None` context: no pane read and no prompt probe (slice 2).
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
