//! What happens to a dispatch that failed or was interrupted: name the reason,
//! save the pane's screen, record the outcome, and close or keep the pane.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mv_herdr::argv;
use serde_json::Value;
use time::OffsetDateTime;

use super::platform::task_dir;
use super::screens::{
    attention_reason_for, human_dialog, is_brief_not_delivered, is_trust_dialog, visible,
    TRUST_DIALOG,
};
use super::waits::is_never_started;
use super::{
    checked, DispatchStore, Herdr, Interrupt, PreparedLaunch, RunnerError, COMMAND_TIMEOUT,
};
use crate::sweep_nudges::dispatch_brief_prompt;
use crate::{input_line, limits};

/// Short, sanitized tag for routing.log's own `reason=` field — cheap
/// enough to recompute from the error already in hand rather than
/// threading a second value through every failure path that can reach
/// [`finalize_dispatch_attempt`]. Deliberately coarse: a filter a human can
/// grep routing.log for, not a copy of the free-text CLI message.
pub(super) fn failed_to_start_reason(error: &RunnerError) -> &'static str {
    match error {
        // Card `20261122-b-1961a6`: a trust dialog is told apart from every
        // other needs-attention pane — it is the one shape that is not
        // recorded `failed-to-start` while it is still up.
        error if is_trust_dialog(error) => "needs-attention:trust-dialog",
        // Card `20261204-b-5c4414`: the brief was sent twice and never
        // landed in an Antigravity pane.
        error if is_brief_not_delivered(error) => "needs-attention:brief-not-delivered",
        RunnerError::NeedsAttention { .. } => "needs-attention",
        // Cards `20261122-b-b8c4b7` / `20261124-b-976ac1`: no agent entry
        // or no pane text in the whole readiness budget, or a command-route
        // pane Herdr never detected, after the one fresh-pane retry.
        error if is_never_started(error) => "never-started",
        RunnerError::Refused(message) if message.contains("did not become readable and ready") => {
            "not-ready-timeout"
        }
        RunnerError::Refused(message) if message.contains("pane is unreadable") => {
            "unreadable-pane"
        }
        // `nudge_stuck_composer`'s own blank post-prompt read (card
        // `20261122-b-3acaeb`): the pane `wait_ready` accepted went blank
        // after the brief was typed — the closest match to the field
        // "could not confirm the prompt reached" report, tagged apart from
        // a generic start error so the next occurrence can be found.
        RunnerError::Refused(message)
            if message.contains("to confirm whether the prompt ever reached its own turn") =>
        {
            "blank-after-prompt"
        }
        _ => "start-error",
    }
}

/// Save what Herdr can still say about a pane whose dispatch failed to
/// start — whatever the reason (card `20261122-b-3acaeb`: a field
/// `reason=start-error` left nothing behind) — so the next occurrence is
/// diagnosable without having caught it live: the last `agent list` entry
/// naming this agent/pane, and a visible plus a recent-scrollback pane
/// read. Best effort, like the
/// other cleanup in [`finalize_dispatch_attempt`] — a failed capture must
/// not replace the dispatch error that triggered it, so failures only ever
/// reach `store.warn`. Named for every failed-to-start reason, not only a
/// not-ready timeout (Scout finding 8 on card `20261122-b-a8b112`). Written
/// to `.multiverse/evidence/<task>-<name>.txt`: `name` is `failed-to-start`
/// for the final failure, and something else for a pane captured before a
/// retry replaces it. Returns the file written, or `None` when it was not
/// written or neither pane read succeeded, so it holds no screen.
pub(super) fn capture_failed_to_start_evidence(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane: &str,
    reason: &str,
    name: &str,
) -> Option<PathBuf> {
    let mut report = format!("reason: {reason}\n");
    match checked(herdr, argv::agent_list(), COMMAND_TIMEOUT) {
        Ok(result) => {
            let entry = result
                .payload
                .as_ref()
                .and_then(|p| p["result"]["agents"].as_array())
                .and_then(|agents| {
                    agents.iter().find(|a| {
                        a["name"].as_str() == Some(&launch.agent_name)
                            && a["pane_id"].as_str() == Some(pane)
                    })
                });
            report.push_str("agent list entry:\n");
            report.push_str(&match entry {
                Some(value) => {
                    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
                }
                None => "<no matching agent list entry>".to_string(),
            });
            report.push('\n');
        }
        Err(error) => {
            report.push_str(&format!("agent list entry: <unavailable: {error}>\n"));
        }
    }
    let mut has_screen = false;
    for source in ["visible", "recent"] {
        report.push_str(&format!("\npane read ({source}):\n"));
        match checked(
            herdr,
            argv::pane_read(pane, Some(source), None),
            COMMAND_TIMEOUT,
        ) {
            Ok(result) => {
                has_screen = true;
                report.push_str(&result.stdout);
            }
            Err(error) => report.push_str(&format!("<unavailable: {error}>")),
        }
        report.push('\n');
    }
    let state = launch.project_root.join(".multiverse");
    let directory = state.join("evidence");
    for path in [&state, &directory] {
        match mv_core::private::create_dir(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.is_dir() => {}
                    Ok(_) => {
                        store.warn(&format!("{} is not a real directory", path.display()));
                        return None;
                    }
                    Err(error) => {
                        store.warn(&format!("could not stat {}: {error}", path.display()));
                        return None;
                    }
                }
            }
            Err(error) => {
                store.warn(&format!("could not create {}: {error}", path.display()));
                return None;
            }
        }
    }
    let path = directory.join(format!("{}-{name}.txt", launch.task_id));
    let report = mv_core::redact::redact_text(&report);
    if let Err(error) = mv_core::atomic::write_atomic(&path, report.as_bytes()) {
        store.warn(&format!(
            "could not write failed-to-start evidence: {error}"
        ));
        return None;
    }
    has_screen.then_some(path)
}

pub(super) const FAILED_START_PANE_FILE: &str = "failed-start-pane.txt";

/// Save the pane's visible text into `<task_dir>/failed-start-pane.txt`
/// before failure teardown can close the pane (card `20261204-b-693616`).
/// Best effort like [`capture_failed_to_start_evidence`]: failures warn via
/// `store.warn` and never replace the dispatch error. Checks each directory
/// component with `symlink_metadata`, writes atomically (`0600`), and scrubs
/// secrets via [`mv_core::redact::redact_text`]. Returns the file written.
fn write_failed_start_pane(
    store: &mut impl DispatchStore,
    launch: &PreparedLaunch,
    visible_text: &str,
) -> Option<PathBuf> {
    let state = launch.cwd.join(".multiverse");
    let tasks = state.join("tasks");
    let directory = task_dir(launch);
    for path in [&state, &tasks, &directory] {
        match mv_core::private::create_dir(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.is_dir() => {}
                    Ok(_) => {
                        store.warn(&format!("{} is not a real directory", path.display()));
                        return None;
                    }
                    Err(error) => {
                        store.warn(&format!("could not stat {}: {error}", path.display()));
                        return None;
                    }
                }
            }
            Err(error) => {
                store.warn(&format!("could not create {}: {error}", path.display()));
                return None;
            }
        }
    }
    let path = directory.join(FAILED_START_PANE_FILE);
    let redacted = mv_core::redact::redact_text(visible_text);
    if let Err(error) = mv_core::atomic::write_atomic(&path, redacted.as_bytes()) {
        store.warn(&format!(
            "could not write failed-start pane capture: {error}"
        ));
        return None;
    }
    Some(path)
}

/// How a delivery error ends. It stops being true when
/// [`finalize_dispatch_attempt`] closes the pane, which then rewrites it.
const PANE_STILL_OPEN: &str = "The pane is still open; read it to see what the agent is showing.";

/// Whether a pane has to stay open because a person's unsent text is in
/// its input line
/// ([`input_line::failed_start_pane_is_free`]). One Herdr call, to be made
/// right before the close it decides on.
fn holds_typed_text(
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane: &str,
    timeout: Duration,
) -> bool {
    let styled = checked(herdr, argv::pane_read_styled(pane), timeout)
        .ok()
        .map(|read| read.stdout);
    let brief = dispatch_brief_prompt(&task_dir(launch).join("brief.md"));
    !input_line::failed_start_pane_is_free(styled.as_deref(), &launch.kind, &[brief])
}

/// How the error of a dispatch whose brief was held back for text in the
/// pane's input line ends.
const HELD_PANE_NEXT_STEP: &str =
    "The pane was left open: submit or clear the text there, then dispatch again.";

/// What [`finalize_dispatch_attempt`] needs to know about the run to decide
/// whether a failed start's pane can be closed.
pub(super) struct StartProgress {
    /// Whether it ended in the configured lane setup, whose failure is
    /// recorded `lane-setup-failed`, never `failed-to-start`.
    pub(super) in_lane_setup: bool,
    /// The launch id in the run's task directory before its agent was
    /// prompted, so a status file found later is known to be this run's.
    pub(super) launch_id: Option<String>,
    /// The reason to record when the brief was held back because of the
    /// pane's input line ([`input_line::held_start_reason`]). A person's text
    /// may be in that pane, so nothing here closes it.
    pub(super) held: Option<&'static str>,
}

/// Herdr's own listing of every open pane. `Err` when it could not be read
/// or has a record with no pane id: neither proves a pane is gone.
fn listed_panes(herdr: &mut impl Herdr) -> Result<Vec<Value>, RunnerError> {
    let result = checked(herdr, argv::pane_list(None), COMMAND_TIMEOUT)?;
    result
        .payload
        .as_ref()
        .and_then(|payload| payload["result"]["panes"].as_array())
        .filter(|panes| panes.iter().all(|pane| pane["pane_id"].is_string()))
        .cloned()
        .ok_or_else(|| RunnerError::Refused("herdr pane list was malformed".into()))
}

/// Herdr's live agents, as the adoption match in `mv_state::tasks` reads
/// them. `Err` when the listing could not be read.
fn listed_agents(
    herdr: &mut impl Herdr,
) -> Result<Vec<mv_state::tasks::LiveAgentStatus>, RunnerError> {
    let result = checked(herdr, argv::agent_list(), COMMAND_TIMEOUT)?;
    result
        .payload
        .as_ref()
        .and_then(|payload| payload["result"]["agents"].as_array())
        .and_then(|agents| {
            agents
                .iter()
                .map(|agent| {
                    Some(mv_state::tasks::LiveAgentStatus {
                        pane_id: agent["pane_id"].as_str()?.to_owned(),
                        name: agent["name"].as_str().map(str::to_owned),
                        status: agent["agent_status"]
                            .as_str()
                            .and_then(|status| status.parse().ok()),
                    })
                })
                .collect()
        })
        .ok_or_else(|| RunnerError::Refused("herdr agent list was malformed".into()))
}

/// Close the pane of a dispatch just recorded `failed-to-start`, once its
/// screen is saved in `capture`, confirm it is gone, and say so. The human
/// approved this on 2026-12-25: such panes were piling up.
///
/// The pane is left open, with a warning saying why, unless Herdr shows
/// that it is still this task's (its label names the task) and that nothing
/// in it is alive on the brief. That second check is the one that adopts a
/// failed start as running (`mv_state::tasks::failed_start_pane_in_use`), so
/// a lane another pass may adopt is never closed.
///
/// Only a dead pane is closed: a cut launch line, a bare shell, an empty
/// screen, or an agent that never came up. One read just before the close
/// that still shows a dialog waiting for a human ([`human_dialog`]), or whose
/// agent is blocked, stays open and the warning names the dialog. So does one
/// with a person's text in its input line ([`holds_typed_text`]).
///
/// `workspace` is the workspace this dispatch opened for the pane, if any.
/// It closes with the pane unless another pane has been opened in it since,
/// as a drained queue ticket's can be. An interrupted start check keeps its
/// original pane, just as it does in `restart_never_started`. Returns whether
/// the pane is gone.
fn close_failed_start_pane(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane: &str,
    workspace: Option<&str>,
    progress: &StartProgress,
    capture: &Path,
) -> bool {
    let task = &launch.task_id;
    if herdr.interrupted() {
        store.warn(&format!(
            "task {task:?}: left its failed-to-start pane {pane} open: dispatch was interrupted"
        ));
        return false;
    }
    let panes = match listed_panes(herdr) {
        Ok(panes) => panes,
        Err(error) => {
            store.warn(&format!(
                "task {task:?}: left its failed-to-start pane {pane} open: {error}"
            ));
            return false;
        }
    };
    let Some(own) = panes
        .iter()
        .find(|record| record["pane_id"].as_str() == Some(pane))
    else {
        store.note(&format!(
            "task {task:?}: its failed-to-start pane {pane} is already gone; its last screen is in {}",
            capture.display()
        ));
        return true;
    };
    let keep = if !mv_state::tasks::label_names_task(own["label"].as_str(), task) {
        Some("its label does not name this task".to_owned())
    } else {
        let screen = checked(
            herdr,
            argv::pane_read(pane, Some("visible"), None),
            COMMAND_TIMEOUT,
        );
        match (screen, listed_agents(herdr)) {
            (Err(error), _) | (_, Err(error)) => Some(error.to_string()),
            (Ok(screen), Ok(live)) => {
                let directory = task_dir(launch);
                let same_run = progress.launch_id.is_some()
                    && mv_state::tasks::read_launch_id(&directory) == progress.launch_id;
                let own_status = same_run.then(|| directory.join("status"));
                human_dialog(&screen.stdout, &launch.kind)
                    .map(|dialog| format!("needs a human: {dialog}"))
                    .or_else(|| {
                        mv_state::tasks::failed_start_pane_in_use(
                            &live,
                            pane,
                            &launch.agent_name,
                            own_status.as_deref(),
                        )
                        .map(str::to_owned)
                    })
            }
        }
    };
    if let Some(why) = keep {
        store.warn(&format!(
            "task {task:?}: left its failed-to-start pane {pane} open: {why}"
        ));
        return false;
    }
    let workspace = workspace.filter(|workspace| {
        own["workspace_id"].as_str() == Some(*workspace)
            && panes.iter().all(|record| {
                record["pane_id"].as_str() == Some(pane)
                    || record["workspace_id"]
                        .as_str()
                        .is_some_and(|other| other != *workspace)
            })
    });
    let (command, closed) = match workspace {
        Some(workspace) => (
            argv::workspace_close(workspace),
            format!("pane {pane} and its workspace {workspace}"),
        ),
        None => (argv::pane_close(pane), format!("pane {pane}")),
    };
    if holds_typed_text(herdr, launch, pane, COMMAND_TIMEOUT) {
        store.warn(&held_pane_warning(task, pane, input_line::LEFT_FOR_TYPING));
        return false;
    }
    // The safety reads above may have been interrupted after the entry check.
    if herdr.interrupted() {
        store.warn(&format!(
            "task {task:?}: left its failed-to-start pane {pane} open: dispatch was interrupted"
        ));
        return false;
    }
    if let Err(error) = checked(herdr, command, COMMAND_TIMEOUT) {
        store.warn(&format!(
            "task {task:?}: could not close failed-to-start {closed}: {error}"
        ));
        return false;
    }
    confirm_failed_start_pane_gone(store, herdr, launch, pane, &closed, Some(capture))
}

/// Ask Herdr whether the failed-to-start `pane` just closed is gone, and
/// tell the operator either way. `closed` names what was closed. Returns
/// whether it is gone.
fn confirm_failed_start_pane_gone(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane: &str,
    closed: &str,
    capture: Option<&Path>,
) -> bool {
    let task = &launch.task_id;
    match listed_panes(herdr) {
        Ok(panes)
            if panes
                .iter()
                .all(|record| record["pane_id"].as_str() != Some(pane)) =>
        {
            let screen = capture.map_or_else(String::new, |path| {
                format!("; its last screen is in {}", path.display())
            });
            store.note(&format!(
                "task {task:?}: closed failed-to-start {closed}, confirmed gone{screen}"
            ));
            return true;
        }
        Ok(_) => store.warn(&format!(
            "task {task:?}: closed failed-to-start {closed}, but Herdr still lists the pane"
        )),
        Err(error) => store.warn(&format!(
            "task {task:?}: closed failed-to-start {closed}, but could not confirm it is gone: \
             {error}"
        )),
    }
    false
}

/// How long an interrupted dispatch waits to hear what is in the input line
/// of the pane it is about to close.
const INTERRUPTED_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// The routing log's `reason=` for an interrupted dispatch.
const INTERRUPTED_REASON: &str = "dispatch interrupted";

/// `attempt`, with any failure after an interrupt read as that interrupt:
/// the calls and waits it cut short fail in ways that say nothing about the
/// agent.
pub(super) fn or_interrupted<T>(
    attempt: Result<T, RunnerError>,
    interrupt: &Interrupt,
) -> Result<T, RunnerError> {
    match attempt {
        Err(_) if interrupt.is_set() => Err(RunnerError::Interrupted),
        other => other,
    }
}

/// What the operator is told about a pane left open for text in its input
/// line: `held` is [`StartProgress::held`] or [`input_line::LEFT_FOR_TYPING`].
fn held_pane_warning(task: &str, pane: &str, held: &str) -> String {
    format!("task {task:?}: left its failed-to-start pane {pane} open: {held}")
}

/// Undo a dispatch interrupted before it was recorded as started: close its
/// pane, or the workspace it opened, whatever `keep_pane_on_failure` says,
/// then record it `failed-to-start`, which releases its reservation.
///
/// Whoever sent the signal may follow it with a KILL, so this makes two
/// Herdr calls, the first one short, and no evidence reads. The pane goes
/// first: a later sweep can settle an unrecorded dispatch whose pane is gone,
/// but nothing closes an idle pane whose dispatch is already recorded failed.
///
/// `held` is [`StartProgress::held`]: with it the pane is left open and the
/// outcome says so. Without it, the first call asks whether a person is
/// typing in the pane ([`holds_typed_text`]), which leaves it open too.
fn clean_up_interrupted(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    owned_pane: Option<&str>,
    owned_workspace: Option<&str>,
    dispatched: Option<&PreparedLaunch>,
    held: Option<&'static str>,
) {
    let keep = held.or_else(|| match (dispatched, owned_pane) {
        (Some(launch), Some(pane)) => {
            holds_typed_text(herdr, launch, pane, INTERRUPTED_READ_TIMEOUT)
                .then_some(input_line::LEFT_FOR_TYPING)
        }
        _ => None,
    });
    let close = match (owned_workspace, owned_pane) {
        _ if keep.is_some() => None,
        (Some(workspace), _) => Some((
            format!("workspace {workspace}"),
            argv::workspace_close(workspace),
        )),
        (None, Some(pane)) => Some((format!("pane {pane}"), argv::pane_close(pane))),
        (None, None) => None,
    };
    let closed = close.map(|(what, command)| {
        let result = checked(herdr, command, COMMAND_TIMEOUT);
        (what, result)
    });
    let recorded = dispatched.map(|launch| {
        let reason = held.unwrap_or(INTERRUPTED_REASON);
        store.record_failed_to_start_reason(launch, owned_pane.unwrap_or(""), reason)
    });
    if let Err(cleanup) = store.release_trial() {
        store.warn(&format!("could not release trial: {cleanup}"));
    }
    let task = dispatched.map_or("", |launch| launch.task_id.as_str());
    match closed {
        Some((what, Ok(_))) => store.warn(&format!(
            "task {task:?}: dispatch interrupted before it started; closed {what}"
        )),
        Some((what, Err(cleanup))) => store.warn(&format!(
            "task {task:?}: dispatch interrupted before it started; could not close {what}: \
             {cleanup}"
        )),
        None => {}
    }
    if let (Some(keep), Some(pane)) = (keep, owned_pane) {
        store.warn(&held_pane_warning(task, pane, keep));
    }
    if let Some(Err(cleanup)) = recorded {
        store.warn(&format!(
            "could not record failed-to-start for task {task:?}: {cleanup}"
        ));
    }
}

/// Clean up after a failed `attempt` and record its outcome; a successful
/// one passes through. Every failure ends with
/// [`DispatchStore::release_interrupts`], which does not return if a held
/// signal arrived.
#[allow(clippy::too_many_arguments)]
pub(super) fn finalize_dispatch_attempt<T>(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    owned_pane: Option<String>,
    owned_agent: Option<String>,
    owned_workspace: Option<String>,
    dispatched: Option<PreparedLaunch>,
    progress: StartProgress,
    attempt: Result<T, RunnerError>,
) -> Result<T, RunnerError> {
    if matches!(attempt, Err(RunnerError::Interrupted)) {
        clean_up_interrupted(
            store,
            herdr,
            owned_pane.as_deref(),
            owned_workspace.as_deref(),
            dispatched.as_ref(),
            progress.held,
        );
        store.release_interrupts();
        return attempt;
    }
    let attempt = match attempt {
        Err(error) if !matches!(error, RunnerError::NeedsAttention { .. }) => {
            if let (Some(agent), Some(pane)) = (&owned_agent, &owned_pane) {
                let kind = dispatched.as_ref().map_or("", |l| l.kind.as_str());
                if let Err(dialog @ RunnerError::NeedsAttention { .. }) =
                    visible(herdr, agent, pane, kind)
                {
                    Err(dialog)
                } else {
                    Err(error)
                }
            } else {
                Err(error)
            }
        }
        other => other,
    };
    let mut pane_gone = false;
    if let Err(error) = &attempt {
        let reason = progress
            .held
            .unwrap_or_else(|| failed_to_start_reason(error));
        // Classify the newly-created pane for vendor exhaustion on every
        // failure shape — Python's `_maybe_trip_breaker` runs from the same
        // `except Exception` branch regardless of which check inside the
        // `try` raised (`runner.py:2908-2920`), and `limits::classify`
        // recognises only vendor-exhaustion wording, so running it
        // unconditionally here is harmless for every other failure (a trust
        // dialog, a halt, a lock timeout): no verdict, no trip.
        let mut pane_closed_by_trip = false;
        // Whether a person's text in the pane's input line stopped one of the
        // closes below ([`holds_typed_text`]). Each asks right before it.
        let mut left_for_typing = false;
        let mut breaker_tripped = false;
        // Card `20261122-b-1961a6`: a pane a fresh read still shows parked
        // on a trust dialog is alive and one keypress from usable, not
        // failed — see the `record_failed_to_start_reason` call below.
        let mut parked_on_trust_dialog = false;
        // Where the pane's screen was saved, and whether the task was
        // recorded `failed-to-start`: closing the pane needs both.
        let mut capture = None;
        let mut recorded = false;
        if let (Some(launch), Some(pane)) = (&dispatched, &owned_pane) {
            let visible_read = checked(
                herdr,
                argv::pane_read(pane, Some("visible"), None),
                COMMAND_TIMEOUT,
            );
            let visible_text = match &visible_read {
                Ok(result) if !result.stdout.trim().is_empty() => Some(result.stdout.as_str()),
                _ => None,
            };
            if let Some(text) = visible_text {
                parked_on_trust_dialog = is_trust_dialog(error)
                    && attention_reason_for(text, &launch.kind) == Some(TRUST_DIALOG);
            }
            // Card `20261204-b-693616`: save the pane's visible text into the
            // task directory before any failure teardown (including a breaker
            // trip or `keep_pane_on_failure == false`) can close the pane.
            if !parked_on_trust_dialog {
                match &visible_read {
                    Ok(result) => {
                        capture = write_failed_start_pane(store, launch, &result.stdout);
                    }
                    Err(read_error) => store.warn(&format!(
                        "could not read pane {pane} before close for task {:?}: {read_error}",
                        launch.task_id
                    )),
                }
            }
            if let Some(text) = visible_text {
                let now = OffsetDateTime::now_utc();
                if let Some(verdict) = limits::classify(text, &launch.kind, Some(now)) {
                    match store.trip_breaker(launch, &verdict, text, now) {
                        Ok(tripped) => breaker_tripped = tripped,
                        Err(cleanup) => store.warn(&format!(
                            "could not trip breaker for task {:?}: {cleanup}",
                            launch.task_id
                        )),
                    }
                    // Card `20260911-fixer-d23119`'s dead-seat half
                    // (`runner.py:3166-3175`): a plain exhaustion banner
                    // leaves nothing more to happen in this pane, so it is
                    // torn down the same way a `done` dispatch's pane
                    // already is — unconditionally, not gated by
                    // `keep_pane_on_failure` (Python's own call there is a
                    // second, separate teardown). An *interactive* verdict
                    // (an unanswered Yes/No) is left exactly as the vendor
                    // left it instead, the same as a trust/approval dialog
                    // already is. So is a pane with a person's text in it.
                    if !verdict.interactive && progress.held.is_none() {
                        if holds_typed_text(herdr, launch, pane, COMMAND_TIMEOUT) {
                            left_for_typing = true;
                        } else if let Err(cleanup) =
                            checked(herdr, argv::pane_close(pane), COMMAND_TIMEOUT)
                        {
                            store.warn(&format!("could not close pane {pane}: {cleanup}"));
                        } else {
                            pane_closed_by_trip = true;
                        }
                    }
                }
            }
        }
        // No failed-to-start leaves anything else behind to diagnose it:
        // the pane is about to be torn down (or kept, but the CLI
        // invocation that will next read it may be long gone), and the
        // diagnostic text is only ever printed to that CLI's stdout, never
        // logged. Capture what Herdr can still say about it now, before
        // that's lost too — for every reason, not only a not-ready timeout
        // (card `20261122-b-3acaeb`: field `reason=start-error` bc945d left
        // no evidence file). A tripped breaker has already written its own
        // redacted pane evidence under the same directory, so it is not
        // captured twice.
        if !breaker_tripped {
            if let (Some(launch), Some(pane)) = (&dispatched, &owned_pane) {
                let evidence = capture_failed_to_start_evidence(
                    store,
                    herdr,
                    launch,
                    pane,
                    reason,
                    "failed-to-start",
                );
                capture = capture.or(evidence);
            }
        }
        // A start or prompt that never lands must not leave the task
        // AWAITING forever against `tasks.resolve`, nor hold its fleet-cap
        // slot open — recorded even for a needs-attention pane, since
        // Python records `failed-to-start` the same way for one (finding 4).
        // The one exception is a pane still parked on a trust dialog (card
        // `20261122-b-1961a6`): the agent is alive behind it and nothing has
        // failed, so the task stays AWAITING on that live pane — recording
        // it failed is what let a human clear the dialog onto a lane the
        // fleet had already written off. The evidence file above still
        // carries `reason: needs-attention:trust-dialog`.
        if parked_on_trust_dialog {
            if let Some(launch) = &dispatched {
                let pane = owned_pane.as_deref().unwrap_or("");
                store.warn(&format!(
                    "task {:?}: pane {pane} worktree {} is waiting on a trust dialog \
                     (reason={reason}); not recorded failed-to-start and the brief \
                     was not delivered — answer the dialog in that pane, then \
                     re-deliver the brief",
                    launch.task_id,
                    launch.cwd.display()
                ));
            }
        } else if let Some(launch) = &dispatched {
            let pane = owned_pane.as_deref().unwrap_or("");
            if is_brief_not_delivered(error) {
                store.warn(&format!(
                    "task {:?}: pane {pane} worktree {} never accepted the brief \
                     (reason={reason})",
                    launch.task_id,
                    launch.cwd.display()
                ));
            }
            match store.record_failed_to_start_reason(launch, pane, reason) {
                Ok(()) => recorded = !progress.in_lane_setup,
                Err(cleanup) => store.warn(&format!(
                    "could not record failed-to-start for task {:?}: {cleanup}",
                    launch.task_id
                )),
            }
        }
        let mut close_pane = !pane_closed_by_trip
            && !left_for_typing
            && !matches!(error, RunnerError::NeedsAttention { .. })
            && !store.keep_pane_on_failure();
        if let (true, Some(launch), Some(pane)) = (close_pane, &dispatched, &owned_pane) {
            left_for_typing = holds_typed_text(herdr, launch, pane, COMMAND_TIMEOUT);
            close_pane = !left_for_typing;
        }
        // A workspace this attempt opened holds nothing but this dispatch's
        // pane. It closes with that pane, or on its own when no pane was
        // ever recorded in it (a reply with no root pane): nothing else
        // knows it exists (card `20261208-b-b9ced6`). A pane kept for a
        // human keeps its workspace.
        let pane_kept = owned_pane.is_some() && !pane_closed_by_trip && !close_pane;
        if let (true, Some(launch), Some(pane)) = (left_for_typing, &dispatched, &owned_pane) {
            let why = input_line::LEFT_FOR_TYPING;
            store.warn(&held_pane_warning(&launch.task_id, pane, why));
        } else if let (true, Some(launch), Some(pane)) = (recorded, &dispatched, &owned_pane) {
            if pane_closed_by_trip {
                let closed = format!("pane {pane}");
                pane_gone = confirm_failed_start_pane_gone(
                    store,
                    herdr,
                    launch,
                    pane,
                    &closed,
                    capture.as_deref(),
                );
            } else if let Some(held) = progress.held {
                store.warn(&held_pane_warning(&launch.task_id, pane, held));
            } else if let (true, Some(capture)) = (pane_kept, &capture) {
                let workspace = owned_workspace.as_deref();
                pane_gone = close_failed_start_pane(
                    store, herdr, launch, pane, workspace, &progress, capture,
                );
            } else if pane_kept {
                store.warn(&format!(
                    "task {:?}: left its failed-to-start pane {pane} open: its screen could not \
                     be saved",
                    launch.task_id
                ));
            }
        }
        match owned_workspace.filter(|_| !pane_kept) {
            Some(workspace) => {
                if let Err(cleanup) =
                    checked(herdr, argv::workspace_close(&workspace), COMMAND_TIMEOUT)
                {
                    store.warn(&format!("could not close workspace {workspace}: {cleanup}"));
                }
            }
            None if close_pane => {
                if let Some(pane) = owned_pane {
                    if let Err(cleanup) = checked(herdr, argv::pane_close(&pane), COMMAND_TIMEOUT) {
                        store.warn(&format!("could not close pane {pane}: {cleanup}"));
                    }
                }
            }
            None => {}
        }
        if let Err(cleanup) = store.release_trial() {
            store.warn(&format!("could not release trial: {cleanup}"));
        }
        store.release_interrupts();
    }
    match attempt {
        Err(RunnerError::Refused(message)) if pane_gone => Err(RunnerError::Refused(
            message.replace(PANE_STILL_OPEN, "The pane has since been closed."),
        )),
        Err(RunnerError::NeedsAttention {
            agent,
            pane,
            reason,
        }) if progress.held.is_some() => Err(RunnerError::NeedsAttention {
            agent,
            pane,
            reason: format!("{reason}. {HELD_PANE_NEXT_STEP}"),
        }),
        attempt => attempt,
    }
}

// Unix only: each test starts an agent, which Windows refuses.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::orchestration::{dispatch, start_dispatch_at, FleetLock, PanePlacement};
    use crate::runner::platform::pane_label;
    use crate::runner::test_support::{
        agy_fixture, assert_interrupted, closed_panes, evidence, fake_agent_index, fake_pane_index,
        fixture, grok_fixture, timing, Fake, InterruptAfter, Sandbox, Store, CODEX_EXHAUSTED,
        CODEX_MODEL_SWITCH, GROK_EXHAUSTED, GROK_TRUST, HALF_TYPED,
    };
    use crate::runner::waits::Timing;
    use mv_herdr::argv::HerdrCommand;
    use mv_herdr::envelope::CommandResult;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn startup_failure_closes_the_captured_pane_and_releases_trial_once() {
        // Task `20261225-builder-d41830`: the screen is saved first, so the
        // pane is no longer the only evidence and does not stay open.
        // Revert mutation: drop the `close_failed_start_pane` call in
        // `finalize_dispatch_attempt`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("start");
        store.release_failed = true;
        let capture = task_dir(&store.launch).join(FAILED_START_PANE_FILE);
        fake.observe_on_pane_close = Some(capture.clone());
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("injected failure"));
        assert!(!error.to_string().contains("trial storage"));
        assert_eq!(store.released, 1);
        assert_eq!(store.warnings.len(), 1);
        assert!(store.warnings[0].contains("trial storage unavailable"));
        let pane = store.panes[0].1.clone();
        assert_eq!(closed_panes(&fake), [pane.as_str()]);
        assert!(
            fake.seen_at_pane_close[0].is_some(),
            "the screen is saved before the pane closes"
        );
        assert_eq!(fake.panes(), mv_herdr::shapes::Shape::Pane.records().len());
        assert_eq!(store.notes.len(), 1, "{:?}", store.notes);
        assert!(
            store.notes[0].contains(&format!(
                "closed failed-to-start pane {pane}, confirmed gone"
            )) && store.notes[0].contains(&capture.display().to_string()),
            "{:?}",
            store.notes
        );
        // Finding 4: a start failure must leave a terminal outcome behind
        // rather than an AWAITING task holding its cap slot forever.
        assert_eq!(store.dispatched, ["example-builder"]);
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].0, "example-builder");
        assert_ne!(store.failed_to_start[0].1, "");
    }

    /// A dispatch whose agent stayed `working`, so its recorded failed start
    /// kept its pane: `(launch, pane)`, for the close to be asked again.
    fn kept_failed_start(store: &mut Store, fake: &mut Fake) -> (PreparedLaunch, String) {
        fake.never_ready = true;
        dispatch(store, fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(closed_panes(fake).is_empty());
        let mut launch = store.launch.clone();
        launch.agent_name = store.failed_to_start[0].0.clone();
        store.warnings.clear();
        (launch, store.panes[0].1.clone())
    }

    fn set_agent_status(fake: &Fake, pane: &str, status: &str) {
        fake.edit(|state| {
            for agent in state["agents"].as_array_mut().unwrap() {
                if agent["pane_id"] == pane {
                    agent["agent_status"] = json!(status);
                }
            }
        });
    }

    /// Task `20261225-builder-d41830`: a working agent is one reconcile may
    /// adopt (card `20261225-b-d9cf34`), so its pane is left open.
    #[test]
    fn a_failed_start_whose_agent_is_working_keeps_its_pane() {
        // Revert mutation: drop the `failed_start_pane_in_use` check in
        // `close_failed_start_pane`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(closed_panes(&fake).is_empty());
        assert!(store.notes.is_empty(), "{:?}", store.notes);
        assert!(
            store
                .warnings
                .iter()
                .any(|w| w.contains("open: its agent is alive and on this task's brief")),
            "{:?}",
            store.warnings
        );
    }

    /// Close `pane`'s failed start again, with no agent in it and `screen` on
    /// it, as a pane Herdr never detected an agent in.
    fn close_agentless_pane_showing(
        store: &mut Store,
        fake: &mut Fake,
        launch: &PreparedLaunch,
        pane: &str,
        screen: &str,
    ) {
        fake.edit(|state| {
            state["agents"]
                .as_array_mut()
                .unwrap()
                .retain(|agent| agent["pane_id"] != pane);
            state["text"][pane] = json!(screen);
        });
        let progress = StartProgress {
            in_lane_setup: false,
            launch_id: None,
            held: None,
        };
        let capture = Path::new("saved.txt");
        close_failed_start_pane(store, fake, launch, pane, None, &progress, capture);
    }

    /// Task `20261225-builder-f9a816`: nothing in these panes can go on.
    #[test]
    fn a_dead_launch_pane_is_closed() {
        for screen in [
            "host % codex --sandbox 'workspace-wri\nquote> ",
            "$ codex --sandbox 'workspace-wri\n> ",
            "host % ",
            "",
            // The agent that asked has exited, so nobody is waiting.
            "Request increase?\n  1. Yes (y)\n  2. No (n)\nuser@host:~$ ",
        ] {
            let (_sandbox, mut store, mut fake) = fixture();
            let (launch, pane) = kept_failed_start(&mut store, &mut fake);
            close_agentless_pane_showing(&mut store, &mut fake, &launch, &pane, screen);
            assert_eq!(closed_panes(&fake), [pane.as_str()], "{screen:?}");
            assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        }
    }

    /// Task `20261225-builder-f9a816`: a dialog waiting for a human is left
    /// for them, whether or not Herdr detected the agent behind it.
    #[test]
    fn a_failed_start_pane_on_a_vendor_dialog_is_kept_and_named() {
        // Revert mutation: drop the `human_dialog` call in
        // `close_failed_start_pane`.
        for (kind, screen, dialog) in [
            ("codex", CODEX_EXHAUSTED, "usage-limit prompt"),
            ("grok", GROK_EXHAUSTED, "usage-limit prompt"),
            (
                "claude",
                "What do you want to do?\n\n❯ 1. Stop and wait for limit to reset\n  \
                 2. Upgrade your plan\n",
                "usage-limit prompt",
            ),
            (
                "claude",
                "Select login method:\n\n❯ 1. Claude account with subscription\n  \
                 2. Anthropic Console account\n",
                "login prompt",
            ),
            (
                "codex",
                "Welcome to Codex\n\n> 1. Sign in with ChatGPT\n  \
                 2. Provide your own API key\n\n  Press enter to continue\n",
                "login prompt",
            ),
            (
                "codex",
                "Trust this folder?\n› 1. Trust and continue\n2. Cancel\n",
                "trust dialog",
            ),
            (
                "claude",
                "Permission required: allow this tool call?",
                "approval dialog or menu",
            ),
        ] {
            let (_sandbox, mut store, mut fake) = fixture();
            let (mut launch, pane) = kept_failed_start(&mut store, &mut fake);
            launch.kind = kind.into();
            close_agentless_pane_showing(&mut store, &mut fake, &launch, &pane, screen);
            assert!(closed_panes(&fake).is_empty(), "{kind}: {screen}");
            assert!(
                store
                    .warnings
                    .iter()
                    .any(|w| w.contains(&pane)
                        && w.contains(&format!("open: needs a human: {dialog}"))),
                "{kind} {dialog}: {:?}",
                store.warnings
            );
            assert_eq!(human_dialog(screen, "").as_deref(), Some(dialog));
        }
    }

    /// Task `20261225-builder-f9a816`: an agent Herdr calls blocked waits for
    /// someone, even on a screen that is no dialog known here, and whether or
    /// not the brief was sent.
    #[test]
    fn a_blocked_agent_keeps_its_pane() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.dialog_after_paste = Some("Permission required: allow this tool call?");
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(closed_panes(&fake).is_empty());
        assert!(
            store
                .warnings
                .iter()
                .any(|w| w.contains("open: needs a human: approval dialog or menu")),
            "{:?}",
            store.warnings
        );

        let (_sandbox, mut store, mut fake) = fixture();
        let (launch, pane) = kept_failed_start(&mut store, &mut fake);
        set_agent_status(&fake, &pane, "blocked");
        let progress = StartProgress {
            in_lane_setup: false,
            launch_id: None,
            held: None,
        };
        let capture = Path::new("saved.txt");
        close_failed_start_pane(
            &mut store, &mut fake, &launch, &pane, None, &progress, capture,
        );
        assert!(closed_panes(&fake).is_empty());
        assert!(
            store
                .warnings
                .iter()
                .any(|w| w.contains("open: needs a human: unrecognised dialog")),
            "{:?}",
            store.warnings
        );
    }

    /// Task `20261225-builder-d41830`: the pane must be labelled for this
    /// task, hold no other agent, and have no status file from this run.
    #[test]
    fn a_failed_start_pane_is_closed_only_when_it_is_this_run_s_and_unused() {
        let (_sandbox, mut store, mut fake) = fixture();
        let (launch, pane) = kept_failed_start(&mut store, &mut fake);
        set_agent_status(&fake, &pane, "idle");
        let run = |launch_id: Option<String>| StartProgress {
            in_lane_setup: false,
            launch_id,
            held: None,
        };
        let own = mv_state::tasks::read_launch_id(&task_dir(&launch));
        assert!(own.is_some());
        let capture = Path::new("saved.txt");
        let relabel = |fake: &Fake, label: &str| {
            fake.edit(|state| {
                let index = fake_pane_index(state, &pane).unwrap();
                state["panes"][index]["label"] = json!(label);
            });
        };
        let rename = |fake: &Fake, name: &str| {
            fake.edit(|state| {
                let index = fake_agent_index(state, &pane).unwrap();
                state["agents"][index]["name"] = json!(name);
            });
        };

        let kept = |store: &mut Store, fake: &mut Fake, launch_id, why: &str| {
            let progress = run(launch_id);
            close_failed_start_pane(store, fake, &launch, &pane, None, &progress, capture);
            assert!(closed_panes(fake).is_empty(), "{why}");
            assert!(
                store.warnings.last().is_some_and(|w| w.contains(why)),
                "{why}: {:?}",
                store.warnings
            );
        };

        relabel(&fake, "builder 20261102-builder-ffffff");
        kept(&mut store, &mut fake, own.clone(), "label does not name");
        relabel(&fake, &pane_label(&launch));

        rename(&fake, "someone-else");
        kept(&mut store, &mut fake, own.clone(), "another agent is in it");
        rename(&fake, &launch.agent_name);

        fs::write(task_dir(&launch).join("status"), "done\n").unwrap();
        kept(&mut store, &mut fake, own, "on this task's brief");

        fake.fail = Some("list");
        kept(&mut store, &mut fake, None, "injected failure");
        fake.fail = None;

        // The same status file under another run's launch id is not this
        // run's, so it keeps nothing open.
        let progress = run(Some("0123456789abcdef0123456789abcdef".into()));
        close_failed_start_pane(
            &mut store, &mut fake, &launch, &pane, None, &progress, capture,
        );
        assert_eq!(closed_panes(&fake), [pane.as_str()]);
        assert_eq!(store.notes.len(), 1, "{:?}", store.notes);

        // Asked again, there is nothing left to close.
        close_failed_start_pane(
            &mut store, &mut fake, &launch, &pane, None, &progress, capture,
        );
        assert_eq!(closed_panes(&fake).len(), 1);
        assert!(store.notes[1].contains("already gone"), "{:?}", store.notes);
    }

    /// Task `20261225-builder-d41830`: a workspace the dispatch opened
    /// closes with its pane, but not while it holds anyone else's.
    #[test]
    fn a_failed_start_closes_the_workspace_it_opened_unless_another_pane_is_in_it() {
        // On the real `fake-herdr`: the in-process one has no workspaces.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.subprocess = true;
        fake.fail = Some("start");
        let placement = PanePlacement::NewWorkspace {
            label: "local".into(),
        };
        let started = start_dispatch_at(
            &mut store,
            &mut fake,
            &placement,
            &timing(),
            FleetLock::Acquire,
        );
        assert!(started.is_err());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(fake.called("workspace", "close").len(), 1);
        assert!(closed_panes(&fake).is_empty());
        let pane = &store.panes[0].1;
        assert!(
            store
                .notes
                .iter()
                .any(|n| n.contains(&format!("pane {pane} and its workspace "))
                    && n.contains("confirmed gone")),
            "{:?}",
            store.notes
        );

        // `w52` also holds the caller's own pane.
        let (_sandbox, mut store, mut fake) = fixture();
        let (launch, pane) = kept_failed_start(&mut store, &mut fake);
        set_agent_status(&fake, &pane, "idle");
        let progress = StartProgress {
            in_lane_setup: false,
            launch_id: None,
            held: None,
        };
        let capture = Path::new("saved.txt");
        let workspace = Some("w52");
        close_failed_start_pane(
            &mut store, &mut fake, &launch, &pane, workspace, &progress, capture,
        );
        assert!(fake.called("workspace", "close").is_empty());
        assert_eq!(closed_panes(&fake), [pane.as_str()]);
    }

    #[test]
    fn keep_pane_on_failure_false_still_closes_the_returned_pane() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("start");
        store.keep_on_failure = false;
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        let closed = &fake.called("pane", "close")[0].argv[3];
        assert_ne!(closed, "w52:p1");
        assert_eq!(fake.called("pane", "close").len(), 1);
        assert_eq!(fake.panes(), mv_herdr::shapes::Shape::Pane.records().len());
    }

    #[test]
    fn split_failure_has_no_pane_to_clean_up() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("split");
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        assert_eq!(store.released, 1);
        assert!(fake.called("pane", "close").is_empty());
        assert!(fake.called("agent", "start").is_empty());
    }

    #[test]
    fn trust_dialog_retains_the_named_pane_and_never_prompts() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.trust = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        match error {
            RunnerError::NeedsAttention {
                agent,
                pane,
                reason,
            } => {
                assert_eq!(agent, "example-builder");
                assert_ne!(pane, "w52:p1");
                assert_eq!(reason, "trust dialog");
            }
            other => panic!("{other}"),
        }
        assert_eq!(store.released, 1);
        assert!(fake.called("pane", "close").is_empty());
        assert!(fake.called("agent", "prompt").is_empty());
        assert_eq!(fake.called("pane", "rename").len(), 1);
    }

    /// Every phase that has a pane but no started record. The Herdr calls
    /// after the interrupt look at that pane's input line and close it,
    /// although the store keeps failed panes. Revert the interrupted branch of
    /// `finalize_dispatch_attempt` and the pane stays open.
    #[test]
    fn an_interrupt_in_any_phase_before_started_closes_the_pane_and_records_it() {
        for at in [
            ("pane", "split"),
            ("pane", "rename"),
            ("pane", "run"),
            ("agent", "start"),
            ("pane", "read"),
            ("agent", "prompt"),
        ] {
            let (_sandbox, mut store, fake) = fixture();
            assert!(store.keep_on_failure);
            let mut herdr = InterruptAfter::new(&store, fake, at);
            let error = dispatch(&mut store, &mut herdr, "w52:p1", &timing()).unwrap_err();
            let pane = store.panes[0].1.clone();
            assert_interrupted(&store, &error, &pane);
            assert_eq!(
                herdr.calls_after(),
                [
                    format!("pane read {pane} --source visible --ansi"),
                    format!("pane close {pane}")
                ],
                "{at:?}"
            );
            assert_eq!(store.lane_env_released, 1, "{at:?}");
            assert!(evidence(&store, "failed-to-start").is_none(), "{at:?}");
        }
    }

    #[test]
    fn an_interrupt_during_lane_setup_closes_the_pane_before_any_prompt() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.interrupt_setup = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        let pane = store.panes[0].1.clone();
        assert_interrupted(&store, &error, &pane);
        assert_eq!(fake.called("pane", "close")[0].argv[3], pane);
        assert!(fake.called("agent", "prompt").is_empty());
    }

    /// The listing before the reservation: nothing exists yet, so nothing is
    /// opened, closed, or recorded.
    #[test]
    fn an_interrupt_before_the_reservation_opens_and_records_nothing() {
        let (_sandbox, mut store, fake) = fixture();
        let mut herdr = InterruptAfter::new(&store, fake, ("agent", "list"));
        let error = dispatch(&mut store, &mut herdr, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Interrupted), "{error:?}");
        assert!(herdr.calls_after().is_empty());
        assert!(store.dispatched.is_empty());
        assert!(store.failed_to_start.is_empty());
        assert_eq!(store.holds_released, 1);
    }

    /// Revert the last `interrupt.check` to after `record_started`, or map a
    /// success to an interrupt, and a started lane loses its pane.
    #[test]
    fn an_interrupt_once_the_lane_is_recorded_started_leaves_it_alone() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.interrupt_started = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.started, ["example-builder"]);
        assert_eq!(fake.agent_pane("example-builder"), task.pane);
        assert!(fake.called("pane", "close").is_empty());
        assert!(store.failed_to_start.is_empty());
        assert_eq!(store.released, 0);
        assert_eq!(store.holds_released, 1);
    }

    /// The first pane is already closed for the never-started retry. The
    /// retry opens no second pane, and there is none left to close.
    #[test]
    fn an_interrupt_between_the_two_panes_of_a_retry_opens_no_second_pane() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.blank_starts = 1;
        let mut herdr = InterruptAfter::new(&store, fake, ("pane", "close"));
        let error = dispatch(&mut store, &mut herdr, "w52:p1", &timing()).unwrap_err();
        assert_interrupted(&store, &error, "");
        assert!(herdr.calls_after().is_empty());
        assert_eq!(store.panes.len(), 1);
    }

    /// The signal arrives while the read that finds a half-typed line is
    /// answered, so the brief was already held back. Pass `None` as `held` to
    /// `clean_up_interrupted` and the pane closes with the text in it.
    #[test]
    fn an_interrupt_leaves_a_pane_with_a_half_typed_line_open() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(HALF_TYPED);
        let mut herdr = InterruptAfter::new(&store, fake, ("pane", "--ansi"));
        let error = dispatch(&mut store, &mut herdr, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Interrupted), "{error:?}");
        assert!(herdr.calls_after().is_empty(), "{:?}", herdr.calls_after());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_held(&store, &store.failed_to_start[0].1);
    }

    /// Both for a workspace whose pane is not recorded yet and for one whose
    /// pane already runs the launch line.
    #[test]
    fn an_interrupt_closes_the_workspace_the_dispatch_opened() {
        for at in [("workspace", "create"), ("pane", "run")] {
            let (_sandbox, mut store, mut fake) = fixture();
            fake.subprocess = true;
            let mut herdr = InterruptAfter::new(&store, fake, at);
            let placement = PanePlacement::NewWorkspace {
                label: "example".into(),
            };
            let error = start_dispatch_at(
                &mut store,
                &mut herdr,
                &placement,
                &timing(),
                FleetLock::Acquire,
            )
            .err()
            .expect("an interrupted start must fail");
            let pane = store.panes[0].1.clone();
            assert_interrupted(&store, &error, &pane);
            let workspace = pane.split(':').next().unwrap();
            assert_eq!(
                herdr.calls_after(),
                [
                    format!("pane read {pane} --source visible --ansi"),
                    format!("workspace close {workspace}")
                ],
                "{at:?}"
            );
        }
    }

    #[test]
    fn an_interrupted_dispatch_whose_pane_will_not_close_is_still_recorded() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("close");
        let mut herdr = InterruptAfter::new(&store, fake, ("agent", "start"));
        let error = dispatch(&mut store, &mut herdr, "w52:p1", &timing()).unwrap_err();
        let pane = store.panes[0].1.clone();
        assert_interrupted(&store, &error, &pane);
        assert!(
            store
                .warnings
                .iter()
                .any(|warning| warning.contains(&format!("could not close pane {pane}"))),
            "{:?}",
            store.warnings
        );
    }

    #[test]
    fn an_interrupted_undetected_dispatch_keeps_its_original_pane() {
        struct InterruptAfterStartProbe {
            inner: Fake,
            interrupted_after: Option<usize>,
        }
        impl Herdr for InterruptAfterStartProbe {
            fn call(
                &mut self,
                command: &HerdrCommand,
                timeout: Duration,
            ) -> Result<CommandResult, RunnerError> {
                let result = self.inner.call(command, timeout);
                // Skip reservation's name lookup. Interrupt only once the
                // new pane's first start probe has missed.
                if self.interrupted_after.is_none()
                    && self.inner.split_done
                    && command.argv[1] == "agent"
                    && command.argv[2] == "list"
                {
                    self.interrupted_after = Some(self.inner.calls.len());
                }
                result
            }

            fn interrupted(&self) -> bool {
                self.interrupted_after.is_some()
            }
        }

        // Zero budget exercises the re-probe; a long one exercises the
        // start wait itself. Both callers must decline their fresh-pane retry.
        for readiness in [Duration::ZERO, Duration::from_secs(600)] {
            for command_route in [false, true] {
                let (_sandbox, mut store, mut inner) = fixture();
                if command_route {
                    store.launch.kind = "claude".into();
                    store.launch.command = Some("wrapper".into());
                    inner.command_route = true;
                    inner.claude_detect_delay = usize::MAX;
                } else {
                    inner.entryless_starts = usize::MAX;
                }
                let mut fake = InterruptAfterStartProbe {
                    inner,
                    interrupted_after: None,
                };
                let slow = Timing {
                    readiness,
                    prompt: Duration::ZERO,
                    poll: Duration::from_secs(600),
                };
                let error = dispatch(&mut store, &mut fake, "w52:p1", &slow).unwrap_err();
                assert!(is_never_started(&error), "{error}");
                let interrupted_after = fake.interrupted_after.expect("start probe interrupted");
                for call in &fake.inner.calls[interrupted_after..] {
                    assert!(
                        !matches!(
                            (call.argv[1].as_str(), call.argv[2].as_str()),
                            ("pane", "close" | "split") | ("workspace", "close" | "create")
                        ),
                        "pane mutation after interrupt: {:?}",
                        call.argv
                    );
                }
                assert_eq!(fake.inner.called("pane", "split").len(), 1);
                assert!(fake.inner.called("pane", "close").is_empty());
                assert!(fake.inner.called("agent", "prompt").is_empty());
                assert_eq!(store.panes.len(), 1);
                assert!(store.started.is_empty());
                assert_eq!(store.failed_to_start.len(), 1);
                assert_eq!(store.failed_to_start[0].1, store.panes[0].1);
                assert_eq!(store.released, 1);
                assert!(evidence(&store, "never-started-first-pane").is_none());
            }
        }
    }

    /// An interrupt that arrives after a caller chose the fresh-pane retry,
    /// while the first pane's evidence is still being saved, stops the retry
    /// before it closes or opens anything.
    #[test]
    fn an_interrupt_during_the_first_pane_capture_keeps_the_original_pane() {
        // Revert mutation: drop the `interrupted` check in
        // `restart_never_started`, or move it above the capture.
        struct InterruptDuringCapture {
            inner: Fake,
            interrupted_after: Option<usize>,
        }
        impl Herdr for InterruptDuringCapture {
            fn call(
                &mut self,
                command: &HerdrCommand,
                timeout: Duration,
            ) -> Result<CommandResult, RunnerError> {
                let result = self.inner.call(command, timeout);
                // Only an evidence capture reads the recent scrollback, and
                // that read is its last call.
                if self.interrupted_after.is_none()
                    && command.argv[1] == "pane"
                    && command.argv[2] == "read"
                    && command.argv.iter().any(|arg| arg == "recent")
                {
                    self.interrupted_after = Some(self.inner.calls.len());
                }
                result
            }

            fn interrupted(&self) -> bool {
                self.interrupted_after.is_some()
            }
        }

        // The command route retries in `launch_reserved`, the other one in
        // `prompt_dispatch`.
        for command_route in [false, true] {
            let (_sandbox, mut store, mut inner) = fixture();
            if command_route {
                store.launch.kind = "claude".into();
                store.launch.command = Some("wrapper".into());
                inner.command_route = true;
                inner.claude_detect_delay = usize::MAX;
            } else {
                inner.entryless_starts = usize::MAX;
            }
            let mut fake = InterruptDuringCapture {
                inner,
                interrupted_after: None,
            };
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(is_never_started(&error), "{error}");
            // Written only by the retry, so the caller's own check passed.
            assert!(evidence(&store, "never-started-first-pane").is_some());
            let interrupted_after = fake.interrupted_after.expect("capture interrupted");
            for call in &fake.inner.calls[interrupted_after..] {
                assert!(
                    !matches!(
                        (call.argv[1].as_str(), call.argv[2].as_str()),
                        ("pane", "close" | "split") | ("workspace", "close" | "create")
                    ),
                    "pane mutation after interrupt: {:?}",
                    call.argv
                );
            }
            assert_eq!(fake.inner.called("pane", "split").len(), 1);
            assert!(fake.inner.called("pane", "close").is_empty());
            assert!(fake.inner.called("agent", "prompt").is_empty());
            assert_eq!(store.panes.len(), 1);
            assert!(store.started.is_empty());
            assert_eq!(store.failed_to_start.len(), 1);
            assert_eq!(store.failed_to_start[0].1, store.panes[0].1);
            assert_eq!(store.failed_to_start[0].2, "never-started");
            assert_eq!(store.released, 1);
        }
    }

    #[test]
    fn failed_to_start_logging_failure_does_not_mask_the_dispatch_error() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("start");
        store.failed_to_start_fails = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("injected failure"));
        assert!(store.warnings.iter().any(|w| w.contains("failed-to-start")));
        assert!(
            closed_panes(&fake).is_empty(),
            "nothing is recorded, so the pane stays"
        );
    }

    // --- Card `20261114-b-1a0c6b`: two blank codex `failed-to-start`
    // results both turned out to be `wait_ready`'s own timeout, but
    // routing.log's `event=result state=failed-to-start` line named only a
    // pane; the diagnostic text ("did not become readable and ready") was
    // printed to the CLI that ran the dispatch and lost the moment it
    // exited. `failed_to_start_reason` tags the record with a short reason
    // instead, and a not-ready timeout specifically also leaves behind an
    // evidence file so the next occurrence is diagnosable. ---

    #[test]
    fn not_ready_timeout_tags_the_reason_and_captures_evidence() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error
            .to_string()
            .contains("did not become readable and ready"));
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].0, "example-builder");
        assert_eq!(store.failed_to_start[0].2, "not-ready-timeout");
        let evidence = fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-failed-to-start.txt", store.launch.task_id)),
        )
        .expect("not-ready timeout must leave an evidence file behind");
        assert!(evidence.contains("agent list entry"));
        assert!(evidence.contains("\"agent_status\": \"working\""));
        assert!(evidence.contains("pane read (visible):"));
        assert!(evidence.contains("pane read (recent):"));
        assert!(evidence.contains("Ready >"));
    }

    // --- Security review part 2, finding 1 (card `20261116-b-57998b`): a
    // pre-planted symlink at the evidence path, or at its parent directory,
    // must not let a not-ready-timeout capture write through it to
    // somewhere outside the project, and the evidence file itself must be
    // `0600`. ---

    #[test]
    fn not_ready_timeout_evidence_does_not_follow_a_planted_symlink() {
        let (_sandbox, mut store, mut fake) = fixture();
        let outside = Sandbox::new();
        let sentinel = outside.0.join("sentinel.txt");
        fs::write(&sentinel, "untouched").unwrap();

        let state = store.launch.project_root.join(".multiverse");
        fs::create_dir(&state).unwrap();
        let directory = state.join("evidence");
        fs::create_dir(&directory).unwrap();
        let evidence_path = directory.join(format!("{}-failed-to-start.txt", store.launch.task_id));
        std::os::unix::fs::symlink(&sentinel, &evidence_path).unwrap();

        fake.never_ready = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error
            .to_string()
            .contains("did not become readable and ready"));

        assert_eq!(
            fs::read_to_string(&sentinel).unwrap(),
            "untouched",
            "a planted symlink's target must not be written through"
        );
        assert!(
            !fs::symlink_metadata(&evidence_path).unwrap().is_symlink(),
            "the evidence write must replace the symlink, not follow it"
        );
        let mode = fs::symlink_metadata(&evidence_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "evidence file must be 0600");
        let evidence = fs::read_to_string(&evidence_path).unwrap();
        assert!(evidence.contains("agent list entry"));
    }

    #[test]
    fn not_ready_timeout_refuses_a_symlinked_evidence_directory() {
        let (_sandbox, mut store, mut fake) = fixture();
        let outside = Sandbox::new();

        let state = store.launch.project_root.join(".multiverse");
        fs::create_dir(&state).unwrap();
        std::os::unix::fs::symlink(&outside.0, state.join("evidence")).unwrap();

        fake.never_ready = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error
            .to_string()
            .contains("did not become readable and ready"));

        assert!(
            fs::read_dir(&outside.0).unwrap().next().is_none(),
            "nothing may be written through a symlinked evidence directory"
        );
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("not a real directory")));
    }

    #[test]
    fn needs_attention_and_start_error_get_their_own_reason_tags() {
        // A non-trust needs-attention pane (an approval prompt) is still
        // recorded `failed-to-start`; a trust dialog no longer is while it
        // is up (card `20261122-b-1961a6`, pinned by its own tests below).
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some("Permission required: allow this tool call?");
        assert!(matches!(
            dispatch(&mut store, &mut fake, "w52:p1", &timing()),
            Err(RunnerError::NeedsAttention { .. })
        ));
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "needs-attention");
        // Card `20261122-b-3acaeb`: every failed-to-start reason leaves its
        // evidence file behind, not only a not-ready timeout.
        let evidence = fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-failed-to-start.txt", store.launch.task_id)),
        )
        .expect("a needs-attention failed-to-start must leave an evidence file behind");
        assert!(evidence.contains("pane read (visible):"), "{evidence}");
        assert!(
            evidence.starts_with("reason: needs-attention\n"),
            "{evidence}"
        );

        let (_sandbox, mut store, mut fake) = fixture();
        fake.start_failures = usize::MAX;
        store.shell_retry = Duration::from_millis(5);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("not an available shell"));
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "start-error");
    }

    #[test]
    fn a_start_error_failed_to_start_captures_evidence() {
        // Card `20261122-b-3acaeb`: field bc945d recorded
        // `reason=start-error` ~65 s after its pane opened and left no
        // `<task>-failed-to-start.txt`, because capture ran only for a
        // not-ready timeout.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.start_failures = usize::MAX;
        store.shell_retry = Duration::from_millis(5);
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "start-error");
        let evidence = fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-failed-to-start.txt", store.launch.task_id)),
        )
        .expect("a start-error failed-to-start must leave an evidence file behind");
        assert!(evidence.contains("agent list entry:"), "{evidence}");
        assert!(evidence.contains("pane read (visible):"), "{evidence}");
        assert!(evidence.contains("pane read (recent):"), "{evidence}");
    }

    #[test]
    fn blocked_startup_keeps_the_named_pane_open() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.trust = true;
        fake.start_not_ready = true;
        assert!(matches!(
            dispatch(&mut store, &mut fake, "w52:p1", &timing()),
            Err(RunnerError::NeedsAttention { .. })
        ));
        assert!(fake.called("pane", "close").is_empty());
        assert!(fake.called("agent", "prompt").is_empty());
        assert_eq!(store.released, 1);
    }

    /// The failed start is on record as held back for the text in `pane`, and
    /// the operator was told that the pane is still open.
    fn assert_held(store: &Store, pane: &str) {
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        let (_, recorded_pane, reason) = &store.failed_to_start[0];
        assert_eq!(recorded_pane, pane);
        assert!(
            reason.starts_with(mv_state::tasks::BRIEF_HELD)
                && reason.contains("someone is typing in the pane")
                && reason.contains("dispatch again"),
            "{reason}"
        );
        assert!(
            store
                .warnings
                .iter()
                .any(|w| w.contains(&format!("left its failed-to-start pane {pane} open"))),
            "{:?}",
            store.warnings
        );
        assert_eq!(store.released, 1, "its slot is given back");
    }

    /// Card `20261230-b-e5d490`. Drop the `progress.held` arm before
    /// `close_failed_start_pane` in `finalize_dispatch_attempt` and the pane
    /// closes with the person's text in it.
    #[test]
    fn a_pane_with_a_half_typed_line_stays_open_when_its_brief_is_held_back() {
        for keep in [true, false] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.keep_on_failure = keep;
            fake.banner = Some(HALF_TYPED);
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(closed_panes(&fake).is_empty(), "keep: {keep}");
            assert!(fake.called("workspace", "close").is_empty());
            assert_held(&store, &store.panes[0].1);
            assert!(matches!(error, RunnerError::NeedsAttention { .. }));
            let error = error.to_string();
            assert!(
                error.contains(input_line::TYPING) && error.contains(HELD_PANE_NEXT_STEP),
                "{error}"
            );
        }
    }

    /// Drop `progress.held.is_none()` from the breaker's `pane close` and the
    /// pane closes with the person's text in it.
    #[test]
    fn a_breaker_trip_leaves_a_pane_with_a_half_typed_line_open() {
        let (_sandbox, mut store, mut fake) = fixture();
        let banner = format!(
            "{}\n› half a line\n\n  sample-model · 90% left\n",
            CODEX_ROLLING.trim_end()
        );
        fake.banner = Some(Box::leak(banner.into_boxed_str()));
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(store.trips.len(), 1);
        assert!(closed_panes(&fake).is_empty());
        assert_held(&store, &store.panes[0].1);
    }

    /// The prompt itself fails here, over an empty box. Set `held` for every
    /// error in `prompt_dispatch` and the dead pane stays open. Each close
    /// comes right after the read of the input line: drop a
    /// `holds_typed_text` call from `finalize_dispatch_attempt` or
    /// `close_failed_start_pane` and one of them does not.
    #[test]
    fn an_ordinary_failed_start_over_an_empty_box_still_closes() {
        for (keep, banner) in [(true, None), (false, None), (true, Some(CODEX_ROLLING))] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.keep_on_failure = keep;
            fake.banner = banner;
            fake.stalled_prompts = 2;
            dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert_eq!(store.trips.len(), usize::from(banner.is_some()));
            assert_eq!(store.failed_to_start.len(), 1);
            assert!(!store.failed_to_start[0]
                .2
                .starts_with(mv_state::tasks::BRIEF_HELD));
            let pane = store.panes[0].1.as_str();
            assert_eq!(closed_panes(&fake), [pane]);
            let close = fake
                .calls
                .iter()
                .position(|call| call.argv[1] == "pane" && call.argv[2] == "close")
                .unwrap();
            assert_eq!(
                fake.calls[close - 1].argv[1..],
                ["pane", "read", pane, "--source", "visible", "--ansi"],
                "keep: {keep}, banner: {banner:?}"
            );
        }
    }

    /// The brief as a collapsed paste that was never submitted, and a
    /// person's text behind it.
    const TYPED_BEHIND_THE_BRIEF: &str = "› [Pasted text #1 +12 lines] and also\n";

    /// The failed start is on record under its own `reason`, and the operator
    /// was told once that its pane is open because someone is typing there.
    fn assert_left_for_typing(store: &Store, reason: &str) {
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        let (_, pane, recorded) = &store.failed_to_start[0];
        assert_eq!(recorded, reason);
        let told = format!(
            "left its failed-to-start pane {pane} open: {}",
            input_line::LEFT_FOR_TYPING
        );
        assert_eq!(
            store.warnings.iter().filter(|w| w.contains(&told)).count(),
            1,
            "{:?}",
            store.warnings
        );
        assert_eq!(store.released, 1, "its slot is given back");
    }

    /// Card `20261230-b-bfa520`: the brief was sent, so this is no held
    /// brief, and a person typed on behind it. Drop the `holds_typed_text`
    /// call from `close_failed_start_pane` (the pane is kept on failure), from
    /// the `close_pane` one (it is not) or from the breaker's close in
    /// `finalize_dispatch_attempt`, and that pane closes with the text in it.
    #[test]
    fn an_ordinary_failed_start_with_a_half_typed_line_keeps_its_pane() {
        let tripped = format!("{}\n{TYPED_BEHIND_THE_BRIEF}", CODEX_ROLLING.trim_end());
        let tripped: &'static str = Box::leak(tripped.into_boxed_str());
        for (keep, screen, trips) in [
            (true, TYPED_BEHIND_THE_BRIEF, 0),
            (false, TYPED_BEHIND_THE_BRIEF, 0),
            (true, tripped, 1),
        ] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.keep_on_failure = keep;
            fake.stuck_pastes = 1;
            fake.stuck_composer_text = Some(screen);
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                error.to_string().contains("holds more than the prompt"),
                "{error}"
            );
            assert_eq!(store.trips.len(), trips);
            assert!(closed_panes(&fake).is_empty(), "keep: {keep}, {screen:?}");
            assert!(fake.called("workspace", "close").is_empty());
            assert_left_for_typing(&store, "start-error");
        }
    }

    /// The signal arrives when the brief was typed and never submitted, with a
    /// person's text behind it. Drop the `holds_typed_text` call from
    /// `clean_up_interrupted` and the pane closes with the text in it.
    #[test]
    fn an_interrupt_after_the_brief_leaves_a_pane_with_a_half_typed_line_open() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some(TYPED_BEHIND_THE_BRIEF);
        let mut herdr = InterruptAfter::new(&store, fake, ("agent", "prompt"));
        let error = dispatch(&mut store, &mut herdr, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Interrupted), "{error:?}");
        assert_eq!(herdr.calls_after().len(), 1, "{:?}", herdr.calls_after());
        assert!(closed_panes(&herdr.fake).is_empty());
        assert_left_for_typing(&store, INTERRUPTED_REASON);
    }

    #[test]
    fn a_grok_trust_dialog_at_startup_is_needs_attention_and_never_recorded_failed() {
        let (_sandbox, mut store, mut fake) = grok_fixture();
        fake.banner = Some(GROK_TRUST);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert_eq!(
            failed_to_start_reason(&error),
            "needs-attention:trust-dialog"
        );
        assert!(
            store.failed_to_start.is_empty(),
            "a pane alive at a trust dialog must never be recorded failed-to-start: {:?}",
            store.failed_to_start
        );
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("pane", "close").is_empty());
        assert_eq!(store.released, 1);
        let evidence = fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-failed-to-start.txt", store.launch.task_id)),
        )
        .expect("a trust-dialog pane must still leave its evidence file behind");
        assert!(
            evidence.starts_with("reason: needs-attention:trust-dialog\n"),
            "{evidence}"
        );
        assert!(evidence.contains("Do you trust the contents of this directory?"));
        let worktree = store.launch.cwd.display().to_string();
        assert!(
            store.warnings.iter().any(|w| {
                w.contains("trust dialog")
                    && w.contains("not recorded failed-to-start")
                    && w.contains(&worktree)
            }),
            "trust-dialog warning must name the worktree {worktree:?}: {:?}",
            store.warnings
        );
    }

    #[test]
    fn a_trust_dialog_gone_by_finalize_is_recorded_failed_as_before() {
        // "While the pane is alive at that dialog": the dialog swallowed the
        // brief and the (zero) wait budget ran out, but by the time
        // `finalize_dispatch_attempt` reads the pane it has cleared — the
        // brief was never delivered there, so the ordinary record applies.
        let (_sandbox, mut store, mut fake) = grok_fixture();
        fake.dialog_after_paste = Some(GROK_TRUST);
        fake.trust_clears_after_reads = Some(1);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "needs-attention:trust-dialog");
    }

    #[test]
    fn not_ready_timeout_saves_visible_pane_text_to_task_dir_before_close_for_every_vendor() {
        // Card `20261204-b-693616`: on any failed-to-start (not-ready-timeout),
        // the pane's visible text is written to `<task_dir>/failed-start-pane.txt`
        // BEFORE `pane close`, for every vendor — including the Antigravity
        // shared-checkout read-only (Seer) case where `wait_agy_interactive_ready`
        // times out on an unrecognized startup screen.
        let secret_banner = "Starting workspace...\nAuthorization: Bearer sk-1234567890abcdef1234567890abcdef\nstill loading\n";
        for vendor in ["codex", "claude", "grok", "antigravity"] {
            let (_sandbox, mut store, mut fake) = match vendor {
                "grok" => grok_fixture(),
                "antigravity" => {
                    let (sandbox, mut store, fake) = agy_fixture();
                    // Read-only Seer runs in the shared project checkout, not a lane worktree.
                    store.launch.role = "seer".into();
                    store.launch.cwd = store.launch.project_root.clone();
                    (sandbox, store, fake)
                }
                _ => fixture(),
            };
            if vendor == "claude" {
                store.launch.kind = "claude".into();
                store.launch.command = Some("CACHE=1 test-wrapper".into());
                store.launch.native_args =
                    argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
                fake.command_route = true;
            }
            store.keep_on_failure = false;
            fake.banner = Some(secret_banner);
            if vendor != "antigravity" {
                // Non-agy kinds time out in `wait_ready` when Herdr stays `working`.
                fake.never_ready = true;
            }
            // For `antigravity`, leave Herdr `idle` so `wait_ready` passes and
            // `wait_agy_interactive_ready` times out on the unrecognized screen.
            let capture_path = task_dir(&store.launch).join(FAILED_START_PANE_FILE);
            fake.observe_on_pane_close = Some(capture_path.clone());

            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("did not become readable and ready"),
                "{vendor}: {error}"
            );
            assert_eq!(store.failed_to_start.len(), 1, "{vendor}");
            assert_eq!(store.failed_to_start[0].2, "not-ready-timeout", "{vendor}");
            assert_eq!(fake.called("pane", "close").len(), 1, "{vendor}");
            assert_eq!(
                fake.panes(),
                mv_herdr::shapes::Shape::Pane.records().len(),
                "{vendor}: pane must be closed after capture"
            );
            assert_eq!(
                fake.seen_at_pane_close.len(),
                1,
                "{vendor}: must observe capture file at pane close"
            );
            let seen_before_close = fake.seen_at_pane_close[0]
                .as_deref()
                .unwrap_or_else(|| panic!("{vendor}: failed-start-pane.txt missing before close"));
            assert!(
                seen_before_close.contains("Starting workspace..."),
                "{vendor}: {seen_before_close}"
            );
            assert!(
                seen_before_close.contains("still loading"),
                "{vendor}: {seen_before_close}"
            );
            assert!(
                !seen_before_close.contains("sk-1234567890abcdef1234567890abcdef"),
                "{vendor}: secrets must be redacted before writing to disk"
            );

            let mode = fs::symlink_metadata(&capture_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{vendor}: failed-start-pane.txt must be 0600");
            assert_eq!(
                fs::read_to_string(&capture_path).unwrap(),
                seen_before_close,
                "{vendor}: on-disk capture must match what existed before close"
            );
        }
    }

    #[test]
    fn not_ready_timeout_saves_failed_start_pane_before_breaker_closes_pane() {
        // Even when a non-interactive exhaustion verdict trips the breaker and
        // closes the pane unconditionally (`keep_on_failure == true`), the task
        // dir capture must be written before `pane close`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        fake.banner = Some(CODEX_ROLLING);
        let capture_path = task_dir(&store.launch).join(FAILED_START_PANE_FILE);
        fake.observe_on_pane_close = Some(capture_path.clone());

        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error
            .to_string()
            .contains("did not become readable and ready"));
        assert_eq!(fake.called("pane", "close").len(), 1);
        let seen = fake.seen_at_pane_close[0]
            .as_deref()
            .expect("failed-start-pane.txt must exist before breaker closes the pane");
        assert!(
            seen.contains("429") || seen.contains("Too Many Requests"),
            "{seen}"
        );
    }

    #[test]
    fn failed_start_pane_does_not_follow_symlinks() {
        let (_sandbox, mut store, mut fake) = fixture();
        let outside = Sandbox::new();
        let sentinel = outside.0.join("sentinel.txt");
        fs::write(&sentinel, "untouched").unwrap();

        let dir = task_dir(&store.launch);
        fs::create_dir_all(&dir).unwrap();
        let capture_path = dir.join(FAILED_START_PANE_FILE);
        std::os::unix::fs::symlink(&sentinel, &capture_path).unwrap();

        let launch = store.launch.clone();
        write_failed_start_pane(&mut store, &launch, "pane output\n");
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "untouched");
        assert!(!fs::symlink_metadata(&capture_path).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&capture_path).unwrap(), "pane output\n");
        let mode = fs::symlink_metadata(&capture_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // A symlinked task directory is refused with a warning and nothing written outside.
        let (_sandbox2, mut store2, _fake2) = fixture();
        let outside2 = Sandbox::new();
        let tasks = store2.launch.cwd.join(".multiverse/tasks");
        fs::create_dir_all(&tasks).unwrap();
        std::os::unix::fs::symlink(&outside2.0, tasks.join(&store2.launch.task_id)).unwrap();
        let launch2 = store2.launch.clone();
        write_failed_start_pane(&mut store2, &launch2, "pane output\n");
        assert!(fs::read_dir(&outside2.0).unwrap().next().is_none());
        assert!(store2
            .warnings
            .iter()
            .any(|w| w.contains("not a real directory")));
        let _ = &mut fake;
    }

    const CODEX_ROLLING: &str =
        include_str!("../../../../tests/fixtures/rate-limit/codex-rolling-429.txt");

    const CLAUDE_ROLLING: &str =
        include_str!("../../../../tests/fixtures/rate-limit/claude-rolling-429.txt");

    #[test]
    fn codex_model_switch_offer_refuses_the_first_prompt_without_tripping() {
        // A model-switch offer is `PromptAudience::DoNotAnswer`, not a
        // `limits::classify` exhaustion verdict (Python's own
        // `_classify_and_record_limit` never recognises it either) — it
        // blocks the blind prompt but never trips a breaker.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(CODEX_MODEL_SWITCH);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        match error {
            RunnerError::NeedsAttention {
                agent,
                pane,
                reason,
            } => {
                assert_eq!(agent, "example-builder");
                assert_ne!(pane, "w52:p1");
                assert_eq!(reason, "dialog (codex_model_switch_offer)");
            }
            other => panic!("{other}"),
        }
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("pane", "close").is_empty());
        assert!(store.trips.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
    }

    #[test]
    fn codex_out_of_credits_dialog_trips_the_breaker_and_leaves_the_pane_open() {
        // An *interactive* billing dialog: trip (so the next chain walk
        // skips this pool), but never type into it or close it — a human
        // still has to answer "Request increase?". It is recorded
        // failed-to-start all the same, and the output names the dialog.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(CODEX_EXHAUSTED);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        match error {
            RunnerError::NeedsAttention { reason, .. } => {
                assert_eq!(reason, "dialog (codex_usage_limit_reached)");
            }
            other => panic!("{other}"),
        }
        assert_eq!(
            store.trips,
            vec![(
                "example-builder".to_string(),
                "codex_usage_limit_reached".to_string(),
                true
            )]
        );
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(fake.called("pane", "close").is_empty());
        assert!(
            store
                .warnings
                .iter()
                .any(|w| w.contains("open: needs a human: usage-limit prompt")),
            "{:?}",
            store.warnings
        );
        assert_eq!(store.failed_to_start.len(), 1);
    }

    #[test]
    fn grok_weekly_limit_dialog_trips_the_breaker_and_leaves_the_pane_open() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "grok".into();
        fake.banner = Some(GROK_EXHAUSTED);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        match error {
            RunnerError::NeedsAttention { reason, .. } => {
                assert_eq!(reason, "dialog (grok_weekly_limit_reached)");
            }
            other => panic!("{other}"),
        }
        assert_eq!(
            store.trips,
            vec![(
                "example-builder".to_string(),
                "grok_weekly_limit_reached".to_string(),
                true
            )]
        );
        assert!(fake.called("pane", "close").is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
    }

    #[test]
    fn codex_rolling_429_banner_trips_the_breaker_and_closes_the_dead_pane() {
        // A plain, non-interactive 429 banner never blocks the first prompt
        // (`classify_prompt` has no shape for it — `codex_dialog_re` never
        // matches, same as Python's `_wait_for_prompt_pane`), so the prompt
        // is attempted and this test forces its own, unrelated failure
        // (stalled prompts) to reach the dispatch-failure classification —
        // which then trips on the banner that was visible the whole time and
        // tears the dead pane down, exactly like a `done` dispatch's pane
        // (card `20260911-fixer-d23119`), unconditionally of
        // `keep_pane_on_failure`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(CODEX_ROLLING);
        fake.stalled_prompts = 2;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)));
        assert_eq!(
            store.trips,
            vec![(
                "example-builder".to_string(),
                "codex_retry_limit_exceeded".to_string(),
                false
            )]
        );
        assert_eq!(fake.called("pane", "close").len(), 1);
        assert!(
            store.notes.iter().any(|n| n.contains("confirmed gone")),
            "{:?}",
            store.notes
        );
        assert_eq!(store.failed_to_start.len(), 1);
    }

    #[test]
    fn claude_rolling_429_banner_trips_the_breaker_and_closes_the_dead_pane() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        fake.banner = Some(CLAUDE_ROLLING);
        fake.stalled_prompts = 2;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)));
        assert_eq!(
            store.trips,
            vec![(
                "example-builder".to_string(),
                "claude_rate_limit_error".to_string(),
                false
            )]
        );
        assert_eq!(fake.called("pane", "close").len(), 1);
        assert_eq!(store.failed_to_start.len(), 1);
    }

    #[test]
    fn trip_breaker_failure_is_only_a_warning_and_never_masks_the_dispatch_error() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(CODEX_ROLLING);
        fake.stalled_prompts = 2;
        store.trip_fails = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("injected stalled prompt"));
        assert!(store.warnings.iter().any(|w| w.contains("breaker")));
        assert_eq!(store.trips.len(), 1);
        // The trip call failed, but the pane close that follows a
        // non-interactive verdict does not depend on it succeeding.
        assert_eq!(fake.called("pane", "close").len(), 1);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::runner::test_support::{evidence, fixture};
    use mv_core::test_support::{is_private, link_dir};

    /// A pane's screen can hold anything, so nobody else may read what is
    /// saved of it, and a link must not carry it elsewhere.
    #[test]
    fn windows_saves_evidence_in_private_folders_and_through_no_link() {
        for linked in [false, true] {
            let (sandbox, mut store, mut fake) = fixture();
            let launch = store.launch.clone();
            let state = launch.project_root.join(".multiverse");
            let outside = sandbox.0.join("outside");
            fs::create_dir(&outside).unwrap();
            if linked {
                fs::create_dir(&state).unwrap();
                link_dir(&outside, &state.join("evidence"));
            }
            capture_failed_to_start_evidence(
                &mut store,
                &mut fake,
                &launch,
                "w1:p1",
                "start-error",
                "failed-to-start",
            );
            if linked {
                assert!(store.warnings[0].contains("is not a real directory"));
            } else {
                assert!(evidence(&store, "failed-to-start")
                    .unwrap()
                    .starts_with("reason: start-error"));
                assert!(is_private(&state));
                assert!(is_private(&state.join("evidence")));
            }
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        }
    }
}
