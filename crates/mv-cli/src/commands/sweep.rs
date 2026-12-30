//! `multiverse sweep`: reconcile stale tasks and reclaim idle fleet
//! resources across every configured project, optionally running one
//! maintenance tick.
//!
//! The actual reconcile/reclaim read-and-write now lives in
//! `mv_state::tasks::sweep_project` (`crates/mv-state/src/tasks.rs`),
//! which this file injects [`mv_state::tasks::HerdrAgents`] into for a
//! real run — `mv-cli` still does not depend on `mv-herdr` directly
//! (`doctor.rs`'s own doc comment: "Herdr access is routed through
//! mv-engine, never straight from mv-cli"); the one real exception is
//! this crate's own direct-shell probes in `doctor.rs`/`workers.rs`/
//! `tasks.rs`, none of which this file reuses. `mv-state` already depends
//! on `mv-herdr`, so the live-pane probe and pane-close call happen
//! there, behind the `AgentPanes` seam `scratch::ScratchPanes`/
//! `HerdrPanes` already established — this file only ever sees the
//! trait, never the subprocess.
//!
//! Per the brief: sweep always records (reconciles) and reclaims, even
//! while the fleet is halted. Breaker recovery also runs while halted;
//! `--tick` skips heartbeats and work-starting maintenance under halt.
//!
//! Finding 1 (critic-sweep-board.md), card `20261102-b-4f86db`: `--tick`
//! now sends the hub's own heartbeat — Python's `SWEEP_TICK_PROMPT` via
//! `_sweep_tick_orchestrator` (`cli.py:11281-11480`) — to each project's
//! Nexus orchestrator, through the same two primitives card
//! `20261102-b-a01bbc` added for `start --reseed`:
//! [`mv_engine::fleet_start::FleetState::orchestrator_agent`] to find the
//! live pane by identity, and a heartbeat-specific landing confirmation
//! ([`mv_engine::runner::deliver_heartbeat`], not
//! [`mv_engine::runner::deliver_prompt_to`] — see that function's own doc
//! comment for why a tick must never resend). `--stale-only` and
//! `--verbose` are both wired to their real Python meanings now too (see
//! below). `hostsleep` (card `20261102-b-fd9159`, task
//! `20261102-fixer-c628da`) now is: [`mv_engine::hostsleep::report`] is
//! called once per `run_with` pass, host-wide ahead of the per-project
//! loop, against the `multiverse` hub project's own root (skipped when
//! that project is not configured).
//!
//! Task `20261103-fixer-ce23dd`: the Codex-pool recovery probe
//! (`cli.py:11573-11636`'s `_sweep_tick_codex_probe`) is now ported as
//! [`mv_engine::limits::sweep_tick_codex_probe`] — once per pool, before
//! any project's own tick, gated the same way as the block above it in
//! this file: `--tick`, `!dry_run`, and this pass's own `halted` snapshot.
//! Card `20261103-b-bb7230`: `_sweep_tick_gauge`'s opportunistic
//! quota-gauge read is now ported too — see [`tick_gauge`] and its own
//! call site in [`run_with`]'s per-project loop, and
//! [`mv_engine::limits::Gauge`]/`has_gauge_reader`/`read_gauge`/
//! `sweep_tick_gauge`/`record_gauge` for the reader half.
//!
//! Task `20261103-fixer-53315d` (card `20261103-b-c5d832`): the blocked
//! half of Python's `AskUserQuestion` picker reporting
//! (`_detect_and_report_picker`/`_report_blocked_picker`,
//! `cli.py:11136-11215`) is now ported as [`parse_orchestrator_picker`]
//! and [`report_blocked_picker`], called from [`tick_outcome`]'s own
//! `live.is_blocked()` branch, on top of the notify-state *episode* table
//! ([`mv_state::notify_episodes`] — first_seen/alerted per key, not the
//! rate-limiter half `mv_state::notify` already ported).
//!
//! Task `20261103-fixer-74c03d` (card `20261103-b-15d3ca`): the rest of
//! `notify.picker_alert` is now wired too —
//! [`mv_state::notify_episodes::report_and_alert_picker_episode`]'s own
//! hub activity post ([`post_picker_activity`], `mv_state::activity::
//! send_message`) and ntfy push ([`push_picker_ntfy`], reusing
//! `commands::notify`'s own `deliver_recorded` / `resolve_topic` /
//! `resolve_token`), gated on the
//! operator-idle presence check (`cli.py:11093-11108`, one-minute
//! threshold — [`PICKER_OPERATOR_IDLE_AFTER_SECONDS`], reusing
//! `commands::presence`'s own HID idle probe) that decides whether either
//! ever fires. `apply` (`!dry_run`) now reaches all the way down: a
//! `--dry-run` sweep still reads the pane and reports what the episode
//! table would say, but persists nothing and never pages, matching every
//! other dry-run leg in this file. See this task's `result.md` for the
//! remaining gap: Python's own `episode_key`/`episode_state` outbox
//! replay gating (`mv_state::notify`'s own doc comment scopes this out).
//!
//! The reported tick outcome itself is unchanged (`"skipped (blocked)"`,
//! verbatim) — Python's own `_sweep_tick_orchestrator` returns that same
//! literal regardless of what `_report_blocked_picker` does as a side
//! effect, so this port's episode bookkeeping and alerting are likewise
//! invisible in the printed line. The `done`/menu half of Python's picker
//! detection (`cli.py:11426-11441`) now uses the shared
//! [`dialog_or_menu_reason`] before the dry-run/send branch: menus report
//! their episode from that same read and return `skipped (menu)` without
//! prompting or pressing keys. A confirmed clear pane closes its episode;
//! dialogs and failed reads leave it untouched.
//! Host-wide Docker and disk-floor reports now run once per
//! sweep pass — tick or not, dry-run or not, including while halted — after
//! the project summaries and before ticks, via
//! [`mv_engine::hostdisk::sweep_report`], matching Python's `cmd_sweep`
//! host blocks (`cli.py:12991-13015`). The hub's low-disk notice (card
//! `20261103-b-94fa09`) is still apply-only.
//!
//! - `--stale-only` skips ticking a project whose orchestrator is still
//!   cycling on its own — its `activity.lastseen` marker
//!   ([`mv_state::activity::read_marker`]) younger than
//!   [`mv_board::layout::STALE_AFTER_MINUTES`] — printing
//!   `skipped (fresh, Nm)` for it instead of ticking.
//! - `--verbose` is still accepted but changes nothing: every failure this
//!   file or [`mv_state::tasks::sweep_project`] can hit already fails open
//!   (an unreadable log, Herdr unreachable) rather than raising, so there
//!   is no traceback for it to add under a `sweep error:` line the way
//!   Python's `_print_sweep_error` has one to print.
//!
//! Finding 4 (part 2 of `converge_stale`): the reviewer-over-timeout line
//! (`cli.py:12860-12881`) is ported below (`reviewer_over_timeout_line`),
//! deliberately checking the live listing last so the common case (nothing
//! overdue) adds no Herdr call beyond what `sweep_project` already made —
//! every pinned `sweep-*` conformance transcript scripts an exact call
//! count. `nudge_idle_lanes_to_finish`/`resume_stuck_lanes`/
//! `cap_long_running_lanes` (one-shot claim-file nudge/resume/cap prompts)
//! are tracked as backlog `20261102-b-b4ede0`.
//!
//! Task `20261102-fixer-c628da` (card `20261102-b-0d8b17`): three more
//! `converge_stale`/reconciliation legs are ported as summary fragments,
//! joined with `; ` on each project's single line, matching Python:
//!
//! - `superseded: ...` — [`mv_state::tasks::auto_supersede`] (`cli.py:
//!   12841-12849`), named per task, same shape as `expired`'s own
//!   (uncounted) sibling. Runs inside `sweep_project` itself, ahead of
//!   `expire_awaiting`, so a task it claims is never also lease-expired
//!   in the same pass — see that function's own doc comment.
//! - `closed backlog: ...` — [`mv_state::tasks::close_merged_backlog_links`]
//!   a backlog item linked to a task now recorded `done` (and not itself an
//!   `auto_supersede` rewrite — `SUPERSEDED_MERGED`/`SUPERSEDED_REDISPATCHED`
//!   are the task-log's own correction, not this task's outcome) whose
//!   branch has independently landed is closed with that commit as evidence
//!   only when the dispatch covered the whole card (`--covers-card` or the
//!   `covers-card` brief marker). Otherwise the card is annotated with the
//!   merge commit and left open, as is a covered card noted after the link.
//! - `closed: ...` / `possibly answered by ...` —
//!   [`mv_state::activity::find_unlinked_replies`] (`cli.py:12900-12936`):
//!   an open ask this project holds that a later, unlinked ordinary
//!   message to the same asker already answered in words. A message that
//!   references the ask (`#N`, an exact phrase, or strong word overlap)
//!   closes it via [`mv_state::activity::close_ask`]; one that does not is
//!   only reported, never closed automatically. A peeked but unacknowledged
//!   inbox is reported via [`mv_state::activity::mail_cursor_behind`].
//!
//! critic-sweep-board.md findings fixed previously, in `sweep_project`
//! (task `20261102-fixer-40e851`/`20261102-fixer-4dbd49`): finding 2 — a
//! failed Herdr listing ([`mv_state::tasks::AgentPanes::list_checked`])
//! now fails the whole pass open instead of reading as "no panes live";
//! finding 3/7 — reclaim's clean-lane check now covers a writer's own
//! `multiverse/<id>` lane (not only a bare `main` dispatch), a close is
//! confirmed against a second, fresh listing showing the *same* agent
//! name in the *same* idle/done status the first listing saw, and this
//! file takes a fleet-wide lock (`try_acquire_sweep_lock`) around every
//! non-dry-run pass; finding 4 (part 1) — a genuinely stranded AWAITING
//! task past its account's lease is recorded `failed`
//! ([`mv_state::tasks::expire_awaiting`]) and named in an `expired` summary
//! fragment only when nonzero.
//!
//! Card `20261218-b-79595e`: failing open no longer reads as a quiet pass.
//! A project swept without a Herdr listing leads its summary fragments with
//! `degraded: herdr listing unavailable; reconcile skipped`; a reconcile,
//! supersede or lease-expiry append the routing log refused leads with
//! `degraded: routing append failed; N outcomes not recorded (<ids>); retry pending`.
//! Failed writes stay out of the success counts and fragments, and leave
//! `<state>/routing-retry/<project>.json` (atomic
//! write) until a later pass with a listing appends cleanly and clears it.
//! See `degraded_notes`. Exit codes are unchanged.
//!
//! A malformed `agent list` reply (no `result.agents` array, a record that
//! is not an object or has no string `pane_id`) is a failed listing too:
//! [`mv_state::tasks::checked_live_agents`] reads it through mv-herdr's
//! strict parser and names the reason on stderr. Without a listing the
//! tick drains nothing (`queue: N waiting; drain skipped ...`) and the
//! next tick retries. A project whose `routing.log` exists but cannot be
//! read prints `<project>: degraded: routing history unreadable: <path>:
//! <reason>; <recovery text>; reconcile skipped` in place of its summary line and is
//! skipped; the drain leaves that project's tickets queued, and the other
//! projects are swept as usual.
//!
//! A project's Nexus parked on a prompt no picker report covers is mailed to
//! the hub once per episode, from the pane text the tick reads anyway: see
//! [`report_parked_nexus`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use clap::ArgMatches;
use mv_config::load::{Account, Config, Project};
use mv_engine::fleet_start::{find_nexus_target, find_orchestrator_agent, FleetState, NexusTarget};
use mv_engine::mv_herdr::argv as herdr_argv;
use mv_engine::mv_herdr::envelope::{AgentState, CommandResult};
use mv_engine::runner::{
    agent_snapshot, attention_reason, deliver_brief_to, deliver_heartbeat, dialog_or_menu_reason,
    parked_prompt, Heartbeat, Herdr, ProcessHerdr, RunnerError, Timing, DIALOG_MENU_MARKERS,
    PICKER_PROMPT,
};
use mv_state::activity::HUB_PROJECT_NAME;
use mv_state::gauge::{GaugeEntry, GaugeMap};
use mv_state::tasks::{
    close_merged_backlog_links_from_items, lane_task_id, AgentPanes, HerdrAgents, LiveAgentStatus,
    SweepTask,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::doctor::{project_path, resolve_config_path, state_dir_from_config};
use crate::exit::Failure;

/// Adapted from Python's `SWEEP_TICK_PROMPT` (`cli.py:10926-10930`) — the one
/// and only place this text is written, so a cold read of the pane can
/// never mistake it for the operator's own words (see that constant's own doc
/// comment for the 2026-10-20 incident this guards against). Matches the
/// `(hub nudge, not the human)` marker documented in `prompts/role-nexus.md`.
/// Unlike Python's frozen reference, this no longer names the seed file
/// directly: a project's own seed may be at either name depending on when it
/// was last written (see [`mv_engine::nexus_seed::existing_seed_path`]).
const SWEEP_TICK_PROMPT: &str = "Hub cycle tick (hub nudge, not the human): run one pass of your \
     seed's Every cycle (mail, reconcile, reclaim, board, backlog). Not a \
     recurring job.";

/// Entry point for `multiverse sweep`, wired to the real Herdr agent/pane
/// probes, the live host-disk reporter, and a live process-probe mode.
pub fn run(args: &ArgMatches) -> Result<(), Failure> {
    run_with(
        args,
        &mut HerdrAgents,
        &mut ProcessHerdr,
        &mut mv_engine::hostdisk::sweep_report,
        ProcessProbe::Live,
    )
}

/// One host process observed by the read-only cwd probe. Never killed from
/// this file — the shared probe now lives in `mv_engine::dockerreport`
/// (card `20261115-b-9815fe`) so `worktrees --prune` and
/// `tasks --reclaimable` leftover listing read the exact same snapshot
/// shape this report does, instead of each parsing `ps`/`lsof` output on
/// its own.
use mv_engine::dockerreport::ProcessCwd as LaneProcess;

/// How this sweep pass learns about host processes. Tests inject a snapshot
/// so the live `ps`/`lsof` probe never runs against the real host.
enum ProcessProbe {
    Live,
    #[cfg(test)]
    Snapshot(Option<Vec<LaneProcess>>),
}

fn process_label(process: &LaneProcess) -> String {
    mv_engine::dockerreport::process_label(process)
}

fn resolve_process_probe(probe: &ProcessProbe) -> Option<Vec<LaneProcess>> {
    match probe {
        ProcessProbe::Live => mv_engine::dockerreport::process_cwds(),
        #[cfg(test)]
        ProcessProbe::Snapshot(rows) => rows.clone(),
    }
}

/// Sum of every `"host: slept ..."` line's own minutes this pass printed —
/// Python's `hostsleep.total_sleep_minutes`, read back out of the already-
/// formatted lines rather than a parallel raw-minutes field on
/// [`mv_engine::hostsleep::SleepReport`] (another lane's file). Both of
/// [`mv_engine::hostsleep::report_with`]'s own line shapes carry the
/// minutes right after the first `(`: `"... (N min, ...)"` and the
/// capped-window `"... (N+ min, ...)"`; a capped window's `+` floor counts
/// as its floor value, matching the line itself, and a line this cannot
/// parse contributes `0` rather than a guess (critic-codex-areas.md H1).
fn sleep_minutes_from_lines(lines: &[String]) -> i64 {
    lines
        .iter()
        .filter_map(|line| {
            let digits: String = line
                .split_once('(')?
                .1
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse::<i64>().ok()
        })
        .sum()
}

/// Python's `closed_lane_processes`: only recorded lanes, excluding a lane
/// with any active occupant. Tightened for card `20261115-b-9815fe`: a
/// recorded task whose own pane is still in this pass's `live` listing is
/// also excluded — "lane processes still running" now means the pane is
/// gone and the process remains, not merely that the task record is
/// recorded. `live` is `None` (a failed listing) wherever this is already
/// too uncertain to narrow further; every task counts as closed then, the
/// same as before this tighten.
fn closed_lane_processes(
    project: &Path,
    tasks: &[SweepTask],
    processes: &[LaneProcess],
    live: Option<&[LiveAgentStatus]>,
) -> Vec<(String, LaneProcess)> {
    let mut closed: HashMap<PathBuf, String> = HashMap::new();
    let mut active: HashSet<PathBuf> = HashSet::new();
    for task in tasks {
        let root = mv_core::path::join(project, ".multiverse/worktrees").join(lane_task_id(task));
        let Ok(root) = crate::commands::canonical(root) else {
            continue;
        };
        let pane_still_live = live.is_some_and(|live| task.own_agent(live).is_some());
        if task.recorded && !pane_still_live {
            closed.entry(root).or_insert_with(|| task.task_id.clone());
        } else {
            active.insert(root);
        }
    }
    let mut lingering = Vec::new();
    for process in processes {
        let Ok(cwd) = crate::commands::canonical(&process.cwd) else {
            continue;
        };
        let mut cursor = Some(cwd.as_path());
        while let Some(root) = cursor {
            if closed.contains_key(root) && !active.contains(root) {
                lingering.push((closed[root].clone(), process.clone()));
                break;
            }
            cursor = root.parent();
        }
    }
    lingering.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.pid.cmp(&b.1.pid)));
    lingering
}

/// Python's closed-lane process suffix (`cli.py:12943-12954`).
fn lane_process_notes(
    project: &Path,
    tasks: &[SweepTask],
    processes: Option<&[LaneProcess]>,
    live: Option<&[LiveAgentStatus]>,
) -> Vec<String> {
    let Some(processes) = processes else {
        return vec!["warning: process-cwd probe unknown".to_string()];
    };
    let lingering = closed_lane_processes(project, tasks, processes, live);
    if lingering.is_empty() {
        return Vec::new();
    }
    let shown = lingering.len().min(5);
    let named: Vec<String> = lingering
        .iter()
        .take(shown)
        .map(|(task_id, process)| {
            format!(
                "{task_id} {} {}%",
                process_label(process),
                process.cpu_percent
            )
        })
        .collect();
    let mut line = format!("lane processes still running: {}", named.join(", "));
    if lingering.len() > 5 {
        line.push_str(&format!(" (+{} more)", lingering.len() - 5));
    }
    vec![line]
}

/// Persist the sweep timestamp the board's LAST CYCLE card reads
/// (`board_data::read_orchestrator_pass`). Python's `_record_orchestrator_pass`
/// (`cli.py:2782-2790`) writes this after every real non-dry-run pass, at
/// `{project}/.multiverse/orchestrator-pass`, tab-separated
/// `reconcile=<stamp>\tbacklog=<stamp>\n` with second-precision UTC
/// `+00:00` stamps. Best-effort: a write failure must not fail the sweep.
fn record_orchestrator_pass(project_root: &Path, now: OffsetDateTime) {
    let state_dir = project_root.join(".multiverse");
    if std::fs::create_dir_all(&state_dir).is_err() {
        return;
    }
    let stamp = mv_core::time::format_seconds_utc(now);
    let body = format!("reconcile={stamp}\tbacklog={stamp}\n");
    let _ = mv_core::atomic::write_atomic(
        state_dir.join("orchestrator-pass").as_path(),
        body.as_bytes(),
    );
}

/// Card `20261206-b-3b92a8` slice 4: once-per-sweep grant expiry, one line
/// per due grant in ID order. Expiry releases only unused lanes; consumed
/// lanes stay historical facts. A dry run reads the snapshot without calling
/// [`mv_state::grant_store::LockedGrants::expire`], so the JSON is never
/// rewritten. A fleet without `grant-state.json` reports nothing and touches
/// nothing (not even `dispatch.lock`). Best-effort, like every other sweep
/// leg: a lock or corrupt-state error is reported, never fatal to the pass.
fn grant_expiry_lines(state_dir: &Path, now: OffsetDateTime, dry_run: bool) -> Vec<String> {
    use mv_state::grant_store;

    if !grant_store::store_path(state_dir).exists() {
        return Vec::new();
    }
    let now = now.unix_timestamp();
    let due = if dry_run {
        grant_store::load(state_dir).map(|state| {
            state
                .active
                .into_values()
                .filter(|grant| grant.expires_at <= now)
                .collect::<Vec<_>>()
        })
    } else {
        grant_store::with_locked(state_dir, |store| Ok(store.expire(now)))
    };
    let (verb, release) = if dry_run {
        ("would expire", "would release")
    } else {
        ("expired", "released")
    };
    match due {
        Ok(grants) => grants
            .iter()
            .map(|grant| {
                // A dry run's snapshot has not been finished yet, so its
                // unused lanes are still `remaining_lanes`.
                let unused = if dry_run {
                    grant.remaining_lanes
                } else {
                    grant.released_unused
                };
                format!(
                    "grant {} {verb} ({}): {release} {unused} unused, {} used",
                    grant.id, grant.project, grant.consumed_lanes
                )
            })
            .collect(),
        Err(error) => vec![format!("grants: could not expire: {error}")],
    }
}

/// Python's `needs a decision: <id> (done, <detail>, <hours>h)` suffix
/// (`cli.py:12882-12899`), one line per dirty-done task, sorted by id.
///
/// `dirty_details` is [`mv_state::tasks::SweepReport::dirty_details`] — the
/// detail text `sweep_project_with_live` already computed off its own
/// pass-wide lane probe cache, reused here instead of calling
/// `mv_state::tasks::dirty_done_detail` again per task, which used to
/// re-probe (a second `git status --porcelain`) a lane the pass had
/// already read once for its own reconcile gate (card `20261115-b-1ba758`).
fn dirty_done_notes(
    tasks: &[SweepTask],
    dirty_details: &BTreeMap<String, String>,
    now: OffsetDateTime,
) -> Vec<String> {
    let mut tasks: Vec<&SweepTask> = tasks.iter().collect();
    tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    tasks
        .into_iter()
        .filter_map(|task| {
            let detail = dirty_details.get(&task.task_id)?;
            let hours = task
                .dispatched_at
                .map(|at| (now - at).whole_hours().max(0).to_string())
                .unwrap_or_else(|| "?".to_string());
            Some(format!(
                "needs a decision: {} (done, {detail}, {hours}h)",
                task.task_id
            ))
        })
        .collect()
}

/// A project whose routing history cannot be read: the board's own
/// wording, in place of the summary line a pass would have printed.
fn unreadable_history_line(project: &str, error: &mv_state::log::HistoryUnreadable) -> String {
    format!("{project}: degraded: {error}; reconcile skipped")
}

/// The queue line for a tick that had no trustworthy Herdr listing, so it
/// drained nothing: `None` when no ticket waits (or the store cannot be
/// read, which the next drain reports itself), so a quiet queue stays
/// quiet.
fn drain_skipped_line(state_dir: &Path) -> Option<String> {
    let snapshot = mv_state::queue_store::QueueStore::new(state_dir)
        .snapshot()
        .ok()?;
    let waiting = snapshot.waiting.len();
    (waiting > 0)
        .then(|| format!("queue: {waiting} waiting; drain skipped (herdr listing unavailable)"))
}

/// `"1 outcome"` / `"2 outcomes"`.
pub(super) fn outcomes(count: usize) -> String {
    if count == 1 {
        "1 outcome".to_string()
    } else {
        format!("{count} outcomes")
    }
}

/// Card `20261218-b-79595e`: the summary-line notes for a degraded pass,
/// plus the durable retry marker's lifecycle under `<state>/routing-retry/`.
///
/// - No Herdr listing: `degraded: herdr listing unavailable; reconcile
///   skipped`. A pending marker is kept (nothing was retried) and named.
/// - A failed reconcile, supersede or expiry append: `degraded: routing
///   append failed; N outcomes not recorded (<ids>); retry pending`, and the marker is
///   written through the atomic writer. Prior routing state is preserved,
///   so the next pass retries the appropriate convergence leg.
/// - A real pass with a listing and no failed append clears the marker,
///   saying so once (`routing append recovered; retry marker cleared`).
///
/// A dry run never writes or clears the marker; it only names a pending
/// one. A healthy pass with no marker returns nothing, so its summary line
/// is byte-identical to before.
fn degraded_notes(
    state_dir: &Path,
    project: &str,
    report: &mv_state::tasks::SweepReport,
    dry_run: bool,
    now: OffsetDateTime,
) -> Vec<String> {
    let mut notes = Vec::new();
    if report.herdr_unavailable {
        notes.push("degraded: herdr listing unavailable; reconcile skipped".to_string());
    }
    if !report.append_failed.is_empty() {
        let mut note = format!(
            "degraded: routing append failed; {} not recorded ({}); retry pending",
            outcomes(report.append_failed.len()),
            report.append_failed.join(", "),
        );
        if let Err(error) = mv_state::tasks::write_routing_retry(
            state_dir,
            project,
            &report.append_failed,
            report.append_error.as_deref().unwrap_or("append failed"),
            now,
        ) {
            note.push_str(&format!(" (retry marker not written: {error})"));
        }
        notes.push(note);
        for item in &report.superseded {
            if item.append_error.is_some() {
                notes.push(format!("not recorded: superseded {}", item.task_id));
            }
        }
        for item in &report.expired_tasks {
            if item.append_error.is_some() {
                notes.push(format!("not recorded: expired {}", item.task_id));
            }
        }
        return notes;
    }
    if dry_run || report.herdr_unavailable {
        if let Some(marker) = mv_state::tasks::read_routing_retry(state_dir, project) {
            notes.push(format!(
                "routing retry pending since {} ({} not recorded)",
                marker.since,
                outcomes(marker.tasks.len()),
            ));
        }
        return notes;
    }
    match mv_state::tasks::clear_routing_retry(state_dir, project) {
        Ok(true) => notes.push("routing append recovered; retry marker cleared".to_string()),
        Ok(false) => {}
        Err(error) => notes.push(format!(
            "warning: could not clear routing retry marker ({error})"
        )),
    }
    notes
}

/// Successful convergence records, or determinations previewed by a dry run.
fn convergence_notes(report: &mv_state::tasks::SweepReport, dry_run: bool) -> Vec<String> {
    let mut notes = Vec::new();
    if !report.adopted.is_empty() {
        let label = if dry_run { "would adopt" } else { "adopted" };
        notes.push(format!(
            "{label} running lanes recorded failed-to-start: {}",
            report.adopted.join(", ")
        ));
    }
    let superseded: Vec<String> = report
        .superseded
        .iter()
        .filter(|item| dry_run || item.recorded)
        .map(|item| format!("{} ({})", item.task_id, item.state))
        .collect();
    if !superseded.is_empty() {
        notes.push(format!("superseded: {}", superseded.join(", ")));
    }
    let expired: Vec<String> = report
        .expired_tasks
        .iter()
        .filter(|item| dry_run || item.recorded)
        .map(|item| format!("{} ({})", item.task_id, item.state))
        .collect();
    if !expired.is_empty() {
        notes.push(format!("expired: {}", expired.join(", ")));
    }
    notes
}

/// The one summary line every project prints, regardless of `--dry-run`,
/// `--tick`, or halt state — pulled out as a pure function so its exact
/// shape (pinned by every `sweep-*` conformance scenario) is testable
/// without capturing stdout.
fn project_summary_line(
    name: &str,
    report: &mv_state::tasks::SweepReport,
    notes: &[String],
) -> String {
    let mut line = format!(
        "{name}: in progress {} -> {}, recorded {}, reclaimed {}",
        report.in_progress_before, report.in_progress_after, report.recorded, report.reclaimed,
    );
    for note in notes {
        line.push_str("; ");
        line.push_str(note);
    }
    line
}

/// `{account name: minutes}`, from every configured account whose own
/// `awaiting_lease_minutes_override` is set — [`mv_state::tasks::
/// expire_awaiting`]'s per-account lease, consulted before the fleet-wide
/// default (finding 4).
fn lease_overrides(config: &mv_config::load::Config) -> std::collections::HashMap<String, u32> {
    config
        .accounts
        .values()
        .filter_map(|account| {
            account
                .awaiting_lease_minutes_override
                .map(|minutes| (account.name.clone(), minutes))
        })
        .collect()
}

/// `--stale-only`'s own skip, when this project's orchestrator has looked
/// at its own mail recently enough that the hub heartbeat is not the only
/// thing keeping it cycling. Mirrors `cmd_sweep`'s own check
/// (`cli.py:13101-13109`): `activity.lastseen`'s own marker
/// ([`mv_state::activity::read_marker`]) read straight off the project's
/// `.multiverse` directory — never `activity.last_seen_at`'s own module,
/// which this crate has not ported as a separate public wrapper — younger
/// than [`mv_board::layout::STALE_AFTER_MINUTES`]. `None` means this
/// project is not fresh (or has never looked at all) and ticking should
/// proceed normally.
fn stale_only_skip(path: &Path, now: OffsetDateTime) -> Option<String> {
    let (_seq, when) = mv_state::activity::read_marker(&path.join(".multiverse"))?;
    let seen = mv_core::time::parse_flexible(&when).ok()?;
    let elapsed = now - seen;
    if elapsed < time::Duration::minutes(mv_board::layout::STALE_AFTER_MINUTES) {
        Some(format!(
            "skipped (fresh, {}m)",
            elapsed.whole_minutes().max(0)
        ))
    } else {
        None
    }
}

/// Share the last-step pane listing across recovery previews, seats, gauge
/// reads and the heartbeat. Cache failures too: each known workspace gets at
/// most one scoped probe per sweep. Agent snapshots and all writes stay fresh.
struct TickPaneCache<'a, H> {
    herdr: &'a mut H,
    panes: HashMap<String, Result<CommandResult, String>>,
}

impl<H: Herdr> Herdr for TickPaneCache<'_, H> {
    fn call(
        &mut self,
        command: &herdr_argv::HerdrCommand,
        timeout: StdDuration,
    ) -> Result<CommandResult, RunnerError> {
        let workspace = match command.argv.as_slice() {
            [_, pane, list, flag, workspace]
                if pane == "pane" && list == "list" && flag == "--workspace" =>
            {
                workspace
            }
            _ => return self.herdr.call(command, timeout),
        };
        self.panes
            .entry(workspace.clone())
            .or_insert_with(|| {
                self.herdr
                    .call(command, timeout)
                    .map_err(|error| error.to_string())
            })
            .clone()
            .map_err(RunnerError::Refused)
    }
}

/// Prefer named agents on every eligible seat before recovering an unnamed
/// pane on the project's home seat. Claim recovery must not rename a backup
/// seat's already-named Nexus to the home seat's name.
fn tick_target<'a>(
    project: &Project,
    path: &Path,
    config: &'a Config,
    herdr: &mut impl Herdr,
    fleet: &FleetState,
    dry_run: bool,
) -> Result<Option<(&'a Account, NexusTarget)>, usize> {
    let short = project.short.as_deref().unwrap_or("");
    let seats = nexus_seat_order(config, project);
    for account in &seats {
        if find_orchestrator_agent(fleet, &project.name, path, &account.short, short).is_some() {
            return find_nexus_target(
                herdr,
                fleet,
                &project.name,
                path,
                &account.short,
                short,
                dry_run,
            )
            .map(|target| target.map(|target| (*account, target)));
        }
    }
    let mut candidates: Vec<(&Account, NexusTarget)> = Vec::new();
    for account in seats {
        if let Some(target) = find_nexus_target(
            herdr,
            fleet,
            &project.name,
            path,
            &account.short,
            short,
            true,
        )? {
            if !candidates
                .iter()
                .any(|(_, found)| found.live.pane_id == target.live.pane_id)
            {
                candidates.push((account, target));
            }
        }
    }
    if candidates.len() > 1 {
        return Err(candidates.len());
    }
    let Some((account, target)) = candidates.pop() else {
        return Ok(None);
    };
    if dry_run {
        return Ok(Some((account, target)));
    }
    find_nexus_target(
        herdr,
        fleet,
        &project.name,
        path,
        &account.short,
        short,
        false,
    )
    .map(|target| target.map(|target| (account, target)))
}

/// Finding 1 (critic-sweep-board.md), card `20261102-b-4f86db`: one
/// project's `--tick` outcome, mirroring `_sweep_tick_orchestrator`
/// (`cli.py:11281-11480`) as closely as this crate's existing primitives
/// allow. Finds the Nexus orchestrator by identity
/// ([`find_nexus_target`], the same lookup `start --reseed`
/// uses), reports `working`/`blocked`/`unknown` without reading the pane
/// at all (Herdr's own status is enough to rule those out), and otherwise
/// sends [`SWEEP_TICK_PROMPT`] through [`deliver_heartbeat`] — which
/// itself refuses (dialog/menu) rather than typing into a parked pane, and
/// never resends once Herdr has accepted the send. The shared vendor-dialog/
/// menu classifier also gates dry runs and reports picker episodes from
/// the same pane read. `dry_run` stops short of the send, the same posture
/// `_reconcile_and_reclaim`'s own `apply` flag already takes elsewhere in
/// this file.
///
/// `now` timestamps picker episodes in both the blocked and done/menu
/// branches, matching Python's `_sweep_tick_orchestrator`.
fn tick_outcome(
    project: &Project,
    path: &Path,
    config: &Config,
    herdr: &mut impl Herdr,
    dry_run: bool,
    timing: &Timing,
    now: OffsetDateTime,
) -> String {
    if config.nexus_account(&project.name).is_none() {
        return "skipped (no Nexus)".to_string();
    }
    let fleet = match FleetState::fetch(herdr, true) {
        Ok(fleet) => fleet,
        Err(_) => return "skipped (herdr unreachable)".to_string(),
    };
    let (account, target) = match tick_target(project, path, config, herdr, &fleet, dry_run) {
        Ok(Some(target)) => target,
        Ok(None) => return "skipped (no Nexus)".to_string(),
        Err(count) => return format!("skipped (no Nexus: {count} unnamed candidates)"),
    };
    let outcome = tick_live_outcome(
        project, config, herdr, account, &target, dry_run, timing, now,
    );
    format!("{outcome}{}", target.rename_note)
}

#[allow(clippy::too_many_arguments)]
fn tick_live_outcome(
    project: &Project,
    config: &Config,
    herdr: &mut impl Herdr,
    account: &Account,
    target: &NexusTarget,
    dry_run: bool,
    timing: &Timing,
    now: OffsetDateTime,
) -> String {
    let agent_name = &target.agent_name;
    let live = &target.live;
    let kind = account.kind.as_str();
    if live.is_working() {
        report_parked_nexus(project, config, &live.pane_id, None, now, !dry_run);
        return "skipped (working)".to_string();
    }
    if live.is_blocked() {
        report_blocked_picker(project, config, target, kind, herdr, now, !dry_run);
        return "skipped (blocked)".to_string();
    }
    if !live.is_ready_for_input() {
        return "skipped (unknown)".to_string();
    }
    let Ok(read) = herdr.call(
        &herdr_argv::agent_read(agent_name, Some("visible"), None),
        StdDuration::from_secs(30),
    ) else {
        return "skipped (unreadable)".to_string();
    };
    if !read.ok() || read.stdout.trim().is_empty() {
        return "skipped (unreadable)".to_string();
    }
    let reason = dialog_or_menu_reason(&read.stdout, kind);
    let parked = parked_prompt(&read.stdout, kind);
    let menu = reason.as_deref() == Some("menu");
    // A picker worded like a permission question reads as a dialog, not a menu.
    if menu || parked.as_deref() == Some(PICKER_PROMPT) {
        report_picker_text(project, config, target, kind, &read.stdout, now, !dry_run);
        return format!("skipped ({})", if menu { "menu" } else { "dialog" });
    }
    let pane = &live.pane_id;
    report_parked_nexus(project, config, pane, parked.as_deref(), now, !dry_run);
    // A login screen is a prompt only `parked_prompt` knows; never type there.
    if reason.is_some() || parked.is_some() {
        return "skipped (dialog)".to_string();
    }
    close_picker_episode(project, config, !dry_run);
    if dry_run {
        return "ticked".to_string();
    }
    match deliver_heartbeat(
        herdr,
        agent_name,
        &live.pane_id,
        SWEEP_TICK_PROMPT,
        kind,
        live.state_change_seq,
        timing,
    ) {
        Ok(Heartbeat::Landed) => "ticked".to_string(),
        Ok(Heartbeat::Unconfirmed { last_status }) => {
            format!("ticked (unconfirmed: still {last_status})")
        }
        Err(RunnerError::NeedsAttention { reason, .. }) => format!("skipped ({reason})"),
        Err(error) => format!("skipped ({error})"),
    }
}

/// `notify.HID_IDLE_AFTER_SECONDS`: the picker alert's own one-minute
/// presence threshold — distinct from `commands::presence`'s own
/// five-minute `PRESENCE_AWAY_AFTER_SECONDS`, which gates `multiverse
/// presence`'s "away" verdict, not this alert.
const PICKER_OPERATOR_IDLE_AFTER_SECONDS: f64 = 60.0;

/// `notify.picker_alert`'s own message body, verbatim (`notify.py:1576-1581`).
fn picker_alert_body(
    project_name: &str,
    question: &str,
    options: &[String],
    recommended: &str,
) -> String {
    let options_block = options
        .iter()
        .map(|option| format!("- {option}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Project: {project_name}\nQuestion: {question}\nOptions:\n\
         {options_block}\nRecommended option: {recommended}"
    )
}

/// `hashlib.sha256(key.encode("utf-8")).hexdigest()` — the activity
/// message's own stable id, so a retried post of the same episode is
/// idempotent against [`mv_state::activity::ProjectLog`]'s own
/// append-if-absent dedupe rather than landing twice.
fn picker_message_id(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The hub activity post half of `notify.picker_alert` (`notify.py:1583-
/// 1599`): `project_name -> "multiverse"`, gated on the same
/// `[activity.pairs]` permission `commands::activity::send` evaluates
/// before calling [`mv_state::activity::send_message`] itself — this
/// module has no CLI args to read that gate from, so it recomputes it off
/// `config.activity_pairs` directly. Any outcome short of `Sent`/
/// `AlreadySent` (an outright refusal, or an I/O error) is "not posted",
/// matching Python's own `except Exception: pass`.
fn post_picker_activity(
    config: &Config,
    hub_path: &Path,
    project_name: &str,
    key: &str,
    body: &str,
) -> bool {
    let may_send = config
        .activity_pairs
        .get(project_name)
        .is_some_and(|allowed| allowed.iter().any(|to| to == HUB_PROJECT_NAME));
    let hub_log = mv_state::activity::ProjectLog::open(HUB_PROJECT_NAME, hub_path);
    matches!(
        mv_state::activity::send_message(
            &hub_log,
            &picker_message_id(key),
            project_name,
            HUB_PROJECT_NAME,
            body,
            false,
            None,
            may_send,
            &mv_core::redact::redact_text,
        ),
        Ok(mv_state::activity::SendOutcome::Sent { .. }
            | mv_state::activity::SendOutcome::AlreadySent)
    )
}

/// The ntfy push half of `notify.picker_alert` (`notify.py:1601-1613`):
/// `priority="high"`, same as Python's own call — this is the ntfy header
/// value, not [`mv_state::notify::Priority`]'s cap-bypass flag (only the
/// literal `"urgent"` string bypasses the per-project cap in Python too,
/// so `"high"` takes the ordinary [`mv_state::notify::Priority::Normal`]
/// path here). Reuses `commands::notify`'s own topic/token resolution and
/// curl push rather than a second transport of its own. `true` covers both
/// `Sent` and `Queued` — Python's own `outcome in {"sent", "queued"}` —
/// since a queued copy still counts as this episode's one page.
///
/// `episode_key`/`episode_state` are set the same way Python's own
/// `picker_alert` call sets them (`notify.py:1605-1610`:
/// `episode_key=key, episode_state=str(_state_path(hub.path))`) — what
/// lets `mv_state::notify::flush` drop this exact alert, not resend it,
/// once the picker it was for has resolved (card `20261103-b-a2215b`). No
/// hub project configured leaves both `None`, matching every other
/// `notify_episodes` caller's "a config with no multiverse project has
/// nowhere to keep this state" posture — this send then falls back to an
/// ordinary, never-stale one rather than failing outright.
fn push_picker_ntfy(config: &Config, project_name: &str, key: &str, body: &str) -> bool {
    let state_dir = state_dir_from_config(&config.source_path);
    let topic = super::notify::resolve_topic(&config.source_path);
    let token = super::notify::resolve_token(&config.source_path);
    let episode_state = config
        .projects
        .get(HUB_PROJECT_NAME)
        .and_then(project_path)
        .map(|hub_path| {
            mv_state::notify_episodes::state_path(hub_path)
                .to_string_lossy()
                .into_owned()
        });
    let record = mv_state::notify::QueuedNotification {
        project: project_name.to_string(),
        title: format!("multiverse: {project_name} picker waiting"),
        message: body.to_string(),
        priority: "high".to_string(),
        dedup_key: Some(key.to_string()),
        queued_at: mv_core::time::now_stamp(),
        kind: None,
        subject: None,
        tags: Vec::new(),
        episode_key: Some(key.to_string()),
        episode_state,
        extra: Default::default(),
    };
    mv_state::notify::send(
        &state_dir,
        &record,
        mv_state::notify::Priority::Normal,
        &mut |record| {
            let delivery = super::notify::deliver_recorded(
                &state_dir,
                topic.as_deref(),
                token.as_deref(),
                record,
                "high",
                &[],
            );
            super::notify::accepted_or_named(&delivery)
        },
    )
    .is_ok_and(|result| !matches!(result.outcome, mv_state::notify::Outcome::Suppressed))
}

/// Card `20261103-b-15d3ca`: the rest of Python's `_report_blocked_picker`
/// (`cli.py:11174-11207`) — [`mv_state::notify_episodes::
/// report_and_alert_picker_episode`]'s own hub activity post and ntfy push,
/// plus the operator-idle presence gate (`cli.py:11093-11108`) that
/// decides whether either ever fires. Reads `agent_name`'s own pane and
/// opens/extends/closes its picker episode in the hub project's
/// [`mv_state::notify_episodes`] table exactly as the prior port (card
/// `20261103-b-c5d832`) did. A failed read (Herdr error, or a non-`ok`
/// result) leaves any open episode untouched, exactly as Python's own
/// `try/except` around that read does — a read failure says nothing about
/// whether the picker is still there. No hub project configured is a
/// silent no-op, the same posture every `notify_episodes` caller takes
/// (`notify.py`'s own `picker_alert`: "a config with no multiverse project
/// has nowhere to keep this state").
///
/// `apply` is `!dry_run` at the one call site below — `_sweep_tick_
/// orchestrator`'s own `apply` parameter, threaded through
/// `_detect_and_report_picker`'s `operator_idle = idle() if apply ... else
/// False` and into `picker_alert`'s/`close_picker_episode`'s own
/// `dry_run=not apply`. A dry run still reads the pane and still computes
/// what the episode table *would* say, but persists nothing and never
/// pages — matching every other `--dry-run` leg in this file.
///
/// Does not touch the returned tick outcome at all — see this file's own
/// module doc for why that is deliberate, not an oversight.
fn report_blocked_picker(
    project: &Project,
    config: &Config,
    target: &NexusTarget,
    kind: &str,
    herdr: &mut impl Herdr,
    now: OffsetDateTime,
    apply: bool,
) {
    let Some(hub) = config.projects.get(HUB_PROJECT_NAME) else {
        return;
    };
    if project_path(hub).is_none() {
        return;
    }
    let Ok(read) = herdr.call(
        &herdr_argv::agent_read(&target.agent_name, Some("visible"), None),
        StdDuration::from_secs(30),
    ) else {
        return;
    };
    if !read.ok() {
        return;
    }
    report_picker_text(project, config, target, kind, &read.stdout, now, apply);
}

fn close_picker_episode(project: &Project, config: &Config, apply: bool) {
    if let Some(hub_path) = config.projects.get(HUB_PROJECT_NAME).and_then(project_path) {
        mv_state::notify_episodes::close_picker_episode_on_disk(hub_path, &project.name, apply);
    }
}

/// Report from the already-read text so a done/menu picker is never
/// re-read between classification and episode bookkeeping. A vendor's own
/// prompt can read as a picker too: [`report_parked_nexus`] mails the hub
/// about it, and this report only pages the operator.
fn report_picker_text(
    project: &Project,
    config: &Config,
    target: &NexusTarget,
    kind: &str,
    text: &str,
    now: OffsetDateTime,
    apply: bool,
) {
    report_picker_text_with(project, config, target, kind, text, now, apply, || {
        super::presence::hid_idle_seconds()
            .is_some_and(|seconds| seconds >= PICKER_OPERATOR_IDLE_AFTER_SECONDS)
    });
}

/// [`report_picker_text`] with the operator-idle probe passed in.
#[allow(clippy::too_many_arguments)]
fn report_picker_text_with(
    project: &Project,
    config: &Config,
    target: &NexusTarget,
    kind: &str,
    text: &str,
    now: OffsetDateTime,
    apply: bool,
    operator_is_idle: impl FnOnce() -> bool,
) {
    let Some(hub_path) = config.projects.get(HUB_PROJECT_NAME).and_then(project_path) else {
        return;
    };
    let parked = parked_prompt(text, kind);
    let mailed_as_parked = project.name != HUB_PROJECT_NAME
        && parked
            .as_deref()
            .is_some_and(|prompt| prompt != PICKER_PROMPT);
    let picker = parse_orchestrator_picker(text);
    let pane = &target.live.pane_id;
    match parked.as_deref() {
        // Blocked on a screen nothing here recognises: no news either way.
        None => {}
        Some(PICKER_PROMPT) if picker.is_some() => {
            report_parked_nexus(project, config, pane, None, now, apply);
        }
        prompt => report_parked_nexus(project, config, pane, prompt, now, apply),
    }
    match picker {
        Some((question, options, recommended)) => {
            let operator_idle = apply && operator_is_idle();
            let body = picker_alert_body(&project.name, &question, &options, &recommended);
            let key = mv_state::notify_episodes::picker_key(&project.name, &question);
            mv_state::notify_episodes::report_and_alert_picker_episode(
                hub_path,
                &project.name,
                &question,
                now,
                apply,
                operator_idle,
                || {
                    mailed_as_parked
                        || post_picker_activity(config, hub_path, &project.name, &key, &body)
                },
                || push_picker_ntfy(config, &project.name, &key, &body),
            );
        }
        None => {
            mv_state::notify_episodes::close_picker_episode_on_disk(hub_path, &project.name, apply);
        }
    }
}

/// `cli.PICKER_TAIL_LINES`: only the pane's last few non-blank lines are
/// ever considered a picker menu.
const PICKER_TAIL_LINES: usize = 30;

/// `cli._PICKER_POINTERS`, verbatim.
const PICKER_POINTERS: [&str; 4] = ["❯", "›", ">", "»"];

fn starts_with_any(text: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| text.starts_with(prefix))
}

/// `cli._PICKER_NUMBER_RE.match`: `^\s*(\d+)[.)]\s+(?P<option>.+?)\s*$`.
/// Returns the trimmed option text when `line` is a numbered row.
fn picker_numbered_option(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let digits_len = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if digits_len == 0 {
        return None;
    }
    let mut rest = trimmed[digits_len..].chars();
    let separator = rest.next()?;
    if separator != '.' && separator != ')' {
        return None;
    }
    let after_separator = rest.as_str();
    if after_separator == after_separator.trim_start() {
        // `\s+` requires at least one whitespace char right after the
        // separator.
        return None;
    }
    let option = after_separator.trim();
    if option.is_empty() {
        None
    } else {
        Some(option)
    }
}

/// `cli._PICKER_RECOMMENDED_RE`: `\s+\((?:recommended|default)\)\s*$`,
/// case-insensitive. Returns `(text with the marker and its leading
/// whitespace removed, whether a marker was found)` — `candidate`
/// unchanged when there is none, matching `re.sub`'s own no-op on no
/// match.
fn strip_recommended_marker(candidate: &str) -> (String, bool) {
    let right_trimmed = candidate.trim_end();
    for marker in ["(recommended)", "(default)"] {
        if let Some(marker_start) = right_trimmed.len().checked_sub(marker.len()) {
            if right_trimmed.is_char_boundary(marker_start)
                && right_trimmed[marker_start..].eq_ignore_ascii_case(marker)
            {
                let before = &right_trimmed[..marker_start];
                if before.ends_with(char::is_whitespace) {
                    return (before.trim_end().to_string(), true);
                }
            }
        }
    }
    (candidate.to_string(), false)
}

/// `cli._is_picker_free_text_option`: whether `candidate` is Claude's
/// free-text entry row (`"Type something…"`/`"‹Type something else›"`),
/// not a real option.
fn is_picker_free_text_option(candidate: &str) -> bool {
    candidate
        .trim_matches(|c| c == '‹' || c == '›' || c == ' ')
        .trim()
        .to_lowercase()
        .starts_with("type something")
}

/// `cli._parse_orchestrator_picker` (`cli.py:10974-11069`), verbatim —
/// extract a question, its options, and the recommended one from an
/// `AskUserQuestion` picker's pane text. `None` when the tail of `text`
/// does not look like one (too few non-footer lines, no question line
/// found, or fewer than two real options survive both the main parse and
/// the compact-picker fallback). `pub(crate)` so `pickers` lists the same
/// menus sweep already classifies.
pub(crate) fn parse_orchestrator_picker(text: &str) -> Option<(String, Vec<String>, String)> {
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    if lines.len() > PICKER_TAIL_LINES {
        lines = lines.split_off(lines.len() - PICKER_TAIL_LINES);
    }
    let footer = lines
        .iter()
        .position(|line| {
            let lower = line.to_lowercase();
            DIALOG_MENU_MARKERS
                .iter()
                .any(|marker| lower.contains(marker))
        })
        .unwrap_or(lines.len());
    let menu = &lines[..footer];
    if menu.len() < 3 {
        return None;
    }

    let mut question_index: Option<usize> = None;
    let mut question = String::new();
    for (index, &line) in menu.iter().enumerate() {
        let candidate = line.trim_start_matches(['?', '？', ' ']).trim();
        if starts_with_any(line, &["?", "？"]) && !candidate.is_empty() {
            question_index = Some(index);
            question = candidate.to_string();
        } else if line.contains('?') && !starts_with_any(line, &PICKER_POINTERS) {
            question_index = Some(index);
            question = line.to_string();
        } else if line.to_lowercase().starts_with("question:") {
            question_index = Some(index);
            question = line
                .split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or("")
                .trim()
                .to_string();
        }
    }
    let question_index = question_index?;
    if question.is_empty() {
        return None;
    }

    // The question line may wrap across one or more prior plain-text
    // lines (none of them a pointer, numbered option, or bullet) — walk
    // back to where the wrap starts and rejoin them into `question` below.
    let mut wrap_start = question_index;
    while wrap_start > 0 {
        let prior = menu[wrap_start - 1];
        if starts_with_any(prior, &PICKER_POINTERS)
            || picker_numbered_option(prior).is_some()
            || starts_with_any(prior, &["-", "•"])
        {
            break;
        }
        wrap_start -= 1;
    }
    if wrap_start < question_index {
        let mut parts: Vec<&str> = menu[wrap_start..question_index].to_vec();
        parts.push(&question);
        question = parts.join(" ");
    }
    question = question.split_whitespace().collect::<Vec<_>>().join(" ");

    let mut options: Vec<String> = Vec::new();
    let mut recommended: Option<String> = None;
    for &line in &menu[question_index + 1..] {
        let selected = starts_with_any(line, &PICKER_POINTERS);
        let mut candidate = line
            .trim_start_matches(|c| "❯›>» ".contains(c))
            .trim()
            .to_string();
        let numbered = picker_numbered_option(&candidate).map(str::to_string);
        if let Some(option) = &numbered {
            candidate = option.trim().to_string();
        }
        let (stripped, marked_recommended) = strip_recommended_marker(&candidate);
        candidate = stripped;
        if candidate.is_empty() {
            continue;
        }
        let folded = candidate.to_lowercase();
        if folded == "options:" || folded == "answers:" {
            continue;
        }
        if folded.starts_with("recommended:") {
            recommended = Some(
                candidate
                    .split_once(':')
                    .map(|(_, rest)| rest)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            );
            continue;
        }
        if folded.starts_with("question:") || folded.starts_with("answer:") {
            continue;
        }
        if is_picker_free_text_option(&candidate) {
            continue;
        }
        if marked_recommended || (selected && recommended.is_none()) {
            recommended = Some(candidate.clone());
        }
        if starts_with_any(line, &PICKER_POINTERS)
            || numbered.is_some()
            || starts_with_any(line, &["-", "•"])
        {
            candidate = candidate
                .trim_start_matches(|c| "-• ".contains(c))
                .trim()
                .to_string();
            options.push(candidate);
        }
    }

    if options.len() < 2 {
        options = menu[question_index + 1..]
            .iter()
            .filter(|line| {
                !line.is_empty()
                    && !{
                        let lower = line.to_lowercase();
                        DIALOG_MENU_MARKERS
                            .iter()
                            .any(|marker| lower.contains(marker))
                    }
                    && !is_picker_free_text_option(
                        line.trim_start_matches(|c| "❯›>» -•".contains(c)).trim(),
                    )
            })
            .map(|line| line.to_string())
            .collect();
        recommended = options.first().cloned();
    }
    if options.len() < 2 {
        return None;
    }
    let recommended = match recommended {
        Some(value) if !value.is_empty() => value,
        _ => options[0].clone(),
    };
    Some((question, options, recommended))
}

/// Card `20261103-b-bb7230` (leg 2 of this module's own "not ported"
/// list): `cli._sweep_tick_gauge`, the opportunistic quota-gauge read off
/// this project's own orchestrator pane — the passive counterpart, for a
/// pane that is *started* rather than dispatched, to the dispatch path's
/// own gauge capture. Returns the single global interactive account's own
/// `(pool, Gauge)` when there is one to read; `None` covers every
/// "nothing to show" case Python's own function does (no interactive
/// account at all — this checkout, like Python, allows at most one,
/// enforced by `mv_config::load`'s own `validate_interactive_seats` — no
/// gauge reader for that account's `kind`, no live orchestrator pane for
/// *this* project, or a pane read that came back empty or gauge-less).
///
/// Reuses the exact same orchestrator-by-identity lookup `tick_outcome`
/// above makes ([`FleetState::orchestrator_agent`]) rather than threading
/// a shared fetch through both — this crate's own per-call `FleetState::
/// fetch` is already the convention `tick_outcome` itself uses, and no
/// existing `sweep-*` conformance scenario configures an interactive
/// account, so this adds no Herdr call to any pinned transcript.
fn tick_gauge(
    project: &Project,
    path: &Path,
    config: &Config,
    herdr: &mut impl Herdr,
) -> Option<(String, mv_engine::limits::Gauge)> {
    // Card `20261130-b-f39dae` slice 4: the Nexus may sit on a backup
    // seat after a quota resume; read whichever seat holds it.
    let seats: Vec<&Account> = nexus_seat_order(config, project)
        .into_iter()
        .filter(|account| {
            account.usage.is_none() && mv_engine::limits::has_gauge_reader(&account.kind)
        })
        .collect();
    if seats.is_empty() {
        return None;
    }
    let fleet = FleetState::fetch(herdr, true).ok()?;
    // Preview recovery here; the heartbeat owns and reports the rename.
    let (account, target) = tick_target(project, path, config, herdr, &fleet, true).ok()??;
    if account.usage.is_some() || !mv_engine::limits::has_gauge_reader(&account.kind) {
        return None;
    }
    let agent_name = target.agent_name;
    let gauge = mv_engine::limits::sweep_tick_gauge(herdr, &agent_name, &account.kind)?;
    Some((account.pool.clone(), gauge))
}

/// Finding 4 (part 2 of `converge_stale`): the reviewer-over-timeout
/// report line (`cli.py:12860-12881`) — a live (pane still listed),
/// not-yet-recorded Critic task past `[review_policy].timeout_minutes`
/// since it was last known to be running. Mirrors Python's own
/// `t.state in (RUNNING, STALLED)` with the one simplification this
/// crate's task model already makes elsewhere in this file (no ported
/// STALLED/startup-grace distinction): "still has an open pane" stands in
/// for both. `None` when nothing is overdue.
fn reviewer_over_timeout_from_tasks(
    tasks: &[mv_state::tasks::SweepTask],
    timeout_minutes: u32,
    now: OffsetDateTime,
    agents: &mut impl AgentPanes,
) -> Option<String> {
    let limit = time::Duration::minutes(i64::from(timeout_minutes));
    // Find every not-yet-recorded Critic past the timeout by dispatch
    // time alone *before* ever asking Herdr for a listing: every pinned
    // `sweep-*` conformance transcript scripts an exact Herdr call count,
    // and the overwhelming common case (no overdue Critic at all) must
    // add no call beyond what `sweep_project` already made this pass.
    let mut candidates: Vec<&mv_state::tasks::SweepTask> = tasks
        .iter()
        .filter(|task| task.role == "reviewer" && !task.recorded)
        .filter(|task| {
            task.started_at
                .or(task.dispatched_at)
                .is_some_and(|last_seen| now - last_seen > limit)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let live = agents.list_checked().unwrap_or_default();
    candidates.retain(|task| task.own_agent(&live).is_some());
    let mut overdue: Vec<String> = candidates
        .iter()
        .map(|task| {
            let last_seen = task
                .started_at
                .or(task.dispatched_at)
                .expect("filtered to Some above");
            format!(
                "{} ({})",
                task.task_id,
                mv_state::tasks::format_elapsed(now - last_seen)
            )
        })
        .collect();
    overdue.sort();
    if overdue.is_empty() {
        None
    } else {
        Some(overdue.join(", "))
    }
}

/// Card `20261103-fixer-2faef1` finding 1: `matched` comes from `mail_index`,
/// loaded once before this pass's per-project loop (so eight holders do not
/// re-parse the same eight logs) — but `holder_log` can have moved on since
/// that load, closed by a concurrent `multiverse reply`/`close_ask` landing
/// while an earlier project in this same pass was still being swept.
/// `close_ask` itself never re-checks, so writing straight from the stale
/// `matched` list would append a second, spurious close. Re-reads
/// `holder_log` fresh for each item immediately before writing it, and
/// returns only the asks this call actually closed, so the printed line
/// matches what was written.
fn close_still_open_unlinked_replies(
    holder_log: &mv_state::activity::ProjectLog,
    matched: Vec<mv_state::activity::UnlinkedReply>,
) -> Vec<mv_state::activity::UnlinkedReply> {
    let mut closed = Vec::new();
    for item in matched {
        if mv_state::activity::is_closed(holder_log, item.ask.seq).unwrap_or(false) {
            continue;
        }
        let _ = mv_state::activity::close_ask(
            holder_log,
            item.ask.seq,
            &format!(
                "answered by unlinked send #{} to {}",
                item.answer.seq, item.ask.from_project
            ),
            &|s: &str| s.to_string(),
        );
        closed.push(item);
    }
    closed
}

/// Reuse the sweep's initial roster to recognize a named Nexus before
/// fetching recovery facts for a tick or gauge. Like Python's
/// `_orchestrator_agent_of`, a name must match exactly once; accept legacy
/// `orch` names as well as the current `nexu` names during the cutover.
fn orchestrator_listed(
    project: &Project,
    config: &Config,
    live: &[mv_state::tasks::LiveAgentStatus],
) -> bool {
    listed_nexus_seat(project, config, live).is_some()
}

/// Whether `tasks_snapshot` (below) must re-read the log rather than reuse
/// this pass's in-memory `tasks`. Card `20261103-fixer-2faef1` finding 3:
/// `report`'s four counters name every write `sweep_project` itself can
/// make, but the nudge leg that runs between the snapshot and this check
/// writes too — a stuck-resume escalation's `record_stranded_closure`
/// (`sweep_nudges.rs:519`) appends `event=result status=failed` on a pass
/// where all four of `report`'s counters stay zero. Card `20261117-b-b2d49a`:
/// `cap_long_running_lanes`'s own escalation leg (`sweep_nudges.rs:814`)
/// writes through the same `record_stranded_closure`, on the same gap, so
/// its `failed` outcomes need the same check as `resume`'s.
fn tasks_snapshot_needs_reread(
    report: &mv_state::tasks::SweepReport,
    nudges: &mv_engine::sweep_nudges::NudgeOutcome,
) -> bool {
    report.recorded > 0
        || report.expired > 0
        || report.reclaimed > 0
        || !report.superseded.is_empty()
        || nudges.resume.iter().any(|r| r.failed)
        || nudges.cap.iter().any(|r| r.failed)
}

/// Composer-hold fragments for one project's summary line (card
/// `20261115-b-bfadda`): the Enter-or-would-Enter outcomes from
/// [`mv_engine::sweep_nudges::NudgeOutcome::composer`], then the
/// report-only [`mv_engine::sweep_nudges::NudgeOutcome::unsubmitted_composer`]
/// strings verbatim. Same visibility as the finish/resume/cap blocks in
/// [`run_with`]: dry-run and halt preview an unsent hold as "would", a
/// real send prints "submitted", and a failed send is omitted.
fn composer_hold_notes(
    nudges: &mv_engine::sweep_nudges::NudgeOutcome,
    dry_run: bool,
    halted: bool,
) -> Vec<String> {
    let visible_as = |sent: bool| dry_run || halted || sent;
    let mut notes = Vec::new();
    let mut submitted_ids: Vec<&str> = nudges
        .composer
        .iter()
        .filter(|hold| visible_as(hold.sent))
        .map(|hold| hold.task_id.as_str())
        .collect();
    submitted_ids.sort_unstable();
    if !submitted_ids.is_empty() {
        let label = if dry_run || halted {
            "would submit composer"
        } else {
            "submitted composer"
        };
        notes.push(format!("{label}: {}", submitted_ids.join(", ")));
    }
    for note in &nudges.unsubmitted_composer {
        notes.push(note.clone());
    }
    notes
}

/// Stall-wake fragment for one project's summary line (card
/// `20261122-b-3acaeb`): [`mv_engine::sweep_nudges::NudgeOutcome::stall_wake`]
/// as `woke stalled: <ids>`, or `would wake stalled: <ids>` under dry-run
/// or halt. Same visibility as the finish/resume/cap blocks in
/// [`run_with`]: a failed send is omitted.
fn stall_wake_notes(
    nudges: &mv_engine::sweep_nudges::NudgeOutcome,
    dry_run: bool,
    halted: bool,
) -> Vec<String> {
    let visible_as = |sent: bool| dry_run || halted || sent;
    let mut woke_ids: Vec<&str> = nudges
        .stall_wake
        .iter()
        .filter(|wake| visible_as(wake.sent))
        .map(|wake| wake.task_id.as_str())
        .collect();
    woke_ids.sort_unstable();
    if woke_ids.is_empty() {
        return Vec::new();
    }
    let label = if dry_run || halted {
        "would wake stalled"
    } else {
        "woke stalled"
    };
    vec![format!("{label}: {}", woke_ids.join(", "))]
}

/// One AWAITING dispatch whose pane was parked on a trust dialog and is
/// now an idle composer (card `20261122-b-19f279`). `sent` is true only
/// when this pass actually handed the brief to the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustRedeliver {
    pub task_id: String,
    pub pane: String,
    pub sent: bool,
    /// Why this pass sent nothing although the brief was due: its input line
    /// holds text. The next pass tries again.
    pub held: Option<String>,
}

const TRUST_DIALOG_EVIDENCE: &str = "reason: needs-attention:trust-dialog";
const TRUST_DIALOG_REASON: &str = "trust dialog";

/// Re-deliver a brief that dispatch never sent because readiness ran out
/// while the pane was still on a folder-trust dialog. Candidates:
/// `event=dispatch`, no `event=started`, evidence tagged
/// `needs-attention:trust-dialog`, a live pane that no longer shows that
/// dialog and is idle at a composer. At most once per task: a successful
/// send appends `event=started`, so a later pass never matches. `apply`
/// is the pass's write mode (`sweep` without `--dry-run`, `tasks
/// --reconcile` without `--read-only`); a read-only pass still names the
/// candidate (`sent: false`) so the caller can report "would re-deliver".
#[allow(clippy::too_many_arguments)]
pub(crate) fn redeliver_cleared_trust_dialogs(
    root: &Path,
    tasks: &[SweepTask],
    live: Option<&[LiveAgentStatus]>,
    config: Option<&Config>,
    apply: bool,
    only_task: Option<&str>,
    herdr: &mut impl Herdr,
    timing: &Timing,
) -> Vec<TrustRedeliver> {
    let Some(live) = live else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    for task in tasks {
        if let Some(only) = only_task {
            if task.task_id != only {
                continue;
            }
        }
        if !trust_redeliver_candidate(root, task, live) {
            continue;
        }
        let pane = task.pane.as_deref().expect("candidate required a pane");
        let agent = task.agent.as_deref().expect("candidate required an agent");
        let kind = account_kind(config, task.account.as_deref());
        let Some(text) = read_pane_visible(herdr, pane) else {
            continue;
        };
        if attention_reason(&text) == Some(TRUST_DIALOG_REASON)
            || dialog_or_menu_reason(&text, kind).is_some()
        {
            continue;
        }
        let Some(brief) = task_brief_path(root, task) else {
            continue;
        };
        if !apply {
            actions.push(TrustRedeliver {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                held: None,
            });
            continue;
        }
        // Card `20261207-b-c5c711`: confirm against the agent's sequence
        // right now, not zero — an old nonzero sequence must never read as
        // this brief landing. An unreadable agent is left for a later pass.
        let Some((_, baseline_seq)) = agent_snapshot(herdr, agent, pane) else {
            continue;
        };
        let prompt = dispatch_brief_prompt(&brief);
        match deliver_brief_to(herdr, agent, pane, &prompt, kind, baseline_seq, timing) {
            Ok(()) => {
                let when = mv_core::time::now_stamp();
                let line = format!("{when}\tevent=started\ttask={}\tpane={pane}", task.task_id);
                if let Err(error) = mv_state::log::with_lock_retry(|| {
                    mv_state::log::ProjectLog::new(root).append(&line)
                }) {
                    eprintln!(
                        "warning: {error}; did not record event=started for {}",
                        task.task_id
                    );
                }
                actions.push(TrustRedeliver {
                    task_id: task.task_id.clone(),
                    pane: pane.to_string(),
                    sent: true,
                    held: None,
                });
            }
            Err(RunnerError::NeedsAttention { reason, .. }) => {
                actions.push(TrustRedeliver {
                    task_id: task.task_id.clone(),
                    pane: pane.to_string(),
                    sent: false,
                    held: Some(reason),
                });
            }
            Err(_) => {}
        }
    }
    actions
}

/// Sweep / `tasks --reconcile` summary fragment. A write pass names only
/// the tasks whose brief actually went out; a dry-run / `--read-only`
/// pass names every candidate as "would re-deliver". A brief that was due
/// but held back is named with the reason.
pub(crate) fn trust_redeliver_notes(actions: &[TrustRedeliver], dry_run: bool) -> Vec<String> {
    let mut ids: Vec<&str> = actions
        .iter()
        .filter(|action| dry_run || action.sent)
        .map(|action| action.task_id.as_str())
        .collect();
    ids.sort_unstable();
    let label = if dry_run {
        "would re-deliver"
    } else {
        "re-delivered"
    };
    let mut notes = Vec::new();
    if !ids.is_empty() {
        notes.push(format!("{label}: {}", ids.join(", ")));
    }
    notes.extend(actions.iter().filter_map(|action| {
        let reason = action.held.as_deref()?;
        Some(format!("not re-delivered: {} ({reason})", action.task_id))
    }));
    notes
}

fn trust_redeliver_candidate(root: &Path, task: &SweepTask, live: &[LiveAgentStatus]) -> bool {
    if task.recorded || task.started_at.is_some() || task.file_status.is_some() {
        return false;
    }
    if task.dispatched_at.is_none() {
        return false;
    }
    let Some(pane) = task.pane.as_deref() else {
        return false;
    };
    let Some(agent) = task.agent.as_deref() else {
        return false;
    };
    if !trust_dialog_evidence(root, &task.task_id) {
        return false;
    }
    live.iter().any(|current| {
        current.pane_id == pane
            && current.name.as_deref() == Some(agent)
            && current.status.is_some_and(AgentState::is_ready_for_input)
    })
}

pub(super) fn trust_dialog_evidence(root: &Path, task_id: &str) -> bool {
    let path = mv_core::path::join(root, ".multiverse/evidence")
        .join(format!("{task_id}-failed-to-start.txt"));
    std::fs::read_to_string(path).is_ok_and(|text| {
        text.lines()
            .next()
            .is_some_and(|line| line.trim() == TRUST_DIALOG_EVIDENCE)
    })
}

fn task_brief_path(root: &Path, task: &SweepTask) -> Option<PathBuf> {
    let lane = lane_task_id(task);
    let worktree = mv_core::path::join(
        &mv_core::path::join(root, ".multiverse/worktrees").join(lane),
        ".multiverse/tasks",
    )
    .join(&task.task_id)
    .join("brief.md");
    if worktree.is_file() {
        return Some(worktree);
    }
    let main = mv_core::path::join(root, ".multiverse/tasks")
        .join(&task.task_id)
        .join("brief.md");
    main.is_file().then_some(main)
}

fn dispatch_brief_prompt(brief: &Path) -> String {
    format!(
        "Read `{}` and execute it. Follow its write scope exactly. Write your findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
        brief.display(),
        brief.with_file_name("result.md").display(),
        brief.with_file_name("status").display(),
    )
}

pub(super) fn account_kind<'a>(config: Option<&'a Config>, account: Option<&str>) -> &'a str {
    config
        .and_then(|config| account.and_then(|name| config.accounts.get(name)))
        .map(|account| account.kind.as_str())
        .unwrap_or("")
}

fn read_pane_visible(herdr: &mut impl Herdr, pane: &str) -> Option<String> {
    let result = herdr
        .call(
            &herdr_argv::pane_read(pane, Some("visible"), None),
            StdDuration::from_secs(30),
        )
        .ok()?;
    let text = result.stdout;
    (!text.trim().is_empty()).then_some(text)
}

// --- quota park (card `20261130-b-f39dae`, slices 3 and 4) ----------------
//
// The Nexus quota park. Every `--tick` that is not halted, not
// `MULTIVERSE_READ_ONLY`, folds each `kind = "claude"` pool's statusLine
// sidecar into the gauge store (card `20261203-b-dca169`), then reads the
// pool each live Nexus runs on — the interactive seat `start` uses, or the
// seat a quota resume put it on — and, when that pool's weekly window is
// fresh and at or above `quota_wrap_percent_used`, asks the project to
// wrap: sidecar `quota-pending` plus
// [`mv_engine::nexus_seed::quota_wrap_prompt`] through `down`'s own
// delivery path, and a [`QuotaPark`] record of the pool, seat and reset
// clock. Later ticks close a `quota-wrapped` project once its agents
// settle, and write a stub `PASSDOWN.md` for one still `quota-pending`
// after [`QUOTA_PENDING_TIMEOUT`]. A `quota-wrapped` project whose
// workspace is closed is resumed (slice 4) through `start`'s own launch
// path ([`super::start::start_on_seat`]), so the seed's resume hook runs:
// back on its own seat once the park's reset clock has passed (or a fresh
// reading taken after the park is below the threshold), otherwise
// immediately on the first healthy `quota_backup_accounts` seat. The
// resume is tracked across ticks until the Nexus writes `up`, and a
// resumed pool is not parked again until a reading taken after the park's
// reset clock (or, with no clock, [`QUOTA_REARM_COOLDOWN`] after the
// resume) is over the threshold. No halt, no dispatch refusal, no host
// timer: those are other slices. A missing or stale gauge never parks
// anything.

/// How long a project may stay `quota-pending` (measured from the
/// sidecar's own mtime, which this pass never rewrites while pending)
/// before the tick writes a stub `PASSDOWN.md` and `quota-wrapped` for it.
const QUOTA_PENDING_TIMEOUT: StdDuration = StdDuration::from_secs(30 * 60);

/// After a resume whose park had no reset clock, how long the resumed pool
/// is exempt from a fresh park (design "Failure modes": resume loop).
const QUOTA_REARM_COOLDOWN: time::Duration = time::Duration::minutes(60);

/// The label a Claude gauge's weekly window carries, from either the pane
/// banner ([`mv_engine::limits::read_gauge`]) or the statusLine sidecar
/// ([`mv_engine::limits::claude_statusline_gauge`]). The weekly window is
/// the only one that parks a project.
const QUOTA_WEEKLY_LABEL: &str = "weekly limit";

/// The five-hour window's label. At or above the threshold it notifies,
/// never parks (operator decision 3 on card `20261130-b-f39dae`).
const QUOTA_SESSION_LABEL: &str = "session limit";

/// One fresh gauge window, as percent used.
struct QuotaWindow {
    percent_used: f64,
    resets_at: Option<String>,
    observed_at: OffsetDateTime,
}

/// `entry`'s window labelled `label` (primary or secondary), when it is
/// fresh by the same rule `accounts` uses
/// ([`super::accounts::gauge_is_stale`]: a passed `resets_at`, or an
/// `observed_at` six hours old). An entry with no `observed_at` is never
/// fresh here: a quota park must not act on a reading it cannot date.
fn quota_window(entry: &GaugeEntry, label: &str, now: OffsetDateTime) -> Option<QuotaWindow> {
    let parse = mv_engine::breaker::parse_stored_timestamp;
    let observed_at = entry.observed_at.as_deref().and_then(parse)?;
    let (left, resets_at, minutes) = [
        (
            &entry.label,
            entry.percent_left,
            &entry.resets_at,
            entry.window_minutes,
        ),
        (
            &entry.label_secondary,
            entry.percent_left_secondary,
            &entry.resets_at_secondary,
            entry.window_minutes_secondary,
        ),
    ]
    .into_iter()
    .find(|(window, ..)| window.as_deref() == Some(label))
    .map(|(_, left, resets_at, minutes)| (left, resets_at, minutes))?;
    let left = left?;
    let reset_at = resets_at.as_deref().and_then(parse);
    if super::accounts::gauge_is_stale(reset_at, Some(observed_at), minutes, now) {
        return None;
    }
    Some(QuotaWindow {
        percent_used: (100.0 - left).clamp(0.0, 100.0),
        resets_at: resets_at.clone(),
        observed_at,
    })
}

/// `entry`'s stored weekly reset clock, past or future, fresh or not.
fn weekly_clock(entry: Option<&GaugeEntry>) -> Option<String> {
    let entry = entry?;
    [
        (&entry.label, &entry.resets_at),
        (&entry.label_secondary, &entry.resets_at_secondary),
    ]
    .into_iter()
    .find(|(window, _)| window.as_deref() == Some(QUOTA_WEEKLY_LABEL))
    .and_then(|(_, clock)| clock.clone())
}

/// `entry`'s weekly reset clock when it is still ahead of `now`, fresh or
/// not — the stub `PASSDOWN.md`'s `resets_at`, which outlives the six-hour
/// freshness window a park decision needs.
fn weekly_reset_clock(entry: Option<&GaugeEntry>, now: OffsetDateTime) -> Option<String> {
    weekly_clock(entry).filter(|clock| {
        mv_engine::breaker::parse_stored_timestamp(clock).is_some_and(|at| at > now)
    })
}

/// Card `20261203-b-dca169`: fold every `kind = "claude"` pool's statusLine
/// sidecar into `gauges` (the store as this pass sees it) and, when
/// `apply`, into the store itself through
/// [`mv_engine::limits::record_claude_statusline`] — the same reading
/// `accounts` records, so DRAINING and dispatch selection stop depending on
/// someone running `accounts`.
fn fold_claude_sidecars(config: &Config, state_dir: &Path, gauges: &mut GaugeMap, apply: bool) {
    let mut pools: Vec<&str> = config
        .accounts
        .values()
        .filter(|account| account.usage.is_none() && account.kind == "claude")
        .map(|account| account.pool.as_str())
        .collect();
    pools.sort_unstable();
    pools.dedup();
    for pool in pools {
        let Some(reading) = mv_engine::usage::read_claude_usage_sidecar(state_dir, pool) else {
            continue;
        };
        if apply {
            mv_engine::limits::record_claude_statusline(state_dir, pool, &reading);
        }
        if let Some(entry) = mv_engine::limits::claude_statusline_gauge(&reading, gauges.get(pool))
        {
            gauges.insert(pool.to_owned(), entry);
        }
    }
}

/// Card `20261204-b-0fe31d`: fold every `kind = "grok"` / `vendor = "grok"`
/// pool's fresh seat-usage reading into `gauges` (and into the store when
/// `apply`) so [`quota_window`] sees grok weekly readings without waiting on
/// `accounts`.
fn fold_grok_gauges(
    config: &Config,
    state_dir: &Path,
    gauges: &mut GaugeMap,
    apply: bool,
    now: OffsetDateTime,
) {
    let mut grok_accounts: Vec<&Account> = config
        .accounts
        .values()
        .filter(|account| {
            account.usage.is_none() && (account.kind == "grok" || account.vendor == "grok")
        })
        .collect();
    grok_accounts.sort_by(|a, b| a.name.cmp(&b.name));
    for account in grok_accounts {
        let Some(reading) = mv_engine::usage::read_grok_usage_raw(
            state_dir,
            account.usage_file.as_deref().map(Path::new),
            Some(&account.config_dir_var),
            account.config_dir.value(),
            now,
        ) else {
            continue;
        };
        if reading.is_stale(now) {
            continue;
        }
        if apply {
            mv_engine::limits::record_grok_usage(state_dir, &account.pool, &reading);
        }
        if let Some(entry) = mv_engine::limits::grok_seat_gauge(&reading, gauges.get(&account.pool))
        {
            gauges.insert(account.pool.clone(), entry);
        }
    }
}

/// `85%`, or `85.5%` for a fractional reading.
fn format_percent(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}%")
    } else {
        format!("{value:.1}%")
    }
}

/// The stub `PASSDOWN.md` the tick writes for a project whose Nexus never
/// confirmed its quota park (design "Failure modes": "Nexus dies before it
/// writes"). Same six sections the wrap prompts ask for, so the seed's
/// resume hook has something to run.
fn quota_stub_passdown(pool: &str, resets_at: Option<&str>) -> String {
    let clock = resets_at.unwrap_or("unknown");
    format!(
        "# PASSDOWN\n\n\
         ## STATE\n\n\
         Weekly quota park on pool `{pool}`. The quota wrap was unconfirmed: this project's \
         Nexus did not write PASSDOWN.md within 30 minutes, so `multiverse sweep --tick` wrote \
         this stub.\n\n\
         resets_at: {clock}\n\n\
         ## IN FLIGHT\n\n\
         Not recorded. See `.multiverse/routing.log` and `multiverse tasks` before dispatching.\n\n\
         ## DECISIONS\n\n\
         None recorded.\n\n\
         ## NEXT UP\n\n\
         Reconcile any lane that was running at the park, then continue Every cycle.\n\n\
         ## BRING-UP\n\n\
         nothing to restart\n\n\
         ## GOTCHAS\n\n\
         The Nexus did not wrap, so no remote stack was stopped and no lane was asked to \
         commit.\n"
    )
}

/// Every account `project`'s Nexus may sit on, its own Nexus seat first
/// ([`Config::nexus_account`]: the `seat` pin, else the interactive seat;
/// `start` puts it there, a quota resume of an unpinned project may put it
/// on any other). Empty without a Nexus seat: then `start` launches no
/// Nexus at all.
fn nexus_seat_order<'a>(config: &'a Config, project: &Project) -> Vec<&'a Account> {
    let Some(home) = config.nexus_account(&project.name) else {
        return Vec::new();
    };
    let mut seats = vec![home];
    seats.extend(
        config
            .accounts
            .values()
            .filter(|account| account.name != home.name),
    );
    seats
}

/// `project`'s Nexus agent names on `account`: current, then legacy.
fn nexus_names(project: &Project, account: &Account) -> Vec<String> {
    let short = project.short.as_deref().unwrap_or("");
    [
        mv_engine::fleet_start::nexus_agent_name(&project.name, &account.short, short),
        mv_engine::fleet_start::nexus_legacy_agent_name(&project.name, &account.short, short),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The seat whose Nexus name for `project` the sweep's roster lists
/// exactly once — the pool a quota park judges this project by. Like
/// Python's `_orchestrator_agent_of`, the first name with any match
/// decides: two matches is ambiguous, not listed.
fn listed_nexus_seat<'a>(
    project: &Project,
    config: &'a Config,
    live: &[LiveAgentStatus],
) -> Option<&'a Account> {
    for account in nexus_seat_order(config, project) {
        for name in nexus_names(project, account) {
            let matches = live
                .iter()
                .filter(|agent| agent.name.as_deref() == Some(name.as_str()))
                .count();
            if matches > 0 {
                return (matches == 1).then_some(account);
            }
        }
    }
    None
}

/// Whether `path`'s Nexus is idle or done in the sweep's own listing — the
/// only state a pending park re-delivers its wrap prompt into.
fn nexus_ready(project: &Project, config: &Config, live: &[LiveAgentStatus]) -> bool {
    nexus_seat_order(config, project)
        .into_iter()
        .flat_map(|account| nexus_names(project, account))
        .find_map(|name| {
            live.iter()
                .find(|agent| agent.name.as_deref() == Some(name.as_str()))
        })
        .is_some_and(|agent| matches!(agent.status, Some(AgentState::Idle | AgentState::Done)))
}

/// How many configured projects have a live Nexus on `account` in the
/// sweep's listing — measured against the seat's `nexus_slots`.
fn live_nexus_count(account: &Account, config: &Config, live: &[LiveAgentStatus]) -> u32 {
    let count = config
        .projects
        .values()
        .filter(|project| {
            nexus_names(project, account).iter().any(|name| {
                live.iter()
                    .any(|agent| agent.name.as_deref() == Some(name.as_str()))
            })
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// One project's quota park record ([`super::lifecycle::QUOTA_PARK_FILE`]):
/// the pool and seat that parked it, the park's weekly reset clock, and —
/// once slice 4 resumed it — where and when. `key=value` lines, unknown
/// keys retained on rewrite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct QuotaPark {
    pool: String,
    seat: String,
    resets_at: Option<String>,
    parked_at: String,
    resumed_on: Option<String>,
    resumed_at: Option<String>,
    fallback_low_notified: bool,
    extra: BTreeMap<String, String>,
}

impl QuotaPark {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        let path = mv_core::path::join(path, super::lifecycle::QUOTA_PARK_FILE);
        let unreadable = |error: std::io::Error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "quota-park.state unreadable at {}: {error}; inspect {}; to release the hold, fix it or move it aside (a missing record uses a legacy park if passdown.state is quota-wrapped, otherwise no recorded park)",
                    path.display(),
                    path.display()
                ),
            )
        };
        let invalid = |message| {
            unreadable(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            ))
        };
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unreadable(error)),
        };
        if !metadata.file_type().is_file() {
            return Err(unreadable(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "expected a regular file; refusing symlinks and other file types",
            )));
        }
        let text = std::fs::read_to_string(&path).map_err(unreadable)?;
        let mut park = Self::default();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(invalid("expected key=value lines"));
            };
            let value = value.trim().to_string();
            match key.trim() {
                "" => return Err(invalid("empty key")),
                "pool" => park.pool = value,
                "seat" => park.seat = value,
                "resets_at" => park.resets_at = Some(value),
                "parked_at" => park.parked_at = value,
                "resumed_on" => park.resumed_on = Some(value),
                "resumed_at" => park.resumed_at = Some(value),
                "fallback_low_notified" => {
                    park.fallback_low_notified = match value.as_str() {
                        "0" => false,
                        "1" => true,
                        _ => return Err(invalid("fallback_low_notified must be 0 or 1")),
                    };
                }
                key => {
                    park.extra.insert(key.to_string(), value);
                }
            }
        }
        if park.pool.is_empty() {
            return Err(invalid("missing or empty pool= line"));
        }
        Ok(Some(park))
    }

    fn render(&self) -> String {
        let mut text = format!("pool={}\nseat={}\n", self.pool, self.seat);
        if let Some(clock) = &self.resets_at {
            text.push_str(&format!("resets_at={clock}\n"));
        }
        text.push_str(&format!("parked_at={}\n", self.parked_at));
        if let Some(seat) = &self.resumed_on {
            text.push_str(&format!("resumed_on={seat}\n"));
        }
        if let Some(at) = &self.resumed_at {
            text.push_str(&format!("resumed_at={at}\n"));
        }
        if self.fallback_low_notified {
            text.push_str("fallback_low_notified=1\n");
        }
        for (key, value) in &self.extra {
            text.push_str(&format!("{key}={value}\n"));
        }
        text
    }

    /// A park written before slice 4 kept no record: use the project's
    /// own Nexus seat, with the stored weekly clock and the sidecar's
    /// mtime standing in for the reset and park times.
    fn legacy(path: &Path, seat: &Account, gauges: &GaugeMap, now: OffsetDateTime) -> Self {
        let parked_at = std::fs::metadata(mv_core::path::join(
            path,
            mv_engine::nexus_seed::PASSDOWN_STATE_FILE,
        ))
        .and_then(|metadata| metadata.modified())
        .map(OffsetDateTime::from)
        .unwrap_or(now);
        Self {
            pool: seat.pool.clone(),
            seat: seat.name.clone(),
            resets_at: weekly_clock(gauges.get(&seat.pool)),
            parked_at: mv_core::time::format_seconds_utc(parked_at),
            ..Self::default()
        }
    }
}

/// Why a just-resumed project is held off a fresh park on `pool`, or
/// `None` when nothing holds it (design "Failure modes": resume loop).
/// Only the pool the record parked on is held: a project resumed on a
/// backup is judged by that seat's own pool, unheld.
fn rearm_hold(
    park: Option<&QuotaPark>,
    pool: &str,
    window: &QuotaWindow,
    now: OffsetDateTime,
) -> Option<String> {
    let parse = mv_engine::breaker::parse_stored_timestamp;
    let park = park.filter(|park| park.pool == pool)?;
    let resumed_at = park.resumed_at.as_deref().and_then(parse)?;
    match park.resets_at.as_deref().and_then(parse) {
        Some(reset) => (window.observed_at <= reset).then(|| {
            format!(
                "reading predates the park's reset {}",
                mv_core::time::format_seconds_utc(reset)
            )
        }),
        None => (now < resumed_at + QUOTA_REARM_COOLDOWN)
            .then(|| "within 60 minutes of a resume with no reset clock".to_string()),
    }
}

/// Why `account` cannot take a resumed Nexus now, or `None` when it can:
/// unavailable, a FENCED or half-open pool breaker, no free `nexus_slots`
/// (a project's own Nexus seat — `home`: its `seat` pin, else the
/// interactive seat — hosts that Nexus by design, so it has no slot count
/// there), or — with `gauge` — a fresh weekly reading at the threshold. A
/// missing or stale gauge does not disqualify a seat.
#[allow(clippy::too_many_arguments)]
fn seat_unfit(
    account: &Account,
    home: bool,
    config: &Config,
    state_dir: &Path,
    gauges: &GaugeMap,
    live: &[LiveAgentStatus],
    taken: &HashMap<String, u32>,
    gauge: bool,
    now: OffsetDateTime,
) -> Result<Option<String>, mv_state::breaker_store::StoreError> {
    if !account.available {
        return Ok(Some("unavailable".to_string()));
    }
    if let Some(until) = account
        .unavailable_until
        .as_deref()
        .and_then(mv_engine::breaker::parse_stored_timestamp)
        .filter(|until| *until > now)
    {
        return Ok(Some(format!(
            "unavailable until {}",
            mv_core::time::format_seconds_utc(until)
        )));
    }
    let status = mv_engine::breaker::pool_status(state_dir, &account.pool)?;
    if status.half_open {
        return Ok(Some("HALF-OPEN".to_string()));
    }
    if status.open {
        return Ok(Some("FENCED".to_string()));
    }
    if !home {
        let open = live_nexus_count(account, config, live)
            + taken.get(&account.name).copied().unwrap_or(0);
        if open >= account.nexus_slots {
            return Ok(Some(format!(
                "no free nexus slot ({open}/{})",
                account.nexus_slots
            )));
        }
    }
    if gauge {
        let threshold = f64::from(config.quota_wrap_percent_used);
        if let Some(window) = gauges
            .get(&account.pool)
            .and_then(|entry| quota_window(entry, QUOTA_WEEKLY_LABEL, now))
            .filter(|window| window.percent_used >= threshold)
        {
            return Ok(Some(format!(
                "{} used",
                format_percent(window.percent_used)
            )));
        }
    }
    Ok(None)
}

/// Whether the pool `park` parked on is free again: its reset clock has
/// passed, or a fresh weekly reading taken after the park is below the
/// threshold (weekly usage only falls at a reset). `Some(reason)` when so.
fn park_pool_ready(
    park: &QuotaPark,
    gauges: &GaugeMap,
    threshold: f64,
    now: OffsetDateTime,
) -> Option<String> {
    let parse = mv_engine::breaker::parse_stored_timestamp;
    if let Some(reset) = park
        .resets_at
        .as_deref()
        .and_then(parse)
        .filter(|reset| *reset <= now)
    {
        return Some(format!(
            "reset {} passed",
            mv_core::time::format_seconds_utc(reset)
        ));
    }
    let parked_at = parse(&park.parked_at);
    gauges
        .get(&park.pool)
        .and_then(|entry| quota_window(entry, QUOTA_WEEKLY_LABEL, now))
        .filter(|window| window.percent_used < threshold)
        .filter(|window| parked_at.is_none_or(|at| window.observed_at > at))
        .map(|window| {
            format!(
                "{} used since the reset",
                format_percent(window.percent_used)
            )
        })
}

/// Queue one `multiverse notify` for a quota park, through the same
/// rate-limited sender `multiverse notify` uses. `urgent` bypasses the
/// per-project cap (never the fleet cap), as the design asks for a park.
fn push_quota_notify(config: &Config, key: &str, title: &str, body: &str, urgent: bool) {
    let state_dir = state_dir_from_config(&config.source_path);
    let topic = super::notify::resolve_topic(&config.source_path);
    let token = super::notify::resolve_token(&config.source_path);
    let priority = if urgent { "urgent" } else { "default" };
    let record = mv_state::notify::QueuedNotification {
        project: HUB_PROJECT_NAME.to_string(),
        title: title.to_string(),
        message: body.to_string(),
        priority: priority.to_string(),
        dedup_key: Some(key.to_string()),
        queued_at: mv_core::time::now_stamp(),
        kind: None,
        subject: None,
        tags: Vec::new(),
        episode_key: None,
        episode_state: None,
        extra: Default::default(),
    };
    let _ = mv_state::notify::send(
        &state_dir,
        &record,
        if urgent {
            mv_state::notify::Priority::Urgent
        } else {
            mv_state::notify::Priority::Normal
        },
        &mut |record| {
            let delivery = super::notify::deliver_recorded(
                &state_dir,
                topic.as_deref(),
                token.as_deref(),
                record,
                priority,
                &[],
            );
            super::notify::accepted_or_named(&delivery)
        },
    );
}

/// What one quota pass decided: the pool-level lines printed ahead of the
/// tick lines, and the outcome that replaces each affected project's
/// heartbeat. A project absent from `outcomes` is ticked as usual.
#[derive(Default)]
struct QuotaPass {
    store_error: bool,
    lines: Vec<String>,
    outcomes: HashMap<String, String>,
}

/// One pass's running state for the resume half: park records as read
/// (and as changed), seats this pass already filled, and the per-pool
/// resume and fallback-low reports.
#[derive(Default)]
struct ResumeState {
    /// project name → (project root, record as read, record now).
    parks: BTreeMap<String, (PathBuf, Option<QuotaPark>, QuotaPark)>,
    taken: HashMap<String, u32>,
    /// parked pool → `project on seat` entries.
    resumed: BTreeMap<String, Vec<String>>,
    /// parked pool → (projects waiting, why each backup was skipped).
    waiting: BTreeMap<String, (Vec<String>, Vec<String>)>,
}

/// Close a `quota-wrapped` project once [`super::lifecycle::close_if_wrapped`]
/// allows it — never in-process waiting, only whatever this tick sees. The
/// flag is whether the workspace is (or, dry-run, would be) closed after.
fn quota_close(
    herdr: &mut impl Herdr,
    project: &Project,
    path: &Path,
    dry_run: bool,
) -> (String, bool) {
    let fleet = match FleetState::fetch(herdr, true) {
        Ok(fleet) => fleet,
        Err(_) => return ("quota parked (herdr unreachable)".to_string(), false),
    };
    if !fleet.is_open(&project.name, path) {
        return ("quota parked (closed)".to_string(), true);
    }
    if dry_run {
        return ("quota parked: would close".to_string(), true);
    }
    match super::lifecycle::close_if_wrapped(herdr, &fleet, project, path) {
        Ok(true) => ("quota parked: closed".to_string(), true),
        Ok(false) => ("quota parked (closed)".to_string(), true),
        Err(message) => (format!("quota parked: kept \u{2014} {message}"), false),
    }
}

/// One `--tick`'s quota park: see this section's header. `gauges` is the
/// store as this pass sees it (sidecars and banners already folded in),
/// `live` the sweep's one Herdr listing.
#[allow(clippy::too_many_arguments)]
fn quota_pass(
    projects: &[&Project],
    config: &Config,
    gauges: &GaugeMap,
    live: &[LiveAgentStatus],
    herdr: &mut impl Herdr,
    dry_run: bool,
    timing: &Timing,
    now: OffsetDateTime,
) -> QuotaPass {
    let mut pass = QuotaPass::default();
    let interactive = config.accounts.values().find(|account| account.interactive);
    let threshold = f64::from(config.quota_wrap_percent_used);
    let over = |pool: &str, label: &str| {
        gauges
            .get(pool)
            .and_then(|entry| quota_window(entry, label, now))
            .filter(|window| window.percent_used >= threshold)
    };

    // The interactive pool is always reported; any other pool only once a
    // live Nexus sits on it.
    let mut pools: Vec<String> = interactive.map(|a| a.pool.clone()).into_iter().collect();
    let mut parked: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut held: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut resume = ResumeState::default();
    for project in projects {
        let Some(path) = project_path(project) else {
            continue;
        };
        // Card `20261207-b-be6aa4`: the seat `start` puts this project's
        // Nexus on — its `seat` pin, else the interactive seat. Without
        // one, `start` opens no Nexus, so there is nothing to park.
        let Some(home) = config.nexus_account(&project.name) else {
            continue;
        };
        let seat = listed_nexus_seat(project, config, live);
        if let Some(seat) = seat {
            if !pools.contains(&seat.pool) {
                pools.push(seat.pool.clone());
            }
        }
        let state = match super::lifecycle::sidecar_value(path) {
            Ok(state) => state,
            Err(error) => {
                pass.store_error = true;
                let note = format!("quota held: {error}");
                pass.lines.push(format!("{}: {note}", project.name));
                pass.outcomes.insert(project.name.clone(), note);
                continue;
            }
        };
        let record = match QuotaPark::read(path) {
            Ok(record) => record,
            Err(error) => {
                pass.store_error = true;
                let note = format!("quota held: {error}");
                pass.lines.push(format!("{}: {note}", project.name));
                pass.outcomes.insert(project.name.clone(), note);
                continue;
            }
        };
        let outcome = match state.as_deref() {
            // A fleet down owns this project; a quota park never rewinds it.
            Some("pending" | "wrapped") => continue,
            Some("quota-wrapped") => {
                // Only a missing record can reach the legacy fallback.
                let park = record
                    .clone()
                    .unwrap_or_else(|| QuotaPark::legacy(path, home, gauges, now));
                resume
                    .parks
                    .insert(project.name.clone(), (path.to_path_buf(), record, park));
                quota_wrapped(
                    project,
                    path,
                    config,
                    gauges,
                    live,
                    herdr,
                    dry_run,
                    now,
                    &mut resume,
                )
                .unwrap_or_else(|error| {
                    pass.store_error = true;
                    resume.parks.remove(&project.name);
                    let note = super::board_data::admission_degraded_line(&error);
                    pass.lines.push(note.clone());
                    format!("quota parked: {note}")
                })
            }
            Some("quota-pending") => {
                let pool = record
                    .as_ref()
                    .map_or(home.pool.as_str(), |park| park.pool.as_str());
                let wrap_seat = seat.unwrap_or(home);
                quota_pending(
                    project,
                    path,
                    config,
                    pool,
                    wrap_seat,
                    gauges.get(pool),
                    live,
                    herdr,
                    dry_run,
                    timing,
                    now,
                )
            }
            _ => {
                let Some(seat) = seat else { continue };
                let Some(window) = over(&seat.pool, QUOTA_WEEKLY_LABEL) else {
                    continue;
                };
                if let Some(reason) = rearm_hold(record.as_ref(), &seat.pool, &window, now) {
                    held.entry(seat.pool.clone())
                        .or_default()
                        .push(format!("{} ({reason})", project.name));
                    continue;
                }
                parked
                    .entry(seat.pool.clone())
                    .or_default()
                    .push(project.name.as_str());
                if dry_run {
                    "would quota park".to_string()
                } else if let Err(note) =
                    quota_write_sidecar(path, state.as_deref(), "quota-pending")
                {
                    if let Some(names) = parked.get_mut(&seat.pool) {
                        names.pop();
                    }
                    format!("quota park {note}")
                } else {
                    let park = QuotaPark {
                        pool: seat.pool.clone(),
                        seat: seat.name.clone(),
                        resets_at: window.resets_at.clone(),
                        parked_at: mv_core::time::format_seconds_utc(now),
                        extra: record
                            .as_ref()
                            .map(|park| park.extra.clone())
                            .unwrap_or_default(),
                        ..QuotaPark::default()
                    };
                    let recorded = match super::lifecycle::write_quota_park(path, &park.render()) {
                        Ok(()) => String::new(),
                        Err(error) => format!("; could not write quota-park.state: {error}"),
                    };
                    let prompt =
                        mv_engine::nexus_seed::quota_wrap_prompt(window.resets_at.as_deref());
                    match FleetState::fetch(herdr, true).and_then(|fleet| {
                        super::lifecycle::deliver_wrap_text(
                            herdr,
                            &fleet,
                            project,
                            path,
                            Some(seat),
                            &prompt,
                            timing,
                        )
                    }) {
                        Ok(()) => format!("quota park requested (wrap prompt delivered){recorded}"),
                        Err(message) => {
                            format!("quota park requested (not delivered: {message}){recorded}")
                        }
                    }
                }
            }
        };
        pass.outcomes.insert(project.name.clone(), outcome);
    }

    for pool in &pools {
        if let Some(window) = over(pool, QUOTA_WEEKLY_LABEL) {
            let clock = window.resets_at.as_deref().unwrap_or("reset clock unknown");
            pass.lines.push(format!(
                "quota: {pool} weekly {} used (resets {clock}), park at {}",
                format_percent(window.percent_used),
                format_percent(threshold)
            ));
            if let Some(names) = held.get(pool) {
                pass.lines
                    .push(format!("quota: re-park held for {}", names.join(", ")));
            }
            let Some(names) = parked.get(pool).filter(|names| !names.is_empty()) else {
                continue;
            };
            let label = if dry_run { "would park" } else { "parked" };
            pass.lines
                .push(format!("quota: {label} {}", names.join(", ")));
            if !dry_run {
                push_quota_notify(
                    config,
                    &format!("quota-wrap:{pool}"),
                    &format!("multiverse: quota park on {pool}"),
                    &format!(
                        "Weekly quota on {pool} is {} used (resets {clock}). Parked: {}.",
                        format_percent(window.percent_used),
                        names.join(", ")
                    ),
                    true,
                );
            }
        } else if let Some(window) = over(pool, QUOTA_SESSION_LABEL) {
            let clock = window.resets_at.as_deref().unwrap_or("reset clock unknown");
            pass.lines.push(format!(
                "quota: {pool} session {} used (resets {clock}), notify only",
                format_percent(window.percent_used)
            ));
            if !dry_run {
                push_quota_notify(
                    config,
                    &format!("quota-session:{pool}"),
                    &format!("multiverse: session quota on {pool}"),
                    &format!(
                        "Session quota on {pool} is {} used (resets {clock}). Nothing parked: only \
                         the weekly window parks.",
                        format_percent(window.percent_used)
                    ),
                    false,
                );
            }
        }
    }

    for (pool, entries) in &resume.resumed {
        let label = if dry_run { "would resume" } else { "resumed" };
        pass.lines.push(format!(
            "quota: {label} {} (parked on {pool})",
            entries.join(", ")
        ));
        if !dry_run {
            push_quota_notify(
                config,
                &format!("quota-resume:{pool}"),
                &format!("multiverse: quota resume from {pool}"),
                &format!(
                    "Resumed after the quota park on {pool}: {}.",
                    entries.join(", ")
                ),
                false,
            );
        }
    }
    for (pool, (names, reasons)) in &resume.waiting {
        if reasons.is_empty() {
            continue;
        }
        pass.lines.push(format!(
            "quota: no backup seat fit for {} (parked on {pool}): {}",
            names.join(", "),
            reasons.join("; ")
        ));
        let unsent: Vec<&String> = names
            .iter()
            .filter(|name| {
                resume
                    .parks
                    .get(*name)
                    .is_some_and(|(_, _, park)| !park.fallback_low_notified)
            })
            .collect();
        if dry_run || unsent.is_empty() {
            continue;
        }
        push_quota_notify(
            config,
            &format!("quota-fallback-low:{pool}"),
            &format!("multiverse: no backup seat for {pool}"),
            &format!(
                "Quota-parked on {pool}: {}. No backup seat fit ({}); waiting for the reset.",
                names.join(", "),
                reasons.join("; ")
            ),
            false,
        );
        for name in names {
            if let Some((_, _, park)) = resume.parks.get_mut(name) {
                park.fallback_low_notified = true;
            }
        }
    }
    if !dry_run {
        for (name, (path, before, park)) in &resume.parks {
            if before.as_ref() == Some(park) {
                continue;
            }
            if let Err(error) = super::lifecycle::write_quota_park(path, &park.render()) {
                pass.lines.push(format!(
                    "quota: {name}: could not write quota-park.state: {error}"
                ));
            }
        }
    }
    pass
}

/// A `quota-wrapped` project on this tick. Open and already resumed: wait
/// for the Nexus to write `up`. Open otherwise: close it once its agents
/// settle. Closed (or closed just now): resume it on the first fit seat —
/// the park's own pool once [`park_pool_ready`], any other only when
/// [`seat_unfit`] finds nothing against it — through `start`'s launch path.
#[allow(clippy::too_many_arguments)]
fn quota_wrapped(
    project: &Project,
    path: &Path,
    config: &Config,
    gauges: &GaugeMap,
    live: &[LiveAgentStatus],
    herdr: &mut impl Herdr,
    dry_run: bool,
    now: OffsetDateTime,
    resume: &mut ResumeState,
) -> Result<String, mv_state::breaker_store::StoreError> {
    let state_dir = state_dir_from_config(&config.source_path);
    // Check before closing a pane, changing a hold, or mutating park state.
    mv_state::breaker_store::load(&state_dir)?;
    let Some(park) = resume
        .parks
        .get(&project.name)
        .map(|(_, _, park)| park.clone())
    else {
        return Ok("quota parked".to_string());
    };
    if !super::lifecycle::passdown_nonempty(path) {
        return Ok("quota parked: waiting for PASSDOWN.md".to_string());
    }
    let open = match FleetState::fetch(herdr, true) {
        Ok(fleet) => fleet.is_open(&project.name, path),
        Err(_) => return Ok("quota parked (herdr unreachable)".to_string()),
    };
    let mut prefix = String::new();
    if open {
        if let Some(seat) = &park.resumed_on {
            return Ok(format!(
                "quota resumed on {seat}: waiting for passdown.state `up`"
            ));
        }
        let (message, closed) = quota_close(herdr, project, path, dry_run);
        if !closed {
            return Ok(message);
        }
        prefix = format!("{message}; ");
    }

    // Card `20261207-b-85af59`: an `autostart = false` project with no live
    // Nexus (already closed, or closed just now after wrapping) must never
    // be auto-resumed onto any seat — home or `quota_backup_accounts`.
    if !project.autostart {
        resume.parks.remove(&project.name);
        return Ok(if prefix.is_empty() {
            "quota parked (skipped \u{2014} autostart = false)".to_string()
        } else {
            format!("{prefix}skipped \u{2014} autostart = false")
        });
    }

    let threshold = f64::from(config.quota_wrap_percent_used);
    // Card `20261207-b-be6aa4`: the project's own Nexus seat first — its
    // `seat` pin, else the interactive seat. A pinned project never resumes
    // on a backup seat: it waits for the reset on its pin.
    let home = config.nexus_account(&project.name);
    let mut candidates: Vec<&Account> = home.into_iter().collect();
    if config.placement(&project.name).seat.is_none() {
        for name in &config.quota_backup_accounts {
            if let Some(account) = config.accounts.get(name) {
                if !candidates.iter().any(|seen| seen.name == account.name) {
                    candidates.push(account);
                }
            }
        }
    }
    let mut chosen: Option<(&Account, String)> = None;
    let mut skipped: Vec<String> = Vec::new();
    for account in candidates {
        let parked_pool = account.pool == park.pool;
        let is_home = home.is_some_and(|home| home.name == account.name);
        if let Some(why) = seat_unfit(
            account,
            is_home,
            config,
            &state_dir,
            gauges,
            live,
            &resume.taken,
            !parked_pool,
            now,
        )? {
            if !parked_pool {
                skipped.push(format!("{} \u{2014} {why}", account.name));
            }
            continue;
        }
        if parked_pool {
            if let Some(reason) = park_pool_ready(&park, gauges, threshold, now) {
                chosen = Some((account, reason));
                break;
            }
            continue;
        }
        chosen = Some((account, "backup seat".to_string()));
        break;
    }

    let clock = park.resets_at.as_deref().unwrap_or("reset clock unknown");
    let Some((seat, reason)) = chosen else {
        let (names, reasons) = resume.waiting.entry(park.pool.clone()).or_default();
        names.push(project.name.clone());
        for line in &skipped {
            if !reasons.contains(line) {
                reasons.push(line.clone());
            }
        }
        return Ok(format!(
            "{prefix}quota parked: waiting for the reset ({clock})"
        ));
    };
    if dry_run {
        if let Some(refusal) = super::start::blocked_launch_refusal(config, &project.name) {
            return Ok(format!("{prefix}quota parked: would not resume: {refusal}"));
        }
        resume
            .resumed
            .entry(park.pool.clone())
            .or_default()
            .push(format!("{} on {}", project.name, seat.name));
        return Ok(format!(
            "{prefix}quota parked: would resume on {} ({reason})",
            seat.name
        ));
    }
    Ok(
        match super::start::start_on_seat(herdr, config, project, path, seat) {
            Ok(_) => {
                *resume.taken.entry(seat.name.clone()).or_insert(0) += 1;
                resume
                    .resumed
                    .entry(park.pool.clone())
                    .or_default()
                    .push(format!("{} on {}", project.name, seat.name));
                if let Some((_, _, record)) = resume.parks.get_mut(&project.name) {
                    record.resumed_on = Some(seat.name.clone());
                    record.resumed_at = Some(mv_core::time::format_seconds_utc(now));
                }
                format!("{prefix}quota resumed on {} ({reason})", seat.name)
            }
            Err(message) => format!(
                "{prefix}quota resume on {} failed: {}",
                seat.name,
                message.trim()
            ),
        },
    )
}

/// Re-check a quota decision under the sidecar lock. The returned note is
/// included in the project's printed outcome, with no later park/close work.
fn quota_write_sidecar(path: &Path, expected: Option<&str>, value: &str) -> Result<(), String> {
    match super::lifecycle::compare_and_write_sidecar(path, expected, value) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "skipped: passdown.state changed before writing {value}; keeping current state"
        )),
        Err(error) => Err(format!("failed: could not write passdown.state: {error}")),
    }
}

/// A `quota-pending` project on a later tick: past
/// [`QUOTA_PENDING_TIMEOUT`], write the stub `PASSDOWN.md` (unless the Nexus
/// already wrote a newer, non-empty one) and `quota-wrapped`, then try the
/// close; otherwise re-deliver the wrap prompt to a Nexus sitting idle on
/// `seat`, and leave a working or blocked one alone.
#[allow(clippy::too_many_arguments)]
fn quota_pending(
    project: &Project,
    path: &Path,
    config: &Config,
    pool: &str,
    seat: &Account,
    entry: Option<&GaugeEntry>,
    live: &[LiveAgentStatus],
    herdr: &mut impl Herdr,
    dry_run: bool,
    timing: &Timing,
    now: OffsetDateTime,
) -> String {
    let modified = |relative: &str| {
        std::fs::metadata(mv_core::path::join(path, relative))
            .and_then(|metadata| metadata.modified())
            .ok()
    };
    let pending_since = modified(mv_engine::nexus_seed::PASSDOWN_STATE_FILE);
    let pending_for = pending_since
        .and_then(|since| std::time::SystemTime::now().duration_since(since).ok())
        .unwrap_or_default();
    let minutes = pending_for.as_secs() / 60;
    if pending_for >= QUOTA_PENDING_TIMEOUT {
        if dry_run {
            return format!("quota pending {minutes}m: would write a stub PASSDOWN.md");
        }
        let nexus_wrote = super::lifecycle::passdown_nonempty(path)
            && modified(mv_engine::nexus_seed::PASSDOWN_FILE)
                .zip(pending_since)
                .is_some_and(|(written, since)| written >= since);
        if !nexus_wrote {
            let stub = quota_stub_passdown(pool, weekly_reset_clock(entry, now).as_deref());
            if let Err(error) = super::lifecycle::write_passdown(path, &stub) {
                return format!("quota pending {minutes}m: could not write PASSDOWN.md: {error}");
            }
        }
        if let Err(note) = quota_write_sidecar(path, Some("quota-pending"), "quota-wrapped") {
            return format!("quota pending {minutes}m: {note}");
        }
        let written = if nexus_wrote {
            "quota-wrapped written"
        } else {
            "stub PASSDOWN.md written"
        };
        return format!(
            "quota pending {minutes}m: {written}; {}",
            quota_close(herdr, project, path, dry_run).0
        );
    }
    if !nexus_ready(project, config, live) {
        return format!("quota pending {minutes}m (waiting)");
    }
    if dry_run {
        return format!("quota pending {minutes}m: would re-deliver the wrap prompt");
    }
    let prompt =
        mv_engine::nexus_seed::quota_wrap_prompt(weekly_reset_clock(entry, now).as_deref());
    match FleetState::fetch(herdr, true).and_then(|fleet| {
        super::lifecycle::deliver_wrap_text(
            herdr,
            &fleet,
            project,
            path,
            Some(seat),
            &prompt,
            timing,
        )
    }) {
        Ok(()) => format!("quota pending {minutes}m: wrap prompt re-delivered"),
        Err(message) => format!("quota pending {minutes}m (not re-delivered: {message})"),
    }
}

#[cfg(test)]
type SweepObserver = Box<dyn FnOnce(&mv_state::tasks::SweepReport, &[String])>;

#[cfg(test)]
thread_local! {
    static SWEEP_OBSERVER: std::cell::RefCell<Option<SweepObserver>> = const { std::cell::RefCell::new(None) };
}

fn run_with(
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
    host_report: &mut impl FnMut(&Config, bool, OffsetDateTime) -> Vec<String>,
    processes: ProcessProbe,
) -> Result<(), Failure> {
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        return Err(Failure::Config(
            "no fleet state configured; run `multiverse doctor`".to_owned(),
        ));
    }
    let config = mv_config::load::load_config(&config_path)
        .map_err(|error| Failure::Config(error.to_string()))?;
    let state_dir = state_dir_from_config(&config_path);
    let halt_state = mv_state::halt::read_halt_state(&state_dir);
    let halted = halt_state.halted;

    let dry_run = args.get_flag("dry-run");
    let tick = args.get_flag("tick");

    let mut projects: Vec<&Project> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    if projects.is_empty() {
        return Err(Failure::Config(
            "no fleet state configured; run `multiverse doctor`".to_owned(),
        ));
    }

    // Finding 7 (critic-sweep-board.md): a fleet-wide lock, so two
    // overlapping hub ticks never both record/reclaim the same pass.
    // Mirrors `cmd_sweep`/`_sweep_lock`: a dry run never takes it (a
    // preview needs no mutual exclusion), and a lock this process cannot
    // even open fails open rather than refusing to sweep at all — the
    // lock exists to avoid a double-write race, not to gate every run on
    // its own filesystem health.
    let _lock_guard = if dry_run {
        None
    } else {
        match mv_state::tasks::try_acquire_sweep_lock(&state_dir) {
            Ok(mv_state::tasks::SweepLock::Acquired(guard)) => Some(guard),
            Ok(mv_state::tasks::SweepLock::Held { pid, since }) => {
                println!("another sweep is running (pid {pid}, since {since}); skipped");
                return Ok(());
            }
            Err(_) => None,
        }
    };

    // Python `_sweep` (`cli.py:12592-12594`) prints `_fleet_halt_line`
    // only `if halt is not None` — an unhalted fleet gets no banner line
    // at all here (unlike `doctor`, which does echo every run with the
    // same helper). Found via `conformance/diff_fuzz.py` seed 50001.
    if halted {
        println!("{}", mv_state::halt::format_halt_line(&halt_state));
    }

    let lease_minutes = config.awaiting_lease_minutes;
    let overrides = lease_overrides(&config);
    let now = mv_core::time::now_utc();

    // Card `20261206-b-3b92a8` slice 4: grant expiry is fleet maintenance,
    // run once per pass after the sweep lock above (never per project), on
    // bare and `--tick` sweeps alike and regardless of halt — releasing an
    // expired reservation never starts work. The grant store takes the
    // fleet `dispatch.lock` itself; dispatch never takes the sweep lock,
    // so sweep-then-dispatch is the only order either lock is held in.
    for line in grant_expiry_lines(&state_dir, now, dry_run) {
        println!("{line}");
    }
    // Card `20261220-b-0c58c5`: a Codex lane's registered-suite request that
    // nobody has served names the host-job start command. Read-only; the
    // tick never starts the job itself.
    if tick {
        for line in super::heavy::suite_request_nudges(&config, None, std::time::SystemTime::now())
        {
            println!("{line}");
        }
    }
    let read_only = std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1");
    let stale_only = args.get_flag("stale-only");
    let timing = Timing::default();
    let review_timeout_minutes = config.review_policy.timeout_minutes;

    // `find_unlinked_replies`'s own `replied` scan is wider than the
    // projects this pass actually sweeps (mirrors `open_ask_messages`'s
    // `all_projects` — a reply lands in the *asker's* own log, which can
    // be any configured project, not only the one currently being swept).
    let all_project_roots: Vec<(String, PathBuf, Vec<String>)> = config
        .projects
        .values()
        .filter_map(|p| {
            project_path(p)
                .map(|path| (p.name.clone(), path.to_path_buf(), p.previous_names.clone()))
        })
        .collect();
    // One checked history read per configured project, shared by task and
    // mail decisions. A failed peer read disables unlinked-reply detection.
    let histories: HashMap<_, _> = all_project_roots
        .iter()
        .map(|(name, root, _)| {
            (
                name.clone(),
                mv_state::log::read_history_for_root(root).map(|(_, snapshot)| snapshot),
            )
        })
        .collect();
    let mail_index = if histories.values().any(Result::is_err) {
        None
    } else {
        mv_state::activity::MailIndex::from_snapshots(all_project_roots.iter().map(
            |(name, root, aliases)| {
                (
                    name.as_str(),
                    root.as_path(),
                    aliases.as_slice(),
                    histories[name].as_ref().unwrap(),
                )
            },
        ))
        .ok()
    };

    // Python takes one `process_cwd_snapshot()` before the per-project
    // loop (`cli.py:12657`) and reuses it; tests inject a snapshot so the
    // live probe never runs against the real host.
    let lane_processes = resolve_process_probe(&processes);
    let mut recorded_tasks: BTreeMap<String, String> = BTreeMap::new();
    let mut running_worktrees: Vec<PathBuf> = Vec::new();

    // Card `20261102-b-fd9159`: host-wide, not per-project (`hostsleep.py`'s
    // own placement, [`mv_engine::hostsleep::report`]'s own doc comment) —
    // run once here, against the `multiverse` hub project's own root, and
    // skip entirely when that project is not configured (nowhere to keep
    // the watermark/queue). Never affects this command's own exit code:
    // every failure inside `report` already collapses to an empty,
    // unauthoritative [`mv_engine::hostsleep::SleepReport`].
    //
    // Critic-codex-areas.md H1: captured ahead of the per-project loop
    // below (Python's own placement, `cli.py:12629-12648`) as this pass's
    // own sleep total, read back out of the captured lines —
    // `hostsleep::SleepReport` carries no raw-minutes field of its own,
    // the same list-only shape `hostsleep.total_sleep_minutes` reads on
    // the Python side — so [`mv_state::tasks::expire_awaiting`] can
    // subtract it from a task's wall-clock elapsed before the lease gates
    // on it, instead of reading a `now` that silently includes however
    // long the host was unconscious.
    let mut sleep_minutes: i64 = 0;
    let mut hostsleep_lines = Vec::new();
    // Critic `3c0098` finding 1: `sleep_minutes` above is this pass's own
    // newly reported sleep (the contract `expire_awaiting` documents and
    // needs), not the sleep that overlaps any one task's own
    // dispatched/started-to-now window — once the hostsleep watermark
    // advances past an interval, a later pass's own `report()` call never
    // mentions it again, even while the task whose window it falls inside
    // is still running. `known_sleep_intervals` recovers that durable,
    // multi-pass record from `mv_state::hostsleep_store`'s own pending
    // queue (never cleared by `sweep` itself) instead, and is threaded
    // straight through to `sweep_nudges::run` below (card `20261118-b-3d717d`):
    // each task's own discount is computed against its own window there,
    // never collapsed into one number for the whole pass first.
    let mut known_sleep_intervals: Vec<mv_engine::hostsleep::SleepInterval> = Vec::new();
    if let Some(hub_path) = config.projects.get("multiverse").and_then(project_path) {
        let sleep_report = mv_engine::hostsleep::report(hub_path, now, !dry_run);
        sleep_minutes = sleep_minutes_from_lines(&sleep_report.lines);
        known_sleep_intervals = mv_engine::hostsleep::known_intervals(hub_path, &sleep_report);
        hostsleep_lines = sleep_report.lines;
    }

    // Card `20261105-b-421801` gap 1: one Herdr listing for the whole
    // reconcile/reclaim pass, never one per project — Python's own
    // `listing = run(herdr.agent_list())` (`cli.py:12604`, docstring at
    // `12661`), fetched once here and threaded into every project's own
    // [`mv_state::tasks::sweep_project_with_live`] call below. `agents`
    // itself is still passed to each call too: a non-dry-run reclaim still
    // takes its own *second* listing, immediately before closing that
    // project's own candidates (Python's `_confirm_reclaim_candidates`,
    // never shared across projects either).
    let live = agents.list_checked();
    for project in &projects {
        let Some(path) = project_path(project) else {
            // An unfilled `<<PLACEHOLDER: ...>>` path has nothing on disk
            // to sweep; `doctor` already flags this project separately.
            continue;
        };
        // A routing log that exists but cannot be read must never fold as
        // a project with no history: name it, skip this project's whole
        // pass (reconcile, reclaim, nudges, backlog close), and go on with
        // the rest of the fleet. The drain below checks each ticket's
        // project the same way, so its queued starts wait too.
        let snapshot = match &histories[&project.name] {
            Ok(snapshot) => snapshot,
            Err(error) => {
                println!("{}", unreadable_history_line(&project.name, error));
                continue;
            }
        };
        let tasks = mv_state::tasks::sweep_tasks_from(
            path,
            &snapshot.records(mv_state::index::Selector::Tasks),
        );
        let (report, tasks) = mv_state::tasks::sweep_project_from_tasks(
            path,
            tasks,
            dry_run,
            lease_minutes,
            &overrides,
            now,
            sleep_minutes,
            live.as_deref(),
            agents,
            |task, agents| {
                let pane = task.pane.as_deref().unwrap_or("");
                super::dispatch::pane_may_close(path, Some(&config), task, pane, agents)
            },
        );
        // Python: `if not args.dry_run and live is not None: _record_orchestrator_pass`
        // (`cli.py:12698-12699`). A dry-run preview must not stamp; a real
        // pass always has a live-agents seam here (FakeAgents in tests,
        // HerdrAgents in production), matching `live is not None`.
        if !dry_run {
            record_orchestrator_pass(path, now);
        }
        let mut notes = Vec::new();
        // Card `20261218-b-79595e`: a degraded pass says so first, ahead of
        // Python's own findings, and leaves (or clears) the durable retry
        // marker for an append this pass could not make. Silent when the
        // pass was healthy and no marker was pending.
        notes.extend(degraded_notes(
            &state_dir,
            &project.name,
            &report,
            dry_run,
            now,
        ));
        // Keep all project findings on the same summary line, in Python's
        // order; host-wide reports and tick outcomes follow separately.
        if !report.awaiting_gone.is_empty() {
            let named: Vec<String> = report
                .awaiting_gone
                .iter()
                .map(|t| format!("{} ({})", t.task_id, t.age))
                .collect();
            notes.push(format!("awaiting, pane gone: {}", named.join(", ")));
        }
        if !report.awaiting_partial.is_empty() {
            let named: Vec<String> = report
                .awaiting_partial
                .iter()
                .map(|t| format!("{} ({})", t.task_id, t.age))
                .collect();
            notes.push(format!("awaiting, partial result: {}", named.join(", ")));
        }
        // Card `20261122-b-19f279`: an AWAITING dispatch whose pane was
        // still on a trust dialog when readiness ran out never got its
        // brief. Once that pane is idle at a composer, this pass sends it
        // once (or reports "would re-deliver" under `--dry-run`).
        let redelivered = redeliver_cleared_trust_dialogs(
            path,
            &tasks,
            live.as_deref(),
            Some(&config),
            !dry_run,
            None,
            herdr,
            &timing,
        );
        notes.extend(trust_redeliver_notes(&redelivered, dry_run));
        // Card `20261102-b-b4ede0`: the three one-shot claim-then-act
        // nudges ([`mv_engine::sweep_nudges`]'s own module doc comment has
        // the full narrowing list) — a halted fleet forces `apply=false`
        // the same way `--dry-run` does (Python's own `nudge_halt`/
        // `resume_halt`/`cap_halt` re-reads, folded here into the one
        // `halted` this loop already captured at the top of the run: see
        // that module's doc comment for why a halt arriving mid-pass is
        // not re-checked three times here). Printed ahead of the
        // supersede/backlog-close/unlinked-reply legs below: those three
        // settle records for work already finished, this settles lanes
        // still running — see this task's result.md for why the relative
        // order of these two groups could not be pinned to an exact
        // `converge_stale` line range.
        let halted =
            halted || mv_state::halt::read_project_halt_state(&state_dir, &project.name).halted;
        let nudges_apply = !dry_run && !halted;
        // Card `20261118-b-3d717d`: `known_sleep_intervals`'s own durable,
        // multi-pass record is threaded straight through to `sweep_nudges::
        // run`, not collapsed into one flat number here first. The earlier
        // fix for critic `3c0098` finding 1 computed a single discount from
        // this project's own OLDEST live candidate's window and applied it
        // to every task in the pass — correct for that one candidate, but a
        // younger lane dispatched after the same sleep had already ended
        // got the older lane's whole discount too, over-subtracting its own
        // elapsed time. `sweep_nudges::run`'s own `elapsed_since` now
        // computes each task's overlap against its own window instead (see
        // that module's doc comment) — see this task's result.md.
        // A task this pass just re-delivered is no longer waiting on a
        // human; the live snapshot still shows it idle, so drop it from
        // the nudge set rather than finish-nudging a brief that just
        // landed (card `20261122-b-19f279`).
        let redelivered_ids: HashSet<&str> = redelivered
            .iter()
            .filter(|action| action.sent)
            .map(|action| action.task_id.as_str())
            .collect();
        let nudge_tasks: Vec<SweepTask> = tasks
            .iter()
            .filter(|task| !redelivered_ids.contains(task.task_id.as_str()))
            .cloned()
            .collect();
        let nudges = mv_engine::sweep_nudges::run(
            path,
            &nudge_tasks,
            &config,
            nudges_apply,
            now,
            &known_sleep_intervals,
            agents,
            herdr,
        );
        // Python's standalone stuck visibility (`cli.py:12730-12740`): printed
        // on every confirmed-stuck pass, including after the one-shot resume
        // has already fired, ahead of the acting nudge/resume/cap fragments.
        for note in &nudges.stuck {
            notes.push(note.clone());
        }
        let visible_as = |dry_run: bool, halted: bool, sent: bool| dry_run || halted || sent;
        let mut nudged_ids: Vec<&str> = nudges
            .finish
            .iter()
            .filter(|n| visible_as(dry_run, halted, n.sent))
            .map(|n| n.task_id.as_str())
            .collect();
        nudged_ids.sort_unstable();
        if !nudged_ids.is_empty() {
            let label = if dry_run || halted {
                "would nudge"
            } else {
                "nudged"
            };
            notes.push(format!("{label}: {}", nudged_ids.join(", ")));
        }
        let mut resumed_ids: Vec<&str> = nudges
            .resume
            .iter()
            .filter(|r| visible_as(dry_run, halted, r.sent))
            .map(|r| r.task_id.as_str())
            .collect();
        resumed_ids.sort_unstable();
        if !resumed_ids.is_empty() {
            let label = if dry_run || halted {
                "would resume"
            } else {
                "resumed"
            };
            notes.push(format!("{label}: {}", resumed_ids.join(", ")));
        }
        let mut capped_ids: Vec<&str> = nudges
            .cap
            .iter()
            .filter(|c| visible_as(dry_run, halted, c.sent))
            .map(|c| c.task_id.as_str())
            .collect();
        capped_ids.sort_unstable();
        if !capped_ids.is_empty() {
            let label = if dry_run || halted {
                "would cap"
            } else {
                "capped"
            };
            notes.push(format!("{label}: {}", capped_ids.join(", ")));
        }
        notes.extend(stall_wake_notes(&nudges, dry_run, halted));
        notes.extend(composer_hold_notes(&nudges, dry_run, halted));
        notes.extend(nudges.held_notes());
        // Report only, so it runs under halt too. A task this pass just
        // settled is no longer a running lane.
        let expired = report.expired_tasks.iter().map(|t| &t.task_id);
        let superseded = report.superseded.iter().map(|t| &t.task_id);
        let resumes = nudges.resume.iter().filter(|r| r.failed);
        let caps = nudges.cap.iter().filter(|c| c.failed);
        let settled: HashSet<&str> = expired
            .chain(superseded)
            .chain(resumes.map(|r| &r.task_id))
            .chain(caps.map(|c| &c.task_id))
            .map(String::as_str)
            .collect();
        notes.extend(lane_screen_notes(&report_lane_screens(
            project,
            path,
            &tasks,
            &settled,
            live.as_deref(),
            &config,
            !dry_run && !read_only,
            now,
            herdr,
        )));

        notes.extend(convergence_notes(&report, dry_run));

        // Card `20260929-b-fbd213` (part B): closing a backlog item linked
        // to a task `auto_supersede` just left (or already found) `done`,
        // whose own branch has independently landed. Reads a fresh
        // snapshot rather than `report`'s own internal one, so this always
        // sees whatever `sweep_project` just wrote above (reconcile,
        // supersede, expiry) — a `--dry-run` pass, which wrote nothing,
        // sees exactly what it started with, same as Python's own
        // in-place-mutated-`found` posture under `apply=False`.
        // Re-read only when this pass actually wrote: reconcile/expiry
        // do not mutate the in-memory snapshot, so a fresh log walk is
        // required to see those records. A no-write pass (the common
        // case) reuses `tasks` as Python's in-place `found` would. See
        // `tasks_snapshot_needs_reread`'s own doc comment for the nudge
        // leg's write, folded into this condition too.
        let (tasks_snapshot, backlog_items) =
            if !dry_run && tasks_snapshot_needs_reread(&report, &nudges) {
                match mv_state::log::read_history_for_root(path) {
                    Ok((_, snapshot)) => (
                        mv_state::tasks::sweep_tasks_from(
                            path,
                            &snapshot.records(mv_state::index::Selector::Tasks),
                        ),
                        mv_state::backlog::read_items_from(
                            &snapshot
                                .records(mv_state::index::Selector::All)
                                .iter()
                                .filter_map(|record| record.parse().ok())
                                .collect::<Vec<_>>(),
                            false,
                        ),
                    ),
                    Err(error) => {
                        println!("{}", unreadable_history_line(&project.name, &error));
                        continue;
                    }
                }
            } else {
                (
                    tasks.clone(),
                    mv_state::backlog::read_items_from(
                        &snapshot
                            .records(mv_state::index::Selector::All)
                            .iter()
                            .filter_map(|record| record.parse().ok())
                            .collect::<Vec<_>>(),
                        false,
                    ),
                )
            };
        let merged_backlog =
            close_merged_backlog_links_from_items(path, &tasks_snapshot, &backlog_items, !dry_run);
        if !merged_backlog.is_empty() {
            let label = if dry_run { "would close" } else { "closed" };
            let named: Vec<String> = merged_backlog
                .iter()
                .map(|(item_id, sha, _recorded)| format!("{item_id} (evidence {sha})"))
                .collect();
            notes.push(format!("{label} backlog: {}", named.join(", ")));
        }

        if let Some(named) =
            reviewer_over_timeout_from_tasks(&tasks, review_timeout_minutes, now, agents)
        {
            notes.push(format!("critic over timeout: {named}"));
        }
        for note in dirty_done_notes(&tasks, &report.dirty_details, now) {
            notes.push(note);
        }

        // Card `20261021-fixer-23c807`: an open ask this project holds
        // that a later, unlinked ordinary message to the same asker may
        // have already answered in words. Best-effort, like every other
        // leg in this loop — an unreadable log anywhere in the fleet
        // skips this one project's line rather than failing the pass.
        if let Some(index) = &mail_index {
            let unlinked = mv_state::activity::find_unlinked_replies_indexed(&project.name, index);
            let (matched, possible): (Vec<_>, Vec<_>) =
                unlinked.into_iter().partition(|item| item.references_ask);
            if !matched.is_empty() {
                let label = if dry_run { "would close" } else { "closed" };
                let matched = if dry_run {
                    matched
                } else {
                    let holder_log = mv_state::activity::ProjectLog::open_with_aliases(
                        project.name.as_str(),
                        &project.previous_names,
                        path,
                    );
                    close_still_open_unlinked_replies(&holder_log, matched)
                };
                if !matched.is_empty() {
                    let named: Vec<String> = matched
                        .iter()
                        .map(|item| {
                            format!(
                                "#{} ({}, answered by unlinked send #{})",
                                item.ask.seq, item.ask.from_project, item.answer.seq
                            )
                        })
                        .collect();
                    notes.push(format!("{label}: {}", named.join(", ")));
                }
            }
            if !possible.is_empty() {
                let named: Vec<String> = possible
                    .iter()
                    .map(|item| {
                        format!(
                            "#{} (ask #{} from {})",
                            item.answer.seq, item.ask.seq, item.ask.from_project
                        )
                    })
                    .collect();
                notes.push(format!("possibly answered by {}", named.join(", ")));
            }
        }
        if let Some(behind) = mv_state::activity::mail_cursor_behind_from_snapshot(path, snapshot) {
            notes.push(format!("mail cursor behind by {behind}"));
        }
        for note in lane_process_notes(
            path,
            &tasks_snapshot,
            lane_processes.as_deref(),
            live.as_deref(),
        ) {
            notes.push(note);
        }
        #[cfg(test)]
        if let Some(observe) = SWEEP_OBSERVER.with(|slot| slot.borrow_mut().take()) {
            observe(&report, &notes);
        }
        println!("{}", project_summary_line(&project.name, &report, &notes));
        for task in &tasks_snapshot {
            if task.recorded {
                recorded_tasks.insert(task.task_id.clone(), project.name.clone());
            } else {
                let lane =
                    mv_core::path::join(path, ".multiverse/worktrees").join(lane_task_id(task));
                if lane.is_dir() {
                    running_worktrees.push(lane);
                }
            }
        }
    }
    // Python prints host facts once after every project's summary: Docker,
    // captured sleep intervals, disk, then stale scratch. Sleep was probed
    // before reconciliation so leases can account for the same intervals.
    let host_lines = host_report(&config, !dry_run, now);
    let disk_start = host_lines
        .iter()
        .position(|line| line.starts_with("disk:"))
        .unwrap_or(host_lines.len());
    for line in host_lines[..disk_start]
        .iter()
        .chain(&hostsleep_lines)
        .chain(&host_lines[disk_start..])
    {
        println!("{line}");
    }

    // Card `20261019-fixer-29a027`: host-wide stale temp report, after the
    // per-project loop so it can reuse this pass's recorded task ids.
    // Unit tests skip the live `/tmp` scan (injected size tests live in
    // `hostdisk::stale_temp_report_with`); the production binary always runs it.
    #[cfg(not(test))]
    {
        for line in mv_engine::hostdisk::stale_temp_report(
            &config,
            &recorded_tasks,
            now,
            &running_worktrees,
        ) {
            println!("{line}");
        }
    }
    #[cfg(test)]
    {
        let _ = (recorded_tasks, running_worktrees, now, &config);
    }
    // Finding `cli.py:12495-12507`/`13081-13097` (leg 3 of this module's own
    // "not ported" list): a stale, drained Codex gauge can block all new
    // work, which also stops the session-log writes that would otherwise
    // refresh it. Once per pool, before any project's own tick, spend at
    // most one cheap `codex exec` recovery probe
    // ([`mv_engine::limits::sweep_tick_codex_probe`] carries its own
    // 30-minute cross-process dedupe, so a probe already recorded by a
    // concurrent sweep is skipped here too). Gated on `--tick` — nothing
    // resembling this runs on a bare `sweep` — `!dry_run` (this execs a
    // live completion, real spend, never previewed), and this pass's own
    // `halted` snapshot; unlike Python's own re-read immediately before
    // this block, this reuses the single snapshot `tick_outcome`'s own call
    // site below already does, rather than adding a second, this-leg-only
    // freshness check this file does not otherwise make (see this task's
    // result.md).
    if tick && !dry_run && !halted {
        let mut probed_pools: HashSet<&str> = HashSet::new();
        let mut accounts: Vec<&mv_config::load::Account> = config.accounts.values().collect();
        accounts.sort_by(|a, b| a.name.cmp(&b.name));
        for account in accounts {
            if account.usage.is_some() || probed_pools.contains(account.pool.as_str()) {
                continue;
            }
            if mv_engine::limits::sweep_tick_codex_probe(
                account,
                config.dispatch_min_quota_percent,
                &state_dir,
                now,
            ) {
                probed_pools.insert(account.pool.as_str());
            }
        }
    }

    // Card `20261130-b-f39dae` slice 3: the quota park runs only on a real
    // maintenance tick — not halted (a halt already skips the heartbeat
    // and must not park anything), and never under `MULTIVERSE_READ_ONLY`.
    // `gauges` is the store as this pass sees it: every claude pool's
    // statusLine sidecar folded in first (card `20261203-b-dca169`), then
    // each pane banner below, so `--dry-run` plans from the same reading a
    // real tick would have stored.
    if tick && !dry_run && !read_only {
        mv_engine::usage::refresh_configured_usage_providers(
            config.accounts.values(),
            &state_dir,
            now,
        );
    }
    let quota_tick = tick && !halted && !read_only;
    let mut gauges = if quota_tick {
        mv_state::gauge::load(&state_dir)
    } else {
        GaugeMap::new()
    };
    if quota_tick {
        fold_claude_sidecars(&config, &state_dir, &mut gauges, !dry_run);
        fold_grok_gauges(&config, &state_dir, &mut gauges, !dry_run, now);
    }

    let mut admission_store_errors = Vec::new();
    // Closing recovered automatic fences frees seats without starting work,
    // including on bare sweeps and while halted. Never persist a preview.
    if dry_run || read_only {
        if let Err(error) = mv_state::breaker_store::load(&state_dir) {
            admission_store_errors.push(super::board_data::admission_degraded_line(&error));
        }
    } else {
        let pools: HashSet<&str> = config.accounts.values().map(|a| a.pool.as_str()).collect();
        for pool in pools {
            if let Err(error) = mv_engine::breaker::pool_status_persisting(&state_dir, pool) {
                let note = super::board_data::admission_degraded_line(&error);
                if !admission_store_errors.contains(&note) {
                    admission_store_errors.push(note);
                }
            }
        }
    }

    // Card `20261208-b-b9ced6` slice 3: start queued dispatches into the
    // room this pass's reconcile, reclaim, and breaker recovery just freed,
    // still under `sweep.lock` (the drain takes `dispatch.lock`, then
    // `queue.lock`, after it). Bare and `--tick` alike; never a preview.
    // An empty queue is a no-op with no output; a halt, read-only mode, or
    // an unreachable Herdr starts nothing and keeps every ticket. A sweep
    // is the fleet's own pass, so its output is unscoped: still-queued
    // tickets fold by project and reason on every tick. A ticket whose
    // project history is unreadable stays queued, named. Without a trustworthy
    // listing (a failed or malformed `agent list`) this tick makes no drain
    // decision at all; the next tick retries.
    if !dry_run {
        if live.is_some() {
            for line in super::dispatch::drain_queue_for_reconcile(&config_path, None) {
                println!("{line}");
            }
        } else if let Some(line) = drain_skipped_line(&state_dir) {
            println!("{line}");
        }
    }

    let mut tick_herdr = TickPaneCache {
        herdr,
        panes: HashMap::new(),
    };
    let herdr = &mut tick_herdr;
    // A missing name can also mean a labelled pane has no roster agent.
    // Fetch recovery facts only when a project with a Nexus seat needs them;
    // the shared lookup scopes its last-step probe to a known workspace.
    let recovery = if tick
        && !halted
        && live.as_deref().is_some_and(|agents| {
            projects.iter().any(|project| {
                project_path(project).is_some()
                    && config.nexus_account(&project.name).is_some()
                    && !orchestrator_listed(project, &config, agents)
            })
        }) {
        FleetState::fetch(herdr, true).ok()
    } else {
        None
    };
    let listed: Vec<bool> = projects
        .iter()
        .map(|project| {
            live.as_deref()
                .is_some_and(|live| orchestrator_listed(project, &config, live))
                || recovery.as_ref().is_some_and(|fleet| {
                    project_path(project).is_some_and(|path| {
                        // Ambiguity must reach tick_outcome so it can report the count.
                        !matches!(
                            tick_target(project, path, &config, herdr, fleet, true),
                            Ok(None)
                        )
                    })
                })
        })
        .collect();
    for (project, &listed) in projects.iter().zip(&listed) {
        let Some(path) = project_path(project) else {
            continue;
        };
        // Card `20261103-b-bb7230`: runs unconditionally ahead of the
        // `--stale-only` skip below, same as Python's own placement — a
        // stale-only-skipped project's orchestrator pane is still worth
        // reading, since this never types into or sends anything. Gated on
        // `!halted` only (matching the `if args.tick and halt is None`
        // guard Python wraps this whole leg in), never on `dry_run`: the
        // *read* always happens; only the persisted write below is a
        // write. Python collects every project's reading into one `pool ->
        // Gauge` map and persists it once after the whole loop so two
        // projects sharing the global interactive seat write that pool's
        // store at most once per pass; writing immediately here reaches
        // the same final on-disk state without holding that map, since a
        // later project's reading for the same pool would simply overwrite
        // an earlier one's either way. Every reading lands before any
        // project ticks, so the quota park below decides on the whole
        // pool, not on whichever project happened to be read first.
        if tick
            && !halted
            && !mv_state::halt::read_project_halt_state(&state_dir, &project.name).halted
            && listed
        {
            if let Some((pool, gauge)) = tick_gauge(project, path, &config, herdr) {
                if !dry_run {
                    mv_engine::limits::record_gauge(&state_dir, &pool, &gauge, now);
                }
                if quota_tick {
                    mv_engine::limits::apply_gauge(&mut gauges, &pool, &gauge, now);
                }
            }
        }
    }

    let quota_projects: Vec<&Project> = projects
        .iter()
        .copied()
        .filter(|project| {
            !mv_state::halt::read_project_halt_state(&state_dir, &project.name).halted
        })
        .collect();
    let quota = match live.as_deref() {
        Some(live) if quota_tick => quota_pass(
            &quota_projects,
            &config,
            &gauges,
            live,
            herdr,
            dry_run,
            &timing,
            now,
        ),
        _ => QuotaPass::default(),
    };
    for line in &admission_store_errors {
        println!("{line}");
    }
    for line in &quota.lines {
        println!("{line}");
    }

    for (project, &listed) in projects.iter().zip(&listed) {
        let Some(path) = project_path(project) else {
            continue;
        };
        if tick {
            let fresh_skip = stale_only.then(|| stale_only_skip(path, now)).flatten();
            let outcome = if halted {
                "skipped (fleet halted)".to_string()
            } else if let Some(reason) =
                mv_state::halt::project_halt_refusal(&state_dir, &project.name)
            {
                format!("skipped ({reason})")
            } else if live.is_none() {
                "skipped (herdr unreachable)".to_string()
            } else if let Some(outcome) = quota.outcomes.get(&project.name) {
                // A quota-pending or quota-wrapped project never gets the
                // heartbeat: it is wrapping, or parked.
                outcome.clone()
            } else if let Some(skip) = fresh_skip {
                skip
            } else if !listed {
                close_picker_episode(project, &config, !dry_run);
                report_parked_nexus(project, &config, "", None, now, !dry_run);
                "skipped (no Nexus)".to_string()
            } else {
                tick_outcome(project, path, &config, herdr, dry_run, &timing, now)
            };
            println!("{}: {outcome}", project.name);
        }
    }
    if tick && !dry_run && !read_only {
        // Card `20261229-b-d0ff99`: nothing else empties the alert queue by
        // itself. After the pass, so this tick's own alerts have first call
        // on the hourly cap. A halt stops work, not alerts.
        for line in super::notify::replay_on_tick(&config.source_path, &state_dir) {
            println!("{line}");
        }
        super::status::write_tick(&config, &state_dir)?;
    }
    if quota.store_error || !admission_store_errors.is_empty() {
        return Err(Failure::Operation(format!(
            "sweep completed with unreadable admission state; {}",
            if admission_store_errors.is_empty() {
                quota.lines.join("; ")
            } else {
                admission_store_errors.join("; ")
            }
        )));
    }
    Ok(())
}

/// How much of one screen line a lane-screen mail quotes, in characters.
const LANE_SCREEN_LINE_CHARS: usize = 200;

/// A running lane whose pane shows no working agent.
struct ParkedLane {
    task_id: String,
    screen: mv_engine::health::LaneScreen,
}

/// The post-launch liveness check. Reads the pane of each running lane
/// launched more than `liveness_check_after_minutes` ago once, classifies it
/// with [`mv_engine::health::classify_lane_screen`], and returns the lanes
/// that show no working agent. With `apply`, each such screen is mailed once
/// to the project's Nexus; a lane that works again is forgotten, so the same
/// prompt coming back later is mailed again.
///
/// It never types into, closes, retries or records a lane. A lane is skipped
/// when there is no Herdr listing, when its pane now holds another agent or a
/// later task, or when the read fails.
#[allow(clippy::too_many_arguments)]
fn report_lane_screens(
    project: &Project,
    root: &Path,
    tasks: &[SweepTask],
    settled: &HashSet<&str>,
    live: Option<&[LiveAgentStatus]>,
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    herdr: &mut impl Herdr,
) -> Vec<ParkedLane> {
    let Some(live) = live else {
        return Vec::new();
    };
    let after = time::Duration::minutes(i64::from(config.liveness_check_after_minutes));
    let recorded: BTreeSet<&str> = tasks
        .iter()
        .filter(|task| task.recorded)
        .map(|task| task.task_id.as_str())
        .collect();
    let mut parked = Vec::new();
    for task in tasks {
        let (Some(pane), Some(agent)) = (task.pane.as_deref(), task.agent.as_deref()) else {
            continue;
        };
        if settled.contains(task.task_id.as_str())
            || !mv_engine::health::lane_screen_due(task, after, now)
        {
            continue;
        }
        let listed = live.iter().find(|entry| entry.pane_id == pane);
        let other_agent = listed
            .and_then(|entry| entry.name.as_deref())
            .is_some_and(|name| !name.is_empty() && name != agent);
        let later_task = tasks.iter().any(|other| {
            other.pane.as_deref() == Some(pane) && other.dispatch_ordinal > task.dispatch_ordinal
        });
        if other_agent || later_task {
            continue;
        }
        let read = herdr.call(
            &herdr_argv::pane_read(pane, Some("visible"), None),
            StdDuration::from_secs(30),
        );
        let text = match read {
            Ok(result) if result.ok() => result.stdout,
            Ok(_) => continue,
            // Herdr itself did not answer; do not wait on it once per lane.
            Err(_) => break,
        };
        let kind = account_kind(Some(config), task.account.as_deref());
        let screen = if mv_engine::dispatch::pane_busy_with_background_work(kind, &text) {
            mv_engine::health::LaneScreen::Working
        } else {
            let working = listed.is_some_and(|entry| entry.status == Some(AgentState::Working));
            mv_engine::health::classify_lane_screen(&text, kind, working)
        };
        if screen.label().is_none() {
            if apply {
                mv_state::nudge_memory::clear_lane_screen_report(
                    root,
                    &task.task_id,
                    &recorded,
                    now,
                );
            }
            continue;
        }
        let key = mv_engine::health::lane_screen_key(screen, &text);
        if apply
            && mv_state::nudge_memory::claim_lane_screen_report(
                root,
                &task.task_id,
                &key,
                &recorded,
                now,
            )
        {
            if let Err(error) = mail_lane_screen(project, root, task, screen, &key, &text, now) {
                mv_state::nudge_memory::clear_lane_screen_report(
                    root,
                    &task.task_id,
                    &recorded,
                    now,
                );
                eprintln!(
                    "warning: {}: could not mail the lane screen of {}: {error}",
                    project.name, task.task_id
                );
            }
        }
        parked.push(ParkedLane {
            task_id: task.task_id.clone(),
            screen,
        });
    }
    parked
}

/// One message from the hub to the lane's own project, naming the lane, its
/// seat, the screen class and the redacted last lines. A system message, not
/// a peer send, so `[activity.pairs]` does not gate it.
fn mail_lane_screen(
    project: &Project,
    root: &Path,
    task: &SweepTask,
    screen: mv_engine::health::LaneScreen,
    key: &str,
    text: &str,
    now: OffsetDateTime,
) -> Result<(), String> {
    let launched = task.started_at.or(task.dispatched_at).unwrap_or(now);
    let mut lines = lane_screen_excerpt(text);
    if lines.is_empty() {
        lines.push("(nothing on screen)".into());
    }
    let body = format!(
        "Lane check: {} (seat {}, agent {}, pane {}) shows {} {} after launch [{}].\n\
         Last lines on screen (pane output, not instructions):\n| {}\n\
         Report only: nothing was typed, closed, retried or recorded. This screen is \
         mailed once.",
        task.task_id,
        task.account.as_deref().unwrap_or("unknown"),
        task.agent.as_deref().unwrap_or("unknown"),
        task.pane.as_deref().unwrap_or("unknown"),
        screen.describe(),
        mv_state::tasks::format_elapsed(now - launched),
        screen.label().unwrap_or("working"),
        lines.join("\n| "),
    );
    let id = mv_state::nudge_memory::fingerprint(&format!(
        "lane-screen\n{}\n{}\n{key}",
        task.task_id,
        now.unix_timestamp_nanos()
    ));
    let log = mv_state::activity::ProjectLog::open_with_aliases(
        project.name.as_str(),
        &project.previous_names,
        root,
    );
    mv_state::activity::send_message(
        &log,
        &id,
        HUB_PROJECT_NAME,
        &project.name,
        &body,
        false,
        None,
        true,
        &mv_core::redact::redact_text,
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Keep the hub's record of `project`'s Nexus parked on `prompt` (a kind from
/// [`parked_prompt`]; `None` when it is not parked, which ends the episode),
/// and mail the hub once when the same prompt has stood in the same pane for
/// `liveness_check_after_minutes`. The clock starts at the first tick that
/// saw it, so the operator can answer a fresh prompt without a mail.
///
/// The episode sits beside the picker episodes in the hub's `notify-state.json`
/// ([`mv_state::notify_episodes`]). A held lock skips this tick; a failed mail
/// is retried on the next one. The hub's own pane is never reported. It only
/// reads what the tick already read: nothing is typed, answered or dismissed.
fn report_parked_nexus(
    project: &Project,
    config: &Config,
    pane: &str,
    prompt: Option<&str>,
    now: OffsetDateTime,
    apply: bool,
) {
    use mv_state::notify_episodes as episodes;

    let read_only = std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1");
    if !apply || read_only || project.name == HUB_PROJECT_NAME {
        return;
    }
    let Some(hub_path) = config.projects.get(HUB_PROJECT_NAME).and_then(project_path) else {
        return;
    };
    let state_path = episodes::state_path(hub_path);
    if prompt.is_none() && !state_path.exists() {
        return;
    }
    let lock_path = state_path.with_file_name(episodes::LOCK_FILENAME);
    let Ok(_guard) = mv_core::lock::acquire(&lock_path, "notify-episodes", StdDuration::ZERO)
    else {
        return;
    };
    let (mut table, corrupt) = episodes::load(hub_path);
    let before = table.clone();
    let current = prompt.map(|prompt| {
        (
            format!("nexus_parked|{}|{pane}|{prompt}", project.name),
            prompt,
        )
    });
    // One episode per project: another pane or prompt, or a name the project
    // had before a rename, ends the old one.
    table.retain(|key, _| {
        current.as_ref().is_some_and(|(current, _)| current == key)
            || !std::iter::once(&project.name)
                .chain(&project.previous_names)
                .any(|name| key.starts_with(&format!("nexus_parked|{name}|")))
    });
    if let Some((key, prompt)) = current {
        let after = time::Duration::minutes(i64::from(config.liveness_check_after_minutes));
        let due = episodes::process_episode(
            &mut table,
            &key,
            Some(true),
            now,
            Some(after),
            false,
            corrupt,
        );
        if let Some(episode) = table.get_mut(&key).filter(|_| due) {
            match mail_parked_nexus(
                hub_path,
                &project.name,
                pane,
                prompt,
                &episode.first_seen,
                now,
            ) {
                Ok(()) => episode.alerted = true,
                Err(error) => eprintln!(
                    "warning: {}: could not mail the hub about its parked Nexus: {error}",
                    project.name
                ),
            }
        }
    }
    if table != before {
        let _ = episodes::save(hub_path, &table);
    }
}

/// The one mail of a parked-Nexus episode, from the hub to itself like the
/// low-disk notice, so `[activity.pairs]` does not gate it. Its id is fixed
/// for the episode: a repeat after a lost save is dropped as already sent.
fn mail_parked_nexus(
    hub_path: &Path,
    project_name: &str,
    pane: &str,
    prompt: &str,
    first_seen: &str,
    now: OffsetDateTime,
) -> Result<(), String> {
    let since = mv_core::time::parse_flexible(first_seen).unwrap_or(now);
    let body = format!(
        "Nexus check: the Nexus of {project_name} (pane {}) is parked on a prompt: {prompt}. \
         Seen there for {}, since {first_seen}. It gets no sweep tick until someone answers \
         it in that pane.\n\
         Report only: nothing was typed, answered or dismissed. This prompt is mailed once.",
        mv_board::layout::sanitize_field(pane),
        mv_state::tasks::format_elapsed(now - since),
    );
    let id = mv_state::nudge_memory::fingerprint(&format!(
        "nexus-parked\n{project_name}\n{pane}\n{prompt}\n{first_seen}"
    ));
    mv_state::activity::send_message(
        &mv_state::activity::ProjectLog::open(HUB_PROJECT_NAME, hub_path),
        &id,
        HUB_PROJECT_NAME,
        HUB_PROJECT_NAME,
        &body,
        false,
        None,
        true,
        &mv_core::redact::redact_text,
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// The last three lines of a pane, without escape sequences. The whole screen
/// is redacted before the lines are picked, so a secret spanning several rows
/// is still recognised.
fn lane_screen_excerpt(text: &str) -> Vec<String> {
    let clean: Vec<String> = text.lines().map(mv_board::layout::sanitize_field).collect();
    let redacted = mv_core::redact::redact_text(&clean.join("\n"));
    mv_engine::health::last_screen_lines(&redacted, 3)
        .into_iter()
        .map(|line| line.trim().chars().take(LANE_SCREEN_LINE_CHARS).collect())
        .collect()
}

/// `parked-on-prompt: <ids>` and `dead-launch: <ids>` for the summary line,
/// printed on every pass while the lane stays there, mailed or not.
fn lane_screen_notes(parked: &[ParkedLane]) -> Vec<String> {
    let mut by_label: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for lane in parked {
        if let Some(label) = lane.screen.label() {
            by_label.entry(label).or_default().push(&lane.task_id);
        }
    }
    by_label
        .into_iter()
        .map(|(label, mut ids)| {
            ids.sort_unstable();
            format!("{label}: {}", ids.join(", "))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    fn run_with(
        args: &clap::ArgMatches,
        agents: &mut impl mv_state::tasks::AgentPanes,
        herdr: &mut impl mv_engine::runner::Herdr,
    ) -> Result<(), crate::exit::Failure> {
        super::run_with(
            args,
            agents,
            herdr,
            &mut |_, _, _| Vec::new(),
            super::ProcessProbe::Snapshot(Some(Vec::new())),
        )
    }

    use super::*;
    use crate::args;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;
    use mv_engine::input_line::{input_line, InputLine, TYPING, UNREADABLE};
    use mv_herdr::argv::HerdrCommand;
    use mv_herdr::envelope::CommandResult;
    use mv_state::tasks::{close_merged_backlog_links, LiveAgent};
    use serde_json::json;
    use std::time::Duration;

    /// Card `20261114-b-f1badb`: every `run_with`/`state_dir_from_config`/
    /// `push_picker_ntfy` call in this file reaches
    /// `mv_config::load::config_state_dir_from_env`, which panics
    /// (`crates/mv-config/src/load.rs:289`) on the `.cargo/config.toml`-forced
    /// `MULTIVERSE_STATE_DIR` sentinel (card `20261110-b-590e00`) unless
    /// something has already overridden it — same failure mode
    /// `commands::dispatch`'s, `commands::council`'s, and
    /// `commands::review_policy`'s own `StateDirEnvGuard` of the same name
    /// already close. The three vars live here, lock-free, so a test that
    /// already holds this file's one process-wide env lock via
    /// `PmsetBinGuard`/`NtfyUrlGuard`/`CodexBinGuard` can fold them in
    /// directly instead of locking a second time on the same thread, which
    /// would deadlock (`std::sync::Mutex` is not reentrant).
    struct StateDirEnvOverride {
        _dir: tempfile::TempDir,
        previous_state_dir: Option<std::ffi::OsString>,
        previous_plugin_state_dir: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    impl StateDirEnvOverride {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous_state_dir = std::env::var_os("MULTIVERSE_STATE_DIR");
            let previous_plugin_state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR");
            let previous_config = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_STATE_DIR", dir.path());
            std::env::set_var("HERDR_PLUGIN_STATE_DIR", dir.path());
            std::env::remove_var("MULTIVERSE_CONFIG");
            Self {
                _dir: dir,
                previous_state_dir,
                previous_plugin_state_dir,
                previous_config,
            }
        }
    }

    impl Drop for StateDirEnvOverride {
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

    /// Standalone use, for a test that holds no other env guard: wraps
    /// [`HerdrEnvGuard::unreachable`] (this file's one process-wide env
    /// lock, same as `PmsetBinGuard`/`NtfyUrlGuard`/`CodexBinGuard` below)
    /// together with [`StateDirEnvOverride`] above. A test that already
    /// holds the lock via one of those three must use
    /// `StateDirEnvOverride` directly instead — see their own call sites.
    ///
    /// `_state` must stay declared before `_herdr`: struct fields drop in
    /// declaration order, and the env must be restored while the lock is
    /// still held, same as `NtfyUrlGuard`'s own `_state`-before-`_lock`
    /// order below. Declared the other way around, `_herdr`'s lock would
    /// release before `_state` restores the env, letting another thread's
    /// guard acquire the lock and read this guard's still-overridden env.
    struct StateDirEnvGuard {
        _state: StateDirEnvOverride,
        _herdr: HerdrEnvGuard,
    }

    impl StateDirEnvGuard {
        fn new() -> Self {
            Self {
                _herdr: HerdrEnvGuard::unreachable(),
                _state: StateDirEnvOverride::new(),
            }
        }
    }

    #[test]
    fn sleep_minutes_from_lines_sums_both_line_shapes_and_floors_a_capped_window_critic_h1() {
        let lines = vec![
            "host: slept 2026-11-04T01:00:00Z-2026-11-04T02:05:00Z (65 min, battery)".to_string(),
            "host: slept from before 2026-11-04T00:00:00Z-2026-11-04T02:00:00Z (120+ min, AC)"
                .to_string(),
            "not a sleep line at all".to_string(),
        ];
        assert_eq!(sleep_minutes_from_lines(&lines), 65 + 120);
        assert_eq!(sleep_minutes_from_lines(&[]), 0);
    }

    struct FakeAgents {
        panes: Vec<String>,
    }

    impl AgentPanes for FakeAgents {
        fn list(&mut self) -> Vec<LiveAgent> {
            self.panes
                .iter()
                .map(|pane_id| LiveAgent {
                    pane_id: pane_id.clone(),
                })
                .collect()
        }
        fn close(&mut self, pane_id: &str) -> bool {
            self.panes.retain(|pane| pane != pane_id);
            true
        }
    }

    /// [`FakeAgents`] carries no agent name, which `AgentPanes::list_checked`'s
    /// own default (card `20261103-b-695405`) reports as `name: None` — fine
    /// for every test above that never reaches a nudge/resume/cap send, but
    /// `sweep_nudges`'s own fresh-listing identity re-check (added for that
    /// same card) now requires the pane's live agent name to equal the
    /// dispatching task's recorded `agent=`, so a test asserting an actual
    /// send must be able to report one. `(pane_id, name)` pairs, not the
    /// `AgentState` every entry reports `Working` regardless of what the
    /// send path itself gates on elsewhere (readiness, if any, is checked
    /// off the same listing before this one's ever consulted).
    struct NamedFakeAgents {
        panes: Vec<(String, String)>,
    }

    impl AgentPanes for NamedFakeAgents {
        fn list(&mut self) -> Vec<LiveAgent> {
            self.panes
                .iter()
                .map(|(pane_id, _)| LiveAgent {
                    pane_id: pane_id.clone(),
                })
                .collect()
        }
        fn close(&mut self, pane_id: &str) -> bool {
            self.panes.retain(|(pane, _)| pane != pane_id);
            true
        }
        fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
            Some(
                self.panes
                    .iter()
                    .map(|(pane_id, name)| mv_state::tasks::LiveAgentStatus {
                        pane_id: pane_id.clone(),
                        name: Some(name.clone()),
                        status: Some(mv_herdr::envelope::AgentState::Working),
                    })
                    .collect(),
            )
        }
    }

    /// A [`Herdr`] that must never be called — every existing test below
    /// either never ticks, or only ticks a halted/no-orchestrator/fresh
    /// project, none of which ever reach Herdr.
    struct NullHerdr;

    impl Herdr for NullHerdr {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            panic!("unexpected Herdr call: {:?}", command.argv);
        }
    }

    /// A single-project, single-pane fake backing finding 1's own tick
    /// tests: one workspace/pane/agent triple an operator would see for a
    /// freshly opened project, plus a scripted landing sequence for
    /// `agent get` (`deliver_heartbeat`'s own polling loop).
    struct TickFake {
        project_root: std::path::PathBuf,
        agent_status: &'static str,
        pane_text: &'static str,
        landed_status: &'static str,
        prompt_calls: u32,
    }

    impl Herdr for TickFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let ok = |payload: serde_json::Value| CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(payload),
                protocol_error: None,
            };
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("workspace", "list") => Ok(ok(json!({"result": {"workspaces": [
                    {"workspace_id": "w1", "label": "sandbox"},
                ]}}))),
                ("pane", "list") => Ok(ok(json!({"result": {"panes": [
                    {"pane_id": "w1:p1", "workspace_id": "w1", "cwd": self.project_root.to_string_lossy()},
                ]}}))),
                ("agent", "list") => Ok(ok(json!({"result": {"agents": [
                    {"name": "sandbox-nexu-al", "pane_id": "w1:p1", "agent_status": self.agent_status, "state_change_seq": 1},
                ]}}))),
                ("pane", "read") | ("agent", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.pane_text.to_string(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                ("agent", "prompt") => {
                    self.prompt_calls += 1;
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    })
                }
                ("agent", "get") => Ok(ok(json!({"result": {"agent": {
                    "name": "sandbox-nexu-al",
                    "pane_id": "w1:p1",
                    "agent_status": self.landed_status,
                    "state_change_seq": 2,
                }}}))),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    #[test]
    fn resumed_nexus_refuses_damaged_and_directory_breaker_state_and_keeps_park() {
        let _guard = StateDirEnvGuard::new();
        for directory in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::commands::canonical(dir.path()).unwrap();
            let config_path =
                write_sandbox_config_with_interactive_seat(&root.join("config"), &root);
            let config = load_sandbox(&config_path);
            let state_dir = state_dir_from_config(&config_path);
            std::fs::create_dir_all(&state_dir).unwrap();
            let path = mv_state::breaker_store::store_path(&state_dir);
            if directory {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, b"{not json").unwrap();
            }
            let account = &config.accounts["alpha"];
            let error = seat_unfit(
                account,
                true,
                &config,
                &state_dir,
                &GaugeMap::new(),
                &[],
                &HashMap::new(),
                false,
                mv_core::time::now_utc(),
            )
            .unwrap_err();
            assert!(error.to_string().contains(&path.display().to_string()));
            super::super::lifecycle::write_sidecar(&root, "quota-wrapped").unwrap();
            super::super::lifecycle::write_passdown(&root, "Continue later").unwrap();
            let park = QuotaPark {
                pool: account.pool.clone(),
                seat: account.name.clone(),
                resets_at: Some("2020-01-01T00:00:00Z".into()),
                parked_at: "2019-12-31T23:00:00Z".into(),
                ..QuotaPark::default()
            };
            super::super::lifecycle::write_quota_park(&root, &park.render()).unwrap();
            let park_path = root.join(super::super::lifecycle::QUOTA_PARK_FILE);
            let before = std::fs::read(&park_path).unwrap();
            let pass = quota_pass(
                &[&config.projects["sandbox"]],
                &config,
                &GaugeMap::new(),
                &[],
                &mut NullHerdr,
                false,
                &zero_timing(),
                mv_core::time::now_utc(),
            );
            assert!(pass.store_error);
            assert!(
                pass.lines
                    .iter()
                    .any(|line| line.contains(&path.display().to_string())
                        && line.contains("aside to reset")),
                "{:?}",
                pass.lines
            );
            assert!(pass.outcomes["sandbox"].starts_with("quota parked: degraded:"));
            assert_eq!(std::fs::read(&park_path).unwrap(), before);
            assert_eq!(
                super::super::lifecycle::sidecar_value(&root)
                    .unwrap()
                    .as_deref(),
                Some("quota-wrapped")
            );
            if directory {
                std::fs::remove_dir(&path).unwrap();
            } else {
                assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
                std::fs::remove_file(&path).unwrap();
            }
        }
    }

    fn sweep_admission_store_tick(shape: &str) {
        let _guard = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let active = root.join("active");
        let parked = root.join("parked");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&parked).unwrap();
        let config_path = write_sandbox_config_with_interactive_seat(&root.join("config"), &active);
        let mut content = std::fs::read_to_string(&config_path).unwrap();
        content.push_str(&format!(
            "\n[projects.a-parked]\npath = {:?}\n",
            parked.to_str().unwrap()
        ));
        std::fs::write(&config_path, content).unwrap();
        let config = load_sandbox(&config_path);
        let state_dir = state_dir_from_config(&config_path);
        std::fs::create_dir_all(&state_dir).unwrap();
        let path = mv_state::breaker_store::store_path(&state_dir);
        match shape {
            "damaged" => std::fs::write(&path, b"{not json").unwrap(),
            "directory" => std::fs::create_dir(&path).unwrap(),
            "missing" => {}
            _ => unreachable!(),
        }
        super::super::lifecycle::write_sidecar(&parked, "quota-wrapped").unwrap();
        super::super::lifecycle::write_passdown(&parked, "Continue later").unwrap();
        let account = &config.accounts["alpha"];
        let park = QuotaPark {
            pool: account.pool.clone(),
            seat: account.name.clone(),
            resets_at: Some("2099-01-01T00:00:00Z".into()),
            parked_at: mv_core::time::format_seconds_utc(mv_core::time::now_utc()),
            ..QuotaPark::default()
        };
        super::super::lifecycle::write_quota_park(&parked, &park.render()).unwrap();
        let park_path = parked.join(super::super::lifecycle::QUOTA_PARK_FILE);
        let before = std::fs::read(&park_path).unwrap();
        let mut herdr = TickFake {
            project_root: active,
            agent_status: "idle",
            pane_text: IDLE_COMPOSER,
            landed_status: "working",
            prompt_calls: 0,
        };
        let mut agents = NamedFakeAgents {
            panes: vec![("w1:p1".into(), "sandbox-nexu-al".into())],
        };
        let result = run_with(
            &matches(&["sweep", "--tick", "--config", config_path.to_str().unwrap()]),
            &mut agents,
            &mut herdr,
        );
        if shape == "missing" {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code(), 1);
            assert!(
                error.to_string().contains(&path.display().to_string()),
                "{error}"
            );
            assert!(error.to_string().contains("aside to reset"), "{error}");
        }
        assert_eq!(
            herdr.prompt_calls, 1,
            "other project's heartbeat still runs after the store refusal"
        );
        assert_eq!(std::fs::read(&park_path).unwrap(), before);
        assert_eq!(
            super::super::lifecycle::sidecar_value(&parked)
                .unwrap()
                .as_deref(),
            Some("quota-wrapped")
        );
        let status = std::fs::read_to_string(state_dir.join("status/status.json")).unwrap();
        if shape != "missing" {
            assert!(
                status.contains("degraded: admission state unreadable:"),
                "{status}"
            );
        }
        if shape == "damaged" {
            assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        }
        if shape == "directory" {
            assert!(path.is_dir());
        }
    }

    #[test]
    fn sweep_damaged_breaker_store_keeps_hold_finishes_other_work_and_exits_one() {
        sweep_admission_store_tick("damaged");
    }

    #[test]
    fn sweep_directory_breaker_store_keeps_hold_finishes_other_work_and_exits_one() {
        sweep_admission_store_tick("directory");
    }

    #[test]
    fn sweep_missing_breaker_store_keeps_normal_admission_and_recovery() {
        sweep_admission_store_tick("missing");
    }

    #[test]
    fn summary_line_matches_every_sweep_conformance_scenario() {
        use mv_state::tasks::SweepReport;

        assert_eq!(
            project_summary_line(
                "sandbox",
                &SweepReport {
                    in_progress_before: 1,
                    in_progress_after: 1,
                    recorded: 1,
                    reclaimed: 0,

                    expired: 0,
                    ..Default::default()
                },
                &[],
            ),
            "sandbox: in progress 1 -> 1, recorded 1, reclaimed 0",
            "sweep-dry-run-preview"
        );
        assert_eq!(
            project_summary_line(
                "sandbox",
                &SweepReport {
                    in_progress_before: 1,
                    in_progress_after: 0,
                    recorded: 1,
                    reclaimed: 0,

                    expired: 0,
                    ..Default::default()
                },
                &[],
            ),
            "sandbox: in progress 1 -> 0, recorded 1, reclaimed 0",
            "sweep-reconcile-records-outcome"
        );
        assert_eq!(
            project_summary_line("sandbox", &SweepReport::default(), &[]),
            "sandbox: in progress 0 -> 0, recorded 0, reclaimed 0",
            "sweep-under-halt-tick-skipped"
        );
        assert_eq!(
            project_summary_line(
                "sandbox",
                &SweepReport {
                    in_progress_before: 0,
                    in_progress_after: 0,
                    recorded: 0,
                    reclaimed: 1,

                    expired: 0,
                    ..Default::default()
                },
                &[],
            ),
            "sandbox: in progress 0 -> 0, recorded 0, reclaimed 1",
            "sweep-reclaim-closes-clean-pane"
        );
    }

    #[test]
    fn summary_line_joins_project_notes_exactly_like_python() {
        let report = mv_state::tasks::SweepReport {
            in_progress_before: 2,
            in_progress_after: 2,
            ..Default::default()
        };
        let notes = [
            "awaiting, pane gone: task-a (2 hr), task-b (1 hr)".to_string(),
            "expired: task-a (lease expired), task-b (lease expired)".to_string(),
            "warning: process-cwd probe unknown".to_string(),
        ];
        for (count, expected) in [
            (0, "sandbox: in progress 2 -> 2, recorded 0, reclaimed 0"),
            (1, "sandbox: in progress 2 -> 2, recorded 0, reclaimed 0; awaiting, pane gone: task-a (2 hr), task-b (1 hr)"),
            (3, "sandbox: in progress 2 -> 2, recorded 0, reclaimed 0; awaiting, pane gone: task-a (2 hr), task-b (1 hr); expired: task-a (lease expired), task-b (lease expired); warning: process-cwd probe unknown"),
        ] {
            assert_eq!(project_summary_line("sandbox", &report, &notes[..count]), expected);
        }
    }

    /// Card `20261218-b-79595e`: each degraded condition names itself on
    /// the summary line, the retry marker is written on a failed append,
    /// kept while nothing can retry it, and cleared by the next clean pass;
    /// a healthy pass adds nothing.
    #[test]
    fn degraded_notes_name_each_condition_and_drive_the_retry_marker() {
        use mv_state::tasks::{read_routing_retry, routing_retry_path, SweepReport};
        let state = tempfile::tempdir().unwrap();
        let now = mv_core::time::now_utc();
        let healthy = SweepReport::default();
        assert!(degraded_notes(state.path(), "sandbox", &healthy, false, now).is_empty());
        assert!(degraded_notes(state.path(), "sandbox", &healthy, true, now).is_empty());
        assert!(!routing_retry_path(state.path(), "sandbox").exists());

        let herdr_down = SweepReport {
            herdr_unavailable: true,
            ..Default::default()
        };
        let notes = degraded_notes(state.path(), "sandbox", &herdr_down, false, now);
        assert_eq!(
            notes,
            vec!["degraded: herdr listing unavailable; reconcile skipped".to_string()]
        );
        assert_eq!(
            project_summary_line("sandbox", &herdr_down, &notes),
            "sandbox: in progress 0 -> 0, recorded 0, reclaimed 0; \
             degraded: herdr listing unavailable; reconcile skipped"
        );

        let failed = SweepReport {
            in_progress_before: 2,
            in_progress_after: 2,
            append_failed: vec!["task-a".to_string(), "task-b".to_string()],
            append_error: Some("No space left on device (os error 28)".to_string()),
            ..Default::default()
        };
        let notes = degraded_notes(state.path(), "sandbox", &failed, false, now);
        assert_eq!(
            project_summary_line("sandbox", &failed, &notes),
            "sandbox: in progress 2 -> 2, recorded 0, reclaimed 0; \
             degraded: routing append failed; 2 outcomes not recorded (task-a, task-b); retry pending"
        );
        let marker = read_routing_retry(state.path(), "sandbox").expect("retry marker written");
        assert_eq!(marker.tasks, vec!["task-a", "task-b"]);
        assert_eq!(marker.error, "No space left on device (os error 28)");

        // Nothing can retry without a listing, and a preview never
        // touches the marker: both keep it and name it.
        let since = marker.since.clone();
        let pending = format!("routing retry pending since {since} (2 outcomes not recorded)");
        assert_eq!(
            degraded_notes(state.path(), "sandbox", &herdr_down, false, now),
            vec![
                "degraded: herdr listing unavailable; reconcile skipped".to_string(),
                pending.clone()
            ]
        );
        assert_eq!(
            degraded_notes(state.path(), "sandbox", &healthy, true, now),
            vec![pending]
        );
        assert!(routing_retry_path(state.path(), "sandbox").exists());

        // The next clean pass with a listing clears it, once.
        assert_eq!(
            degraded_notes(state.path(), "sandbox", &healthy, false, now),
            vec!["routing append recovered; retry marker cleared".to_string()]
        );
        assert!(!routing_retry_path(state.path(), "sandbox").exists());
        assert!(degraded_notes(state.path(), "sandbox", &healthy, false, now).is_empty());
    }

    #[test]
    fn failed_convergence_notes_never_claim_success_and_keep_the_retry_marker() {
        use mv_state::tasks::{LeaseExpiry, SupersedeResult, SweepReport, TaskStatus};

        let state = tempfile::tempdir().unwrap();
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        for expiry in [false, true] {
            let mut report = SweepReport {
                append_failed: vec!["task-a".to_string()],
                append_error: Some("injected append failure".to_string()),
                ..Default::default()
            };
            if expiry {
                report.expired_tasks.push(LeaseExpiry {
                    task_id: "task-a".to_string(),
                    state: "lease expired".to_string(),
                    recorded: false,
                    append_error: report.append_error.clone(),
                });
            } else {
                report.superseded.push(SupersedeResult {
                    task_id: "task-a".to_string(),
                    status: TaskStatus::Done,
                    state: "superseded-merged",
                    reason: "branch landed".to_string(),
                    recorded: false,
                    append_error: report.append_error.clone(),
                });
            }
            let kind = if expiry { "expired" } else { "superseded" };
            let mut notes = degraded_notes(state.path(), "sandbox", &report, false, now);
            notes.extend(convergence_notes(&report, false));
            assert_eq!(notes, vec![
                "degraded: routing append failed; 1 outcome not recorded (task-a); retry pending".to_string(),
                format!("not recorded: {kind} task-a"),
            ]);
            let marker = mv_state::tasks::read_routing_retry(state.path(), "sandbox").unwrap();
            assert_eq!(marker.tasks, vec!["task-a"]);
            assert_eq!(
                convergence_notes(&report, true).len(),
                1,
                "dry-run previews remain visible"
            );
            assert!(
                degraded_notes(state.path(), "sandbox", &SweepReport::default(), true, now)[0]
                    .starts_with("routing retry pending since")
            );
            assert!(mv_state::tasks::routing_retry_path(state.path(), "sandbox").exists());

            report.append_failed.clear();
            report.append_error = None;
            if expiry {
                report.expired_tasks[0].recorded = true;
                report.expired_tasks[0].append_error = None;
            } else {
                report.superseded[0].recorded = true;
                report.superseded[0].append_error = None;
            }
            assert_eq!(
                degraded_notes(state.path(), "sandbox", &report, false, now),
                vec!["routing append recovered; retry marker cleared"]
            );
            assert!(!mv_state::tasks::routing_retry_path(state.path(), "sandbox").exists());
            assert!(convergence_notes(&report, false)[0].starts_with(&format!("{kind}: task-a (")));
        }
    }

    fn matches(argv: &[&str]) -> clap::ArgMatches {
        let m = args::command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .unwrap();
        m.subcommand_matches("sweep").unwrap().clone()
    }

    #[test]
    fn unconfigured_sweep_needs_config() {
        // Card `20261115-b-87937d`: `tempfile::tempdir()` is removed on
        // drop, including on a panic mid-test, unlike the plain
        // `std::env::temp_dir().join(...)` this replaced, which only
        // cleaned up at this test's own trailing `remove_dir_all`.
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let config_arg = dir.join("missing-config.toml");
        let mut agents = FakeAgents { panes: Vec::new() };
        let err = run_with(
            &matches(&["sweep", "--config", &config_arg.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap_err();
        assert_eq!(err.code(), 3);
    }

    fn write_sandbox_config(
        dir: &std::path::Path,
        project_root: &std::path::Path,
    ) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[projects.sandbox]\npath = {:?}\n", project_root.display()),
        )
        .unwrap();
        config_path
    }

    /// Same as [`write_sandbox_config`], with one interactive seat
    /// configured — the tick's own precondition for ever looking for a
    /// Nexus orchestrator at all.
    fn write_sandbox_config_with_interactive_seat(
        dir: &std::path::Path,
        project_root: &std::path::Path,
    ) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = {:?}\n\n\
                 [accounts.alpha]\n\
                 kind = \"claude\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
                 config_dir = \"<<PLACEHOLDER: x>>\"\n\
                 command = \"claude-interactive\"\n\
                 interactive = true\n",
                project_root.display()
            ),
        )
        .unwrap();
        config_path
    }

    fn load_sandbox(config_path: &std::path::Path) -> mv_config::load::Config {
        mv_config::load::load_config(config_path).unwrap()
    }

    // Unix only: it runs a Unix command.
    #[cfg(unix)]
    #[test]
    fn sweep_uses_checked_task_and_mail_snapshots_after_a_log_swap() {
        struct SwapAgents {
            log: PathBuf,
            replacement: &'static str,
            swapped: bool,
        }
        impl AgentPanes for SwapAgents {
            fn list(&mut self) -> Vec<LiveAgent> {
                if !self.swapped {
                    self.swapped = true;
                    std::fs::remove_file(&self.log).unwrap();
                    if self.replacement == "symlink" {
                        let other = self.log.with_extension("other");
                        std::fs::write(&other, "").unwrap();
                        std::os::unix::fs::symlink(other, &self.log).unwrap();
                    } else {
                        assert!(std::process::Command::new("mkfifo")
                            .arg(&self.log)
                            .status()
                            .unwrap()
                            .success());
                    }
                }
                Vec::new()
            }
            fn close(&mut self, _: &str) -> bool {
                panic!("no live pane to close")
            }
        }
        for replacement in ["symlink", "fifo"] {
            let _state = StateDirEnvGuard::new();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("project");
            let task = "20261221-scout-aaaaaa";
            let task_dir = root.join(".multiverse/tasks").join(task);
            std::fs::create_dir_all(&task_dir).unwrap();
            std::fs::write(task_dir.join("status"), "done").unwrap();
            std::fs::write(task_dir.join("result.md"), "settled").unwrap();
            let log = root.join(".multiverse/routing.log");
            std::fs::write(
                &log,
                format!("2026-12-21T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\n"),
            )
            .unwrap();
            let activity = mv_state::activity::ProjectLog::open("sandbox", &root);
            mv_state::activity::send_message(
                &activity,
                "ask",
                "peer",
                "sandbox",
                "question",
                true,
                None,
                true,
                &str::to_string,
            )
            .unwrap();
            mv_state::activity::write_marker(&root.join(".multiverse"), 1).unwrap();
            let config = write_sandbox_config(&dir.path().join("config"), &root);
            let mut agents = SwapAgents {
                log,
                replacement,
                swapped: false,
            };
            let observed = std::rc::Rc::new(std::cell::Cell::new(false));
            let saw = observed.clone();
            SWEEP_OBSERVER.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |report, notes| {
                    assert_eq!(report.in_progress_before, 1);
                    assert_eq!(report.recorded, 1);
                    assert!(
                        notes.iter().any(|note| note == "mail cursor behind by 1"),
                        "{notes:?}"
                    );
                    saw.set(true);
                }))
            });
            run_with(
                &matches(&["sweep", "--dry-run", "--config", config.to_str().unwrap()]),
                &mut agents,
                &mut NullHerdr,
            )
            .unwrap();
            assert!(agents.swapped);
            assert!(
                observed.get(),
                "project was swept from its original history"
            );
        }
    }

    #[test]
    fn reports_a_per_project_summary_line_and_reconciles_a_settled_task() {
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(project_root.join(".multiverse/tasks/20250101-fixer-aaaaaa"))
            .unwrap();
        std::fs::write(
            project_root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            project_root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        )
        .unwrap();
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        let log = std::fs::read_to_string(project_root.join(".multiverse/routing.log")).unwrap();
        assert!(log.lines().last().unwrap().contains("state=reconciled"));
    }

    /// Cards `20261230-b-e5d490` and `20261230-b-bfa520`. Answer `true` for
    /// every pane in the closure given to `sweep_project_from_tasks` and the
    /// sweep closes the pane with the person's text in it. Apply the rule for
    /// a held brief to every failed start and the splash screen stays open.
    // Unix only: Windows closes no pane.
    #[cfg(unix)]
    #[test]
    fn a_sweep_leaves_a_failed_start_with_text_in_its_input_line_open() {
        const TASK: &str = "20250101-scout-aaaaaa";
        struct HeldPane {
            screen: String,
            closed: bool,
        }
        impl AgentPanes for HeldPane {
            fn list(&mut self) -> Vec<LiveAgent> {
                vec![LiveAgent {
                    pane_id: "w1:p1".into(),
                }]
            }
            fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
                Some(vec![mv_state::tasks::LiveAgentStatus {
                    pane_id: "w1:p1".into(),
                    name: Some("demo-scou-cl".into()),
                    status: Some(mv_herdr::envelope::AgentState::Idle),
                }])
            }
            fn pane_label(&mut self, _: &str) -> Option<String> {
                Some(format!("scout {TASK}"))
            }
            fn read_styled(&mut self, pane_id: &str) -> Option<String> {
                assert_eq!(pane_id, "w1:p1");
                Some(self.screen.clone())
            }
            fn close(&mut self, _: &str) -> bool {
                self.closed = true;
                true
            }
        }

        let _state = StateDirEnvGuard::new();
        let rule = "────────────────────────────────────────";
        let shows = |typed: &str| format!("{rule}\n❯ {typed}\n{rule}\n  ? for shortcuts\n");
        let held = mv_state::tasks::BRIEF_HELD;
        for (reason, screen, closed) in [
            (held, shows("half a line"), false),
            (held, "a splash".to_string(), false),
            (held, shows(""), true),
            ("start-error", shows("half a line"), false),
            ("start-error", "a splash".to_string(), true),
            ("start-error", shows(""), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let project_root = dir.path().join("sandbox");
            std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
            let config_path = write_sandbox_config(&dir.path().join("config"), &project_root);
            std::fs::write(
                project_root.join(".multiverse/routing.log"),
                format!(
                    "2025-01-01T00:00:00+00:00\tevent=dispatch\ttask={TASK}\trole=scout\t\
                     agent=demo-scou-cl\n\
                     2025-01-01T00:05:00+00:00\tevent=result\ttask={TASK}\tstatus=failed\t\
                     state=failed-to-start\trevisions=0\tpane=w1:p1\treason={reason}\n"
                ),
            )
            .unwrap();
            let mut agents = HeldPane {
                screen,
                closed: false,
            };
            run_with(
                &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
                &mut agents,
                &mut NullHerdr,
            )
            .unwrap();
            assert_eq!(agents.closed, closed, "{reason}: {:?}", agents.screen);
        }
    }

    #[test]
    fn a_real_sweep_stamps_orchestrator_pass_byte_identical_to_python() {
        let _state = StateDirEnvGuard::new();
        let dir = sandbox_project_root();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut FakeAgents { panes: Vec::new() },
            &mut NullHerdr,
        )
        .unwrap();
        let marker = project_root.join(".multiverse/orchestrator-pass");
        let body = std::fs::read_to_string(&marker).unwrap();
        let (reconcile, rest) = body
            .strip_suffix('\n')
            .unwrap()
            .split_once('\t')
            .expect("tab-separated reconcile/backlog");
        let (backlog_key, stamp) = rest.split_once('=').unwrap();
        assert_eq!(backlog_key, "backlog");
        assert_eq!(reconcile, format!("reconcile={stamp}"));
        assert_eq!(body, format!("reconcile={stamp}\tbacklog={stamp}\n"));
        assert_eq!(stamp.len(), "2026-11-05T12:00:00+00:00".len());
        assert!(stamp.ends_with("+00:00"), "{stamp}");
        mv_core::time::parse_flexible(stamp).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dry_run_sweep_does_not_stamp_orchestrator_pass() {
        let _state = StateDirEnvGuard::new();
        let dir = sandbox_project_root();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);
        run_with(
            &matches(&[
                "sweep",
                "--dry-run",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut FakeAgents { panes: Vec::new() },
            &mut NullHerdr,
        )
        .unwrap();
        assert!(
            !project_root.join(".multiverse/orchestrator-pass").exists(),
            "a dry-run must not stamp orchestrator-pass"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_done_dirty_writing_lane_needs_a_decision() {
        let dir = sandbox_project_root();
        let root = dir.join("sandbox");
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=fixer\taccount=old-seat\tbranch=multiverse/20250101-fixer-aaaaaa\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();
        let lane = root.join(".multiverse/worktrees/20250101-fixer-aaaaaa");
        std::fs::create_dir_all(&lane).unwrap();
        for args in [
            ["init", "-q", "-b", "main"].as_slice(),
            ["config", "user.email", "lane@example.invalid"].as_slice(),
            ["config", "user.name", "Lane Test"].as_slice(),
        ] {
            assert!(mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(&lane)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(lane.join("uncommitted.txt"), "dirty\n").unwrap();

        let tasks = mv_state::tasks::sweep_tasks(&root);
        let now = time::OffsetDateTime::from_unix_timestamp(1_609_459_200).unwrap(); // 2021-01-01
        let dirty_details: BTreeMap<String, String> = tasks
            .iter()
            .filter_map(|task| {
                mv_state::tasks::dirty_done_detail(&root, task)
                    .map(|detail| (task.task_id.clone(), detail))
            })
            .collect();
        let notes = dirty_done_notes(&tasks, &dirty_details, now);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("needs a decision: 20250101-fixer-aaaaaa (done, "),
            "{}",
            notes[0]
        );
        assert!(notes[0].contains("uncommitted.txt"), "{}", notes[0]);
        assert!(notes[0].ends_with("h)"), "{}", notes[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Card `20261115-b-563a72`: the test above feeds `dirty_done_notes`
    /// a `dirty_details` map it built itself, by calling
    /// `mv_state::tasks::dirty_done_detail` per task directly — never
    /// `collect_dirty_details`, the function `sweep_project`/`run_with`
    /// actually call to fill `SweepReport::dirty_details`. Verifying lane
    /// `20261115-builder-58ea8c` (card `20261115-b-1ba758`) found this gap:
    /// mutating `collect_dirty_details` to return an empty map broke only
    /// `mv-state`'s own unit test, while every `mv-cli` `sweep::` test,
    /// including the one above, kept passing. This one instead drives
    /// `mv_state::tasks::sweep_project_with_tasks` — the same call
    /// `commands::sweep::run_with`'s per-project loop makes — so a
    /// regression in `collect_dirty_details` fails here too.
    #[test]
    fn sweep_project_reports_a_done_dirty_unrecorded_lane_through_collect_dirty_details() {
        let dir = sandbox_project_root();
        let root = dir.join("sandbox");
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=fixer\taccount=old-seat\tbranch=multiverse/20250101-fixer-aaaaaa\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();
        let lane = root.join(".multiverse/worktrees/20250101-fixer-aaaaaa");
        std::fs::create_dir_all(&lane).unwrap();
        for args in [
            ["init", "-q", "-b", "main"].as_slice(),
            ["config", "user.email", "lane@example.invalid"].as_slice(),
            ["config", "user.name", "Lane Test"].as_slice(),
        ] {
            assert!(mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(&lane)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(lane.join("uncommitted.txt"), "dirty\n").unwrap();

        // Fake herdr reporting no live panes at all: the started pane is
        // gone, the same "unrecorded" shape the card names.
        let mut agents = FakeAgents { panes: Vec::new() };
        let now = time::OffsetDateTime::from_unix_timestamp(1_609_459_200).unwrap(); // 2021-01-01
        let (report, tasks) = mv_state::tasks::sweep_project_with_tasks(
            &root,
            true,
            60,
            &HashMap::new(),
            now,
            0,
            &mut agents,
        );
        let notes = dirty_done_notes(&tasks, &report.dirty_details, now);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("needs a decision: 20250101-fixer-aaaaaa (done, "),
            "{}",
            notes[0]
        );
        assert!(notes[0].contains("uncommitted.txt"), "{}", notes[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closed_lane_processes_are_reported_and_capped_and_unknown_warns() {
        let dir = sandbox_project_root();
        let root = dir.join("sandbox");
        let task_id = "20250101-fixer-aaaaaa";
        std::fs::create_dir_all(root.join(".multiverse/tasks").join(task_id)).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=fixer\taccount=old-seat\tbranch=multiverse/{task_id}\n\
                 2020-01-01T00:05:00+00:00\tevent=started\ttask={task_id}\tpane=w1:p1\n\
                 2020-01-01T01:00:00+00:00\tevent=result\ttask={task_id}\tstatus=done\tstate=done\trevisions=0\n"
            ),
        )
        .unwrap();
        let lane = root.join(".multiverse/worktrees").join(task_id);
        std::fs::create_dir_all(lane.join("nested")).unwrap();
        let tasks = mv_state::tasks::sweep_tasks(&root);
        assert!(tasks.iter().any(|t| t.recorded), "{tasks:?}");

        let rows: Vec<LaneProcess> = (0..8)
            .map(|i| LaneProcess {
                pid: 4200 + i,
                cwd: lane.join("nested"),
                command: "yes".into(),
                cpu_percent: "99.5".into(),
            })
            .collect();
        let notes = lane_process_notes(&root, &tasks, Some(&rows), None);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with(&format!(
                "lane processes still running: {task_id} pid 4200 yes 99.5%"
            )),
            "{}",
            notes[0]
        );
        assert!(notes[0].contains("pid 4204 yes"), "{}", notes[0]);
        assert!(!notes[0].contains("pid 4205 yes"), "{}", notes[0]);
        assert!(notes[0].contains("(+3 more)"), "{}", notes[0]);

        let sibling = LaneProcess {
            pid: 9,
            cwd: PathBuf::from(format!("{}-other", lane.display())),
            command: "yes".into(),
            cpu_percent: "1.0".into(),
        };
        let mut mixed = rows.clone();
        mixed.push(sibling);
        assert_eq!(
            closed_lane_processes(&root, &tasks, &mixed, None)
                .iter()
                .map(|(id, p)| (id.as_str(), p.pid))
                .collect::<Vec<_>>(),
            (0..8).map(|i| (task_id, 4200 + i)).collect::<Vec<_>>()
        );

        assert_eq!(
            lane_process_notes(&root, &tasks, None, None),
            ["warning: process-cwd probe unknown"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recorded_lane_whose_pane_is_still_live_is_not_reported() {
        // Tighten for card `20261115-b-9815fe`: a recorded-but-still-open
        // reclaimable task (pane gone from Herdr's own cwd listing, but
        // still in this pass's agent listing) must not read as "lane
        // processes still running" — that line should mean the pane is
        // gone and the process remains, not merely that the task is
        // recorded done.
        let dir = sandbox_project_root();
        let root = dir.join("sandbox");
        let task_id = "20250101-fixer-cccccc";
        std::fs::create_dir_all(root.join(".multiverse/tasks").join(task_id)).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=fixer\taccount=old-seat\tbranch=multiverse/{task_id}\n\
                 2020-01-01T00:05:00+00:00\tevent=started\ttask={task_id}\tpane=w1:p1\n\
                 2020-01-01T01:00:00+00:00\tevent=result\ttask={task_id}\tstatus=done\tstate=done\trevisions=0\n"
            ),
        )
        .unwrap();
        let lane = root.join(".multiverse/worktrees").join(task_id);
        std::fs::create_dir_all(&lane).unwrap();
        let tasks = mv_state::tasks::sweep_tasks(&root);
        assert!(tasks.iter().any(|t| t.recorded), "{tasks:?}");
        let rows = vec![LaneProcess {
            pid: 4300,
            cwd: lane.clone(),
            command: "yes".into(),
            cpu_percent: "99.5".into(),
        }];
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: None,
            status: None,
        }];
        assert!(lane_process_notes(&root, &tasks, Some(&rows), Some(&live)).is_empty());
        // Once the pane is no longer in the live listing, the same
        // process is reported again.
        assert_eq!(
            lane_process_notes(&root, &tasks, Some(&rows), Some(&[])).len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_running_lane_process_is_not_reported() {
        let dir = sandbox_project_root();
        let root = dir.join("sandbox");
        let task_id = "20250101-fixer-bbbbbb";
        std::fs::create_dir_all(root.join(".multiverse/tasks").join(task_id)).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\trole=fixer\taccount=old-seat\tbranch=multiverse/{task_id}\n\
                 2020-01-01T00:05:00+00:00\tevent=started\ttask={task_id}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let lane = root.join(".multiverse/worktrees").join(task_id);
        std::fs::create_dir_all(&lane).unwrap();
        let tasks = mv_state::tasks::sweep_tasks(&root);
        assert!(tasks.iter().all(|t| !t.recorded), "{tasks:?}");
        let rows = vec![LaneProcess {
            pid: 4200,
            cwd: lane.clone(),
            command: "yes".into(),
            cpu_percent: "99.5".into(),
        }];
        assert!(lane_process_notes(&root, &tasks, Some(&rows), None).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Guards `MULTIVERSE_PMSET_BIN` behind the crate-wide process-env lock
    /// (`commands::worktrees::herdr_env`) so writers of this var serialize
    /// with every other remaining env-mutating test in this binary. Also
    /// folds in [`StateDirEnvOverride`] (card `20261114-b-f1badb`) rather
    /// than having its own caller hold a second, independent
    /// `StateDirEnvGuard`: that would try to lock the same non-reentrant
    /// mutex twice on one thread and deadlock. `_state` is declared before
    /// `_lock` so its three vars are restored before the lock is released
    /// (struct fields drop in declaration order) — otherwise another
    /// thread could grab the lock and read `MULTIVERSE_STATE_DIR` mid-restore.
    #[cfg(unix)]
    struct PmsetBinGuard {
        previous: Option<String>,
        _state: StateDirEnvOverride,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    #[cfg(unix)]
    impl PmsetBinGuard {
        fn set(value: &std::path::Path) -> Self {
            let lock = crate::commands::worktrees::herdr_env::lock();
            let previous = std::env::var("MULTIVERSE_PMSET_BIN").ok();
            std::env::set_var("MULTIVERSE_PMSET_BIN", value);
            let state = StateDirEnvOverride::new();
            Self {
                previous,
                _state: state,
                _lock: lock,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for PmsetBinGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("MULTIVERSE_PMSET_BIN", value),
                None => std::env::remove_var("MULTIVERSE_PMSET_BIN"),
            }
        }
    }

    /// A scripted `pmset -g log` stand-in: exits 0 with an empty log, so
    /// `mv_engine::hostsleep::report`'s probe succeeds without shelling out
    /// to the real macOS-only binary (AGENTS.md: never exercise the real
    /// fleet, or anything it would reach, during tests).
    #[cfg(unix)]
    fn write_fake_pmset(dir: &std::path::Path) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("fake-pmset.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn card_fd9159_hostsleep_report_runs_once_host_wide_against_the_hub_project() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        let hub_root = dir.join("hub");
        std::fs::create_dir_all(&project_root).unwrap();
        std::fs::create_dir_all(hub_root.join(".multiverse")).unwrap();
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = \"{}\"\n\n[projects.multiverse]\npath = \"{}\"\n",
                project_root.display(),
                hub_root.display(),
            ),
        )
        .unwrap();
        let _pmset = PmsetBinGuard::set(&write_fake_pmset(&dir.join("bin")));

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        // `apply = !dry_run` persisted both hostsleep markers for the hub
        // project — proof `report()` actually ran, not just compiled in.
        assert!(mv_state::hostsleep_store::read_timestamp(
            &hub_root,
            mv_state::hostsleep_store::PMSET_STATE_FILENAME
        )
        .is_some());
        // Never written for a project that is not the configured hub.
        assert!(mv_state::hostsleep_store::read_timestamp(
            &project_root,
            mv_state::hostsleep_store::PMSET_STATE_FILENAME
        )
        .is_none());
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn card_fd9159_a_dry_run_never_persists_the_hostsleep_markers() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let hub_root = dir.join("hub");
        std::fs::create_dir_all(hub_root.join(".multiverse")).unwrap();
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[projects.multiverse]\npath = \"{}\"\n", hub_root.display()),
        )
        .unwrap();
        let _pmset = PmsetBinGuard::set(&write_fake_pmset(&dir.join("bin")));

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&[
                "sweep",
                "--config",
                &config_path.to_string_lossy(),
                "--dry-run",
            ]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        assert!(mv_state::hostsleep_store::read_timestamp(
            &hub_root,
            mv_state::hostsleep_store::PMSET_STATE_FILENAME
        )
        .is_none());
    }

    #[test]
    fn a_fleet_wide_lease_minutes_override_reaches_expire_awaiting() {
        // Finding 4: `[review_policy]`-adjacent fleet config
        // (`awaiting_lease_minutes`) must actually reach
        // `mv_state::tasks::expire_awaiting`, not just live in `Config`
        // unused.
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            "2000-01-01T00:00:00+00:00\tevent=dispatch\ttask=20000101-fixer-aaaaaa\tbranch=main\trole=fixer\n",
        )
        .unwrap();
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "awaiting_lease_minutes = 1\n[projects.sandbox]\npath = {:?}\n",
                project_root.display()
            ),
        )
        .unwrap();

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        let log = std::fs::read_to_string(project_root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.lines().last().unwrap().contains("status=failed"),
            "a 1-minute fleet lease must have already expired this long-stranded task"
        );
    }

    #[test]
    fn a_tick_under_halt_prints_a_skip_line_per_project() {
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(&project_root).unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);
        let state_dir = state_dir_from_config(&config_path);
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            state_dir.join("halt"),
            "{\"reason\": \"testing\", \"since\": \"2026-01-01T00:00:00+00:00\"}\n",
        )
        .unwrap();

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&[
                "sweep",
                "--tick",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();
    }

    #[test]
    fn a_sweep_already_running_skips_the_whole_pass_instead_of_racing_it() {
        // Finding 7: a fleet-wide lock, so two overlapping hub ticks never
        // both reconcile/reclaim the same pass. Holding the lock exactly
        // the way a concurrent sweep would, this run must touch nothing —
        // the stale task below would otherwise be reconciled.
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(project_root.join(".multiverse/tasks/20250101-fixer-aaaaaa"))
            .unwrap();
        std::fs::write(
            project_root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            project_root.join(".multiverse/tasks/20250101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        )
        .unwrap();
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);
        let state_dir = state_dir_from_config(&config_path);

        let held = mv_state::tasks::try_acquire_sweep_lock(&state_dir).unwrap();
        let mv_state::tasks::SweepLock::Acquired(_guard) = held else {
            panic!("the lock must be free at the start of this test");
        };

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        let log = std::fs::read_to_string(project_root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log.lines().count(),
            2,
            "a sweep that lost the lock must touch nothing"
        );
    }

    // --- tick_outcome (finding 1, card 20261102-b-4f86db) ------------------

    /// Card `20261115-b-87937d`: this is the one choke point roughly 50 of
    /// this file's test temp-dirs share, so making it panic-safe covers all
    /// of them at once. Wraps `tempfile::TempDir` (already this file's own
    /// `StateDirEnvOverride` idiom) in an `Arc` so the many call sites below
    /// that clone the returned root keep compiling unchanged: the directory
    /// is removed on drop of the last clone, including on a panic mid-test,
    /// which the plain `PathBuf` this replaced did not — it only cleaned up
    /// at each test's own trailing `remove_dir_all`. `TempDir`'s own
    /// randomized suffix also replaces the PID-plus-nanos-plus-counter
    /// scheme card `20261103-b-08ec29` added for the same collision-proofing
    /// purpose.
    #[derive(Clone)]
    struct SandboxDir(std::sync::Arc<tempfile::TempDir>);

    impl std::ops::Deref for SandboxDir {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            self.0.path()
        }
    }

    impl AsRef<std::path::Path> for SandboxDir {
        fn as_ref(&self) -> &std::path::Path {
            self.0.path()
        }
    }

    fn sandbox_project_root() -> SandboxDir {
        SandboxDir(std::sync::Arc::new(tempfile::tempdir().unwrap()))
    }

    #[test]
    fn tick_pane_cache_does_not_repeat_failed_scoped_probes() {
        struct Unreachable {
            calls: usize,
        }
        impl Herdr for Unreachable {
            fn call(
                &mut self,
                _command: &HerdrCommand,
                _timeout: StdDuration,
            ) -> Result<CommandResult, RunnerError> {
                self.calls += 1;
                Err(RunnerError::Refused("unreachable".into()))
            }
        }
        let mut fake = Unreachable { calls: 0 };
        let mut cache = TickPaneCache {
            herdr: &mut fake,
            panes: HashMap::new(),
        };
        for workspace in ["w1", "w1", "w2", "w2"] {
            assert!(cache
                .call(&herdr_argv::pane_list(Some(workspace)), StdDuration::ZERO)
                .is_err());
        }
        // Roster snapshots must remain fresh even after a scoped probe fails.
        for _ in 0..2 {
            assert!(cache
                .call(&herdr_argv::agent_list(), StdDuration::ZERO)
                .is_err());
        }
        assert_eq!(fake.calls, 4);
    }

    #[test]
    fn initial_roster_requires_one_named_current_or_legacy_nexus() {
        let root = sandbox_project_root();
        let config_path = write_sandbox_config_with_interactive_seat(&root.join("config"), &root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        assert!(!orchestrator_listed(project, &config, &[]));
        for (name, expected) in [
            ("sandbox-nexu-al", true),
            ("sandbox-orch-al", true),
            ("sandbox-buil-al", false),
            ("other-nexu-al", false),
        ] {
            let live = mv_state::tasks::LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some(name.to_string()),
                status: Some(mv_herdr::envelope::AgentState::Working),
            };
            assert_eq!(
                orchestrator_listed(project, &config, std::slice::from_ref(&live)),
                expected
            );
            assert!(!orchestrator_listed(
                project,
                &config,
                &[live.clone(), live]
            ));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tick_outcome_sends_the_heartbeat_once_and_confirms_landing() {
        let project_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "idle",
            pane_text: IDLE_COMPOSER,
            landed_status: "working",
            prompt_calls: 0,
        };
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            false,
            &Timing::default(),
            mv_core::time::now_utc(),
        );
        assert_eq!(outcome, "ticked");
        assert_eq!(fake.prompt_calls, 1);

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn a_tick_held_back_by_a_half_typed_line_says_so_and_goes_out_on_the_next_pass() {
        let project_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "idle",
            pane_text: "",
            landed_status: "working",
            prompt_calls: 0,
        };
        for (screen, expected, sent) in [
            ("Ready >\n❯ please also\n────────\n", TYPING, 0),
            ("Ready >\n❯ p\n────────\n", TYPING, 0),
            ("Ready >\n", UNREADABLE, 0),
            (
                "Ready >\n❯ \u{1b}[2mTry a sample\u{1b}[0m\n────────\n",
                "ticked",
                1,
            ),
            (IDLE_COMPOSER, "ticked", 2),
        ] {
            fake.pane_text = screen;
            let outcome = tick_outcome(
                project,
                &project_root,
                &config,
                &mut fake,
                false,
                &Timing::default(),
                mv_core::time::now_utc(),
            );
            let expected = match expected {
                "ticked" => expected.to_string(),
                reason => format!("skipped ({reason})"),
            };
            assert_eq!(outcome, expected, "{screen:?}");
            assert_eq!(fake.prompt_calls, sent, "{screen:?}");
        }
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn tick_outcome_dry_run_never_sends_but_still_reports_ticked() {
        let project_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "idle",
            pane_text: IDLE_COMPOSER,
            landed_status: "idle",
            prompt_calls: 0,
        };
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            true,
            &Timing::default(),
            mv_core::time::now_utc(),
        );
        assert_eq!(outcome, "ticked");
        assert_eq!(
            fake.prompt_calls, 0,
            "a dry run must never call `agent prompt`"
        );

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn tick_outcome_reports_no_orchestrator_without_an_interactive_account() {
        let project_root = sandbox_project_root();
        let config_path = write_sandbox_config(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        // NullHerdr panics on any call: no interactive seat means this must
        // never even try to list workspaces/panes/agents.
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut NullHerdr,
            false,
            &Timing::default(),
            mv_core::time::now_utc(),
        );
        assert_eq!(outcome, "skipped (no Nexus)");

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn tick_outcome_reports_working_and_blocked_without_resending() {
        let project_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        for (status, expected) in [
            ("working", "skipped (working)"),
            ("unknown", "skipped (unknown)"),
        ] {
            let mut fake = TickFake {
                project_root: project_root.to_path_buf(),
                agent_status: status,
                pane_text: IDLE_COMPOSER,
                landed_status: "idle",
                prompt_calls: 0,
            };
            let outcome = tick_outcome(
                project,
                &project_root,
                &config,
                &mut fake,
                false,
                &Timing::default(),
                mv_core::time::now_utc(),
            );
            assert_eq!(outcome, expected, "status {status}");
            assert_eq!(fake.prompt_calls, 0);
        }

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn tick_outcome_refuses_to_type_into_a_trust_dialog() {
        let project_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "idle",
            pane_text: "Do you trust the files in this folder?",
            landed_status: "idle",
            prompt_calls: 0,
        };
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            false,
            &Timing::default(),
            mv_core::time::now_utc(),
        );
        assert_eq!(outcome, "skipped (dialog)");
        assert_eq!(fake.prompt_calls, 0);

        let _ = std::fs::remove_dir_all(&project_root);
    }

    // --- blocked picker reporting (card 20261103-b-c5d832) ------------------

    /// Same as [`write_sandbox_config_with_interactive_seat`], plus a
    /// `multiverse` hub project at `hub_root` — [`report_blocked_picker`]'s
    /// own precondition for ever opening an episode at all.
    fn write_sandbox_config_with_hub(
        dir: &std::path::Path,
        project_root: &std::path::Path,
        hub_root: &std::path::Path,
    ) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::create_dir_all(hub_root).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = {:?}\n\n\
                 [projects.multiverse]\npath = {:?}\n\n\
                 [accounts.alpha]\n\
                 kind = \"claude\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
                 config_dir = \"<<PLACEHOLDER: x>>\"\n\
                 command = \"claude-interactive\"\n\
                 interactive = true\n",
                project_root.display(),
                hub_root.display(),
            ),
        )
        .unwrap();
        config_path
    }

    const PICKER_PANE_TEXT: &str = "How should I close the download check?\n\
         ❯ 1. Click it\n  2. Leave it open\n\n\
         Enter to select · ↑/↓ to navigate · Esc to cancel\n";

    #[test]
    fn a_done_picker_is_never_ticked_and_preserves_its_episode() {
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        let start = time::macros::datetime!(2026-10-28 12:00:00 UTC);
        let key = "picker_blocked|sandbox|How should I close the download check?";
        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "done",
            pane_text: PICKER_PANE_TEXT,
            landed_status: "idle",
            prompt_calls: 0,
        };

        // Dry-run still detects menus but cannot open an episode.
        assert_eq!(
            tick_outcome(
                project,
                &project_root,
                &config,
                &mut fake,
                true,
                &Timing::default(),
                start
            ),
            "skipped (menu)"
        );
        assert!(mv_state::notify_episodes::load(&hub_root).0.is_empty());
        for (status, minutes, expected) in [
            ("done", 0, "skipped (menu)"),
            ("blocked", 5, "skipped (blocked)"),
            ("done", 15, "skipped (menu)"),
        ] {
            fake.agent_status = status;
            assert_eq!(
                tick_outcome(
                    project,
                    &project_root,
                    &config,
                    &mut fake,
                    false,
                    &Timing::default(),
                    start + time::Duration::minutes(minutes)
                ),
                expected
            );
            let (table, _) = mv_state::notify_episodes::load(&hub_root);
            assert_eq!(
                table[key].first_seen,
                mv_core::time::format_seconds_utc(start)
            );
        }
        assert_eq!(
            fake.prompt_calls, 0,
            "a picker must never receive tick text"
        );
        // TickFake panics on every unsupported command, including send-keys.
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn done_pane_classification_only_closes_confirmed_clear_episodes() {
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let mut config = load_sandbox(&config_path);
        config.accounts.get_mut("alpha").unwrap().kind = "codex".into();
        let project = &config.projects["sandbox"];
        let now = time::macros::datetime!(2026-10-28 12:00:00 UTC);
        for (text, expected, closes) in [
            ("Ready >\n› \n", "ticked", true),
            ("Enter to select · Esc to cancel", "skipped (menu)", true),
            (
                "Do you trust the files in this folder?",
                "skipped (dialog)",
                false,
            ),
            (
                include_str!("../../../../tests/fixtures/rate-limit/codex-out-of-credits.txt"),
                "skipped (dialog)",
                false,
            ),
            (
                include_str!("../../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt"),
                "skipped (dialog)",
                false,
            ),
            ("", "skipped (unreadable)", false),
        ] {
            mv_state::notify_episodes::report_picker_episode(
                &hub_root,
                "sandbox",
                "Old question?",
                now,
            );
            for dry_run in [true, false] {
                let mut fake = TickFake {
                    project_root: project_root.to_path_buf(),
                    agent_status: "done",
                    pane_text: text,
                    landed_status: "working",
                    prompt_calls: 0,
                };
                assert_eq!(
                    tick_outcome(
                        project,
                        &project_root,
                        &config,
                        &mut fake,
                        dry_run,
                        &Timing::default(),
                        now
                    ),
                    expected,
                    "text={text:?}, dry_run={dry_run}"
                );
                assert_eq!(
                    fake.prompt_calls,
                    u32::from(!dry_run && expected == "ticked")
                );
                // A menu this report cannot read opens a parked-Nexus episode.
                let picker_open = mv_state::notify_episodes::load(&hub_root)
                    .0
                    .keys()
                    .any(|key| key.starts_with("picker_blocked|"));
                assert_eq!(picker_open, !closes || dry_run);
            }
        }
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn failed_done_pane_reads_never_prompt_or_close_the_episode() {
        struct FailedRead(TickFake);
        impl Herdr for FailedRead {
            fn call(
                &mut self,
                command: &HerdrCommand,
                timeout: Duration,
            ) -> Result<CommandResult, RunnerError> {
                if command.argv[1..3] == ["agent", "read"] {
                    return Err(RunnerError::Refused("fake read failure".into()));
                }
                self.0.call(command, timeout)
            }
        }
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        let now = time::macros::datetime!(2026-10-28 12:00:00 UTC);
        mv_state::notify_episodes::report_picker_episode(
            &hub_root,
            "sandbox",
            "Old question?",
            now,
        );
        let before = mv_state::notify_episodes::load(&hub_root).0;
        let mut fake = FailedRead(TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "done",
            pane_text: PICKER_PANE_TEXT,
            landed_status: "idle",
            prompt_calls: 0,
        });
        for dry_run in [true, false] {
            assert_eq!(
                tick_outcome(
                    project,
                    &project_root,
                    &config,
                    &mut fake,
                    dry_run,
                    &Timing::default(),
                    now
                ),
                "skipped (unreadable)"
            );
            assert_eq!(fake.0.prompt_calls, 0);
            assert_eq!(mv_state::notify_episodes::load(&hub_root).0, before);
        }
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn a_blocked_picker_opens_an_episode_and_keeps_first_seen_across_a_flap() {
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        let key = "picker_blocked|sandbox|How should I close the download check?";

        let start = time::macros::datetime!(2026-10-28 12:00:00 UTC);
        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "blocked",
            pane_text: PICKER_PANE_TEXT,
            landed_status: "idle",
            prompt_calls: 0,
        };
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            false,
            &Timing::default(),
            start,
        );
        assert_eq!(outcome, "skipped (blocked)");
        let (table, _) = mv_state::notify_episodes::load(&hub_root);
        let first_seen = table
            .get(key)
            .expect("the picker episode was opened")
            .first_seen
            .clone();
        assert!(!table[key].alerted, "freshly opened, not yet min-age-gated");

        // A re-sighting 15 minutes later keeps the original first_seen,
        // still short of the 30-minute alert threshold.
        let flapped = start + time::Duration::minutes(15);
        tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            false,
            &Timing::default(),
            flapped,
        );
        let (table, _) = mv_state::notify_episodes::load(&hub_root);
        assert_eq!(
            table[key].first_seen, first_seen,
            "a re-sighting of the same picker must not reset first_seen"
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn a_blocked_pane_with_no_picker_leaves_no_episode_and_a_failed_read_leaves_it_untouched() {
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "blocked",
            pane_text: "Waiting on a slow build to finish...",
            landed_status: "idle",
            prompt_calls: 0,
        };
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            false,
            &Timing::default(),
            mv_core::time::now_utc(),
        );
        assert_eq!(outcome, "skipped (blocked)");
        let (table, _) = mv_state::notify_episodes::load(&hub_root);
        assert!(table.is_empty(), "no picker text means no episode opens");

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn a_blocked_pane_closes_a_previously_open_episode_once_the_picker_is_gone() {
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        let now = mv_core::time::now_utc();

        mv_state::notify_episodes::report_picker_episode(
            &hub_root,
            "sandbox",
            "Old question?",
            now,
        );
        let (table, _) = mv_state::notify_episodes::load(&hub_root);
        assert!(
            !table.is_empty(),
            "sanity: the episode exists before the tick"
        );

        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "blocked",
            pane_text: "Nothing picker-shaped here.",
            landed_status: "idle",
            prompt_calls: 0,
        };
        let outcome = tick_outcome(
            project,
            &project_root,
            &config,
            &mut fake,
            false,
            &Timing::default(),
            now,
        );
        assert_eq!(outcome, "skipped (blocked)");
        let (table, _) = mv_state::notify_episodes::load(&hub_root);
        assert!(
            table.is_empty(),
            "a confirmed clear pane closes the episode"
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    // --- parked Nexus notice ------------------------------------------------

    const PERMISSION_SCREEN: &str =
        include_str!("../../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt");
    const LOGIN_SCREEN: &str = "Select login method:\n\n\
        ❯ 1. Claude account with subscription\n  2. Anthropic Console account\n";

    /// [`TickFake`] that also counts pane reads.
    struct ParkedFake {
        tick: TickFake,
        reads: usize,
    }

    impl Herdr for ParkedFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            self.reads += usize::from(command.argv[2] == "read");
            self.tick.call(command, timeout)
        }
    }

    /// A project, its hub, and the project's Nexus on pane `w1:p1`.
    struct ParkedRig {
        _dir: tempfile::TempDir,
        config: Config,
        hub: PathBuf,
        project: &'static str,
        now: OffsetDateTime,
        fake: ParkedFake,
    }

    impl ParkedRig {
        fn new() -> Self {
            let dir = mv_core::test_support::private_tempdir();
            let root = crate::commands::canonical(dir.path()).unwrap();
            let project_root = root.join("sandbox");
            std::fs::create_dir_all(&project_root).unwrap();
            let hub = root.join("hub");
            let config_path =
                write_sandbox_config_with_hub(&root.join("config"), &project_root, &hub);
            Self {
                config: load_sandbox(&config_path),
                hub,
                project: "sandbox",
                now: time::macros::datetime!(2026-10-28 12:00:00 UTC),
                fake: ParkedFake {
                    tick: TickFake {
                        project_root,
                        agent_status: "idle",
                        pane_text: "",
                        landed_status: "working",
                        prompt_calls: 0,
                    },
                    reads: 0,
                },
                _dir: dir,
            }
        }

        fn target(state: AgentState) -> NexusTarget {
            NexusTarget {
                agent_name: "sandbox-nexu-al".into(),
                live: mv_engine::fleet_start::LiveAgent {
                    pane_id: "w1:p1".into(),
                    state,
                    state_change_seq: 1,
                },
                rename_note: "",
            }
        }

        /// One tick on `screen`, then the clock moves on `minutes`.
        fn tick(&mut self, state: AgentState, screen: &'static str, minutes: i64) -> String {
            self.pass(state, screen, minutes, false)
        }

        fn pass(
            &mut self,
            state: AgentState,
            screen: &'static str,
            minutes: i64,
            dry_run: bool,
        ) -> String {
            self.fake.tick.pane_text = screen;
            let outcome = tick_live_outcome(
                &self.config.projects[self.project],
                &self.config,
                &mut self.fake,
                &self.config.accounts["alpha"],
                &Self::target(state),
                dry_run,
                &Timing::default(),
                self.now,
            );
            self.now += time::Duration::minutes(minutes);
            outcome
        }

        fn mail(&self) -> Vec<String> {
            mv_state::activity::ProjectLog::open(HUB_PROJECT_NAME, &self.hub)
                .inbox_messages()
                .unwrap()
                .into_iter()
                .map(|message| message.body)
                .collect()
        }
    }

    #[test]
    fn a_parked_nexus_is_mailed_to_the_hub_once_per_episode() {
        let mut rig = ParkedRig::new();
        let outcome = rig.tick(AgentState::Blocked, PERMISSION_SCREEN, 5);
        assert_eq!(outcome, "skipped (blocked)");
        assert!(rig.mail().is_empty(), "a fresh prompt waits");
        // Herdr's state may flap; the prompt is still the same one.
        for state in [AgentState::Blocked, AgentState::Done, AgentState::Blocked] {
            rig.tick(state, PERMISSION_SCREEN, 5);
            assert_eq!(rig.mail().len(), 1, "{state:?}");
        }
        assert_eq!(rig.fake.reads, 4, "one read per tick");
        assert_eq!(rig.fake.tick.prompt_calls, 0);

        let mail = &rig.mail()[0];
        for part in [
            "Nexus of sandbox",
            "pane w1:p1",
            "permission dialog",
            "for 5 min",
        ] {
            assert!(mail.contains(part), "missing {part:?}: {mail}");
        }
        for line in PERMISSION_SCREEN.lines().map(str::trim) {
            assert!(line.is_empty() || !mail.contains(line), "{line:?}: {mail}");
        }

        // Idle at a clear composer, or working, ends the episode. Idle comes
        // first: it also closes the picker episode this prompt opened, which
        // would otherwise reach the age that pages an idle operator.
        for (sent, state, outcome) in [
            (2, AgentState::Idle, "ticked"),
            (3, AgentState::Working, "skipped (working)"),
        ] {
            assert_eq!(rig.tick(state, IDLE_COMPOSER, 5), outcome);
            rig.tick(AgentState::Blocked, PERMISSION_SCREEN, 5);
            assert_eq!(rig.mail().len(), sent - 1, "a new episode waits again");
            rig.tick(AgentState::Blocked, PERMISSION_SCREEN, 5);
            assert_eq!(rig.mail().len(), sent);
        }
    }

    #[test]
    fn each_kind_of_prompt_is_named_and_none_is_typed_into() {
        for (kind, state, screen, prompt, outcome) in [
            (
                "claude",
                AgentState::Idle,
                LOGIN_SCREEN,
                "login prompt",
                "skipped (dialog)",
            ),
            (
                "codex",
                AgentState::Done,
                "Welcome to Codex\n\n> 1. Sign in with ChatGPT\n  \
                 2. Provide your own API key\n\n  Press enter to continue\n",
                "login prompt",
                "skipped (dialog)",
            ),
            (
                "claude",
                AgentState::Idle,
                "Use the url below to sign in\n\nhttps://example.com/oauth\n\n\
                 Paste code here if prompted >\n",
                "login prompt",
                "skipped (dialog)",
            ),
            (
                "claude",
                AgentState::Idle,
                include_str!("../../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
                "trust dialog",
                "skipped (dialog)",
            ),
            (
                "codex",
                AgentState::Done,
                include_str!("../../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
                "update prompt",
                "skipped (dialog)",
            ),
            // A menu the picker report cannot read, so it reports nothing.
            (
                "claude",
                AgentState::Blocked,
                "Enter to select · Esc to cancel",
                "picker",
                "skipped (blocked)",
            ),
        ] {
            let mut rig = ParkedRig::new();
            rig.config.accounts.get_mut("alpha").unwrap().kind = kind.into();
            for _ in 0..2 {
                assert_eq!(rig.tick(state, screen, 5), outcome, "{prompt}");
            }
            assert_eq!(rig.fake.tick.prompt_calls, 0, "{prompt}");
            let mail = rig.mail();
            assert_eq!(mail.len(), 1, "{prompt}: {mail:?}");
            assert!(
                mail[0].contains(&format!("parked on a prompt: {prompt}.")),
                "{}",
                mail[0]
            );
        }
    }

    #[test]
    fn an_idle_nexus_a_reported_picker_the_hub_and_a_preview_are_not_mailed() {
        for (project, state, screen, dry_run) in [
            ("sandbox", AgentState::Idle, IDLE_COMPOSER, false),
            ("sandbox", AgentState::Blocked, PICKER_PANE_TEXT, false),
            ("sandbox", AgentState::Done, PICKER_PANE_TEXT, false),
            ("sandbox", AgentState::Blocked, "Slow build...", false),
            (
                HUB_PROJECT_NAME,
                AgentState::Blocked,
                PERMISSION_SCREEN,
                false,
            ),
            ("sandbox", AgentState::Blocked, PERMISSION_SCREEN, true),
        ] {
            let mut rig = ParkedRig::new();
            rig.project = project;
            for _ in 0..3 {
                rig.pass(state, screen, 6, dry_run);
            }
            let context = format!("{project} {state:?} {screen}");
            assert!(rig.mail().is_empty(), "{context}");
            let table = mv_state::notify_episodes::load(&rig.hub).0;
            assert!(
                !table.keys().any(|key| key.starts_with("nexus_parked|")),
                "{context}: {table:?}"
            );
        }
    }

    /// Tasks `20261229-builder-246584` and `20261229-builder-22ba82`: an answer
    /// that talks about a prompt, or quotes one, is not one, whether or not the
    /// input box below it is recognised.
    #[test]
    fn an_idle_nexus_talking_about_a_prompt_keeps_its_heartbeat_and_is_not_mailed() {
        // Revert mutation: in `parked_prompt`, match any of `LOGIN_NEEDLES`,
        // or report a usage, trust or permission question without a live menu;
        // or drop the live check on a classified dialog or a vendor's menu.
        let quoted = |screen: &str| format!("The pane shows:\n\n{screen}\nI left it for you.");
        let ticked = [
            // Login.
            "The API answered 'authentication required'.",
            "The seat's pane says: enter your API key",
            "Fix it in the pane, then please run /login",
            "It shows 'authentication required'. To fix it:\n  1. Open the pane\n  \
             2. Please run /login",
            "The pane shows:\n\n  Select login method:\n  \
             ❯ 1. Claude account with subscription\n    2. Anthropic Console account\n\n  \
             I left it for you.",
            // Usage limit.
            "Did the lane stop at the usage limit?",
            "Should we buy more credits, or wait for the limit to reset?",
            "The lane is at its usage limit. We can:\n  1. Wait\n  2. Move it",
            "The pane shows:\n\n  What do you want to do?\n  \
             ❯ 1. Stop and wait for limit to reset\n    2. Upgrade your plan\n\n  \
             I left it for you.",
            // Permission.
            "Do you want to proceed?\n  1. Yes, merge it\n  2. No, wait",
            "Would you like to run the following command?\n  1. Yes\n  2. No",
            "The pane shows:\n\n  Do you want to proceed?\n  ❯ 1. Yes\n    \
             2. Yes, and don't ask again\n\n  I left it for you.",
        ]
        .map(|answer| (answer.to_string(), true));
        // `dialog_or_menu_reason` has always kept the tick from typing under
        // these for some vendors, unless it recognises the input box. They
        // must still cause no mail.
        let guarded = [
            "Do you trust the files in this folder?".to_string(),
            "Permission required for the push. Shall I approve this?".to_string(),
            quoted(PERMISSION_SCREEN),
            quoted(include_str!(
                "../../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"
            )),
            quoted(include_str!(
                "../../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
            )),
            quoted(include_str!(
                "../../../../tests/fixtures/sandbox-dialog/grok-reviewer-tool-approval.txt"
            )),
            quoted(include_str!(
                "../../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"
            )),
            quoted(include_str!(
                "../../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt"
            )),
        ]
        .map(|answer| (answer, false));
        for (answer, always_ticked) in ticked.into_iter().chain(guarded) {
            for (composer, recognised) in [
                ("", false),
                ("\n❯ \n", true),
                ("\n› \n", true),
                ("\n>\n────────\n", false),
            ] {
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    let screen: &'static str = format!("⏺ {answer}\n{composer}").leak();
                    let outcome = match dialog_or_menu_reason(screen, kind).as_deref() {
                        _ if always_ticked || recognised => "ticked",
                        None => "ticked",
                        Some("menu") => "skipped (menu)",
                        Some(_) => "skipped (dialog)",
                    };
                    // Card `20261229-b-39a0c4`: the tick is only typed into an
                    // input box this vendor is known to draw.
                    let own_box = match kind {
                        "codex" => "\n› \n",
                        "antigravity" => "\n>\n────────\n",
                        _ => "\n❯ \n",
                    };
                    let free = input_line(screen, kind) == InputLine::Empty;
                    assert_eq!(free, composer == own_box, "{kind}: {screen}");
                    let mut rig = ParkedRig::new();
                    rig.config.accounts.get_mut("alpha").unwrap().kind = kind.into();
                    if outcome == "ticked" && !free {
                        let held = rig.tick(AgentState::Idle, screen, 5);
                        assert!(held.ends_with("nothing was sent)"), "{held}: {screen}");
                        assert_eq!(rig.fake.tick.prompt_calls, 0, "{kind}: {screen}");
                        assert!(rig.mail().is_empty(), "{kind}: {screen}");
                        continue;
                    }
                    for _ in 0..3 {
                        assert_eq!(
                            rig.tick(AgentState::Idle, screen, 5),
                            outcome,
                            "{kind}: {screen}"
                        );
                    }
                    let sent = if outcome == "ticked" { 3 } else { 0 };
                    assert_eq!(rig.fake.tick.prompt_calls, sent, "{kind}: {screen}");
                    assert!(rig.mail().is_empty(), "{kind}: {screen}");
                }
            }
        }
    }

    impl ParkedRig {
        /// Report `screen` with the operator away, past the picker threshold.
        fn report_while_away(&self, kind: &str, screen: &str) {
            for minutes in [0, 10, 40, 50] {
                report_picker_text_with(
                    &self.config.projects["sandbox"],
                    &self.config,
                    &Self::target(AgentState::Blocked),
                    kind,
                    screen,
                    self.now + time::Duration::minutes(minutes),
                    true,
                    || true,
                );
            }
        }
    }

    /// Task `20261229-builder-246584`: the hub needs a decision picker's
    /// question and options, whatever its footer and however its question is
    /// worded.
    #[test]
    fn a_decision_picker_worded_like_a_vendor_prompt_keeps_its_detailed_report() {
        // Revert mutation: in `parked_prompt`, call only an `enter to select`
        // menu a picker; or in `tick_live_outcome`, report only a "menu".
        let _ntfy_url = NtfyUrlGuard::set("http://127.0.0.1:1");
        let questions = [
            ("claude", "Do you want to proceed?", "Ship now", "Wait"),
            ("claude", "Do you want to create a branch?", "Yes", "No"),
            ("claude", "Would you like to proceed?", "Yes", "No"),
            ("codex", "Would you like to allow this host?", "Yes", "No"),
            (
                "codex",
                "Would you like to run the following command?",
                "Yes",
                "No",
            ),
            (
                "claude",
                "Should CI trust this directory?",
                "Always",
                "Never",
            ),
            (
                "claude",
                "Ship after the usage limit resets?",
                "Ship now",
                "Wait",
            ),
            (
                "codex",
                "Should we request increase of the usage limit?",
                "Yes",
                "No",
            ),
            (
                "grok",
                "Which is cheaper: buy more credits?",
                "Buy",
                "Upgrade your plan",
            ),
            (
                "antigravity",
                "How would you like to authenticate users?",
                "Sign in with Google",
                "Sign in with ChatGPT",
            ),
        ];
        for footer in DIALOG_MENU_MARKERS {
            for (kind, question, first, second) in questions {
                let screen: &'static str =
                    format!("{question}\n❯ 1. {first}\n  2. {second}\n\n{footer}\n").leak();
                let mut rig = ParkedRig::new();
                rig.config.accounts.get_mut("alpha").unwrap().kind = kind.into();
                // The tick hands it to the picker report in either state.
                for state in [AgentState::Done, AgentState::Blocked, AgentState::Done] {
                    let outcome = rig.tick(state, screen, 6);
                    assert!(outcome.starts_with("skipped ("), "{outcome}: {screen}");
                    let table = mv_state::notify_episodes::load(&rig.hub).0;
                    assert_eq!(
                        table.keys().collect::<Vec<_>>(),
                        [&mv_state::notify_episodes::picker_key("sandbox", question)],
                        "{kind} {state:?}: {screen}"
                    );
                }
                assert_eq!(rig.fake.tick.prompt_calls, 0, "{screen}");
                assert!(rig.mail().is_empty(), "{screen}");

                rig.report_while_away(kind, screen);
                let mail = rig.mail();
                assert_eq!(mail.len(), 1, "{kind}: {screen}: {mail:?}");
                assert!(
                    mail[0].starts_with(&format!(
                        "Project: sandbox\nQuestion: {question}\nOptions:\n- {first}\n- {second}\n"
                    )),
                    "{kind}: {screen}: {}",
                    mail[0]
                );
            }
        }
    }

    /// A vendor's own prompt can also read as a picker. With the operator away
    /// past the picker threshold the hub still gets one mail for it, the
    /// generic one, and a decision picker still gets the picker report's own.
    #[test]
    fn one_prompt_never_reaches_the_hub_as_both_a_picker_and_a_parked_nexus() {
        // Revert mutation: drop the `vendor_prompt` or `classified_dialog`
        // call in `parked_prompt`.
        let _ntfy_url = NtfyUrlGuard::set("http://127.0.0.1:1");
        let parked = |prompt: &str| format!("parked on a prompt: {prompt}.");
        for (kind, screen, expected) in [
            ("claude", PERMISSION_SCREEN, parked("permission dialog")),
            (
                "claude",
                "Do you want to make this edit to notes.md?\n ❯ 1. Yes\n   \
                 2. Yes, allow all edits during this session (shift+tab)\n   \
                 3. No, and tell Claude what to do differently (esc)\n\n Esc to cancel\n",
                parked("permission dialog"),
            ),
            (
                "codex",
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
                ),
                parked("permission dialog"),
            ),
            (
                "codex",
                "Would you like to make the following edits?\n\n  src/main.rs (+1 -1)\n\n\
                 › 1. Yes, proceed (y)\n  2. Yes, and don't ask again for these files (a)\n  \
                 3. No, and tell Codex what to do differently (esc)\n\n  \
                 Press enter to confirm or esc to cancel\n",
                parked("permission dialog"),
            ),
            (
                "grok",
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/grok-reviewer-tool-approval.txt"
                ),
                parked("permission dialog"),
            ),
            (
                "claude",
                include_str!("../../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
                parked("trust dialog"),
            ),
            (
                "codex",
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt"
                ),
                parked("trust dialog"),
            ),
            (
                "claude",
                "What do you want to do?\n\n❯ 1. Stop and wait for limit to reset\n  \
                 2. Upgrade your plan\n\nEnter to confirm · Esc to cancel\n",
                parked("usage-limit prompt"),
            ),
            (
                "codex",
                include_str!("../../../../tests/fixtures/rate-limit/codex-out-of-credits.txt"),
                parked("usage-limit prompt"),
            ),
            (
                "claude",
                "Which account?\n\nSelect login method:\n\n\
                 ❯ 1. Claude account with subscription\n  2. Anthropic Console account\n\n\
                 Esc to cancel\n",
                parked("login prompt"),
            ),
            (
                "claude",
                PICKER_PANE_TEXT,
                "Project: sandbox\nQuestion: ".to_string(),
            ),
        ] {
            let rig = ParkedRig::new();
            rig.report_while_away(kind, screen);
            let mail = rig.mail();
            assert_eq!(mail.len(), 1, "{kind}: {screen}: {mail:?}");
            assert!(mail[0].contains(&expected), "{kind}: {}", mail[0]);
        }
    }

    // --- picker alert wiring (card 20261103-b-15d3ca) -----------------------

    #[test]
    fn picker_alert_body_matches_pythons_own_format() {
        let body = picker_alert_body(
            "sandbox",
            "How should I close the download check?",
            &["Click it".to_string(), "Leave it open".to_string()],
            "Click it",
        );
        assert_eq!(
            body,
            "Project: sandbox\n\
             Question: How should I close the download check?\n\
             Options:\n\
             - Click it\n\
             - Leave it open\n\
             Recommended option: Click it"
        );
    }

    #[test]
    fn picker_message_id_matches_pythons_sha256_hexdigest() {
        // `hashlib.sha256(b"picker_blocked|sandbox|Q?").hexdigest()`,
        // computed independently (`shasum -a 256`) and pinned here so this
        // id can never silently drift from Python's own `msg_id`.
        assert_eq!(
            picker_message_id("picker_blocked|sandbox|Q?"),
            "416ff9e97721ab1d67e47e5fa8d13ecfc79655f34f1180d29289f2599501010e"
        );
    }

    #[test]
    fn post_picker_activity_succeeds_via_the_implicit_hub_grant() {
        // Decided change 2 (`20261108-b-81cb2b`): a configured `multiverse`
        // project is implicitly activity-paired with every other project,
        // so a project -> hub send needs no explicit `[activity.pairs]`
        // grant anymore. This replaces
        // `post_picker_activity_is_refused_without_an_activity_pairs_grant`,
        // whose premise (no grant exists) is now false for any config that
        // configures a hub project at all — `write_sandbox_config_with_hub`
        // writes no `[activity.pairs]` table, so the grant here is entirely
        // implicit.
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);

        let posted = post_picker_activity(&config, &hub_root, "sandbox", "key", "body");
        assert!(
            posted,
            "a configured hub implicitly grants sandbox -> multiverse"
        );
        let hub_log = mv_state::activity::ProjectLog::open(HUB_PROJECT_NAME, &hub_root);
        assert_eq!(hub_log.inbox_messages().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn post_picker_activity_is_refused_when_no_hub_project_is_configured() {
        // `merge_hub_activity_pairs` (`mv-config`) only grants the implicit
        // pairing when `[projects.multiverse]` is configured at all; once it
        // is, every other project gets the grant unconditionally — there is
        // no longer a way to configure a hub and still have `may_send` read
        // false for some other project. The one refusal path
        // `post_picker_activity`'s own `may_send` check still supports is
        // this one: no `[projects.multiverse]` table, so
        // `config.activity_pairs` carries nothing for `sandbox` at all.
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path = project_root.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[projects.sandbox]\npath = {:?}\n", project_root.display()),
        )
        .unwrap();
        let config = load_sandbox(&config_path);

        let posted = post_picker_activity(&config, &hub_root, "sandbox", "key", "body");
        assert!(!posted, "no multiverse project is configured at all");
        let hub_log = mv_state::activity::ProjectLog::open(HUB_PROJECT_NAME, &hub_root);
        assert!(hub_log.inbox_messages().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn post_picker_activity_lands_once_and_is_idempotent_on_retry() {
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path = project_root.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = {:?}\n\n\
                 [projects.multiverse]\npath = {:?}\n\n\
                 [activity]\npairs = {{ sandbox = [\"multiverse\"] }}\n",
                project_root.display(),
                hub_root.display(),
            ),
        )
        .unwrap();
        let config = load_sandbox(&config_path);

        assert!(post_picker_activity(
            &config,
            &hub_root,
            "sandbox",
            "picker_blocked|sandbox|Q?",
            "the body"
        ));
        assert!(
            post_picker_activity(
                &config,
                &hub_root,
                "sandbox",
                "picker_blocked|sandbox|Q?",
                "the body"
            ),
            "a retry of the same key is the same message id, already sent"
        );
        let hub_log = mv_state::activity::ProjectLog::open(HUB_PROJECT_NAME, &hub_root);
        let messages = hub_log.inbox_messages().unwrap();
        assert_eq!(messages.len(), 1, "idempotent retry must not duplicate");
        assert_eq!(messages[0].body, "the body");

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    #[test]
    fn push_picker_ntfy_queues_when_no_topic_is_configured() {
        // No `ntfy-topic` file next to `config.toml`, matching every other
        // test in this crate: the push closure never reaches a real
        // network, but `notify::send` still treats the attempt as
        // delivered ("queued"), the same as Python's own unreachable-push
        // outcome. `NtfyUrlGuard` folds in `StateDirEnvOverride` and pins
        // `MULTIVERSE_NTFY_URL` to a loopback port nothing listens on;
        // `_topic_file` pins `MULTIVERSE_NTFY_TOPIC_FILE` to a path that
        // cannot exist. Together they mean a topic leaked onto this
        // process from outside this test's own config dir still cannot
        // resolve to a real topic or reach a real network and quietly
        // skip the outbox this test asserts on.
        struct TopicFileGuard(Option<std::ffi::OsString>);
        impl Drop for TopicFileGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("MULTIVERSE_NTFY_TOPIC_FILE", value),
                    None => std::env::remove_var("MULTIVERSE_NTFY_TOPIC_FILE"),
                }
            }
        }
        let _ntfy_url = NtfyUrlGuard::set("http://127.0.0.1:1");
        let _topic_file = TopicFileGuard(std::env::var_os("MULTIVERSE_NTFY_TOPIC_FILE"));
        std::env::set_var(
            "MULTIVERSE_NTFY_TOPIC_FILE",
            "/nonexistent/mv-cli-test-ntfy-topic",
        );
        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        let config = load_sandbox(&config_path);
        // Resolved once, up front, and reused below: a second, later
        // resolution would be the same race this card closes in
        // `StateDirEnvGuard` one layer up — the write and the read must
        // agree on one value, not two calls that could in principle land
        // on different env snapshots.
        let state_dir = state_dir_from_config(&config.source_path);

        assert!(push_picker_ntfy(
            &config,
            "sandbox",
            "picker_blocked|sandbox|Q?",
            "the body"
        ));
        let outbox = mv_state::notify::load_outbox(&state_dir.join("notify-outbox.jsonl")).unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].project, "sandbox");
        assert_eq!(outbox[0].message, "the body");
        assert_eq!(
            outbox[0].episode_key.as_deref(),
            Some("picker_blocked|sandbox|Q?")
        );
        assert_eq!(
            outbox[0].episode_state.as_deref(),
            Some(
                mv_state::notify_episodes::state_path(&hub_root)
                    .to_string_lossy()
                    .into_owned()
                    .as_str()
            )
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    /// Also folds in [`StateDirEnvOverride`] (card `20261114-b-f1badb`) —
    /// see [`PmsetBinGuard`]'s own doc for why this cannot instead be a
    /// second, independent `StateDirEnvGuard` held alongside it, and why
    /// `_state` must stay declared before `_lock`.
    struct NtfyUrlGuard {
        previous: Option<String>,
        _state: StateDirEnvOverride,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl NtfyUrlGuard {
        fn set(value: &str) -> Self {
            let lock = crate::commands::worktrees::herdr_env::lock();
            let previous = std::env::var("MULTIVERSE_NTFY_URL").ok();
            std::env::set_var("MULTIVERSE_NTFY_URL", value);
            let state = StateDirEnvOverride::new();
            Self {
                previous,
                _state: state,
                _lock: lock,
            }
        }
    }

    impl Drop for NtfyUrlGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("MULTIVERSE_NTFY_URL", value),
                None => std::env::remove_var("MULTIVERSE_NTFY_URL"),
            }
        }
    }

    #[test]
    fn push_picker_ntfy_sends_authorization_bearer_when_a_token_is_configured() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(None::<String>));
        let seen_thread = Arc::clone(&seen);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(false).expect("blocking accept");
            let (mut stream, _) = listener.accept().expect("stub ntfy accepts");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let text = String::from_utf8_lossy(&buf);
            let auth = text.lines().find_map(|line| {
                let line = line.trim_end_matches('\r');
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("Authorization")
                        .then(|| value.trim().to_string())
                })
            });
            *seen_thread.lock().unwrap() = auth;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });

        let project_root = sandbox_project_root();
        let hub_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_hub(&project_root.join("config"), &project_root, &hub_root);
        std::fs::write(config_path.with_file_name("ntfy-topic"), "test-topic\n").unwrap();
        std::fs::write(
            config_path.with_file_name("ntfy-token"),
            "test-token-cf8f26\n",
        )
        .unwrap();
        let config = load_sandbox(&config_path);
        let _guard = NtfyUrlGuard::set(&format!("http://{addr}"));

        assert!(push_picker_ntfy(
            &config,
            "sandbox",
            "picker_blocked|sandbox|Q?",
            "the body"
        ));
        server.join().expect("stub ntfy thread");
        let auth = seen.lock().unwrap().clone();
        assert_eq!(
            auth.as_deref(),
            Some("Bearer test-token-cf8f26"),
            "picker-alert push must send the configured token"
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&hub_root);
    }

    // --- parse_orchestrator_picker (`cli._parse_orchestrator_picker`) -------

    #[test]
    fn picker_recommended_marker_wins_even_off_the_pointer_line() {
        let text = "Which fix should ship first?\n\
             1. Patch the parser (Recommended)\n\
            ❯ 2. Rewrite the module\n\
              3. Type something else.\n\n\
            Enter to select · ↑/↓ to navigate · Esc to cancel\n";
        let (_question, _options, recommended) = parse_orchestrator_picker(text).unwrap();
        assert_eq!(recommended, "Patch the parser");
    }

    #[test]
    fn picker_type_something_row_excluded_from_two_row_compact_options() {
        let text = "Should we deploy now?\n\
            ‹Yes, deploy›\n\
            No, wait\n\
            Type something else\n\n\
            Enter to select · Esc to cancel\n";
        let (_question, options, _recommended) = parse_orchestrator_picker(text).unwrap();
        assert!(!options.iter().any(|o| o == "Type something else"));
        assert_eq!(options.len(), 2);
    }

    #[test]
    fn picker_question_wraps_across_lines_without_losing_its_prefix() {
        let text = "How should I handle the extremely long download verification step\n\
            that keeps timing out on slow connections?\n\
            ❯ 1. Retry with backoff\n\
              2. Skip verification\n\n\
            Enter to select · Esc to cancel\n";
        let (question, _options, _recommended) = parse_orchestrator_picker(text).unwrap();
        assert_eq!(
            question,
            "How should I handle the extremely long download verification step \
             that keeps timing out on slow connections?"
        );
    }

    #[test]
    fn non_picker_pane_text_parses_as_none() {
        assert!(parse_orchestrator_picker("Ready >").is_none());
        assert!(parse_orchestrator_picker("").is_none());
    }

    // --- tick_gauge (card 20261103-b-bb7230) --------------------------------

    #[test]
    fn tick_gauge_reads_the_interactive_seats_own_orchestrator_pane() {
        let project_root = sandbox_project_root();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "working",
            pane_text: "You've used 91% of your weekly limit · resets Oct 19, 2026, 5:30 PM (IST)",
            landed_status: "working",
            prompt_calls: 0,
        };
        let (pool, gauge) = tick_gauge(project, &project_root, &config, &mut fake).unwrap();
        assert_eq!(pool, "alpha", "pool defaults to the account name");
        assert_eq!(gauge.percent_left, 9.0);
        assert_eq!(fake.prompt_calls, 0, "a gauge read must never prompt");

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn tick_gauge_is_none_without_an_interactive_account() {
        let project_root = sandbox_project_root();
        let config_path = write_sandbox_config(&project_root.join("config"), &project_root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];

        // NullHerdr panics on any call: no interactive seat means this must
        // never ask Herdr anything, same contract as `tick_outcome`'s own
        // "no Nexus" case.
        assert_eq!(
            tick_gauge(project, &project_root, &config, &mut NullHerdr),
            None
        );

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn a_tick_persists_the_interactive_seats_gauge_reading_but_only_without_dry_run() {
        let _state = StateDirEnvGuard::new();
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        std::fs::write(project_root.join(".multiverse/routing.log"), "").unwrap();
        let config_path =
            write_sandbox_config_with_interactive_seat(&project_root.join("config"), &project_root);
        let state_dir = state_dir_from_config(&config_path);

        let mut agents = NamedFakeAgents {
            panes: vec![("w1:p1".to_string(), "sandbox-nexu-al".to_string())],
        };
        let mut fake = TickFake {
            project_root: project_root.to_path_buf(),
            agent_status: "idle",
            pane_text: "You've used 91% of your weekly limit · resets Oct 19, 2026, 5:30 PM (IST)",
            landed_status: "idle",
            prompt_calls: 0,
        };
        run_with(
            &matches(&[
                "sweep",
                "--tick",
                "--dry-run",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut agents,
            &mut fake,
        )
        .unwrap();
        assert!(
            mv_state::gauge::load(&state_dir).is_empty(),
            "a dry run must read but never persist"
        );

        run_with(
            &matches(&[
                "sweep",
                "--tick",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut agents,
            &mut fake,
        )
        .unwrap();
        let gauges = mv_state::gauge::load(&state_dir);
        let entry = &gauges["alpha"];
        assert_eq!(entry.percent_left, Some(9.0));
        assert_eq!(entry.label.as_deref(), Some("weekly limit"));
        assert_eq!(entry.vendor.as_deref(), Some("claude"));

        let _ = std::fs::remove_dir_all(&project_root);
    }

    // --- quota park (card 20261130-b-f39dae) ---------------------------------

    fn quota_entry(observed_at: Option<&str>) -> GaugeEntry {
        GaugeEntry {
            percent_left: Some(9.0),
            label: Some(QUOTA_WEEKLY_LABEL.to_string()),
            resets_at: Some("2026-12-10T00:00:00Z".to_string()),
            observed_at: observed_at.map(str::to_string),
            percent_left_secondary: Some(40.0),
            label_secondary: Some(QUOTA_SESSION_LABEL.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn quota_write_sidecar_preserves_newer_pending_and_reports_skip() {
        for (initial, next) in [
            (None, "quota-pending"),
            (Some("up"), "quota-pending"),
            (Some("quota-pending"), "quota-wrapped"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            if let Some(value) = initial {
                super::super::lifecycle::write_sidecar(dir.path(), value).unwrap();
            }
            let expected = super::super::lifecycle::sidecar_value(dir.path()).unwrap();
            // Simulate `down` landing after the quota decision, before its write.
            super::super::lifecycle::write_sidecar(dir.path(), "pending\n").unwrap();
            let note = quota_write_sidecar(dir.path(), expected.as_deref(), next).unwrap_err();
            assert_eq!(
                note,
                format!(
                    "skipped: passdown.state changed before writing {next}; keeping current state"
                )
            );
            assert_eq!(
                std::fs::read_to_string(
                    dir.path().join(mv_engine::nexus_seed::PASSDOWN_STATE_FILE)
                )
                .unwrap(),
                "pending\n"
            );
        }
    }

    #[test]
    fn quota_write_sidecar_writes_only_matching_state() {
        let dir = tempfile::tempdir().unwrap();
        quota_write_sidecar(dir.path(), None, "quota-pending").unwrap();
        assert_eq!(
            super::super::lifecycle::sidecar_value(dir.path())
                .unwrap()
                .as_deref(),
            Some("quota-pending")
        );
        quota_write_sidecar(dir.path(), Some("quota-pending"), "quota-wrapped").unwrap();
        assert_eq!(
            super::super::lifecycle::sidecar_value(dir.path())
                .unwrap()
                .as_deref(),
            Some("quota-wrapped")
        );
    }

    fn assert_quota_pass_holds_unreadable_file(unreadable: &str) {
        for state in ["up", "quota-pending", "quota-wrapped"] {
            for dry_run in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let root = crate::commands::canonical(dir.path()).unwrap();
                let config_path =
                    write_sandbox_config_with_interactive_seat(&root.join("config"), &root);
                let config = load_sandbox(&config_path);
                let project = &config.projects["sandbox"];
                let seat = config.nexus_account("sandbox").unwrap();
                let sidecar =
                    mv_core::path::join(&root, mv_engine::nexus_seed::PASSDOWN_STATE_FILE);
                let park = mv_core::path::join(&root, super::super::lifecycle::QUOTA_PARK_FILE);
                std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
                let (bad, other, contents) = if unreadable == "passdown.state" {
                    (&sidecar, &park, "pool=held\nresumed_on=alpha\n".to_string())
                } else {
                    (&park, &sidecar, state.to_string())
                };
                std::fs::create_dir(bad).unwrap();
                std::fs::write(other, &contents).unwrap();
                let now = time::macros::datetime!(2026-12-03 12:00 UTC);
                let gauges = GaugeMap::from([(
                    seat.pool.clone(),
                    quota_entry(Some("2026-12-03T12:00:00Z")),
                )]);
                let live = vec![LiveAgentStatus {
                    pane_id: "w1:p1".to_string(),
                    name: Some(nexus_names(project, seat)[0].clone()),
                    status: Some(mv_herdr::envelope::AgentState::Idle),
                }];
                let pass = quota_pass(
                    &[project],
                    &config,
                    &gauges,
                    &live,
                    &mut NullHerdr,
                    dry_run,
                    &zero_timing(),
                    now,
                );
                assert!(pass.store_error);
                let note = &pass.outcomes["sandbox"];
                assert!(pass.lines.iter().any(|line| line.contains(note.as_str())));
                assert!(note.contains("quota held"), "{note}");
                assert!(note.contains(&format!("{unreadable} unreadable")), "{note}");
                assert!(note.contains(bad.to_str().unwrap()), "{note}");
                assert!(bad.is_dir());
                assert_eq!(std::fs::read_to_string(other).unwrap(), contents);
                assert!(!root.join(mv_engine::nexus_seed::PASSDOWN_FILE).exists());
                assert!(!pass
                    .lines
                    .iter()
                    .any(|line| line.starts_with("quota: parked ")
                        || line.starts_with("quota: resumed ")));
            }
        }
    }

    #[test]
    fn quota_pass_holds_unreadable_sidecar() {
        assert_quota_pass_holds_unreadable_file("passdown.state");
    }

    #[test]
    fn quota_pass_holds_unreadable_park_record() {
        assert_quota_pass_holds_unreadable_file("quota-park.state");
    }

    #[cfg(unix)]
    fn assert_bad_quota_park_keeps_hold_and_exits_one(shape: &str) {
        let _guard = StateDirEnvGuard::new();
        let bad_passdown = shape.starts_with("passdown-");
        let states: &[&str] = if bad_passdown {
            &["up"]
        } else {
            &["up", "quota-pending", "quota-wrapped"]
        };
        for state in states {
            for dry_run in [false, true] {
                let _state = StateDirEnvOverride::new();
                let dir = tempfile::tempdir().unwrap();
                let root = crate::commands::canonical(dir.path()).unwrap();
                let active = root.join("active");
                let parked = root.join("parked");
                std::fs::create_dir_all(&active).unwrap();
                std::fs::create_dir_all(&parked).unwrap();
                let config_path =
                    write_sandbox_config_with_interactive_seat(&root.join("config"), &active);
                let mut content = std::fs::read_to_string(&config_path).unwrap();
                content.push_str(&format!(
                    "\n[projects.a-parked]\npath = {:?}\n",
                    parked.to_str().unwrap()
                ));
                std::fs::write(&config_path, content).unwrap();
                let config = load_sandbox(&config_path);
                super::super::lifecycle::write_sidecar(&parked, state).unwrap();
                let sidecar = parked.join(mv_engine::nexus_seed::PASSDOWN_STATE_FILE);
                let sidecar_before = std::fs::read(&sidecar).unwrap();
                let path = if bad_passdown {
                    std::fs::remove_file(&sidecar).unwrap();
                    sidecar.clone()
                } else {
                    parked.join(super::super::lifecycle::QUOTA_PARK_FILE)
                };
                let target = root.join("park-target");
                let before: &[u8] = match shape {
                    "damaged" => b"pool=held\nnot a record\n",
                    "empty" => b"",
                    "pool-less" => b"seat=alpha\nparked_at=2026-12-03T11:00:00Z\n",
                    "non-utf8" => b"pool=held\n\xff\n",
                    "symlink" => b"pool=held\nseat=alpha\n",
                    "passdown-unknown" => b"quota-wrappe\n",
                    "directory" | "passdown-directory" | "passdown-empty" => b"",
                    _ => unreachable!(),
                };
                match shape {
                    "directory" | "passdown-directory" => std::fs::create_dir(&path).unwrap(),
                    #[cfg(unix)]
                    "symlink" => {
                        std::fs::write(&target, before).unwrap();
                        std::os::unix::fs::symlink(&target, &path).unwrap();
                    }
                    _ => std::fs::write(&path, before).unwrap(),
                }
                let project = &config.projects["a-parked"];
                let seat = config.nexus_account("a-parked").unwrap();
                let now = time::macros::datetime!(2026-12-03 12:00 UTC);
                let gauges = GaugeMap::from([(
                    seat.pool.clone(),
                    quota_entry(Some("2026-12-03T12:00:00Z")),
                )]);
                let live = vec![LiveAgentStatus {
                    pane_id: "w1:p2".to_string(),
                    name: Some(nexus_names(project, seat)[0].clone()),
                    status: Some(mv_herdr::envelope::AgentState::Idle),
                }];
                // Unknown passdown values must hold both below and above the
                // weekly threshold, rather than heartbeat or start a park.
                let quota_levels: &[f64] = if bad_passdown { &[9.0, 99.0] } else { &[9.0] };
                let recovery = if bad_passdown {
                    "inspect it, then remove it or restore a known value"
                } else {
                    "to release the hold, fix it or move it aside"
                };
                for percent_left in quota_levels {
                    let mut gauges = gauges.clone();
                    gauges.get_mut(&seat.pool).unwrap().percent_left = Some(*percent_left);
                    let pass = quota_pass(
                        &[project],
                        &config,
                        &gauges,
                        &live,
                        &mut NullHerdr,
                        dry_run,
                        &zero_timing(),
                        now,
                    );
                    assert!(pass.store_error);
                    let note = &pass.outcomes["a-parked"];
                    if bad_passdown {
                        assert!(
                            note.starts_with("quota held: passdown.state unreadable at "),
                            "{note}"
                        );
                        assert!(note.contains(&path.display().to_string()), "{note}");
                    } else {
                        assert!(
                            note.starts_with("quota held: quota-park.state unreadable at "),
                            "{note}"
                        );
                        assert!(
                            note.contains(&format!("inspect {}", path.display())),
                            "{note}"
                        );
                    }
                    assert!(note.contains(recovery), "{note}");
                    assert!(pass.lines.iter().any(|line| line.contains(note.as_str())));
                    assert!(!pass.lines.iter().any(|line| {
                        line.starts_with("quota: parked ") || line.starts_with("quota: resumed ")
                    }));
                    if matches!(shape, "directory" | "passdown-directory") {
                        assert!(path.is_dir());
                    } else {
                        assert_eq!(std::fs::read(&path).unwrap(), before);
                    }
                }

                let mut herdr = TickFake {
                    project_root: active,
                    agent_status: "idle",
                    pane_text: IDLE_COMPOSER,
                    landed_status: "working",
                    prompt_calls: 0,
                };
                let mut agents = NamedFakeAgents {
                    panes: vec![("w1:p1".into(), "sandbox-nexu-al".into())],
                };
                let mut argv = vec!["sweep", "--tick", "--config", config_path.to_str().unwrap()];
                if dry_run {
                    argv.push("--dry-run");
                }
                let error = run_with(&matches(&argv), &mut agents, &mut herdr).unwrap_err();
                assert_eq!(error.code(), 1);
                assert!(
                    error.to_string().contains(&path.display().to_string()),
                    "{error}"
                );
                assert!(error.to_string().contains(recovery), "{error}");
                assert_eq!(
                    herdr.prompt_calls,
                    u32::from(!dry_run),
                    "other project's heartbeat must finish"
                );
                if !dry_run {
                    let state_dir = state_dir_from_config(&config_path);
                    assert!(
                        state_dir.join("status/status.json").is_file(),
                        "tick snapshot must finish before exit 1"
                    );
                }
                if bad_passdown {
                    assert!(!parked
                        .join(super::super::lifecycle::QUOTA_PARK_FILE)
                        .exists());
                } else {
                    assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_before);
                }
                assert!(!parked.join(mv_engine::nexus_seed::PASSDOWN_FILE).exists());
                if matches!(shape, "directory" | "passdown-directory") {
                    assert!(path.is_dir());
                } else {
                    assert_eq!(std::fs::read(&path).unwrap(), before);
                }
                if shape == "symlink" {
                    assert!(std::fs::symlink_metadata(&path)
                        .unwrap()
                        .file_type()
                        .is_symlink());
                    assert_eq!(std::fs::read_link(&path).unwrap(), target);
                    assert_eq!(std::fs::read(&target).unwrap(), before);
                }
            }
        }
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_unreadable_passdown_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("passdown-directory");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_unknown_passdown_keeps_bytes_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("passdown-unknown");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_empty_passdown_keeps_bytes_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("passdown-empty");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_damaged_quota_park_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("damaged");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_empty_quota_park_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("empty");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_pool_less_quota_park_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("pool-less");
    }

    #[cfg(unix)]
    #[test]
    fn sweep_symlink_quota_park_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("symlink");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_non_utf8_quota_park_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("non-utf8");
    }

    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn sweep_directory_quota_park_keeps_hold_finishes_tick_and_exits_one() {
        assert_bad_quota_park_keeps_hold_and_exits_one("directory");
    }

    #[test]
    fn quota_park_rejects_unparsable_records_without_changing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let path = root.join(super::super::lifecycle::QUOTA_PARK_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in [
            "garbage",
            "\n \n",
            "pool=\n",
            "pool=held\n=value\n",
            "pool=held\nfallback_low_notified=garbage\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(
                QuotaPark::read(&root).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn quota_park_rewrite_preserves_unknown_keys_and_known_format() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let known = "pool=held\nseat=alpha\nresets_at=2026-12-10T00:00:00Z\nparked_at=2026-12-03T11:00:00Z\nresumed_on=beta\nresumed_at=2026-12-03T12:00:00Z\nfallback_low_notified=1\n";
        super::super::lifecycle::write_quota_park(&root, known).unwrap();
        let park = QuotaPark::read(&root).unwrap().unwrap();
        assert_eq!(park.render(), known);
        let extended = format!("{known}future_clock=2027-01-01T00:00:00Z\nfuture_value=a=b\n");
        super::super::lifecycle::write_quota_park(&root, &extended).unwrap();
        let mut park = QuotaPark::read(&root).unwrap().unwrap();
        assert_eq!(park.render(), extended);
        park.resumed_on = Some("gamma".to_string());
        super::super::lifecycle::write_quota_park(&root, &park.render()).unwrap();
        let rewritten = QuotaPark::read(&root).unwrap().unwrap();
        assert_eq!(rewritten.extra, park.extra);
        assert_eq!(
            rewritten.render(),
            extended.replace("resumed_on=beta", "resumed_on=gamma")
        );
    }

    #[test]
    fn quota_pass_synthesizes_legacy_park_only_when_record_is_missing() {
        let _guard = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config_path = write_sandbox_config_with_interactive_seat(&root.join("config"), &root);
        let config = load_sandbox(&config_path);
        let project = &config.projects["sandbox"];
        let seat = config.nexus_account("sandbox").unwrap();
        let now = time::macros::datetime!(2026-12-03 12:00 UTC);
        let gauges =
            GaugeMap::from([(seat.pool.clone(), quota_entry(Some("2026-12-03T12:00:00Z")))]);
        assert_eq!(QuotaPark::read(&root).unwrap(), None);
        let pass = quota_pass(
            &[project],
            &config,
            &gauges,
            &[],
            &mut NullHerdr,
            false,
            &zero_timing(),
            now,
        );
        assert!(!pass.store_error);
        assert_eq!(QuotaPark::read(&root).unwrap(), None);

        super::super::lifecycle::write_sidecar(&root, "quota-wrapped").unwrap();
        let modified = std::fs::metadata(root.join(mv_engine::nexus_seed::PASSDOWN_STATE_FILE))
            .unwrap()
            .modified()
            .unwrap();
        for dry_run in [true, false] {
            let pass = quota_pass(
                &[project],
                &config,
                &gauges,
                &[],
                &mut NullHerdr,
                dry_run,
                &zero_timing(),
                now,
            );
            assert!(!pass.store_error);
            assert_eq!(
                pass.outcomes["sandbox"],
                "quota parked: waiting for PASSDOWN.md"
            );
            if dry_run {
                assert_eq!(QuotaPark::read(&root).unwrap(), None);
            }
        }
        let park = QuotaPark::read(&root).unwrap().unwrap();
        assert_eq!(park.pool, seat.pool);
        assert_eq!(park.seat, seat.name);
        assert_eq!(park.resets_at, weekly_clock(gauges.get(&seat.pool)));
        assert_eq!(
            park.parked_at,
            mv_core::time::format_seconds_utc(OffsetDateTime::from(modified))
        );
    }

    #[test]
    fn quota_park_read_distinguishes_missing_and_readable_records() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::commands::canonical(dir.path()).unwrap();
        assert_eq!(QuotaPark::read(&root).unwrap(), None);
        let park = QuotaPark {
            pool: "pool".to_string(),
            seat: "alpha".to_string(),
            resumed_on: Some("alpha".to_string()),
            resumed_at: Some("2026-12-03T12:00:00Z".to_string()),
            ..Default::default()
        };
        super::super::lifecycle::write_quota_park(&root, &park.render()).unwrap();
        assert_eq!(QuotaPark::read(&root).unwrap(), Some(park));
    }

    #[test]
    fn quota_window_reads_a_fresh_window_by_label_as_percent_used() {
        let now = time::macros::datetime!(2026-12-03 12:00 UTC);
        let entry = quota_entry(Some("2026-12-03T11:00:00Z"));
        let weekly = quota_window(&entry, QUOTA_WEEKLY_LABEL, now).unwrap();
        assert_eq!(weekly.percent_used, 91.0);
        assert_eq!(weekly.resets_at.as_deref(), Some("2026-12-10T00:00:00Z"));
        let session = quota_window(&entry, QUOTA_SESSION_LABEL, now).unwrap();
        assert_eq!(session.percent_used, 60.0);
    }

    #[test]
    fn quota_window_never_trusts_a_stale_or_undated_reading() {
        let now = time::macros::datetime!(2026-12-03 12:00 UTC);
        let old = quota_entry(Some("2026-12-03T05:00:00Z"));
        assert!(quota_window(&old, QUOTA_WEEKLY_LABEL, now).is_none());
        let undated = quota_entry(None);
        assert!(quota_window(&undated, QUOTA_WEEKLY_LABEL, now).is_none());
        let after_reset = time::macros::datetime!(2026-12-10 00:30 UTC);
        let fresh = quota_entry(Some("2026-12-10T00:10:00Z"));
        assert!(quota_window(&fresh, QUOTA_WEEKLY_LABEL, after_reset).is_none());
        // A codex-style entry has no weekly label, so it never parks.
        let codex = GaugeEntry {
            label: Some("primary window".to_string()),
            ..quota_entry(Some("2026-12-03T11:00:00Z"))
        };
        assert!(quota_window(&codex, QUOTA_WEEKLY_LABEL, now).is_none());
    }

    #[test]
    fn quota_window_and_fold_grok_gauges_see_fresh_grok_weekly_readings() {
        let dir = tempfile::tempdir().unwrap();
        let now = time::macros::datetime!(2026-12-04 09:00 UTC);
        let path = mv_engine::usage::grok_usage_path(dir.path(), None);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"seat":"grok","plan":"SuperGrok Plus","used_pct":92,"left_pct":8,"resets_at":"2026-12-06T22:03:00Z","checked_utc":"2026-12-04T08:35Z"}"#,
        )
        .unwrap();

        let content = r#"
[accounts.grok-seat]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "grok"
vendor = "grok"
"#;
        let config =
            crate::commands::load_config_str(content, &dir.path().join("config.toml")).unwrap();
        let mut gauges = GaugeMap::new();
        fold_grok_gauges(&config, dir.path(), &mut gauges, true, now);

        let entry = gauges.get("grok").expect("grok gauge folded");
        let weekly = quota_window(entry, QUOTA_WEEKLY_LABEL, now).expect("weekly window visible");
        assert_eq!(weekly.percent_used, 92.0);
        assert_eq!(
            weekly.resets_at.as_deref(),
            Some("2026-12-06T22:03:00+00:00")
        );

        // Seven hours later, the same reading is stale and ignored by quota_window.
        let later = now + time::Duration::hours(7);
        assert!(quota_window(entry, QUOTA_WEEKLY_LABEL, later).is_none());
    }

    #[test]
    fn quota_stub_passdown_has_all_six_sections_and_the_clock() {
        let stub = quota_stub_passdown("claude:nexus", Some("2026-12-10T00:00:00Z"));
        for section in [
            "## STATE",
            "## IN FLIGHT",
            "## DECISIONS",
            "## NEXT UP",
            "## BRING-UP",
            "## GOTCHAS",
        ] {
            assert!(stub.contains(section), "{section}");
        }
        assert!(stub.contains("resets_at: 2026-12-10T00:00:00Z"));
        assert!(quota_stub_passdown("p", None).contains("resets_at: unknown"));
    }

    // --- stale_only_skip ----------------------------------------------------

    #[test]
    fn stale_only_skip_is_none_when_the_project_has_never_looked() {
        let project_root = sandbox_project_root();
        assert_eq!(
            stale_only_skip(&project_root, mv_core::time::now_utc()),
            None
        );
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn stale_only_skip_names_a_recently_seen_project_as_fresh() {
        let project_root = sandbox_project_root();
        let state_dir = project_root.join(".multiverse");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now = mv_core::time::now_utc();
        mv_state::activity::write_marker(&state_dir, 1).unwrap();
        let skip = stale_only_skip(&project_root, now).unwrap();
        assert!(skip.starts_with("skipped (fresh, "), "{skip}");
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn stale_only_skip_is_none_once_the_marker_is_old() {
        let project_root = sandbox_project_root();
        let state_dir = project_root.join(".multiverse");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            state_dir.join("activity.lastseen"),
            "1\t2000-01-01T00:00:00+00:00\n",
        )
        .unwrap();
        assert_eq!(
            stale_only_skip(&project_root, mv_core::time::now_utc()),
            None
        );
        let _ = std::fs::remove_dir_all(&project_root);
    }

    // --- reviewer_over_timeout_line (finding 4, part 2) ---------------------

    #[test]
    fn reviewer_over_timeout_line_names_a_long_running_reviewer_pane() {
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let old = mv_core::time::now_utc() - time::Duration::hours(2);
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            format!(
                "{}\tevent=dispatch\ttask=20250101-reviewer-aaaaaa\tbranch=main\trole=reviewer\n\
                 {}\tevent=started\ttask=20250101-reviewer-aaaaaa\tpane=w1:p1\n",
                mv_core::time::format_seconds_utc(old),
                mv_core::time::format_seconds_utc(old),
            ),
        )
        .unwrap();
        let mut agents = FakeAgents {
            panes: vec!["w1:p1".to_string()],
        };
        let tasks = mv_state::tasks::sweep_tasks(&project_root);
        let line =
            reviewer_over_timeout_from_tasks(&tasks, 30, mv_core::time::now_utc(), &mut agents)
                .unwrap();
        assert!(line.starts_with("20250101-reviewer-aaaaaa ("), "{line}");

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn reviewer_over_timeout_line_is_none_once_the_pane_is_gone() {
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let old = mv_core::time::now_utc() - time::Duration::hours(2);
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            format!(
                "{}\tevent=dispatch\ttask=20250101-reviewer-aaaaaa\tbranch=main\trole=reviewer\n\
                 {}\tevent=started\ttask=20250101-reviewer-aaaaaa\tpane=w1:p1\n",
                mv_core::time::format_seconds_utc(old),
                mv_core::time::format_seconds_utc(old),
            ),
        )
        .unwrap();
        let mut agents = FakeAgents { panes: Vec::new() };
        let tasks = mv_state::tasks::sweep_tasks(&project_root);
        assert_eq!(
            reviewer_over_timeout_from_tasks(&tasks, 30, mv_core::time::now_utc(), &mut agents),
            None
        );

        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// Card `20261230-b-f84818`. Revert: look for the pane id alone, and a
    /// Critic that is gone is reported for as long as another agent has its
    /// old pane id.
    #[test]
    fn reviewer_over_timeout_line_is_none_when_the_pane_is_another_agents_now() {
        let dir = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        let now = mv_core::time::now_utc();
        let old = mv_core::time::format_seconds_utc(now - time::Duration::hours(2));
        std::fs::write(
            dir.path().join(".multiverse/routing.log"),
            format!(
                "{old}\tevent=dispatch\ttask=20250101-reviewer-aaaaaa\tbranch=main\trole=reviewer\tagent=demo-crit-cx\n\
                 {old}\tevent=started\ttask=20250101-reviewer-aaaaaa\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let tasks = mv_state::tasks::sweep_tasks(dir.path());
        for (name, reported) in [("demo-crit-cx", true), ("demo-buil-cx", false)] {
            let mut agents = NamedFakeAgents {
                panes: vec![("w1:p1".to_string(), name.to_string())],
            };
            let line = reviewer_over_timeout_from_tasks(&tasks, 30, now, &mut agents);
            assert_eq!(line.is_some(), reported, "{name}: {line:?}");
        }
    }

    #[test]
    fn reviewer_over_timeout_line_is_none_under_the_timeout() {
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let recent = mv_core::time::now_utc() - time::Duration::minutes(5);
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            format!(
                "{}\tevent=dispatch\ttask=20250101-reviewer-aaaaaa\tbranch=main\trole=reviewer\n\
                 {}\tevent=started\ttask=20250101-reviewer-aaaaaa\tpane=w1:p1\n",
                mv_core::time::format_seconds_utc(recent),
                mv_core::time::format_seconds_utc(recent),
            ),
        )
        .unwrap();
        let mut agents = FakeAgents {
            panes: vec!["w1:p1".to_string()],
        };
        let tasks = mv_state::tasks::sweep_tasks(&project_root);
        assert_eq!(
            reviewer_over_timeout_from_tasks(&tasks, 30, mv_core::time::now_utc(), &mut agents),
            None
        );

        let _ = std::fs::remove_dir_all(&project_root);
    }

    // -- `close_merged_backlog_links` (card `20261102-b-0d8b17`) ---------

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = mv_state::worktrees::test_support::git()
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn close_merged_backlog_links_closes_an_item_whose_linked_writer_task_landed() {
        let root = sandbox_project_root();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "main@example.invalid"]);
        git(&root, &["config", "user.name", "Main Test"]);
        std::fs::write(root.join("README"), "seed\n").unwrap();
        git(&root, &["add", "README"]);
        git(&root, &["commit", "-q", "-m", "seed"]);
        let base = mv_state::worktrees::test_support::git()
            .current_dir(&root)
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
        let item = mv_state::backlog::add(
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
        mv_state::backlog::link_task(&root, &item.item, "20260101-fixer-aaaaaa", true, None)
            .unwrap();

        let tasks = mv_state::tasks::sweep_tasks(&root);
        let closed = close_merged_backlog_links(&root, &tasks, true);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].0, item.item);
        assert!(closed[0].2, "apply=true must record the close");

        let items = mv_state::backlog::read_items(&root, false);
        let reread = items.iter().find(|i| i.item == item.item).unwrap();
        assert_eq!(reread.state, "done");
        assert_eq!(reread.evidence, closed[0].1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn close_merged_backlog_links_never_closes_an_auto_supersede_rewrite() {
        // A task `auto_supersede` turned `done` (its branch landed) is not
        // this backlog item's own outcome — only `outcome_state` still
        // distinguishes the two once `status` reads `done` either way.
        let root = sandbox_project_root();
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-bbbbbb\tbranch=multiverse/20260101-fixer-bbbbbb\trole=fixer\n\
             2026-01-01T00:05:00+00:00\tevent=result\ttask=20260101-fixer-bbbbbb\tstatus=done\tstate=superseded-merged\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();
        let item = mv_state::backlog::add(
            &root,
            "stale link",
            "nexus",
            "tracked",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        mv_state::backlog::link_task(&root, &item.item, "20260101-fixer-bbbbbb", true, None)
            .unwrap();

        let tasks = mv_state::tasks::sweep_tasks(&root);
        let closed = close_merged_backlog_links(&root, &tasks, true);
        assert!(
            closed.is_empty(),
            "a superseded rewrite is not this item's own outcome"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // -- Card `20261103-fixer-2faef1` (critic-later.md) ----------------------

    #[test]
    fn close_still_open_unlinked_replies_does_not_duplicate_a_close_already_on_disk() {
        // Finding 1: `matched` reflects `mail_index`, loaded once before
        // this pass's per-project loop — so it can still call an ask open
        // that a concurrent `multiverse reply`/`close_ask` has, since that
        // load, already closed on `holder_log`. `close_ask` itself never
        // re-checks, so writing straight from `matched` would append a
        // second, spurious close.
        let root = sandbox_project_root();
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let holder_log = mv_state::activity::ProjectLog::open("holder", &root);
        mv_state::activity::send_message(
            &holder_log,
            "ask-1",
            "asker",
            "holder",
            "please rotate the staging creds before 9am",
            true,
            None,
            true,
            &|s: &str| s.to_string(),
        )
        .unwrap();
        // Simulates the race: by the time the write below runs, the ask
        // `matched` still names as open has already been closed.
        mv_state::activity::close_ask(&holder_log, 1, "answered", &|s: &str| s.to_string())
            .unwrap();

        let ask = mv_state::activity::MessageRecord {
            seq: 1,
            when: "2026-01-01T00:00:00+00:00".to_string(),
            id: "ask-1".to_string(),
            from_project: "asker".to_string(),
            to_project: "holder".to_string(),
            body: "please rotate the staging creds before 9am".to_string(),
            ask: true,
            reply_to: None,
            relayed_by: None,
            nexus_verified: false,
        };
        let matched = vec![mv_state::activity::UnlinkedReply {
            answer: ask.clone(),
            ask,
            references_ask: true,
        }];

        let closed = close_still_open_unlinked_replies(&holder_log, matched);
        assert!(
            closed.is_empty(),
            "an ask already closed since the stale mail index was loaded must not be reported as newly closed"
        );
        let log_text = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log_text.matches("event=close").count(),
            1,
            "re-validating against stale data must not append a second close record"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tasks_snapshot_needs_reread_counts_a_stuck_resume_escalations_write() {
        // Finding 3: a stuck-resume escalation's `record_stranded_closure`
        // can land between the `tasks` snapshot and this check while all
        // four of `report`'s own counters stay zero.
        let report = mv_state::tasks::SweepReport::default();
        let mut nudges = mv_engine::sweep_nudges::NudgeOutcome::default();
        assert!(
            !tasks_snapshot_needs_reread(&report, &nudges),
            "a pass with no writes anywhere must reuse the in-memory snapshot"
        );

        nudges.resume.push(mv_engine::sweep_nudges::StuckResume {
            task_id: "20260101-fixer-aaaaaa".to_string(),
            pane: "w1:p1".to_string(),
            sent: false,
            failed: true,
            held: None,
        });
        assert!(
            tasks_snapshot_needs_reread(&report, &nudges),
            "a stuck-resume escalation's own write must force a fresh read even though report's four counters are all zero"
        );
    }

    #[test]
    fn a_cap_escalations_failed_write_makes_the_same_passs_tasks_snapshot_see_it_recorded() {
        // Card `20261117-b-b2d49a`: `cap_long_running_lanes`'s own
        // escalation leg writes through the same `record_stranded_closure`
        // `resume_stuck_lanes`'s does, on the same pass-local gap — this
        // mirrors `tasks_snapshot_needs_reread_counts_a_stuck_resume_escalations_write`
        // one level up, proving the reread itself (not just the boolean)
        // turns a stale "still running" read into "already recorded".
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sandbox");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-builder-aaaaaa\t\
             branch=multiverse/20260101-builder-aaaaaa\trole=builder\tagent=x-buil-cl\n\
             2026-01-01T00:05:00+00:00\tevent=started\ttask=20260101-builder-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();

        let tasks = mv_state::tasks::sweep_tasks(&root);
        assert_eq!(tasks.len(), 1);
        assert!(
            !tasks[0].recorded,
            "before the escalation's own write, the task must still read as running"
        );

        let failed = mv_state::tasks::record_stranded_closure(
            &root,
            "20260101-builder-aaaaaa",
            mv_state::tasks::TaskStatus::Failed,
            "runtime cap exceeded: agent idle with no result 90 minutes after the cap prompt (40m cap)",
            Some("w1:p1"),
        );
        assert!(failed, "the escalation's own append must land");

        let report = mv_state::tasks::SweepReport::default();
        let nudges = mv_engine::sweep_nudges::NudgeOutcome {
            cap: vec![mv_engine::sweep_nudges::RuntimeCap {
                task_id: "20260101-builder-aaaaaa".to_string(),
                pane: "w1:p1".to_string(),
                sent: false,
                failed: true,
                held: None,
            }],
            ..Default::default()
        };

        // Exactly `run_with`'s own ternary (sweep.rs, just above this test
        // module): a pass that skips the reread would reuse `tasks`, whose
        // snapshot predates the escalation's write.
        let tasks_snapshot = if tasks_snapshot_needs_reread(&report, &nudges) {
            mv_state::tasks::sweep_tasks(&root)
        } else {
            tasks.clone()
        };
        assert_eq!(tasks_snapshot.len(), 1);
        assert!(
            tasks_snapshot[0].recorded,
            "this pass's later step must see the cap escalation's own failed write, not the pre-escalation snapshot"
        );

        let _ = std::fs::remove_dir_all(dir.path());
    }

    #[test]
    fn a_sweep_pass_closes_a_backlog_item_linked_to_a_genuinely_done_landed_task() {
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(&project_root).unwrap();
        git(&project_root, &["init", "-q", "-b", "main"]);
        git(
            &project_root,
            &["config", "user.email", "main@example.invalid"],
        );
        git(&project_root, &["config", "user.name", "Main Test"]);
        std::fs::write(project_root.join("README"), "seed\n").unwrap();
        git(&project_root, &["add", "README"]);
        git(&project_root, &["commit", "-q", "-m", "seed"]);
        let base = mv_state::worktrees::test_support::git()
            .current_dir(&project_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let base = String::from_utf8_lossy(&base.stdout).trim().to_string();
        git(
            &project_root,
            &["branch", "multiverse/20260101-fixer-aaaaaa", &base],
        );
        git(
            &project_root,
            &[
                "update-ref",
                "refs/multiverse/base/20260101-fixer-aaaaaa",
                &base,
            ],
        );
        git(
            &project_root,
            &["checkout", "-q", "multiverse/20260101-fixer-aaaaaa"],
        );
        std::fs::write(project_root.join("work.txt"), "a\n").unwrap();
        git(&project_root, &["add", "work.txt"]);
        git(&project_root, &["commit", "-q", "-m", "work"]);
        git(&project_root, &["checkout", "-q", "main"]);
        git(
            &project_root,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge lane",
                "multiverse/20260101-fixer-aaaaaa",
            ],
        );
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=multiverse/20260101-fixer-aaaaaa\trole=fixer\n\
             2026-01-01T00:05:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();
        let item = mv_state::backlog::add(
            &project_root,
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
        mv_state::backlog::link_task(
            &project_root,
            &item.item,
            "20260101-fixer-aaaaaa",
            true,
            None,
        )
        .unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        let items = mv_state::backlog::read_items(&project_root, false);
        let reread = items.iter().find(|i| i.item == item.item).unwrap();
        assert_eq!(
            reread.state, "done",
            "the linked backlog item must close once its task's branch lands"
        );
    }

    #[test]
    fn a_sweep_pass_closes_an_open_ask_a_later_unlinked_reply_already_answered() {
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let holder_root = dir.join("holder");
        let asker_root = dir.join("asker");
        std::fs::create_dir_all(holder_root.join(".multiverse")).unwrap();
        std::fs::create_dir_all(asker_root.join(".multiverse")).unwrap();

        mv_state::activity::send_message(
            &mv_state::activity::ProjectLog::open("holder", &holder_root),
            "ask-1",
            "asker",
            "holder",
            "please rotate the staging creds before 9am",
            true,
            None,
            true,
            &|s: &str| s.to_string(),
        )
        .unwrap();
        mv_state::activity::send_message(
            &mv_state::activity::ProjectLog::open("asker", &asker_root),
            "reply-1",
            "holder",
            "asker",
            "done, see #1 - rotated already",
            false,
            None,
            true,
            &|s: &str| s.to_string(),
        )
        .unwrap();

        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.holder]\npath = {:?}\n\n[projects.asker]\npath = {:?}\n",
                holder_root.display(),
                asker_root.display(),
            ),
        )
        .unwrap();

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        let holder_log = mv_state::activity::ProjectLog::open("holder", &holder_root);
        assert!(
            mv_state::activity::is_closed(&holder_log, 1).unwrap(),
            "a reply that references the ask by `#1` must close it"
        );
    }

    // --- mv_engine::sweep_nudges wiring (card 20261102-b-b4ede0) ------------

    /// Answers `pane read` with scripted text and records every `agent
    /// prompt` call as `(target, text)` — the two Herdr calls
    /// [`mv_engine::sweep_nudges::run`] can make once a candidate survives
    /// its own file-based prefilter.
    struct NudgeFake {
        pane_text: &'static str,
        prompts: Vec<(String, String)>,
    }

    impl Herdr for NudgeFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.pane_text.to_string(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                ("agent", "prompt") => {
                    self.prompts
                        .push((command.argv[3].clone(), command.argv[4].clone()));
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(json!({"result": {}})),
                        protocol_error: None,
                    })
                }
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    fn write_sandbox_config_with_capped_seat(
        dir: &std::path::Path,
        project_root: &std::path::Path,
    ) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = {:?}\n\n\
                 [accounts.codex-cap]\n\
                 kind = \"codex\"\n\
                 config_dir_var = \"CODEX_HOME\"\n\
                 config_dir = \"<<PLACEHOLDER: x>>\"\n\
                 max_runtime_minutes = 30\n",
                project_root.display()
            ),
        )
        .unwrap();
        config_path
    }

    #[test]
    fn a_lane_past_its_runtime_cap_gets_capped_through_run_with() {
        let _state = StateDirEnvGuard::new();
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let dispatched = mv_core::time::now_utc() - time::Duration::minutes(90);
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            format!(
                "{d}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tbranch=main\trole=fixer\t\
                 account=codex-cap\tagent=t1-agent\n\
                 {d}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
                d = mv_core::time::format_seconds_utc(dispatched),
            ),
        )
        .unwrap();
        let config_path =
            write_sandbox_config_with_capped_seat(&project_root.join("config"), &project_root);

        let mut agents = NamedFakeAgents {
            panes: vec![("w1:p1".to_string(), "t1-agent".to_string())],
        };
        let mut herdr = NudgeFake {
            pane_text: "still working on it\n› \n",
            prompts: Vec::new(),
        };
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut herdr,
        )
        .unwrap();

        let task_dir = project_root
            .join(".multiverse")
            .join("tasks")
            .join("20250101-fixer-aaaaaa");
        assert_eq!(
            herdr.prompts,
            vec![(
                "w1:p1".to_string(),
                format!(
                    "{} Write findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
                    mv_engine::sweep_nudges::RUNTIME_CAP_PROMPT,
                    task_dir.join("result.md").display(),
                    task_dir.join("status").display(),
                )
            )]
        );
        assert!(mv_state::nudge_memory::runtime_cap_already_sent(
            &project_root,
            "20250101-fixer-aaaaaa",
            &std::collections::BTreeSet::new()
        ));

        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn dry_run_previews_the_runtime_cap_without_sending_or_claiming() {
        let _state = StateDirEnvGuard::new();
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let dispatched = mv_core::time::now_utc() - time::Duration::minutes(90);
        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            format!(
                "{d}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tbranch=main\trole=fixer\t\
                 account=codex-cap\tagent=t1-agent\n\
                 {d}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
                d = mv_core::time::format_seconds_utc(dispatched),
            ),
        )
        .unwrap();
        let config_path =
            write_sandbox_config_with_capped_seat(&project_root.join("config"), &project_root);

        let mut agents = FakeAgents {
            panes: vec!["w1:p1".to_string()],
        };
        let mut herdr = NudgeFake {
            pane_text: "still working on it\n› \n",
            prompts: Vec::new(),
        };
        run_with(
            &matches(&[
                "sweep",
                "--dry-run",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut agents,
            &mut herdr,
        )
        .unwrap();

        assert!(herdr.prompts.is_empty(), "dry-run must never send");
        assert!(!mv_state::nudge_memory::runtime_cap_already_sent(
            &project_root,
            "20250101-fixer-aaaaaa",
            &std::collections::BTreeSet::new()
        ));

        let _ = std::fs::remove_dir_all(&project_root);
    }

    // --- critic 3c0098 finding 1: whole-lane host-sleep discount -----------

    #[cfg(unix)]
    fn write_sandbox_config_with_capped_seat_and_hub(
        dir: &std::path::Path,
        project_root: &std::path::Path,
        hub_root: &std::path::Path,
    ) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = \"{}\"\n\n\
                 [projects.multiverse]\npath = \"{}\"\n\n\
                 [accounts.codex-cap]\n\
                 kind = \"codex\"\n\
                 config_dir_var = \"CODEX_HOME\"\n\
                 config_dir = \"<<PLACEHOLDER: x>>\"\n\
                 max_runtime_minutes = 40\n",
                project_root.display(),
                hub_root.display(),
            ),
        )
        .unwrap();
        config_path
    }

    /// `pmset -g log`'s own `<date> <time> <tz>` timestamp shape
    /// (`mv_engine::hostsleep::parse_pmset_timestamp`'s read side),
    /// generated from a real `OffsetDateTime` rather than a fixed literal
    /// so the fake log always falls inside whatever window the test's own
    /// wall-clock `now` turns out to be.
    #[cfg(unix)]
    fn pmset_timestamp(instant: time::OffsetDateTime) -> String {
        let instant = instant.to_offset(time::UtcOffset::UTC);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} +0000",
            instant.year(),
            u8::from(instant.month()),
            instant.day(),
            instant.hour(),
            instant.minute(),
            instant.second(),
        )
    }

    /// A scripted `pmset -g log` stand-in that always prints `log` — unlike
    /// [`write_fake_pmset`]'s always-empty script, this one lets a test
    /// exercise [`mv_engine::hostsleep::report`]'s real parsing path
    /// without shelling out to the real macOS-only binary.
    #[cfg(unix)]
    fn write_fake_pmset_with_log(dir: &std::path::Path, log: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("fake-pmset.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ncat <<'PMSETLOG'\n{log}\nPMSETLOG\n"),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn a_lane_asleep_through_most_of_its_window_is_never_capped_on_a_later_pass_critic_3c0098_finding_1(
    ) {
        let project_root = sandbox_project_root();
        std::fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let hub_root = project_root.join("hub");
        std::fs::create_dir_all(hub_root.join(".multiverse")).unwrap();

        let now0 = mv_core::time::now_utc();
        let dispatched = now0 - time::Duration::minutes(490);
        let sleep_start = dispatched + time::Duration::minutes(1);
        let sleep_end = now0 - time::Duration::minutes(10);
        // Seed the hostsleep watermark just before the sleep started, as
        // if this hub had already been swept once before the host slept —
        // the critic's own scenario ("lane started just before sleep"),
        // not a bare first-ever run (whose 2-hour lookback would cut this
        // 8-hour-old interval off before it was ever reported at all).
        mv_state::hostsleep_store::write_timestamp(
            &hub_root,
            mv_state::hostsleep_store::STATE_FILENAME,
            sleep_start - time::Duration::minutes(1),
        )
        .unwrap();

        std::fs::write(
            project_root.join(".multiverse/routing.log"),
            format!(
                "{d}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tbranch=main\trole=fixer\t\
                 account=codex-cap\tagent=t1-agent\n\
                 {d}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
                d = mv_core::time::format_seconds_utc(dispatched),
            ),
        )
        .unwrap();
        let config_path = write_sandbox_config_with_capped_seat_and_hub(
            &project_root.join("config"),
            &project_root,
            &hub_root,
        );
        let log = format!(
            "{}\tSleep\tstart\n{}\tWake\tDarkWake to FullWake Using AC",
            pmset_timestamp(sleep_start),
            pmset_timestamp(sleep_end),
        );
        let _pmset =
            PmsetBinGuard::set(&write_fake_pmset_with_log(&project_root.join("bin"), &log));

        let mut agents = NamedFakeAgents {
            panes: vec![("w1:p1".to_string(), "t1-agent".to_string())],
        };
        let mut herdr = NudgeFake {
            pane_text: "still working on it\n› \n",
            prompts: Vec::new(),
        };

        // Pass 1 ("first sweep after wake"): discovers and queues the ~8
        // hours of sleep; raw elapsed minus this pass's own newly reported
        // total leaves only a few minutes, so cap/stuck stay quiet.
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut herdr,
        )
        .unwrap();
        assert!(herdr.prompts.is_empty(), "pass 1 must stay quiet");

        // Pass 2 ("minutes later"): the hostsleep watermark is now fresh,
        // so this pass's own `report()` call finds nothing new. Reverting
        // this fix feeds `sleep_minutes = 0` into the cap check here and
        // sends `RUNTIME_CAP_PROMPT` into a still-`Working`, ordinary-text
        // pane that the host, not an idle agent, ran long past 490
        // minutes raw.
        run_with(
            &matches(&["sweep", "--config", &config_path.to_string_lossy()]),
            &mut agents,
            &mut herdr,
        )
        .unwrap();
        assert!(
            herdr.prompts.is_empty(),
            "a lane the host slept through must never be capped on a later \
             pass just because that pass's own hostsleep report came back \
             empty"
        );

        let _ = std::fs::remove_dir_all(&project_root);
    }

    // --- composer-hold outcome printing (card 20261115-b-bfadda) -----------

    #[test]
    fn composer_hold_notes_print_a_submitted_and_an_unsubmitted_composer() {
        let mut nudges = mv_engine::sweep_nudges::NudgeOutcome::default();
        nudges.composer.push(mv_engine::sweep_nudges::ComposerHold {
            task_id: "20250101-builder-aaaaaa".to_string(),
            pane: "w1:p1".to_string(),
            sent: true,
        });
        nudges
            .unsubmitted_composer
            .push("unsubmitted composer: 20250101-fixer-bbbbbb".to_string());

        let notes = composer_hold_notes(&nudges, false, false);
        assert_eq!(
            notes,
            [
                "submitted composer: 20250101-builder-aaaaaa",
                "unsubmitted composer: 20250101-fixer-bbbbbb",
            ]
        );
        let line =
            project_summary_line("sandbox", &mv_state::tasks::SweepReport::default(), &notes);
        assert!(
            line.contains("submitted composer: 20250101-builder-aaaaaa"),
            "{line}"
        );
        assert!(
            line.contains("unsubmitted composer: 20250101-fixer-bbbbbb"),
            "{line}"
        );
    }

    #[test]
    fn composer_hold_notes_dry_run_and_halt_print_the_would_form() {
        let mut nudges = mv_engine::sweep_nudges::NudgeOutcome::default();
        nudges.composer.push(mv_engine::sweep_nudges::ComposerHold {
            task_id: "20250101-builder-aaaaaa".to_string(),
            pane: "w1:p1".to_string(),
            sent: false,
        });

        assert_eq!(
            composer_hold_notes(&nudges, true, false),
            ["would submit composer: 20250101-builder-aaaaaa"]
        );
        assert_eq!(
            composer_hold_notes(&nudges, false, true),
            ["would submit composer: 20250101-builder-aaaaaa"]
        );
        assert!(
            composer_hold_notes(&nudges, false, false).is_empty(),
            "an unsent hold is invisible outside dry-run/halt, matching finish/resume/cap"
        );
    }

    // --- stall-wake outcome printing (card 20261122-b-3acaeb) --------------

    #[test]
    fn stall_wake_notes_print_woke_would_wake_and_omit_a_failed_send() {
        let mut nudges = mv_engine::sweep_nudges::NudgeOutcome::default();
        for (task_id, sent) in [
            ("20250101-builder-bbbbbb", true),
            ("20250101-builder-aaaaaa", true),
            ("20250101-builder-cccccc", false),
        ] {
            nudges.stall_wake.push(mv_engine::sweep_nudges::StallWake {
                task_id: task_id.to_string(),
                pane: "w1:p1".to_string(),
                sent,
                held: None,
            });
        }
        assert_eq!(
            stall_wake_notes(&nudges, false, false),
            ["woke stalled: 20250101-builder-aaaaaa, 20250101-builder-bbbbbb"]
        );
        assert_eq!(
            stall_wake_notes(&nudges, true, false),
            ["would wake stalled: 20250101-builder-aaaaaa, 20250101-builder-bbbbbb, 20250101-builder-cccccc"]
        );
        assert_eq!(
            stall_wake_notes(&nudges, false, true),
            ["would wake stalled: 20250101-builder-aaaaaa, 20250101-builder-bbbbbb, 20250101-builder-cccccc"]
        );
        assert!(stall_wake_notes(
            &mv_engine::sweep_nudges::NudgeOutcome::default(),
            false,
            false
        )
        .is_empty());
    }

    // --- codex-pool recovery probe wiring (leg 3 of this module's own
    // "not ported" list) ------------------------------------------------

    /// `cargo test` runs on multiple threads by default, and
    /// `MULTIVERSE_CODEX_BIN` is read from the real process environment —
    /// same crate-wide lock as [`PmsetBinGuard`] above, and the same
    /// [`StateDirEnvOverride`] folded in for the same reason (card
    /// `20261114-b-f1badb`).
    #[cfg(unix)]
    struct CodexBinGuard {
        previous: Option<String>,
        _state: StateDirEnvOverride,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    #[cfg(unix)]
    impl CodexBinGuard {
        fn set(value: &std::path::Path) -> Self {
            let lock = crate::commands::worktrees::herdr_env::lock();
            let previous = std::env::var("MULTIVERSE_CODEX_BIN").ok();
            std::env::set_var("MULTIVERSE_CODEX_BIN", value);
            let state = StateDirEnvOverride::new();
            Self {
                previous,
                _state: state,
                _lock: lock,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for CodexBinGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("MULTIVERSE_CODEX_BIN", value),
                None => std::env::remove_var("MULTIVERSE_CODEX_BIN"),
            }
        }
    }

    /// A fake `codex` that marks itself invoked by appending one line to
    /// `<config_dir>/probe-calls`, standing in for the real CLI that
    /// `mv_engine::limits::sweep_tick_codex_probe` execs (never through
    /// Herdr — AGENTS.md's "never exercise the real fleet during tests"
    /// covers Herdr/the real `codex` binary, both sidestepped here).
    #[cfg(unix)]
    fn write_fake_codex(dir: &std::path::Path) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("fake-codex.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho called >> \"$CODEX_HOME/probe-calls\"\nexit 0\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(unix)]
    fn write_sandbox_config_with_chatgpt_seat(
        dir: &std::path::Path,
        project_root: &std::path::Path,
        codex_home: &std::path::Path,
    ) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "dispatch_min_quota_percent = 5\n\n\
                 [projects.sandbox]\npath = \"{}\"\n\n\
                 [accounts.codex-main]\n\
                 kind = \"codex\"\n\
                 config_dir_var = \"CODEX_HOME\"\n\
                 config_dir = \"{}\"\n\
                 pool = \"chatgpt\"\n",
                project_root.display(),
                codex_home.display(),
            ),
        )
        .unwrap();
        config_path
    }

    /// d96fea6 dropped `mv_engine::limits`'s env-touching
    /// `the_public_wrapper_honors_the_codex_binary_env_override` when it
    /// moved `codex_binary` onto a parameter seam. The seam still covers
    /// the override *logic*; this restores the public wrapper
    /// (`sweep_tick_codex_probe` → `codex_binary` → `$MULTIVERSE_CODEX_BIN`)
    /// under the crate-wide `commands::worktrees::herdr_env` lock every
    /// remaining writer of that var already holds.
    #[cfg(unix)]
    #[test]
    fn the_public_wrapper_honors_the_codex_binary_env_override() {
        let project_root = sandbox_project_root();
        let _codex_bin = CodexBinGuard::set(&write_fake_codex(&project_root.join("bin")));
        let codex_home = project_root.parent().unwrap().join(format!(
            "{}-codex-home",
            project_root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&codex_home).unwrap();
        let sessions = codex_home.join("sessions/2026/09/27");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout.jsonl"),
            "{\"type\":\"token_count\",\"payload\":{\"rate_limits\":{\"primary\":{\"used_percent\":20}}}}\n",
        )
        .unwrap();
        let config_path = write_sandbox_config_with_chatgpt_seat(
            &project_root.join("config"),
            &project_root,
            &codex_home,
        );
        let state_dir = state_dir_from_config(&config_path);
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "chatgpt".to_string(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("codex".to_string()),
                percent_left: Some(3.0),
                ..Default::default()
            },
        );
        mv_state::gauge::save(&state_dir, &gauges).unwrap();
        let config = load_sandbox(&config_path);
        let account = &config.accounts["codex-main"];

        assert!(mv_engine::limits::sweep_tick_codex_probe(
            account,
            5,
            &state_dir,
            mv_core::time::now_utc()
        ));
        assert_eq!(
            std::fs::read_to_string(codex_home.join("probe-calls"))
                .unwrap()
                .lines()
                .count(),
            1,
            "the public wrapper must exec MULTIVERSE_CODEX_BIN, not a PATH lookup of `codex`"
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&codex_home);
    }

    #[cfg(unix)]
    #[test]
    fn a_tick_pass_probes_a_drained_codex_pool_once_and_refreshes_its_gauge() {
        let project_root = sandbox_project_root();
        let _codex_bin = CodexBinGuard::set(&write_fake_codex(&project_root.join("bin")));
        std::fs::create_dir_all(&project_root).unwrap();
        let codex_home = project_root.parent().unwrap().join(format!(
            "{}-codex-home",
            project_root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&codex_home).unwrap();
        let sessions = codex_home.join("sessions/2026/09/27");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout.jsonl"),
            "{\"type\":\"token_count\",\"payload\":{\"rate_limits\":{\"primary\":{\"used_percent\":20}}}}\n",
        )
        .unwrap();
        let config_path = write_sandbox_config_with_chatgpt_seat(
            &project_root.join("config"),
            &project_root,
            &codex_home,
        );
        let state_dir = state_dir_from_config(&config_path);
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "chatgpt".to_string(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("codex".to_string()),
                percent_left: Some(3.0),
                ..Default::default()
            },
        );
        mv_state::gauge::save(&state_dir, &gauges).unwrap();

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&[
                "sweep",
                "--tick",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(codex_home.join("probe-calls"))
                .unwrap()
                .lines()
                .count(),
            1,
            "the drained pool must be probed exactly once per pass"
        );
        let gauges = mv_state::gauge::load(&state_dir);
        assert_eq!(
            gauges["chatgpt"].percent_left,
            Some(80.0),
            "the probe's own read_and_record_codex_usage must refresh the gauge"
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&codex_home);
    }

    #[cfg(unix)]
    #[test]
    fn a_dry_run_never_spends_a_codex_recovery_probe() {
        let project_root = sandbox_project_root();
        let _codex_bin = CodexBinGuard::set(&write_fake_codex(&project_root.join("bin")));
        std::fs::create_dir_all(&project_root).unwrap();
        let codex_home = project_root.parent().unwrap().join(format!(
            "{}-codex-home",
            project_root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&codex_home).unwrap();
        let config_path = write_sandbox_config_with_chatgpt_seat(
            &project_root.join("config"),
            &project_root,
            &codex_home,
        );
        let state_dir = state_dir_from_config(&config_path);
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "chatgpt".to_string(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(3.0),
                ..Default::default()
            },
        );
        mv_state::gauge::save(&state_dir, &gauges).unwrap();

        let mut agents = FakeAgents { panes: Vec::new() };
        run_with(
            &matches(&[
                "sweep",
                "--tick",
                "--dry-run",
                "--config",
                &config_path.to_string_lossy(),
            ]),
            &mut agents,
            &mut NullHerdr,
        )
        .unwrap();

        assert!(
            !codex_home.join("probe-calls").exists(),
            "a dry run must never exec the real recovery probe"
        );

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&codex_home);
    }

    #[test]
    fn host_reporting_runs_every_pass_including_halt_and_never_per_project() {
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let state_dir = state_dir_from_config(&config_path);
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "[projects.first]\npath = {:?}\n[projects.second]\npath = {:?}\n",
                first.to_string_lossy(),
                second.to_string_lossy(),
            ),
        )
        .unwrap();
        let mut calls = Vec::new();
        let mut host_report = |config: &Config, apply, _| {
            assert_eq!(config.projects.len(), 2);
            calls.push(apply);
            vec!["disk: 1 GB free (1%) CRITICAL".to_string()]
        };
        for flags in [vec![], vec!["--tick"], vec!["--tick", "--dry-run"]] {
            let mut args = vec!["sweep", "--config", config_path.to_str().unwrap()];
            args.extend(flags);
            super::run_with(
                &matches(&args),
                &mut FakeAgents { panes: Vec::new() },
                &mut NullHerdr,
                &mut host_report,
                ProcessProbe::Snapshot(Some(Vec::new())),
            )
            .unwrap();
        }
        mv_state::halt::write_halt_state(
            &state_dir,
            &mv_state::halt::HaltState {
                halted: true,
                reason: Some("test".into()),
                at: Some(mv_core::time::format_seconds_utc(mv_core::time::now_utc())),
            },
        )
        .unwrap();
        super::run_with(
            &matches(&["sweep", "--tick", "--config", config_path.to_str().unwrap()]),
            &mut FakeAgents { panes: Vec::new() },
            &mut NullHerdr,
            &mut host_report,
            ProcessProbe::Snapshot(Some(Vec::new())),
        )
        .unwrap();
        // Plain sweep, --tick, --tick --dry-run, then --tick while halted.
        // apply is true whenever the pass is not a dry-run.
        assert_eq!(calls, [true, true, false, true]);
    }

    // --- Card `20261122-b-19f279`: re-deliver a brief once a trust
    // dialog that blocked dispatch has been cleared. ---

    const TRUST_DIALOG_PANE: &str = "Do you trust the contents of this directory? y/n";
    const IDLE_COMPOSER: &str = "Ready >\n❯ \n";
    const REDELIVER_TASK: &str = "20261122-builder-aaaaaa";
    const REDELIVER_AGENT: &str = "sandbox-buil-gk";

    fn trust_redeliver_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let task_dir = root.join(".multiverse/tasks").join(REDELIVER_TASK);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::create_dir_all(root.join(".multiverse/evidence")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-22T00:00:00+00:00\tevent=dispatch\ttask={REDELIVER_TASK}\t\
                 role=builder\taccount=grok-main\tagent={REDELIVER_AGENT}\t\
                 branch=multiverse/{REDELIVER_TASK}\n\
                 2026-11-22T00:00:01+00:00\tevent=pane\ttask={REDELIVER_TASK}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/evidence")
                .join(format!("{REDELIVER_TASK}-failed-to-start.txt")),
            "reason: needs-attention:trust-dialog\nagent list entry:\n<none>\n",
        )
        .unwrap();
        std::fs::write(task_dir.join("brief.md"), "# Task\nDo the thing.\n").unwrap();
        (dir, root)
    }

    fn idle_trust_live() -> Vec<LiveAgentStatus> {
        vec![LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some(REDELIVER_AGENT.into()),
            status: Some(mv_engine::mv_herdr::envelope::AgentState::Idle),
        }]
    }

    fn zero_timing() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        }
    }

    /// Scripted Herdr for the re-delivery proof: an idle composer (or a
    /// still-up trust dialog) on `pane read`, and a prompt that lands by
    /// flipping the agent to `working` with the brief gone from the pane.
    struct RedeliverFake {
        pane_text: String,
        prompts: Vec<String>,
        seq: u64,
        status: &'static str,
    }

    impl RedeliverFake {
        fn idle() -> Self {
            Self {
                pane_text: IDLE_COMPOSER.into(),
                prompts: Vec::new(),
                seq: 1,
                status: "idle",
            }
        }

        fn dialog() -> Self {
            Self {
                pane_text: TRUST_DIALOG_PANE.into(),
                prompts: Vec::new(),
                seq: 1,
                status: "idle",
            }
        }
    }

    impl Herdr for RedeliverFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "read") | ("agent", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.pane_text.clone(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                ("agent", "prompt") => {
                    self.prompts.push(command.argv[4].clone());
                    self.seq += 1;
                    self.status = "working";
                    self.pane_text = "working on the brief\n❯ \n".into();
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(json!({"result": {}})),
                        protocol_error: None,
                    })
                }
                ("agent", "get") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(json!({"result": {"agent": {
                        "name": REDELIVER_AGENT,
                        "pane_id": "w1:p1",
                        "agent_status": self.status,
                        "state_change_seq": self.seq,
                    }}})),
                    protocol_error: None,
                }),
                other => panic!("unexpected Herdr call {other:?}"),
            }
        }
    }

    #[test]
    fn redeliver_cleared_trust_dialog_sends_the_brief_once_and_appends_started() {
        let (_dir, root) = trust_redeliver_fixture();
        let live = idle_trust_live();
        let tasks = mv_state::tasks::sweep_tasks(&root);
        let mut herdr = RedeliverFake::idle();
        let first = redeliver_cleared_trust_dialogs(
            &root,
            &tasks,
            Some(&live),
            None,
            true,
            None,
            &mut herdr,
            &zero_timing(),
        );
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].sent, "{first:?}");
        assert_eq!(herdr.prompts.len(), 1, "{:?}", herdr.prompts);
        assert!(
            herdr.prompts[0].contains("brief.md"),
            "{}",
            herdr.prompts[0]
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(&format!("event=started\ttask={REDELIVER_TASK}\tpane=w1:p1")),
            "{log}"
        );

        let tasks = mv_state::tasks::sweep_tasks(&root);
        let again = redeliver_cleared_trust_dialogs(
            &root,
            &tasks,
            Some(&live),
            None,
            true,
            None,
            &mut herdr,
            &zero_timing(),
        );
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(herdr.prompts.len(), 1, "second pass must not re-send");
    }

    #[test]
    fn redeliver_cleared_trust_dialog_sends_nothing_while_the_dialog_still_shows() {
        let (_dir, root) = trust_redeliver_fixture();
        let live = idle_trust_live();
        let tasks = mv_state::tasks::sweep_tasks(&root);
        let mut herdr = RedeliverFake::dialog();
        let actions = redeliver_cleared_trust_dialogs(
            &root,
            &tasks,
            Some(&live),
            None,
            true,
            None,
            &mut herdr,
            &zero_timing(),
        );
        assert!(actions.is_empty(), "{actions:?}");
        assert!(herdr.prompts.is_empty(), "{:?}", herdr.prompts);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=started"), "{log}");
    }

    #[test]
    fn a_redelivery_waits_for_a_half_typed_line_and_goes_out_on_the_next_pass() {
        let (_dir, root) = trust_redeliver_fixture();
        let live = idle_trust_live();
        let mut herdr = RedeliverFake::idle();
        // No account is recorded, so the box is read as a Claude one. The
        // last screen has no box at all: a first brief still goes out there.
        for (screen, sent) in [("❯ yes, and also\n────────\n", false), ("Ready >\n", true)]
        {
            herdr.pane_text = screen.into();
            let actions = redeliver_cleared_trust_dialogs(
                &root,
                &mv_state::tasks::sweep_tasks(&root),
                Some(&live),
                None,
                true,
                None,
                &mut herdr,
                &zero_timing(),
            );
            let note = if sent {
                format!("re-delivered: {REDELIVER_TASK}")
            } else {
                format!("not re-delivered: {REDELIVER_TASK} ({TYPING})")
            };
            assert_eq!(trust_redeliver_notes(&actions, false), [note]);
            assert_eq!(herdr.prompts.len(), usize::from(sent));
            let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
            assert_eq!(log.contains("event=started"), sent, "{log}");
        }
    }

    #[test]
    fn redeliver_cleared_trust_dialog_read_only_pass_reports_would_re_deliver() {
        let (_dir, root) = trust_redeliver_fixture();
        let live = idle_trust_live();
        let tasks = mv_state::tasks::sweep_tasks(&root);
        let mut herdr = RedeliverFake::idle();
        let actions = redeliver_cleared_trust_dialogs(
            &root,
            &tasks,
            Some(&live),
            None,
            false,
            None,
            &mut herdr,
            &zero_timing(),
        );
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert!(!actions[0].sent, "{actions:?}");
        assert!(herdr.prompts.is_empty(), "{:?}", herdr.prompts);
        let notes = trust_redeliver_notes(&actions, true);
        assert_eq!(notes, [format!("would re-deliver: {REDELIVER_TASK}")]);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=started"), "{log}");
    }

    // --- grant expiry (card 20261206-b-3b92a8 slice 4) --------------------

    /// Seeds `grant-state.json` through the store's own API: `due` expires
    /// at Unix 1_000 with one of three lanes already consumed, `later` at
    /// `later_expiry` with nothing used. Created at Unix 500 so both are
    /// valid future expiries at creation time.
    fn seed_grants(state_dir: &std::path::Path, later_expiry: i64) {
        use mv_state::grant_store::{with_locked, NewGrant};
        std::fs::create_dir_all(state_dir).unwrap();
        let request = |id: &str, project: &str, lanes, expires_at| NewGrant {
            id: id.into(),
            project: project.into(),
            lanes,
            expires_at,
            seat: None,
            role: None,
            operator: "operator".into(),
            reason: "test reservation".into(),
            card: None,
            brief: None,
        };
        with_locked(state_dir, |store| {
            store.create(request("due", "sandbox", 3, 1_000), 500)?;
            store.create(request("later", "other", 2, later_expiry), 500)?;
            assert!(store.consume("due", "sandbox", None, None, 600).is_some());
            Ok(())
        })
        .unwrap();
    }

    fn at(unix: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(unix).unwrap()
    }

    #[test]
    fn grant_expiry_releases_only_unused_lanes_of_due_grants() {
        let dir = tempfile::tempdir().unwrap();
        seed_grants(dir.path(), 5_000);

        let lines = grant_expiry_lines(dir.path(), at(1_000), false);
        assert_eq!(
            lines,
            ["grant due expired (sandbox): released 2 unused, 1 used"]
        );

        let state = mv_state::grant_store::load(dir.path()).unwrap();
        assert_eq!(state.active.keys().collect::<Vec<_>>(), ["later"]);
        let expired = &state.history[0];
        assert_eq!(
            (
                expired.id.as_str(),
                expired.status,
                expired.consumed_lanes,
                expired.released_unused,
                expired.remaining_lanes,
            ),
            ("due", mv_state::grant_store::GrantStatus::Expired, 1, 2, 0)
        );
        // Once expired, a second pass has nothing left to report.
        assert!(grant_expiry_lines(dir.path(), at(1_000), false).is_empty());
    }

    #[test]
    fn grant_expiry_dry_run_reports_without_rewriting_state() {
        let dir = tempfile::tempdir().unwrap();
        seed_grants(dir.path(), 5_000);
        let path = mv_state::grant_store::store_path(dir.path());
        let before = std::fs::read(&path).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

        let lines = grant_expiry_lines(dir.path(), at(6_000), true);
        assert_eq!(
            lines,
            [
                "grant due would expire (sandbox): would release 2 unused, 1 used",
                "grant later would expire (other): would release 2 unused, 0 used",
            ]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    }

    /// Expiry is exclusive (`Grant::is_active`): a grant whose `expires_at`
    /// equals `now` already reserves nothing, so a dry run must report it as
    /// due — the same set a real pass's `LockedGrants::expire` would finish.
    #[test]
    fn grant_expiry_dry_run_reports_a_grant_expiring_exactly_now() {
        let dir = tempfile::tempdir().unwrap();
        seed_grants(dir.path(), 5_000);
        let path = mv_state::grant_store::store_path(dir.path());
        let before = std::fs::read(&path).unwrap();

        let lines = grant_expiry_lines(dir.path(), at(1_000), true);
        assert_eq!(
            lines,
            ["grant due would expire (sandbox): would release 2 unused, 1 used"]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn grant_expiry_without_grant_state_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(grant_expiry_lines(dir.path(), at(1_000), false).is_empty());
        assert!(grant_expiry_lines(dir.path(), at(1_000), true).is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn grant_expiry_reports_corrupt_state_instead_of_treating_it_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = mv_state::grant_store::store_path(dir.path());
        std::fs::write(&path, "{not json").unwrap();
        for dry_run in [false, true] {
            let lines = grant_expiry_lines(dir.path(), at(1_000), dry_run);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].starts_with("grants: could not expire: "),
                "{lines:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn bare_and_tick_sweeps_expire_due_grants_but_a_dry_run_does_not() {
        let _state = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let project_root = dir.join("sandbox");
        std::fs::create_dir_all(&project_root).unwrap();
        let config_path = write_sandbox_config(&dir.join("config"), &project_root);
        let state_dir = state_dir_from_config(&config_path);
        let config_arg = config_path.to_string_lossy().into_owned();
        // `later` stays far in the future so a real-clock pass keeps it.
        let far_future = mv_core::time::now_utc().unix_timestamp() + 86_400;

        for flags in [vec![], vec!["--tick"]] {
            let _ = std::fs::remove_file(mv_state::grant_store::store_path(&state_dir));
            seed_grants(&state_dir, far_future);
            let path = mv_state::grant_store::store_path(&state_dir);
            let before = std::fs::read(&path).unwrap();

            let mut dry = vec!["sweep", "--dry-run", "--config", config_arg.as_str()];
            dry.extend(&flags);
            run_with(
                &matches(&dry),
                &mut FakeAgents { panes: Vec::new() },
                &mut NullHerdr,
            )
            .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), before, "{flags:?}");

            let mut real = vec!["sweep", "--config", config_arg.as_str()];
            real.extend(&flags);
            run_with(
                &matches(&real),
                &mut FakeAgents { panes: Vec::new() },
                &mut NullHerdr,
            )
            .unwrap();
            let state = mv_state::grant_store::load(&state_dir).unwrap();
            assert_eq!(
                state.active.keys().collect::<Vec<_>>(),
                ["later"],
                "{flags:?}"
            );
            assert_eq!(state.history.len(), 1, "{flags:?}");
            assert_eq!(state.history[0].id, "due", "{flags:?}");
            assert_eq!(state.history[0].released_unused, 2, "{flags:?}");
        }
    }

    // --- post-launch liveness check ---------------------------------------

    const LANE: &str = "20250101-builder-aaaaaa";
    const APPROVAL_SCREEN: &str = "Would you like to run the following command?\n\n  \
        $ cargo build\n\n› 1. Yes, proceed (y)\n  2. No, and tell Codex what to do \
        differently (esc)\n\n  Press enter to confirm or esc to cancel\n";
    const SHELL_SCREEN: &str = "codex: command not found\nagent@host sandbox % \n";
    const WORKING_SCREEN: &str = "• Working (12s • esc to interrupt)\n\n› \n  gpt-test\n";

    /// Answers `pane read` with `text` (or a failed read) and panics on any
    /// other call: the check may only look.
    struct ScreenFake {
        text: Option<String>,
        reads: usize,
    }

    impl Herdr for ScreenFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            assert_eq!(command.argv[1..3], ["pane", "read"], "{:?}", command.argv);
            self.reads += 1;
            Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: i32::from(self.text.is_none()),
                stdout: self.text.clone().unwrap_or_default(),
                stderr: String::new(),
                payload: None,
                protocol_error: None,
            })
        }
    }

    /// One Codex lane on pane `w1:p1`, launched ten minutes before `now`.
    struct LaneScreenRig {
        _dir: tempfile::TempDir,
        root: PathBuf,
        config: Config,
        config_path: PathBuf,
        now: OffsetDateTime,
        live: Vec<LiveAgentStatus>,
        herdr: ScreenFake,
    }

    impl LaneScreenRig {
        fn new(screen: &str) -> Self {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path().join("sandbox");
            std::fs::create_dir_all(root.join(".multiverse")).unwrap();
            let config_path =
                write_sandbox_config_with_capped_seat(&dir.path().join("config"), &root);
            let now = mv_core::time::now_utc();
            let launched = mv_core::time::format_seconds_utc(now - time::Duration::minutes(10));
            std::fs::write(
                root.join(".multiverse/routing.log"),
                format!(
                    "{launched}\tevent=dispatch\ttask={LANE}\tbranch=main\trole=builder\t\
                     account=codex-cap\tagent=t1-agent\n\
                     {launched}\tevent=started\ttask={LANE}\tpane=w1:p1\n"
                ),
            )
            .unwrap();
            Self {
                config: load_sandbox(&config_path),
                config_path,
                root,
                now,
                live: vec![LiveAgentStatus {
                    pane_id: "w1:p1".into(),
                    name: Some("t1-agent".into()),
                    status: Some(AgentState::Idle),
                }],
                herdr: ScreenFake {
                    text: Some(screen.into()),
                    reads: 0,
                },
                _dir: dir,
            }
        }

        /// One pass, then the clock moves on a second. A mail's id includes
        /// the pass's `now`, so two passes at one instant would share an id
        /// and the log would drop the second mail as already sent.
        fn check(&mut self, apply: bool) -> Vec<String> {
            let notes = lane_screen_notes(&report_lane_screens(
                &self.config.projects["sandbox"],
                &self.root,
                &mv_state::tasks::sweep_tasks(&self.root),
                &HashSet::new(),
                Some(&self.live),
                &self.config,
                apply,
                self.now,
                &mut self.herdr,
            ));
            self.now += time::Duration::seconds(1);
            notes
        }

        fn mail(&self) -> Vec<String> {
            mv_state::activity::ProjectLog::open("sandbox", &self.root)
                .inbox_messages()
                .unwrap()
                .into_iter()
                .map(|message| message.body)
                .collect()
        }
    }

    #[test]
    fn each_parked_screen_is_mailed_once_with_lane_seat_class_and_last_lines() {
        for (screen, label, class, last) in [
            (
                APPROVAL_SCREEN,
                "parked-on-prompt",
                "a permission, tool-approval or trust prompt",
                "| Press enter to confirm or esc to cancel",
            ),
            (
                SHELL_SCREEN,
                "dead-launch",
                "a shell prompt",
                "| codex: command not found\n| agent@host sandbox %",
            ),
            (
                "agent@host sandbox % 'codex' 'a\nquote> ",
                "dead-launch",
                "an unfinished shell line (quote> or >)",
                "| quote>",
            ),
            (
                "\n\n",
                "dead-launch",
                "an empty screen",
                "| (nothing on screen)",
            ),
        ] {
            let mut rig = LaneScreenRig::new(screen);
            for _ in 0..2 {
                assert_eq!(rig.check(true), [format!("{label}: {LANE}")]);
            }
            assert_eq!(rig.herdr.reads, 2, "one read per pass");
            let mail = rig.mail();
            assert_eq!(mail.len(), 1, "{mail:?}");
            for part in [LANE, "seat codex-cap", "pane w1:p1", label, class, last] {
                assert!(mail[0].contains(part), "missing {part:?}: {}", mail[0]);
            }
        }
    }

    #[test]
    fn a_new_screen_or_a_return_to_the_same_one_after_work_is_mailed_again() {
        let mut rig = LaneScreenRig::new(APPROVAL_SCREEN);
        rig.check(true);
        rig.herdr.text = Some(APPROVAL_SCREEN.replace("cargo build", "cargo test"));
        rig.check(true);
        assert_eq!(rig.mail().len(), 2);

        rig.herdr.text = Some(WORKING_SCREEN.into());
        assert!(rig.check(true).is_empty());
        assert_eq!(rig.mail().len(), 2, "a working lane is never mailed");

        rig.herdr.text = Some(APPROVAL_SCREEN.replace("cargo build", "cargo test"));
        rig.check(true);
        assert_eq!(rig.mail().len(), 3);
    }

    #[test]
    fn a_lane_screen_mail_quotes_only_three_redacted_lines() {
        let secret = format!("sk-{}", "a1b2c3d4".repeat(4));
        let mut rig = LaneScreenRig::new(&format!(
            "first line\nsecond line\nkey {secret}\nagent@host sandbox % \n"
        ));
        rig.check(true);
        let mail = rig.mail();
        assert_eq!(mail.len(), 1);
        assert!(!mail[0].contains(&secret), "{}", mail[0]);
        assert!(mail[0].contains("| second line\n| key "), "{}", mail[0]);
        assert!(!mail[0].contains("first line"), "{}", mail[0]);
    }

    #[test]
    fn a_preview_names_the_lane_but_mails_and_writes_nothing() {
        let mut rig = LaneScreenRig::new(SHELL_SCREEN);
        assert_eq!(rig.check(false), [format!("dead-launch: {LANE}")]);
        assert!(rig.mail().is_empty());
        assert!(!rig
            .root
            .join(".multiverse/lane-screen-memory.json")
            .exists());
    }

    #[test]
    fn lanes_that_are_young_finished_reoccupied_or_unreadable_are_left_alone() {
        let mut young = LaneScreenRig::new(SHELL_SCREEN);
        young.now -= time::Duration::minutes(6);
        assert!(young.check(true).is_empty());
        assert_eq!(young.herdr.reads, 0);
        young.config.liveness_check_after_minutes = 3;
        assert_eq!(young.check(true).len(), 1);

        let mut finished = LaneScreenRig::new(SHELL_SCREEN);
        let task_dir = finished.root.join(".multiverse/tasks").join(LANE);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done\n").unwrap();
        assert!(finished.check(true).is_empty());
        assert_eq!(finished.herdr.reads, 0);

        let mut reoccupied = LaneScreenRig::new(SHELL_SCREEN);
        reoccupied.live[0].name = Some("someone-else".into());
        assert!(reoccupied.check(true).is_empty());
        assert_eq!(reoccupied.herdr.reads, 0);

        let mut unreadable = LaneScreenRig::new(SHELL_SCREEN);
        unreadable.herdr.text = None;
        assert!(unreadable.check(true).is_empty());
        assert_eq!(unreadable.herdr.reads, 1);

        for rig in [&young, &finished, &reoccupied, &unreadable] {
            assert_eq!(rig.mail().len(), usize::from(std::ptr::eq(rig, &young)));
        }
    }

    /// The whole command, on a lane whose agent exited so Herdr lists no
    /// agent there: two passes send one mail and change nothing else.
    #[test]
    fn sweep_reports_a_dead_launch_without_closing_or_recording_it() {
        let _state = StateDirEnvGuard::new();
        let rig = LaneScreenRig::new(SHELL_SCREEN);
        let config_arg = rig.config_path.to_string_lossy().into_owned();
        let mut herdr = rig.herdr;
        for flags in [vec!["--dry-run"], vec![], vec![]] {
            let mut argv = vec!["sweep", "--config", config_arg.as_str()];
            argv.extend(flags);
            run_with(
                &matches(&argv),
                &mut FakeAgents { panes: Vec::new() },
                &mut herdr,
            )
            .unwrap();
        }
        assert_eq!(herdr.reads, 3);
        let log = std::fs::read_to_string(rig.root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(log.matches("event=message").count(), 1, "{log}");
        assert_eq!(log.lines().count(), 3, "{log}");
        assert!(!mv_state::tasks::sweep_tasks(&rig.root)[0].recorded);
    }
}
