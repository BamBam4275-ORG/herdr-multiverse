//! Every wait on a pane, and its budget: agent detection, readiness, start screens,
//! and the settled turn with its status file.

use std::fs;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use mv_herdr::argv;
use mv_herdr::envelope::{AgentState, CommandResult, HerdrErrorCode};
use serde_json::Value;

use super::platform::{host_load_per_cpu, task_dir};
use super::screens::{
    agy_idle_prompt_visible, attention, is_antigravity_kind, is_trust_dialog,
    refuse_if_parked_on_dialog, start_screen_in_pane, update_screen, visible,
};
use super::{
    checked, DispatchStore, Dispatched, Herdr, PreparedLaunch, RunnerError, COMMAND_TIMEOUT,
    INTERRUPT_POLL,
};

/// Poll cadence and budgets for the readiness/prompt-confirmation waits
/// below; production uses [`Default::default`], tests shrink it.
#[derive(Debug, Clone)]
pub struct Timing {
    pub readiness: Duration,
    pub prompt: Duration,
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            readiness: Duration::from_secs(120),
            prompt: Duration::from_secs(120),
            poll: Duration::from_secs(2),
        }
    }
}

/// Upper bound on [`load_multiplier`]. Default budgets of 120 s
/// therefore never stretch past 360 s, however loaded the host is.
pub const LOAD_MULTIPLIER_CAP: f64 = 3.0;

/// How much to stretch the readiness and prompt budgets for a host whose
/// 1-minute load average per CPU is `load_per_cpu` (card
/// `20261122-b-b8c4b7`). At or below one runnable process per CPU the
/// budgets are unchanged (`1.0`). Above that, the multiplier is the load
/// per CPU itself, capped at [`LOAD_MULTIPLIER_CAP`]. In the field, at load
/// 150-220, a pane needed well over the fixed 120 s to come up. An unknown
/// or non-finite load reads as `1.0`.
pub fn load_multiplier(load_per_cpu: Option<f64>) -> f64 {
    match load_per_cpu {
        Some(load) if load.is_finite() && load > 1.0 => load.min(LOAD_MULTIPLIER_CAP),
        _ => 1.0,
    }
}

impl Timing {
    /// These budgets with `readiness` and `prompt` stretched by
    /// [`load_multiplier`] for `load_per_cpu`. `poll` is left unchanged,
    /// so a loaded host keeps polling just as often for longer.
    pub fn scaled_for_load(&self, load_per_cpu: Option<f64>) -> Self {
        let multiplier = load_multiplier(load_per_cpu);
        Self {
            readiness: self.readiness.mul_f64(multiplier),
            prompt: self.prompt.mul_f64(multiplier),
            poll: self.poll,
        }
    }

    /// [`Timing::default`] scaled for this host's current load. A
    /// dispatch or council start uses this.
    pub fn for_host() -> Self {
        Self::default().scaled_for_load(host_load_per_cpu())
    }
}

/// `name`'s current `(agent_status, state_change_seq)` in `pane`, read
/// fresh with `agent get`; `None` when Herdr cannot answer or the agent
/// that answers is not `name` in `pane`. Card `20261207-b-c5c711`: a
/// caller about to send a prompt captures this as its pre-send baseline,
/// so evidence of delivery is a change relative to *now*, never relative
/// to zero.
pub fn agent_snapshot(herdr: &mut impl Herdr, name: &str, pane: &str) -> Option<(AgentState, u64)> {
    let result = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT).ok()?;
    snapshot(&result.payload.as_ref()?["result"]["agent"], name, pane)
}

pub(super) fn snapshot(value: &Value, agent: &str, pane: &str) -> Option<(AgentState, u64)> {
    if value["name"].as_str() != Some(agent) || value["pane_id"].as_str() != Some(pane) {
        return None;
    }
    Some((
        value["agent_status"].as_str()?.parse().ok()?,
        value["state_change_seq"].as_u64()?,
    ))
}

/// Sleep one `poll`. `false` when `budget` is spent or the dispatch was
/// interrupted, either of which ends the caller's wait.
pub(super) fn pause(herdr: &impl Herdr, start: Instant, budget: Duration, poll: Duration) -> bool {
    let remaining = budget.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return false;
    }
    let mut left = poll.min(remaining);
    while !left.is_zero() && !herdr.interrupted() {
        let step = left.min(INTERRUPT_POLL);
        thread::sleep(step);
        left -= step;
    }
    !herdr.interrupted()
}

/// Wait until `agent` in `pane` is both detected by Herdr and ready for
/// input, or until `timing.readiness` runs out. Returns the state-change
/// sequence Herdr reported at that point, for callers to use as a baseline.
/// Fails fast on a dialog/menu ([`RunnerError::NeedsAttention`]) rather than
/// waiting it out.
///
/// A timeout is told apart by what the wait ever saw (card
/// `20261122-b-b8c4b7`). If no `agent list` entry for this agent and pane
/// ever appeared, or no pane read ever returned any text, the agent never
/// started, and the error says `never started` (`is_never_started`). An
/// agent that was detected and readable but never reported ready gets the
/// generic `did not become readable and ready` error. That one may be a
/// slow live agent, so it is never retried.
pub fn wait_ready(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    timing: &Timing,
) -> Result<u64, RunnerError> {
    wait_ready_for(herdr, agent, pane, "", timing)
}

pub(super) fn wait_ready_for(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    kind: &str,
    timing: &Timing,
) -> Result<u64, RunnerError> {
    let start = Instant::now();
    let mut detected = false;
    let mut readable = false;
    loop {
        // Read even a not-yet-detected agent's pane: startup can be parked at
        // a trust dialog before Herdr gives it a usable agent state.
        let screen = visible(herdr, agent, pane, kind);
        if let Err(error @ RunnerError::NeedsAttention { .. }) = screen {
            return Err(error);
        }
        readable |= screen.is_ok();
        if let Ok(result) = checked(herdr, argv::agent_list(), COMMAND_TIMEOUT) {
            if let Some(agents) = result
                .payload
                .as_ref()
                .and_then(|p| p["result"]["agents"].as_array())
            {
                if let Some((state, seq)) = agents.iter().find_map(|a| snapshot(a, agent, pane)) {
                    detected = true;
                    if state.is_ready_for_input()
                        && screen.as_ref().is_ok_and(|s| !update_screen(s))
                    {
                        return Ok(seq);
                    }
                }
            }
        }
        if !pause(&*herdr, start, timing.readiness, timing.poll) {
            let never = match (detected, readable) {
                (false, false) => {
                    Some("no agent list entry ever appeared and no pane read showed any text")
                }
                (false, true) => Some("no agent list entry ever appeared"),
                (true, false) => Some("no pane read ever showed any text"),
                (true, true) => None,
            };
            return Err(RunnerError::Refused(match never {
                Some(why) => format!("agent {agent} {NEVER_STARTED} in pane {pane}: {why}"),
                None => format!("agent {agent} in pane {pane} did not become readable and ready"),
            }));
        }
    }
}

/// One last look at a start check that ran out of budget, before the start
/// is given up on (card `20261225-b-d9cf34`): on a loaded host an agent can
/// come up just after the deadline. Waits one `timing.poll`, then runs
/// `check` with a zero budget, which is a single probe. Anything but success
/// keeps `timeout`, the check's own error, so a real failure reads as before.
/// An interrupt ends the wait at once, and then nothing is probed.
///
/// Only for detection and start checks that ran out of time. A brief that was
/// not submitted, a refused Enter included, is never looked at again here.
pub(super) fn reprobe_once<H: Herdr, T>(
    herdr: &mut H,
    timing: &Timing,
    timeout: RunnerError,
    check: impl FnOnce(&mut H, &Timing) -> Result<T, RunnerError>,
) -> Result<T, RunnerError> {
    // Its result is no use here: a zero poll reads as a spent budget.
    pause(&*herdr, Instant::now(), timing.poll, timing.poll);
    if herdr.interrupted() {
        return Err(timeout);
    }
    let once = Timing {
        readiness: Duration::ZERO,
        ..timing.clone()
    };
    check(herdr, &once).map_err(|_| timeout)
}

/// The start check's one extension, for a pane that `error` was about to
/// fail while it shows a [`StartScreen`](super::screens::StartScreen): that agent is still starting, held
/// up by one human answer. Any other pane gets `error` back at once.
///
/// Waits out `rest`, what is left of the start wait itself. If the screen is
/// still up then, reports `waiting at <screen>` and waits
/// [`DispatchStore::start_screen_wait`] longer. That happens once per
/// dispatch, tracked by `extended`, and is not stretched for host load. It
/// comes after [`reprobe_once`], so the two add at most one `timing.poll`
/// plus that one extension to the wait that timed out.
///
/// `check` is one probe of the condition the caller was waiting for, asked
/// only while no screen shows. A screen still up at the end, or an agent
/// that never got there, returns `error`; it is only replaced when the pane
/// moved on to the other kind of screen, so the recorded reason names the
/// one showing. A different dialog is returned as soon as it is seen. Never
/// sends a key.
#[allow(clippy::too_many_arguments)]
pub(super) fn wait_at_start_screen<S: DispatchStore, H: Herdr, T>(
    store: &mut S,
    herdr: &mut H,
    launch: &PreparedLaunch,
    pane: &str,
    timing: &Timing,
    rest: Duration,
    extended: &mut bool,
    mut error: RunnerError,
    check: impl Fn(&mut H, &Timing) -> Result<T, RunnerError>,
) -> Result<T, RunnerError> {
    let extension = store.start_screen_wait();
    if extension.is_zero() || *extended {
        return Err(error);
    }
    let Some(mut screen) = start_screen_in_pane(herdr, pane, &launch.kind) else {
        return Err(error);
    };
    let once = Timing {
        readiness: Duration::ZERO,
        ..timing.clone()
    };
    let start = Instant::now();
    let mut budget = rest;
    let mut showing = true;
    loop {
        if !pause(&*herdr, start, budget, timing.poll) {
            if *extended || !showing || herdr.interrupted() {
                return Err(error);
            }
            *extended = true;
            budget = start.elapsed() + extension;
            store.warn(&format!(
                "task {:?}: waiting at {} in pane {pane}; answer it there, the start check \
                 ends in {extension:?}",
                launch.task_id,
                screen.name()
            ));
            continue;
        }
        let now = start_screen_in_pane(herdr, pane, &launch.kind);
        showing = now.is_some();
        if let Some(now) = now {
            if now != screen {
                screen = now;
                error = attention(&launch.agent_name, pane, now.reason());
            }
            continue;
        }
        match check(herdr, &once) {
            // A start screen that opened between the two reads keeps waiting.
            Err(other @ RunnerError::NeedsAttention { .. })
                if start_screen_in_pane(herdr, pane, &launch.kind).is_none() =>
            {
                return Err(other);
            }
            Err(_) => {}
            ready => return ready,
        }
    }
}

/// The phrase [`wait_ready`] puts in its error for a pane whose agent never
/// came up. [`is_never_started`] and [`failed_to_start_reason`](super::failed_start::failed_to_start_reason) look for it.
const NEVER_STARTED: &str = "never started";

/// The phrase [`wait_detected`] puts in its error when Herdr never lists
/// an agent in a command-routed pane. [`is_never_started`] treats that
/// miss as the same class as [`wait_ready`]'s never-started timeout.
const NEVER_DETECTED: &str = "never detected";

/// Whether `error` is a never-started pane: [`wait_ready`]'s timeout, or
/// [`wait_detected`]'s command-route miss. That is the one failure class
/// retried in a fresh pane ([`prompt_dispatch`](super::prompt_dispatch) and [`start_dispatch`](super::start_dispatch)).
pub(super) fn is_never_started(error: &RunnerError) -> bool {
    matches!(
        error,
        RunnerError::Refused(message)
            if message.contains(NEVER_STARTED) || message.contains(NEVER_DETECTED)
    )
}

/// Poll `pane` after a trust dialog was seen until a later read shows the
/// dialog gone and `name` idle at its own composer again, bounded by
/// `timing.readiness` (card `20261122-b-1961a6`). Returns the fresh
/// `state_change_seq` from that read — the dialog's own keypress moved it,
/// so it, not the pre-dialog sequence, is the baseline a following
/// [`deliver_prompt_to`](super::deliver_prompt_to) must compare against. Never sends a key: the
/// dialog is a human's to answer. A blank, unreadable, or failed read
/// keeps polling (a TUI redraw between the dialog and its composer can
/// read blank); a *different* dialog or menu is returned as its own
/// [`RunnerError::NeedsAttention`] at once; a budget that ends with the
/// dialog still up (or the pane never readable) returns `dialog`, the
/// error that started the wait, unchanged.
pub(super) fn wait_for_trust_dialog_to_clear(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    kind: &str,
    timing: &Timing,
    dialog: RunnerError,
) -> Result<u64, RunnerError> {
    let start = Instant::now();
    loop {
        if !pause(&*herdr, start, timing.readiness, timing.poll) {
            return Err(dialog);
        }
        match visible(herdr, name, pane, kind) {
            Err(error @ RunnerError::NeedsAttention { .. }) if !is_trust_dialog(&error) => {
                return Err(error);
            }
            Err(_) => continue,
            Ok(text) if update_screen(&text) => continue,
            Ok(_) => {}
        }
        let fresh = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT)
            .ok()
            .and_then(|result| {
                result
                    .payload
                    .as_ref()
                    .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            });
        if let Some((state, seq)) = fresh {
            if state.is_ready_for_input() {
                return Ok(seq);
            }
        }
    }
}

/// Wait only for Herdr to notice the pane in `agent list`, in any state —
/// the weaker condition `agent rename` needs, not the full
/// `is_ready_for_input` [`wait_ready`] waits for. Python's
/// `wait_until_ready(..., require_ready=False)` (`runner.py:3328-3366`).
/// Renaming before this returns can fail with "agent target <pane> not
/// found" the moment Herdr has not yet classified a freshly run seat
/// command (A29). A timeout is [`is_never_started`], retried once in a
/// fresh pane by [`start_dispatch`](super::start_dispatch) (card `20261124-b-976ac1`).
pub(super) fn wait_detected(
    herdr: &mut impl Herdr,
    pane: &str,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let start = Instant::now();
    loop {
        if let Ok(result) = checked(herdr, argv::agent_list(), COMMAND_TIMEOUT) {
            if let Some(agents) = result
                .payload
                .as_ref()
                .and_then(|p| p["result"]["agents"].as_array())
            {
                if agents.iter().any(|a| a["pane_id"].as_str() == Some(pane)) {
                    return Ok(());
                }
            }
        }
        if !pause(&*herdr, start, timing.readiness, timing.poll) {
            return Err(RunnerError::Refused(format!(
                "Herdr {NEVER_DETECTED} an agent in pane {pane}"
            )));
        }
    }
}

/// Codex's own self-update screen clearing, a hardcoded wait independent of
/// [`Timing`] — Python's `CODEX_UPDATE_WAIT_SECONDS = 120.0`
/// (`runner.py:132`), not a per-caller tunable there either.
const CODEX_UPDATE_WAIT: Duration = Duration::from_secs(120);

/// Wait for a Codex self-update screen to clear. Python's
/// `_wait_for_codex_update` (`runner.py:3422-3429`): fail-open on a
/// diagnostic read error, since this is a secondary check inside a start
/// retry, not the dispatch's primary evidence.
fn wait_for_codex_update(herdr: &mut impl Herdr, agent: &str, pane: &str, timing: &Timing) -> bool {
    let start = Instant::now();
    loop {
        let still_updating =
            visible(herdr, agent, pane, "codex").is_ok_and(|text| update_screen(&text));
        if !still_updating {
            return true;
        }
        if !pause(&*herdr, start, CODEX_UPDATE_WAIT, timing.poll) {
            return false;
        }
    }
}

/// Retry `agent start` against a shell that has not finished coming up yet
/// — Python's `_start_agent` retry loop (`runner.py:3567-3592`):
/// "agent target pane ... is not an available shell" can race a shell
/// that simply has not accepted the pane's own `pane run` line yet. Retries
/// for `budget` (Python's `SHELL_READY_RETRY_SECONDS`, `store.shell_ready_retry()`
/// in this port), with a Codex self-update screen getting its own,
/// separately-bounded wait rather than counting against that budget.
/// `result` is the already-attempted first call; this only runs again if
/// that one failed.
pub(super) fn retry_agent_start(
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane: &str,
    timing: &Timing,
    budget: Duration,
    mut result: CommandResult,
) -> Result<CommandResult, RunnerError> {
    let start = Instant::now();
    while !result.ok() {
        let codex_updating = launch.kind == "codex"
            && matches!(result.error_code(), Some(HerdrErrorCode::AgentNotReady))
            && visible(herdr, &launch.agent_name, pane, &launch.kind)
                .is_ok_and(|text| update_screen(&text));
        if codex_updating {
            if !wait_for_codex_update(herdr, &launch.agent_name, pane, timing) {
                return Err(RunnerError::Refused(format!(
                    "Codex self-update in pane {pane} did not clear within {CODEX_UPDATE_WAIT:?}; \
                     leaving the pane open for inspection"
                )));
            }
        } else if !pause(&*herdr, start, budget, timing.poll) {
            break;
        }
        result = herdr.call(
            &argv::agent_start(
                &launch.agent_name,
                &launch.kind,
                pane,
                Some(60_000),
                &launch.native_args,
            ),
            Duration::from_secs(65),
        )?;
    }
    Ok(result)
}

/// Sequence movement, rather than a pre-existing idle/done state, is the
/// completion gate. A blocked sample must hold still for a second poll.
#[derive(Default)]
pub struct TurnGate {
    blocked_seq: Option<u64>,
}

impl TurnGate {
    /// Feed one poll's `(state, seq)` sample in; returns whether the turn
    /// should now be considered complete. A `Blocked` sample only passes on
    /// its *second* consecutive observation at the same `seq` (it must hold
    /// still); any other state passes once `seq` has moved past `baseline`
    /// and is ready for input.
    pub fn observe(&mut self, baseline: u64, state: AgentState, seq: u64) -> bool {
        if state == AgentState::Blocked {
            let settled = self.blocked_seq == Some(seq);
            self.blocked_seq = Some(seq);
            settled
        } else {
            self.blocked_seq = None;
            seq > baseline && state.is_ready_for_input()
        }
    }
}

/// [`wait_ready`], then, on a trust dialog at startup (grok's first run in
/// a repo, card `20261122-b-1961a6`), wait for a later read to show it
/// cleared. That dialog is one human keypress away from a usable agent.
/// It is never answered here. If it does not clear in time,
/// `finalize_dispatch_attempt` keeps the pane and does not record it
/// failed.
///
/// A check that times out gets one more probe ([`reprobe_once`]) first.
///
/// Card `20261204-b-5c4414`: an Antigravity pane is not ready for the
/// brief just because Herdr lists it idle — its TUI has to show the idle
/// prompt first. A trust dialog during that wait is still never answered.
fn wait_ready_or_trust_cleared(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    timing: &Timing,
    kind: &str,
) -> Result<u64, RunnerError> {
    let seq = match wait_ready_for(herdr, agent, pane, kind, timing) {
        Err(dialog) if is_trust_dialog(&dialog) => {
            wait_for_trust_dialog_to_clear(herdr, agent, pane, kind, timing, dialog)?
        }
        Err(timeout @ RunnerError::Refused(_)) => {
            reprobe_once(herdr, timing, timeout, |herdr, once| {
                wait_ready_for(herdr, agent, pane, kind, once)
            })?
        }
        other => other?,
    };
    if is_antigravity_kind(kind) {
        match wait_agy_interactive_ready(herdr, agent, pane, timing) {
            Err(dialog) if is_trust_dialog(&dialog) => {
                wait_for_trust_dialog_to_clear(herdr, agent, pane, kind, timing, dialog)?;
                wait_agy_interactive_ready(herdr, agent, pane, timing)?;
            }
            Err(timeout @ RunnerError::Refused(_)) => {
                reprobe_once(herdr, timing, timeout, |herdr, once| {
                    wait_agy_interactive_ready(herdr, agent, pane, once)
                })?
            }
            other => other?,
        }
    }
    Ok(seq)
}

/// A dispatch's whole readiness check for one pane:
/// [`wait_ready_or_trust_cleared`], then [`refuse_if_parked_on_dialog`],
/// with [`wait_at_start_screen`]'s one extension when it ends at a trust or
/// permission screen. A permission prompt seen early first gets the rest of
/// `timing.readiness`; a trust screen has already had a wait of its own.
pub(super) fn start_check<S: DispatchStore, H: Herdr>(
    store: &mut S,
    herdr: &mut H,
    launch: &PreparedLaunch,
    pane: &str,
    timing: &Timing,
    extended: &mut bool,
) -> Result<u64, RunnerError> {
    let (agent, kind) = (launch.agent_name.as_str(), launch.kind.as_str());
    let start = Instant::now();
    let ready = wait_ready_or_trust_cleared(herdr, agent, pane, timing, kind)
        .and_then(|seq| refuse_if_parked_on_dialog(herdr, agent, pane, kind).map(|()| seq));
    let error = match ready {
        Err(error) => error,
        ready => return ready,
    };
    wait_at_start_screen(
        store,
        herdr,
        launch,
        pane,
        timing,
        timing.readiness.saturating_sub(start.elapsed()),
        extended,
        error,
        |herdr, once| {
            let seq = wait_ready_for(herdr, agent, pane, kind, once)?;
            if is_antigravity_kind(kind) {
                wait_agy_interactive_ready(herdr, agent, pane, once)?;
            }
            refuse_if_parked_on_dialog(herdr, agent, pane, kind)?;
            Ok(seq)
        },
    )
}

/// [`wait_agy_interactive_ready`] for a pane outside dispatch — the
/// project Nexus that `fleet_start::launch_script_and_seed` seeds after a
/// `pane run` launch (card `20261207-b-c5c711`). Herdr lists that agent
/// idle before Antigravity's TUI accepts input, too.
pub(crate) fn wait_agy_ready_for_seed(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    timing: &Timing,
) -> Result<(), RunnerError> {
    wait_agy_interactive_ready(herdr, agent, pane, timing)
}

/// Poll until Antigravity's idle prompt is on the pane, bounded by
/// `timing.readiness`. Herdr can list the agent idle before the TUI is
/// actually ready to accept a brief (card `20261204-b-5c4414`). A dialog
/// or menu is returned at once; a blank or failed read keeps polling (a
/// TUI redraw). Never sends a key.
fn wait_agy_interactive_ready(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let start = Instant::now();
    loop {
        match visible(herdr, agent, pane, "antigravity") {
            Err(error @ RunnerError::NeedsAttention { .. }) => return Err(error),
            Ok(text) if agy_idle_prompt_visible(&text) => return Ok(()),
            Ok(_) | Err(_) => {}
        }
        if !pause(&*herdr, start, timing.readiness, timing.poll) {
            return Err(RunnerError::Refused(format!(
                "agent {agent} in pane {pane} did not become readable and ready"
            )));
        }
    }
}

/// Wait for a settled turn. A usable status file plus nonempty result is
/// the success pair; a settled turn missing either still returns the
/// Herdr `agent_status` so `--wait` can print `settled as {state}`
/// (`cli.py:3792`) before the missing-status line. A timeout with no
/// settled snapshot leaves the session open and is not completion.
///
/// The pair is Python's `live.status` plus `live.settled.state`
/// (`runner.py:2828-2856`, `cli.py:3792`): the status file the agent wrote,
/// and the raw Herdr `agent_status` observed when the turn settled. They
/// can disagree; neither field is dropped.
pub fn wait_for_result(
    herdr: &mut impl Herdr,
    task: &Dispatched,
    timeout: Duration,
    poll: Duration,
) -> Result<(Option<crate::gateway::TaskStatus>, AgentState), RunnerError> {
    let start = Instant::now();
    let mut gate = TurnGate::default();
    let mut settled: Option<AgentState> = None;
    loop {
        if let Ok(result) = checked(
            herdr,
            argv::agent_get(&task.launch.agent_name),
            COMMAND_TIMEOUT,
        ) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], &task.launch.agent_name, &task.pane))
            {
                if gate.observe(task.baseline_seq, state, seq) {
                    settled = Some(state);
                    let status = wait_status(task);
                    if let Some(status) = usable_wait_status(task, status) {
                        return Ok((Some(status), state));
                    }
                    // Python `wait_for_turn` returns `blocked` without a
                    // status file; a DONE whose result.md is empty is then
                    // nulled (`runner.py:2835-2841`). Idle/done with no
                    // status file yet keep polling, matching wait_for_turn's
                    // requirement that those labels mean READY FOR INPUT.
                    if state == AgentState::Blocked || status.is_some() {
                        return Ok((None, state));
                    }
                }
            }
        }
        if !pause(&*herdr, start, timeout, poll) {
            return match settled {
                Some(state) => Ok((usable_wait_status(task, wait_status(task)), state)),
                None => Err(RunnerError::Refused(
                    "no settled turn with usable result before timeout".into(),
                )),
            };
        }
    }
}

fn wait_status(task: &Dispatched) -> Option<crate::gateway::TaskStatus> {
    mv_state::tasks::read_status_since(&task_dir(&task.launch).join("status"), status_floor(task))
}

/// The oldest mtime a status file may carry and still be this run's.
///
/// The run's own task directory started empty, so any status in it is this
/// run's whatever its mtime says: a host clock can step back by seconds
/// between the start and the write. A directory that has since taken its
/// place may hold an earlier run's files, and there only the mtime tells.
fn status_floor(task: &Dispatched) -> SystemTime {
    if task.own_dir.is_at(&task_dir(&task.launch)) {
        SystemTime::UNIX_EPOCH
    } else {
        task.started_at
    }
}

/// Why [`wait_for_result`] came back with no usable status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoStatusReason {
    /// No status file.
    Missing,
    /// A status file older than this run's own start, in a task directory
    /// other than the one this run created.
    Stale,
    /// A status file that is unreadable or holds none of the three terminal
    /// values.
    Unrecognized,
    /// `done`, but `result.md` is missing or empty.
    NoResult,
    /// A usable status file, but the wait ended before accepting it: the
    /// turn never settled, or the file landed after the last read.
    NotAccepted,
}

/// Look again at a finished wait's status file to name why it was unusable.
pub fn no_status_reason(task: &Dispatched) -> NoStatusReason {
    use mv_state::tasks::StatusRead;

    let path = task_dir(&task.launch).join("status");
    if mv_state::tasks::status_predates_run(&path, status_floor(task)) {
        return NoStatusReason::Stale;
    }
    match mv_state::tasks::read_status_verbose(&path) {
        StatusRead::Absent if fs::symlink_metadata(&path).is_err() => NoStatusReason::Missing,
        StatusRead::Absent | StatusRead::Unrecognized(_) => NoStatusReason::Unrecognized,
        StatusRead::Terminal(status) if usable_wait_status(task, Some(status)).is_none() => {
            NoStatusReason::NoResult
        }
        StatusRead::Terminal(_) => NoStatusReason::NotAccepted,
    }
}

/// Python `_usable_result` (`tasks.py:744-747`) is applied only to DONE:
/// a blocked/failed status file stands on its own. DONE also needs a
/// nonempty result.md, otherwise `live.status` is cleared to None. The
/// result is found the way sweep and tasks find it, nested copy included.
fn usable_wait_status(
    task: &Dispatched,
    status: Option<crate::gateway::TaskStatus>,
) -> Option<crate::gateway::TaskStatus> {
    let status = status?;
    if status == crate::gateway::TaskStatus::Done
        && !mv_state::tasks::has_usable_result(&task.launch.cwd, &task.launch.task_id)
    {
        return None;
    }
    Some(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::runner::failed_start::FAILED_START_PANE_FILE;
    #[cfg(unix)]
    use crate::runner::orchestration::dispatch;
    use crate::runner::platform::parse_loadavg;
    #[cfg(unix)]
    use crate::runner::screens::StartScreen;
    #[cfg(unix)]
    use crate::runner::test_support::{
        agy_fixture, assert_interrupted, evidence, seed_agy_settings, trust_clear_timing,
        InterruptAfter, AGY_TRUST, GROK_APPROVAL, START_SCREENS,
    };
    use crate::runner::test_support::{fixture, timing, Fake, Sandbox, Store, CODEX_APPROVAL};
    use mv_herdr::argv::HerdrCommand;
    use serde_json::json;
    #[cfg(unix)]
    use std::fs::File;

    /// A wait loop ignores failed calls, so it has to see the interrupt
    /// itself. The 10-minute budget only runs out if it does not.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn an_interrupt_ends_a_readiness_wait_at_once() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        let mut herdr = InterruptAfter::new(&store, fake, ("pane", "read"));
        let slow = Timing {
            readiness: Duration::from_secs(600),
            prompt: Duration::from_secs(600),
            poll: Duration::from_secs(600),
        };
        let start = Instant::now();
        let error = dispatch(&mut store, &mut herdr, "w52:p1", &slow).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(300));
        let pane = store.panes[0].1.clone();
        assert_interrupted(&store, &error, &pane);
    }

    /// Card `20261225-b-d9cf34`: an agent that comes up just after the
    /// readiness deadline is found by the one re-probe, in the pane it
    /// already had, and the dispatch is recorded started.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_slow_start_that_comes_up_just_after_the_deadline_is_recorded_started() {
        // Revert mutation: drop the `reprobe_once` arm in
        // `wait_ready_or_trust_cleared`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        // `timing()`'s zero budget allows one probe, which misses.
        fake.ready_after_lists = Some(1);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.started, ["example-builder"]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(fake.called("pane", "split").len(), 1);
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert_eq!(task.pane, store.panes[0].1);
        assert!(evidence(&store, "failed-to-start").is_none());
        assert_eq!(store.released, 0);
    }

    /// Card `20261225-b-d9cf34`: the re-probe is a single one. An agent that
    /// needs a third look is still `not-ready-timeout`, never prompted.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_start_still_not_ready_at_the_re_probe_fails_as_before() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        fake.ready_after_lists = Some(2);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("did not become readable and ready"),
            "{error}"
        );
        assert!(store.started.is_empty());
        assert!(fake.called("agent", "prompt").is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "not-ready-timeout");
        assert!(evidence(&store, "failed-to-start").is_some());
        assert!(task_dir(&store.launch)
            .join(FAILED_START_PANE_FILE)
            .is_file());
    }

    /// Listed idle in `w1:p1` when `listed`, but its screen never shows a
    /// composer. Keeps when each call was made. Interrupted for good once
    /// `interrupt_at` has passed.
    struct NeverUpFake {
        listed: bool,
        interrupt_at: Option<Instant>,
        calls: Vec<(String, Instant)>,
    }
    impl NeverUpFake {
        fn new(listed: bool) -> Self {
            Self {
                listed,
                interrupt_at: None,
                calls: Vec::new(),
            }
        }
        /// The `group action` of every call.
        fn made(&self) -> Vec<&str> {
            self.calls.iter().map(|(call, _)| call.as_str()).collect()
        }
    }
    impl Herdr for NeverUpFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let call = command.argv[1..3].join(" ");
            let (stdout, payload) = match call.as_str() {
                "pane read" => ("Starting Antigravity...", None),
                "agent list" if self.listed => (
                    "",
                    Some(json!({"result": {"agents": [{
                        "name": "demo",
                        "pane_id": "w1:p1",
                        "agent_status": "idle",
                        "state_change_seq": 1,
                    }]}})),
                ),
                "agent list" => ("", Some(json!({"result": {"agents": []}}))),
                other => panic!("unexpected call {other:?}"),
            };
            self.calls.push((call, Instant::now()));
            Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: stdout.into(),
                stderr: String::new(),
                payload,
                protocol_error: None,
            })
        }

        fn interrupted(&self) -> bool {
            self.interrupt_at.is_some_and(|at| Instant::now() >= at)
        }
    }

    /// The re-probe waits out one poll and then looks once, whichever check
    /// it repeats. `timing()`'s zero poll cannot tell that from a check that
    /// looks at once, waits, and looks again.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_re_probe_waits_one_poll_and_then_looks_once() {
        // Revert mutation: `readiness: timing.poll` in `reprobe_once`, or no
        // `pause` there.
        let polled = Timing {
            poll: Duration::from_millis(50),
            ..timing()
        };

        let mut fake = NeverUpFake::new(false);
        wait_ready_or_trust_cleared(&mut fake, "demo", "w1:p1", &polled, "codex").unwrap_err();
        assert_eq!(
            fake.made(),
            ["pane read", "agent list", "pane read", "agent list"]
        );
        assert!(fake.calls[2].1 - fake.calls[1].1 >= polled.poll);

        // The first two calls are the readiness wait, which succeeds.
        let mut fake = NeverUpFake::new(true);
        wait_ready_or_trust_cleared(&mut fake, "demo", "w1:p1", &polled, "antigravity")
            .unwrap_err();
        assert_eq!(
            fake.made(),
            ["pane read", "agent list", "pane read", "pane read"]
        );
        assert!(fake.calls[3].1 - fake.calls[2].1 >= polled.poll);

        // Detection: a pane that needs a third look is given up on for a
        // fresh one.
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper".into());
        fake.command_route = true;
        fake.claude_detect_delay = 2;
        dispatch(&mut store, &mut fake, "w52:p1", &polled).unwrap();
        assert_eq!(fake.called("pane", "split").len(), 2);
    }

    /// An interrupt that arrives while a start check sleeps between two
    /// probes ends it there, in its own loop (a long budget) and in the
    /// re-probe after it (none). The 10-minute poll only runs out if the
    /// sleep does not notice.
    #[test]
    fn an_interrupt_during_a_start_check_ends_its_sleep_without_another_probe() {
        // Revert mutation: one `thread::sleep` of the whole poll in `pause`,
        // or no `interrupted` check in `reprobe_once`.
        let long = Duration::from_secs(600);
        for readiness in [long, Duration::ZERO] {
            let slow = Timing {
                readiness,
                prompt: Duration::ZERO,
                poll: long,
            };
            let start = Instant::now();
            let interrupted = |listed| NeverUpFake {
                interrupt_at: Some(Instant::now() + Duration::from_millis(250)),
                ..NeverUpFake::new(listed)
            };

            let mut fake = interrupted(false);
            let error = wait_ready_or_trust_cleared(&mut fake, "demo", "w1:p1", &slow, "codex")
                .unwrap_err();
            assert!(is_never_started(&error), "{error}");
            assert_eq!(fake.made(), ["pane read", "agent list"], "{readiness:?}");

            let mut fake = interrupted(true);
            wait_ready_or_trust_cleared(&mut fake, "demo", "w1:p1", &slow, "antigravity")
                .unwrap_err();
            assert_eq!(
                fake.made(),
                ["pane read", "agent list", "pane read"],
                "{readiness:?}"
            );

            let mut fake = interrupted(false);
            let error = wait_detected(&mut fake, "w1:p1", &slow)
                .or_else(|timeout| {
                    reprobe_once(&mut fake, &slow, timeout, |herdr, once| {
                        wait_detected(herdr, "w1:p1", once)
                    })
                })
                .unwrap_err();
            assert!(is_never_started(&error), "{error}");
            assert_eq!(fake.made(), ["agent list"], "{readiness:?}");

            assert!(start.elapsed() < Duration::from_secs(300), "{readiness:?}");
        }
    }

    /// Card `20261225-b-d9cf34`: a command-routed pane Herdr detects just
    /// after the deadline keeps its agent instead of being closed for a
    /// fresh one.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_command_route_pane_detected_just_after_the_deadline_is_kept() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper".into());
        fake.command_route = true;
        fake.claude_detect_delay = 1;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.started, ["example-builder"]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(fake.called("pane", "split").len(), 1);
        assert!(fake.called("pane", "close").is_empty());
    }

    /// Card `20261225-b-d9cf34`: an `agent start` that ran out of time gets
    /// one re-probe. An agent ready by then is prompted in the pane it has;
    /// one that needs a second look fails with the start's own error.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn an_agent_start_timeout_gets_a_single_re_probe() {
        // Revert mutation: drop the `reprobe_once` return in
        // `start_agent_in_pane`.
        for code in ["agent_not_ready", "timeout"] {
            for (misses, starts) in [(0, true), (1, false)] {
                let (_sandbox, mut store, mut fake) = fixture();
                fake.start_not_ready = true;
                fake.start_error_code = code;
                fake.never_ready = true;
                fake.ready_after_lists = Some(misses);
                let result = dispatch(&mut store, &mut fake, "w52:p1", &timing());
                assert_eq!(result.is_ok(), starts, "{code} after {misses} misses");
                assert_eq!(fake.called("agent", "prompt").len(), usize::from(starts));
                assert_eq!(store.started.len(), usize::from(starts));
                assert_eq!(store.failed_to_start.len(), usize::from(!starts));
                assert_eq!(fake.called("pane", "split").len(), 1);
                if let Err(error) = result {
                    assert!(error.to_string().contains("startup dialog"), "{error}");
                }
            }
        }
    }

    /// Long enough that only a screen that never clears reaches its end.
    const LONG_SCREEN_WAIT: Duration = Duration::from_secs(30);
    #[cfg(unix)]
    const SHORT_SCREEN_WAIT: Duration = Duration::from_millis(30);

    /// [`fixture`] for a `kind` agent whose pane opens on `screen`.
    fn start_screen_fixture(
        kind: &str,
        screen: &'static str,
        wait: Duration,
    ) -> (Sandbox, Store, Fake) {
        let (sandbox, mut store, mut fake) = fixture();
        store.launch.kind = kind.into();
        store.screen_wait = wait;
        fake.banner = Some(screen);
        // Claude is only ever launched through an account command.
        if kind == "claude" {
            store.launch.command = Some("wrapper".into());
            fake.command_route = true;
        }
        (sandbox, store, fake)
    }

    #[cfg(unix)]
    fn waiting_reports(store: &Store) -> Vec<&String> {
        store
            .warnings
            .iter()
            .filter(|warning| warning.contains("waiting at "))
            .collect()
    }

    /// The start wait is zero here, so only the extension can see the
    /// screen clear.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_start_screen_cleared_in_the_extension_is_recorded_started() {
        // Revert mutation: return `error` at once from `wait_at_start_screen`.
        for (kind, text, screen) in START_SCREENS {
            let (_sandbox, mut store, mut fake) =
                start_screen_fixture(kind, text, LONG_SCREEN_WAIT);
            fake.trust_clears_after_reads = Some(4);
            let task = dispatch(&mut store, &mut fake, "w52:p1", &timing())
                .unwrap_or_else(|error| panic!("{kind} {screen:?}: {error}"));
            assert_eq!(store.started, ["example-builder"], "{kind} {screen:?}");
            assert!(store.failed_to_start.is_empty(), "{kind} {screen:?}");
            let reports = waiting_reports(&store);
            assert_eq!(reports.len(), 1, "{kind} {screen:?}: {reports:?}");
            assert!(
                reports[0].contains(&format!(
                    "waiting at {} in pane {}",
                    screen.name(),
                    task.pane
                )),
                "{reports:?}"
            );
            assert_eq!(fake.called("pane", "split").len(), 1);
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert!(fake.called("agent", "send-keys").is_empty());
        }
    }

    /// Still up after the one extension: a permission prompt is recorded
    /// failed and a trust screen is left awaiting, both as before, with the
    /// screen in the evidence and no key ever sent.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_start_screen_still_up_after_the_extension_fails_as_before() {
        for (kind, text, screen) in START_SCREENS {
            let (_sandbox, mut store, mut fake) =
                start_screen_fixture(kind, text, SHORT_SCREEN_WAIT);
            let began = Instant::now();
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(began.elapsed() >= SHORT_SCREEN_WAIT, "{kind} {screen:?}");
            assert_eq!(waiting_reports(&store).len(), 1, "{kind} {screen:?}");
            assert!(store.started.is_empty());
            assert!(fake.called("agent", "prompt").is_empty());
            assert!(fake.called("agent", "send-keys").is_empty());
            assert!(fake.called("pane", "close").is_empty());
            let reason = if *screen == StartScreen::FolderTrust {
                assert!(is_trust_dialog(&error), "{kind}: {error}");
                assert!(store.failed_to_start.is_empty(), "{kind}");
                "needs-attention:trust-dialog"
            } else {
                assert_eq!(store.failed_to_start.len(), 1, "{kind}");
                assert_eq!(store.failed_to_start[0].2, "needs-attention", "{kind}");
                "needs-attention"
            };
            let evidence = evidence(&store, "failed-to-start").expect("evidence is written");
            assert!(
                evidence.starts_with(&format!("reason: {reason}\n")),
                "{evidence}"
            );
            let shown = text.lines().find(|line| !line.trim().is_empty()).unwrap();
            assert!(evidence.contains(shown.trim()), "{evidence}");
        }
    }

    /// `start_screen_wait_seconds = 0`: a permission prompt fails at once.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn no_extension_configured_fails_a_permission_prompt_at_once() {
        let (_sandbox, mut store, mut fake) =
            start_screen_fixture("codex", CODEX_APPROVAL, Duration::ZERO);
        // It would clear a few reads later: nothing may wait for that.
        fake.trust_clears_after_reads = Some(3);
        let patient = Timing {
            readiness: LONG_SCREEN_WAIT,
            ..timing()
        };
        dispatch(&mut store, &mut fake, "w52:p1", &patient).unwrap_err();
        assert!(waiting_reports(&store).is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
    }

    /// A permission prompt answered inside the ordinary start wait needs no
    /// extension, so none is reported.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_permission_prompt_is_still_starting_for_the_rest_of_the_start_wait() {
        let (_sandbox, mut store, mut fake) =
            start_screen_fixture("codex", CODEX_APPROVAL, SHORT_SCREEN_WAIT);
        fake.trust_clears_after_reads = Some(4);
        let patient = Timing {
            readiness: LONG_SCREEN_WAIT,
            ..timing()
        };
        dispatch(&mut store, &mut fake, "w52:p1", &patient).unwrap();
        assert_eq!(store.started, ["example-builder"]);
        assert!(waiting_reports(&store).is_empty());
    }

    /// The re-probe comes first, then the one extension: an `agent start`
    /// that failed at a screen is given it, and a dispatch gets only one.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn an_agent_start_that_ends_at_a_start_screen_gets_the_one_extension() {
        for (code, clears) in [
            ("agent_not_ready", true),
            ("agent_blocked", true),
            ("agent_not_ready", false),
        ] {
            let wait = if clears {
                LONG_SCREEN_WAIT
            } else {
                SHORT_SCREEN_WAIT
            };
            let (_sandbox, mut store, mut fake) = start_screen_fixture("grok", GROK_APPROVAL, wait);
            fake.start_not_ready = true;
            fake.start_error_code = code;
            fake.trust_clears_after_reads = clears.then_some(6);
            let result = dispatch(&mut store, &mut fake, "w52:p1", &timing());
            assert_eq!(result.is_ok(), clears, "{code}");
            assert_eq!(waiting_reports(&store).len(), 1, "{code}");
            assert_eq!(store.failed_to_start.len(), usize::from(!clears), "{code}");
        }
    }

    /// The extension is one per dispatch: a caller that has spent it gets
    /// its error back without another look at the pane.
    #[test]
    fn a_spent_extension_is_never_given_again() {
        let (_sandbox, mut store, mut fake) =
            start_screen_fixture("codex", CODEX_APPROVAL, LONG_SCREEN_WAIT);
        let launch = store.launch.clone();
        let mut extended = true;
        let result: Result<(), RunnerError> = wait_at_start_screen(
            &mut store,
            &mut fake,
            &launch,
            "w52:p1",
            &timing(),
            Duration::ZERO,
            &mut extended,
            RunnerError::Refused("first error".into()),
            |_, _| Ok(()),
        );
        assert!(result.unwrap_err().to_string().contains("first error"));
        assert!(fake.calls.is_empty());
        assert!(store.warnings.is_empty());
    }

    /// Card `20261122-b-b8c4b7`: readiness and prompt budgets stretch with
    /// an injected load per CPU, never below 1x or above the cap, and the
    /// poll interval is left alone. The real host load is never read here.
    #[test]
    fn readiness_budgets_scale_with_an_injected_host_load() {
        let base = Timing::default();
        let idle = base.scaled_for_load(Some(0.4));
        assert_eq!(idle.readiness, Duration::from_secs(120));
        assert_eq!(idle.prompt, Duration::from_secs(120));
        let busy = base.scaled_for_load(Some(2.0));
        assert_eq!(busy.readiness, Duration::from_secs(240));
        assert_eq!(busy.prompt, Duration::from_secs(240));
        assert_eq!(busy.poll, base.poll);
        let swamped = base.scaled_for_load(Some(18.0));
        assert_eq!(swamped.readiness, Duration::from_secs(360));
        assert_eq!(swamped.prompt, Duration::from_secs(360));
        assert_eq!(load_multiplier(None), 1.0);
        assert_eq!(load_multiplier(Some(f64::NAN)), 1.0);
        assert_eq!(load_multiplier(Some(f64::INFINITY)), 1.0);
        assert_eq!(load_multiplier(Some(1.5)), 1.5);
        assert_eq!(parse_loadavg("{ 18.40 17.02 15.90 }\n"), Some(18.40));
        assert_eq!(parse_loadavg("0.52 0.58 0.59 1/389 12345\n"), Some(0.52));
        assert_eq!(parse_loadavg(""), None);
    }

    #[cfg(unix)]
    fn set_status_mtime(task: &Dispatched, modified: SystemTime) {
        File::options()
            .write(true)
            .open(task_dir(&task.launch).join("status"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// Puts another directory where this run's task directory was, the way
    /// a removed and recreated one would look.
    #[cfg(unix)]
    fn replace_task_dir(task: &Dispatched) {
        let dir = task_dir(&task.launch);
        fs::rename(&dir, dir.with_file_name("moved-away")).unwrap();
        fs::create_dir(&dir).unwrap();
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_status_stamped_before_the_start_in_this_run_s_own_task_dir_is_accepted() {
        // Revert mutation: make status_floor always return started_at.
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let dir = task_dir(&task.launch);
        fs::write(dir.join("result.md"), "findings\n").unwrap();
        for (text, status) in [
            ("done\n", crate::gateway::TaskStatus::Done),
            ("blocked\n", crate::gateway::TaskStatus::Blocked),
            ("failed\n", crate::gateway::TaskStatus::Failed),
        ] {
            fs::write(dir.join("status"), text).unwrap();
            set_status_mtime(&task, task.started_at - Duration::from_secs(10));
            assert_eq!(
                wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
                (Some(status), AgentState::Done),
                "a clock step back must not drop this run's own status"
            );
            assert_eq!(no_status_reason(&task), NoStatusReason::NotAccepted);
        }
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_status_file_older_than_this_run_s_start_is_not_mistaken_for_this_run_s_result() {
        // Revert mutation: make status_floor always return UNIX_EPOCH.
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        // The task directory is no longer the one this run created, so it
        // may hold a previous occupant's status/result pair, and only the
        // mtime can tell.
        replace_task_dir(&task);
        let dir = task_dir(&task.launch);
        fs::write(dir.join("status"), "done\n").unwrap();
        fs::write(dir.join("result.md"), "stale result from a previous run\n").unwrap();
        set_status_mtime(&task, task.started_at - Duration::from_secs(10));
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (None, AgentState::Done),
            "a status file older than this run's start is not this run's Done; Herdr's settled state is still kept"
        );
        assert_eq!(no_status_reason(&task), NoStatusReason::Stale);

        // A status file written at or after the run's own start is this
        // run's own result and must be honored.
        set_status_mtime(&task, task.started_at);
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (Some(crate::gateway::TaskStatus::Done), AgentState::Done)
        );
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn no_status_reason_names_what_is_wrong_with_the_status_file() {
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let status_path = task_dir(&task.launch).join("status");
        let result_path = task_dir(&task.launch).join("result.md");

        fs::write(&status_path, "done\n").unwrap();
        fs::write(&result_path, "findings\n").unwrap();
        assert_eq!(no_status_reason(&task), NoStatusReason::NotAccepted);

        fs::write(&result_path, " \n").unwrap();
        assert_eq!(no_status_reason(&task), NoStatusReason::NoResult);
        fs::remove_file(&result_path).unwrap();
        assert_eq!(no_status_reason(&task), NoStatusReason::NoResult);

        fs::write(&status_path, "donedone\n").unwrap();
        assert_eq!(no_status_reason(&task), NoStatusReason::Unrecognized);
        fs::write(&status_path, b"\xff\xfe").unwrap();
        assert_eq!(no_status_reason(&task), NoStatusReason::Unrecognized);

        set_status_mtime(&task, task.started_at - Duration::from_secs(10));
        assert_eq!(no_status_reason(&task), NoStatusReason::Unrecognized);

        replace_task_dir(&task);
        fs::write(&status_path, "done\n").unwrap();
        set_status_mtime(&task, task.started_at - Duration::from_secs(10));
        assert_eq!(no_status_reason(&task), NoStatusReason::Stale);

        fs::remove_file(&status_path).unwrap();
        assert_eq!(no_status_reason(&task), NoStatusReason::Missing);
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_done_agent_without_status_or_nonempty_result_is_not_success() {
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        for status in ["running", "done"] {
            fs::write(task_dir(&task.launch).join("status"), status).unwrap();
            fs::write(task_dir(&task.launch).join("result.md"), " \n").unwrap();
            assert_eq!(
                wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
                (None, AgentState::Done),
                "Python's --wait report keeps live.settled.state when the status/result pair is unusable"
            );
        }
        fs::remove_file(task_dir(&task.launch).join("status")).unwrap();
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (None, AgentState::Done),
            "a settled turn with no status file must still return Herdr agent_status"
        );
        assert!(fake.called("pane", "close").is_empty());
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_done_status_and_result_both_left_nested_are_accepted() {
        // Revert mutation: read only the canonical result in usable_wait_status.
        let (_sandbox, mut store, mut fake) = fixture();
        let mut task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        // The fake agent already wrote both canonical files in the fixture's
        // lane, so wait on a lane that holds neither.
        let lane = mv_core::test_support::private_tempdir();
        task.launch.cwd = lane.path().to_path_buf();
        let dir = task_dir(&task.launch);
        let nested = dir.join(".multiverse/tasks").join(&task.launch.task_id);
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("status"), "done\n").unwrap();
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (None, AgentState::Done),
            "a nested done still needs a result"
        );
        assert_eq!(no_status_reason(&task), NoStatusReason::NoResult);

        fs::write(nested.join("result.md"), "findings\n").unwrap();
        assert!(!dir.join("status").exists());
        assert!(!dir.join("result.md").exists());
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (Some(crate::gateway::TaskStatus::Done), AgentState::Done)
        );

        fs::write(dir.join("result.md"), " \n").unwrap();
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (None, AgentState::Done),
            "an empty canonical result still wins over the nested copy"
        );
    }

    #[test]
    fn turn_gate_requires_movement_and_stable_blocked_samples() {
        let mut gate = TurnGate::default();
        assert!(!gate.observe(4, AgentState::Done, 4));
        assert!(!gate.observe(4, AgentState::Working, 5));
        assert!(!gate.observe(4, AgentState::Unknown, 6));
        assert!(gate.observe(4, AgentState::Idle, 7));
        assert!(gate.observe(4, AgentState::Done, 7));
        assert!(!gate.observe(4, AgentState::Blocked, 8));
        assert!(!gate.observe(4, AgentState::Blocked, 9));
        assert!(gate.observe(4, AgentState::Blocked, 9));
        assert!(!gate.observe(4, AgentState::Working, 10));
        assert!(!gate.observe(4, AgentState::Blocked, 9));
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn agent_start_retries_a_not_yet_ready_shell_then_succeeds() {
        // Finding 9: `agent target pane ... is not an available shell` can
        // race a shell that has not finished coming up; retry rather than
        // fail the dispatch on the first miss.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.start_failures = 1;
        store.shell_retry = Duration::from_millis(200);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "start").len(), 2);
        assert!(fake.called("pane", "close").is_empty());
        assert_eq!(store.started, ["example-builder"]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(task.launch.agent_name, "example-builder");
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn agent_start_retry_exhausted_still_fails_the_dispatch() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.start_failures = usize::MAX;
        // Room for a second attempt also when a busy host stops this thread.
        store.shell_retry = Duration::from_secs(1);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("not an available shell"));
        assert!(fake.called("agent", "start").len() >= 2);
        assert_eq!(fake.called("pane", "close").len(), 1);
        assert_eq!(store.failed_to_start.len(), 1);
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn agy_startup_footer_does_not_bypass_a_trust_dialog() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.banner = Some(
            "Do you trust the contents of this project?\n\n\
             > Yes, I trust this folder\n  No, I don't trust this folder\n\n\
             ? for shortcuts\nAuto mode\n",
        );
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(store.started.is_empty());
        assert!(store.failed_to_start.is_empty());
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn an_agy_trust_dialog_sends_no_keys_and_does_not_deliver() {
        let (sandbox, mut store, mut fake) = agy_fixture();
        let root = fs::canonicalize(&store.launch.project_root).unwrap();
        seed_agy_settings(&sandbox, json!([root]));
        fake.banner = Some(AGY_TRUST);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(store.started.is_empty());
        assert!(store.failed_to_start.is_empty());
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

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn an_agy_dispatch_waits_for_the_idle_prompt_before_the_first_brief() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_ready_after_reads = Some(1);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &trust_clear_timing()).unwrap();
        let prompt_at = fake
            .calls
            .iter()
            .position(|c| c.argv[1] == "agent" && c.argv[2] == "prompt")
            .expect("the brief is delivered once the idle prompt appears");
        let reads_before = fake.calls[..prompt_at]
            .iter()
            .filter(|c| c.argv[1] == "pane" && c.argv[2] == "read")
            .count();
        assert!(
            reads_before >= 2,
            "must poll past the starting-up screen before sending: {reads_before} reads"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
    }
}
