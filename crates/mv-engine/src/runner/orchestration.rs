//! The dispatch itself: prepare the lane, reserve the seat, open the pane, start
//! the agent, and hand over to the prompt.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use mv_herdr::argv::{self, HerdrCommand};
use mv_herdr::envelope::{pane_id_from, CommandResult, HerdrErrorCode};

use super::access::{
    apply_codex_worktree_permissions, prepare_dispatch_hub_mail, resolve_dispatch_hub_root,
    trust_launch_directories, TentativeTrust,
};
use super::delivery::deliver_prompt;
use super::failed_start::{
    capture_failed_to_start_evidence, finalize_dispatch_attempt, or_interrupted, StartProgress,
};
use super::guards::{
    install_lane_guard, lane_guard_dir, lane_guard_setup_line, write_lane_herdr_proxy,
    write_ssh_guard, LANE_HERDR_FILE,
};
use super::pane_layout::{
    crowding_warning, equalize, equalize_columns, placement, rectangles, Placement,
};
use super::platform::{
    command_launch_line_with_cd, command_words, environment_setup_line, native_launch_line,
    native_program, pane_label, pane_run_checked, quote, refuse_unsupported_start, task_dir,
    write_brief, write_launch_script, OwnTaskDir,
};
use super::screens::{attention, visible};
use super::waits::{
    is_never_started, reprobe_once, retry_agent_start, start_check, wait_at_start_screen,
    wait_detected, wait_ready_for, Timing,
};
use super::{
    checked, reader_sandbox, DispatchStore, Dispatched, Herdr, Interrupt, PreparedLaunch,
    RunnerError, COMMAND_TIMEOUT,
};
use crate::input_line;

/// A dispatch's Herdr while its signals are held: once `interrupt` is set,
/// every call fails with [`RunnerError::Interrupted`]. Cleanup uses the
/// wrapped Herdr directly.
struct Watched<'a, H> {
    herdr: &'a mut H,
    interrupt: &'a Interrupt,
}

impl<H: Herdr> Herdr for Watched<'_, H> {
    fn call(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
    ) -> Result<CommandResult, RunnerError> {
        self.interrupt.check()?;
        if opens_or_closes(command) {
            return self.herdr.call(command, timeout);
        }
        self.herdr.call_until(command, timeout, self.interrupt)
    }

    fn interrupted(&self) -> bool {
        // The wrapped Herdr may report an interrupt of its own.
        self.interrupt.is_set() || self.herdr.interrupted()
    }
}

/// Whether `command` opens or closes a pane or workspace. Such a call is
/// never abandoned halfway: its reply is the only thing that says what
/// there is to clean up.
fn opens_or_closes(command: &HerdrCommand) -> bool {
    matches!(
        (
            command.argv.get(1).map(String::as_str),
            command.argv.get(2).map(String::as_str),
        ),
        (Some("pane"), Some("split" | "close")) | (Some("workspace"), Some("create" | "close"))
    )
}

fn validate(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    if !mv_state::paths::is_valid_task_id(&launch.task_id) || launch.agent_name.trim().is_empty() {
        return Err(RunnerError::Refused("invalid task id or agent name".into()));
    }
    if ![
        "nexus",
        "scout",
        "builder",
        "archivist",
        "critic",
        "seer",
        "council",
        "artisan",
        "watcher",
    ]
    .contains(&launch.role.as_str())
    {
        return Err(RunnerError::Refused(
            "launch requires a current role name".into(),
        ));
    }
    if !launch.cwd.is_absolute() || !launch.project_root.is_absolute() {
        return Err(RunnerError::Refused("launch paths must be absolute".into()));
    }
    if launch.kind == "claude"
        && launch
            .command
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(RunnerError::Refused(
            "Claude requires an account command wrapper".into(),
        ));
    }
    if launch.clear_auth.iter().any(|name| {
        name.is_empty()
            || name.as_bytes()[0].is_ascii_digit()
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    }) {
        return Err(RunnerError::Refused("invalid auth variable name".into()));
    }
    if let Some(command) = &launch.command {
        command_words(command)?;
    }
    Ok(())
}

/// Whether [`start_dispatch`] should take the fleet lock itself.
///
/// [`FleetLock::Acquire`] is the ordinary single-dispatch path: take the
/// lock, recheck admission, reserve the seat and open the pane, then drop
/// the lock before the agent starts.
/// [`FleetLock::AlreadyHeld`] is Python's `DispatchRunner(config=None)`
/// (`council.py:591-606`): the caller already holds `_fleet_lock` and has
/// already run the batch-level cap/capacity checks, so a second acquire
/// would be thread-local-reentrant (`held: None`) and would *not* drop the
/// caller's lock before the prompt — the defect critic-grok3 row 4 names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetLock {
    /// Ordinary single-dispatch path: take the fleet lock, recheck
    /// admission, reserve, then drop the lock before the agent starts.
    Acquire,
    /// The caller already holds the fleet lock and has already run the
    /// batch-level cap/capacity checks; do not acquire or drop it here.
    AlreadyHeld,
}

/// A dispatch that holds its seat but whose agent has not started: its
/// `event=dispatch` line is recorded, so every other admission counts it
/// and keeps clear of its agent name, and its pane is open.
/// [`launch_reserved`] starts the agent, or records the failure that
/// releases the reservation.
pub struct ReservedDispatch(StartedDispatch);

impl ReservedDispatch {
    /// The pane of the workspace this dispatch opened for itself
    /// ([`PanePlacement::NewWorkspace`]), if it did. Until the dispatch has
    /// its prompt, a failure closes that whole workspace, so nothing else
    /// may be placed beside this pane.
    pub fn own_workspace_pane(&self) -> Option<&str> {
        self.0.workspace.as_ref().map(|_| self.0.pane.as_str())
    }
}

/// Agent started and countable, but not yet prompted — the state Python
/// has once `_start_agent` returns and `_fleet_lock` has released
/// (`runner.py:2724-2731`).
pub struct StartedDispatch {
    launch: PreparedLaunch,
    pane: String,
    brief: PathBuf,
    started_at: SystemTime,
    own_dir: OwnTaskDir,
    /// Where the dispatch's pane was placed, kept so a never-started
    /// retry ([`prompt_dispatch`]) can place its fresh pane the same way.
    placement: PanePlacement,
    /// The workspace [`PanePlacement::NewWorkspace`] opened for this
    /// dispatch, if any: still owned by it, so a failed prompt closes it
    /// with its pane.
    workspace: Option<String>,
    /// Whether this dispatch has used its one [`wait_at_start_screen`]
    /// extension.
    screen_extended: bool,
    /// Set once a held signal arrived ([`DispatchStore::hold_interrupts`]).
    interrupt: Interrupt,
}

/// Where [`start_dispatch_at`] opens a dispatch's pane.
///
/// A live dispatch is always [`PanePlacement::Beside`] the caller's own
/// pane (`HERDR_PANE_ID`), refused when that is empty. A drained queue
/// ticket (card `20261208-b-b9ced6`, `mv_engine::queue::drain`) has no
/// caller pane: it opens beside a live pane of its project, or, when the
/// project has none, in a fresh workspace of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanePlacement {
    /// Split a pane in this pane's own tab — never a new tab — then
    /// re-balance the worker columns there.
    Beside(String),
    /// Create a workspace with this label, rooted at the launch's working
    /// directory, and run the dispatch in its root pane.
    NewWorkspace { label: String },
}

/// Start one already-planned dispatch. The caller supplies the current pane
/// explicitly (normally HERDR_PANE_ID), so tests cannot inherit a live pane.
pub fn dispatch(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    current_pane: &str,
    timing: &Timing,
) -> Result<Dispatched, RunnerError> {
    let started = start_dispatch(store, herdr, current_pane, timing, FleetLock::Acquire)?;
    prompt_dispatch(store, herdr, started, timing)
}

/// Pane creation and agent start, up through the moment the new agent is
/// countable. A lock this call itself acquires covers only the reservation
/// ([`reserve_dispatch_at`]), never the agent start; it does not acquire
/// (and therefore cannot drop) a lock the caller still holds.
///
/// A command-routed seat whose pane Herdr never detects (`wait_detected`)
/// is retried once in a fresh pane ([`launch_reserved`]). A second miss
/// fails with `reason=never-started`. Other start errors (a bad command, a
/// spawn failure) are not retried.
pub fn start_dispatch(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    current_pane: &str,
    timing: &Timing,
    lock: FleetLock,
) -> Result<StartedDispatch, RunnerError> {
    start_dispatch_at(
        store,
        herdr,
        &PanePlacement::Beside(current_pane.to_owned()),
        timing,
        lock,
    )
}

/// [`start_dispatch`], with the pane opened at `placement`:
/// [`reserve_dispatch_at`], then [`launch_reserved`].
pub fn start_dispatch_at(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    placement: &PanePlacement,
    timing: &Timing,
    lock: FleetLock,
) -> Result<StartedDispatch, RunnerError> {
    let reserved = reserve_dispatch_at(store, herdr, placement, lock)?;
    launch_reserved(store, herdr, reserved, timing, lock)
}

/// A lane [`prepare_lane`] made ready, before anything records it.
struct PreparedLane {
    launch: PreparedLaunch,
    brief: PathBuf,
    own_dir: OwnTaskDir,
    sandboxed: bool,
}

/// Create the lane and write its brief and launch id, under the project
/// lock.
fn prepare_lane(store: &mut impl DispatchStore) -> Result<PreparedLane, RunnerError> {
    let (mut launch, brief, own_dir, sandboxed) = {
        let _project = store.lock_project()?;
        let launch = store.prepare()?;
        validate(&launch)?;
        // A sandbox that cannot start refuses here, before any task
        // file, record or pane exists.
        let sandboxed = reader_sandbox::prepare(store.reader_sandbox(), &launch, None)?.is_some();
        let (brief, own_dir) = write_brief(&launch)?;
        store.lane_prepared(&launch)?;
        (launch, brief, own_dir, sandboxed)
    };
    launch
        .environment
        .retain(|(key, _)| key != "MULTIVERSE_TASK_ID" && key != "MULTIVERSE_PROJECT");
    launch.environment.extend([
        ("MULTIVERSE_TASK_ID".into(), launch.task_id.clone()),
        ("MULTIVERSE_PROJECT".into(), launch.project.clone()),
    ]);
    Ok(PreparedLane {
        launch,
        brief,
        own_dir,
        sandboxed,
    })
}

/// [`prepare_lane`] without the fleet lock, once
/// [`DispatchStore::begin_tentative_lane`] has allowed it. The store gets the
/// trust entry this wrote, if any. A lane that could not be prepared is
/// removed.
fn prepare_unadmitted(store: &mut impl DispatchStore) -> Result<PreparedLane, RunnerError> {
    let lane = prepare_lane(store);
    match &lane {
        Ok(lane) => {
            if let Some(trust) = TentativeTrust::write(&lane.launch) {
                store.tentative_lane_trusted(trust);
            }
        }
        // Out of the way of admission's own look at the task id.
        Err(_) => store.discard_tentative_lane(),
    }
    lane
}

/// A lane prepared ahead of the fleet lock by a caller that takes that lock
/// itself ([`prepare_tentative_lane`]). Nothing records it yet: it is either
/// started ([`reserve_tentative_at`]) or taken back ([`Self::discard`]).
pub struct TentativeLane {
    /// `None` once a start has used it.
    lane: Option<PreparedLane>,
}

impl TentativeLane {
    /// Remove the lane and whatever trust entry was written for it. Call it
    /// without the fleet lock. A lane whose dispatch was recorded, or that
    /// another attempt replaced, is kept with its entry.
    pub fn discard(self, store: &mut impl DispatchStore) {
        store.discard_tentative_lane();
    }
}

/// What [`reserve_dispatch_at`] does before it takes the fleet lock, for a
/// caller that takes the lock itself (a queue drain). `None` when
/// [`DispatchStore::begin_tentative_lane`] says no. A lane that could not be
/// prepared is already removed. Windows refuses here, before the store is asked.
pub fn prepare_tentative_lane(
    store: &mut impl DispatchStore,
) -> Option<Result<TentativeLane, RunnerError>> {
    if let Err(refusal) = refuse_unsupported_start() {
        return Some(Err(refusal));
    }
    store
        .begin_tentative_lane()
        .then(|| prepare_unadmitted(store).map(|lane| TentativeLane { lane: Some(lane) }))
}

/// Everything a start does before its agent runs: prepare the lane, recheck
/// admission, mint the agent name, record `event=dispatch` (which reserves
/// the seat), and open the pane. The agent is not started: Herdr can take
/// minutes to detect one, far longer than another dispatch or a queue drain
/// waits for the fleet lock.
///
/// With [`FleetLock::Acquire`] the lane is prepared first, without that
/// lock, wherever [`DispatchStore::begin_tentative_lane`] allows it. It
/// counts towards no limit until it is recorded, so admission answers just
/// as it would have before the lane existed, and a refusal or an earlier
/// error removes the lane again. The lock then covers only admission, the
/// record, and the pane.
///
/// A lock this call acquired is dropped before it returns. A failure after
/// `event=dispatch` is recorded `failed-to-start`, which releases the
/// reservation.
///
/// A [`PanePlacement::Beside`] with an empty pane id is refused exactly as
/// a live dispatch without `HERDR_PANE_ID` always was; only a drained
/// queue ticket uses [`PanePlacement::NewWorkspace`].
pub fn reserve_dispatch_at(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    placement: &PanePlacement,
    lock: FleetLock,
) -> Result<ReservedDispatch, RunnerError> {
    reserve_lane_at(store, herdr, placement, lock, None)
}

/// [`reserve_dispatch_at`] with [`FleetLock::AlreadyHeld`], for a `lane`
/// prepared before the caller took that lock. It never prepares another: a
/// lane that is no longer this dispatch's own refuses the start.
///
/// On an error the caller discards `lane` once it has released the lock
/// ([`TentativeLane::discard`]).
pub fn reserve_tentative_at(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    placement: &PanePlacement,
    lane: &mut TentativeLane,
) -> Result<ReservedDispatch, RunnerError> {
    let Some(prepared) = lane.lane.take() else {
        return Err(RunnerError::Refused(
            "this lane was already used by another start".into(),
        ));
    };
    reserve_lane_at(
        store,
        herdr,
        placement,
        FleetLock::AlreadyHeld,
        Some(prepared),
    )
}

/// [`reserve_dispatch_at`] and [`reserve_tentative_at`]. `prepared` is the
/// latter's lane.
fn reserve_lane_at(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    placement: &PanePlacement,
    lock: FleetLock,
    prepared: Option<PreparedLane>,
) -> Result<ReservedDispatch, RunnerError> {
    let mut owned_pane = None;
    let mut owned_agent = None;
    // Set the instant a `NewWorkspace` placement creates its workspace, so
    // a failure before its pane is recorded (no root pane returned) still
    // closes it (card `20261208-b-b9ced6`).
    let mut owned_workspace = None;
    // Set once `record_dispatch` succeeds — the agent now has a name and a
    // routing-log line naming it, so any later failure in this closure owes
    // it a matching `failed-to-start` record (finding 4).
    let mut dispatched: Option<PreparedLaunch> = None;
    let mut interrupt = Interrupt::default();
    // Whether this call prepared a tentative lane, which it then removes too.
    let mut tentative = false;
    let attempt = (|| {
        refuse_unsupported_start()?;
        if let PanePlacement::Beside(current_pane) = placement {
            if current_pane.trim().is_empty() {
                return Err(RunnerError::Refused(
                    "dispatch requires HERDR_PANE_ID".into(),
                ));
            }
        }
        let early = match lock {
            FleetLock::Acquire => {
                store.converge_before_admission()?;
                tentative = store.begin_tentative_lane();
                // An error is kept until admission has answered: a full
                // fleet still refuses first, as when the lane was prepared
                // after it.
                tentative.then(|| prepare_unadmitted(store))
            }
            FleetLock::AlreadyHeld => prepared.map(Ok),
        };
        // Held to the end of this closure, and no longer.
        let _fleet = match lock {
            FleetLock::Acquire => Some(store.lock_fleet()?),
            FleetLock::AlreadyHeld => None,
        };
        // Fresh admission recheck against *current* fleet state, not the
        // plan-time answer, while the fleet lock just taken is held and
        // before anything is recorded (finding 5). Skipped when the caller
        // already holds the lock and has done the batch-level checks
        // (Python `DispatchRunner(config=None)`).
        if matches!(lock, FleetLock::Acquire) {
            store.recheck_admission()?;
        }
        let started_at = SystemTime::now();
        let PreparedLane {
            mut launch,
            brief,
            own_dir,
            sandboxed,
        } = match early {
            Some(Err(error)) => return Err(error),
            Some(Ok(lane)) if store.tentative_lane_stands() => lane,
            // Preparing another here would hold the caller's lock for it.
            Some(Ok(_)) if matches!(lock, FleetLock::AlreadyHeld) => {
                return Err(RunnerError::Refused(
                    "its lane was removed or replaced before the dispatch was recorded".into(),
                ));
            }
            _ => {
                store.enter_fleet_phase("prepare");
                prepare_lane(store)?
            }
        };
        write_lane_herdr_proxy(&launch)?;
        store.enter_fleet_phase("record");
        let mut taken = store.unfinished_agent_names()?;
        if let Ok(result) = checked(herdr, argv::agent_list(), COMMAND_TIMEOUT) {
            if let Some(agents) = result
                .payload
                .as_ref()
                .and_then(|p| p["result"]["agents"].as_array())
            {
                taken.extend(
                    agents
                        .iter()
                        .filter_map(|a| a["name"].as_str().map(str::to_owned)),
                );
            }
        }
        launch.agent_name = store.unique_agent_name(&launch.agent_name, &taken)?;
        interrupt = store.hold_interrupts();
        interrupt.check()?;
        // Before the agent exists, so anything that appears afterwards is
        // its doing (finding 4; Python's `append_routing_log`).
        store.record_dispatch(&launch)?;
        dispatched = Some(launch.clone());
        store.enter_fleet_phase("pane");
        let pane = create_pane(
            store,
            &mut Watched {
                herdr: &mut *herdr,
                interrupt: &interrupt,
            },
            &launch,
            placement,
            &mut owned_pane,
            &mut owned_agent,
            &mut owned_workspace,
        )?;
        if sandboxed {
            // The sandbox can write the hub's mail directory, not create it.
            let hub_root = resolve_dispatch_hub_root(store);
            prepare_dispatch_hub_mail(store, hub_root);
        }
        Ok(ReservedDispatch(StartedDispatch {
            launch,
            pane,
            brief,
            started_at,
            own_dir,
            placement: placement.clone(),
            workspace: owned_workspace.clone(),
            screen_extended: false,
            interrupt: interrupt.clone(),
        }))
    })();
    let attempt = or_interrupted(attempt, &interrupt);
    if attempt.is_err() {
        store.release_lane_env();
        // The fleet lock went with the closure. Nothing names this lane yet.
        if tentative && dispatched.is_none() {
            store.discard_tentative_lane();
        }
    }
    finalize_dispatch_attempt(
        store,
        herdr,
        owned_pane,
        owned_agent,
        owned_workspace,
        dispatched,
        // No agent has been started, so none can have left a status file.
        StartProgress {
            in_lane_setup: false,
            launch_id: None,
            held: None,
        },
        attempt,
    )
}

/// Trust the lane and start the agent of a [`reserve_dispatch_at`]
/// reservation in its pane, with no fleet lock taken by this call. `lock`
/// says whether the caller still holds that lock; only the never-started
/// retry's fresh pane needs it, for as long as it takes to open that pane.
///
/// On success the reservation stands and the agent waits for
/// [`prompt_dispatch`]. A failure is recorded `failed-to-start`, which
/// releases it. A halt ([`DispatchStore::check_halt_before_launch`]) is
/// recorded with no pane, exactly as a halt before the pane is opened:
/// the pane is still unused, so it is closed even with
/// `keep_pane_on_failure`.
pub fn launch_reserved(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    reserved: ReservedDispatch,
    timing: &Timing,
    lock: FleetLock,
) -> Result<StartedDispatch, RunnerError> {
    let ReservedDispatch(mut started) = reserved;
    let mut owned_pane = Some(started.pane.clone());
    let owned_agent = Some(started.launch.agent_name.clone());
    let mut owned_workspace = started.workspace.clone();
    let progress = StartProgress {
        in_lane_setup: false,
        launch_id: mv_state::tasks::read_launch_id(&task_dir(&started.launch)),
        held: None,
    };
    let dispatched = Some(started.launch.clone());
    // No start-screen extension while the caller holds the fleet lock:
    // every other dispatch would wait on it too. The seat still has its
    // extension in `prompt_dispatch`, after the lock is dropped.
    let lock_held = matches!(lock, FleetLock::AlreadyHeld);
    let mut extended = lock_held;
    let interrupt = started.interrupt.clone();
    let attempt: Result<StartedDispatch, RunnerError> = (|| {
        let herdr = &mut Watched {
            herdr: &mut *herdr,
            interrupt: &interrupt,
        };
        interrupt.check()?;
        store.enter_fleet_phase("launch");
        if let Err(halted) = store.check_halt_before_launch() {
            let close = match owned_workspace.as_deref() {
                Some(workspace) => argv::workspace_close(workspace),
                None => argv::pane_close(&started.pane),
            };
            match checked(herdr, close, COMMAND_TIMEOUT) {
                Ok(_) => {
                    owned_pane = None;
                    owned_workspace = None;
                }
                Err(cleanup) => store.warn(&format!(
                    "could not close unused pane {}: {cleanup}",
                    started.pane
                )),
            }
            return Err(halted);
        }
        trust_launch_directories(store, &started.launch)?;
        apply_codex_worktree_permissions(store, &mut started.launch)?;
        match start_agent_in_pane(
            store,
            herdr,
            &started.launch,
            &started.pane,
            timing,
            &mut extended,
        ) {
            Err(first) if is_never_started(&first) && !herdr.interrupted() => {
                started.pane = restart_never_started(
                    store,
                    herdr,
                    &started.launch,
                    &started.pane,
                    &started.placement,
                    timing,
                    first,
                    &mut owned_pane,
                    &mut owned_workspace,
                    lock,
                    &mut extended,
                )?;
                started.workspace = owned_workspace.clone();
            }
            other => other?,
        }
        started.screen_extended = extended && !lock_held;
        Ok(started)
    })();
    let attempt = or_interrupted(attempt, &interrupt);
    // A started agent keeps the snapshot: `prompt_dispatch` can still
    // relaunch it in a fresh pane, whose launch line sources it again.
    if attempt.is_err() {
        store.release_lane_env();
    }
    finalize_dispatch_attempt(
        store,
        herdr,
        owned_pane,
        owned_agent,
        owned_workspace,
        dispatched,
        progress,
        attempt,
    )
}

/// Open the dispatch's pane — a split in the anchor pane's own tab (never
/// a new tab, card `20261212-b-f5b6ea`), or a fresh workspace's root pane
/// ([`PanePlacement`]) — after a last fleet-halt check, record it the
/// instant it exists, and label it.
/// `owned_pane`/`owned_agent` are set as soon as the pane exists, and
/// `owned_workspace` as soon as a [`PanePlacement::NewWorkspace`] exists,
/// so [`finalize_dispatch_attempt`] knows what to clean up even when a
/// later step fails. The caller holds the fleet lock.
pub(super) fn create_pane<S: DispatchStore>(
    store: &mut S,
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane_placement: &PanePlacement,
    owned_pane: &mut Option<String>,
    owned_agent: &mut Option<String>,
    owned_workspace: &mut Option<String>,
) -> Result<String, RunnerError> {
    // Keep the override out of account state: reader_sandbox treats
    // absolute account environment values as writable seat directories.
    let herdr_path = lane_guard_dir(launch)?.join(LANE_HERDR_FILE);
    let herdr_path = herdr_path.to_string_lossy();
    let mut env: Vec<_> = launch
        .environment
        .iter()
        .filter(|(key, _)| key != "MULTIVERSE_NEXUS_TOKEN" && key != "HERDR_BIN_PATH")
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    env.push(("HERDR_BIN_PATH", herdr_path.as_ref()));
    let current_pane = match pane_placement {
        PanePlacement::Beside(current_pane) => current_pane.as_str(),
        PanePlacement::NewWorkspace { label } => {
            // The fleet could have been halted since planning; this is the
            // last check before a pane is actually created (finding 5).
            store.check_halt_before_pane_creation()?;
            let pane = open_dispatch_workspace(herdr, label, &launch.cwd, &env, owned_workspace)?;
            return label_created_pane(store, herdr, launch, pane, owned_pane, owned_agent);
        }
    };
    let layout = checked(herdr, argv::pane_layout(current_pane), COMMAND_TIMEOUT)
        .ok()
        .and_then(|r| rectangles(&r));
    let decision = layout
        .as_ref()
        .map_or(Placement::Split(None, "right"), |panes| {
            placement(current_pane, panes)
        });
    let crowded = layout
        .as_deref()
        .and_then(|panes| crowding_warning(&decision, panes));
    // The fleet could have been halted since planning; this is the last
    // check before a pane is actually created (finding 5).
    store.check_halt_before_pane_creation()?;
    let Placement::Split(split_pane, direction) = decision;
    let split = checked(
        herdr,
        argv::pane_split(
            &launch.cwd,
            &env,
            split_pane.as_deref(),
            split_pane.is_none(),
            Some(direction),
            false,
        ),
        COMMAND_TIMEOUT,
    )?;
    let pane = pane_id_from(&split)?;
    if pane.trim().is_empty()
        || pane == current_pane
        || split_pane.as_deref() == Some(pane.as_str())
        || layout
            .as_ref()
            .is_some_and(|panes| panes.iter().any(|p| p.pane == pane))
    {
        return Err(RunnerError::Refused(
            "split did not return a new pane id".into(),
        ));
    }
    if let Some(warning) = crowded {
        store.warn(&warning);
    }
    // Re-balance after every split (card `20261212-b-f5b6ea`), among the
    // panes the split actually shares a band with (card
    // `20261212-b-051b18`): row heights within the new pane's column after
    // a down split, widths across the new pane's row after a right split.
    if direction == "down" {
        equalize(herdr, &pane);
    } else {
        equalize_columns(herdr, current_pane, &pane);
    }
    label_created_pane(store, herdr, launch, pane, owned_pane, owned_agent)
}

/// [`create_pane`]'s shared tail, for whichever pane it just created.
fn label_created_pane<S: DispatchStore>(
    store: &mut S,
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    pane: String,
    owned_pane: &mut Option<String>,
    owned_agent: &mut Option<String>,
) -> Result<String, RunnerError> {
    *owned_pane = Some(pane.clone());
    *owned_agent = Some(launch.agent_name.clone());
    // Durable the instant the pane exists — before rename, start, or
    // prompt, any of which can be the kill point this is guarding
    // against (finding 1).
    if let Err(error) = store.record_pane(launch, &pane) {
        store.warn(&format!(
            "could not record pane for task {:?}: {error}",
            launch.task_id
        ));
    }
    checked(
        herdr,
        argv::pane_rename(&pane, &pane_label(launch)),
        COMMAND_TIMEOUT,
    )?;
    Ok(pane)
}

/// [`PanePlacement::NewWorkspace`]: create a workspace labelled `label`,
/// rooted at `cwd` and carrying the launch's environment, and return its
/// root pane. `root_pane` is a sibling of `workspace` in the envelope
/// (`fleet_start::create_workspace` reads it the same way).
///
/// `owned_workspace` is set to the new workspace's id before its root pane
/// is even read: a reply with no root pane still leaves a workspace behind,
/// and nothing but this dispatch knows it exists, so the failure path has
/// to close it (card `20261208-b-b9ced6`).
fn open_dispatch_workspace(
    herdr: &mut impl Herdr,
    label: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    owned_workspace: &mut Option<String>,
) -> Result<String, RunnerError> {
    let created = checked(
        herdr,
        argv::workspace_create(label, cwd, env, false),
        COMMAND_TIMEOUT,
    )?;
    let result = created.payload.as_ref().map(|payload| &payload["result"]);
    *owned_workspace = result
        .and_then(|result| result["workspace"]["workspace_id"].as_str())
        .filter(|workspace| !workspace.trim().is_empty())
        .map(str::to_owned);
    result
        .and_then(|result| result["root_pane"]["pane_id"].as_str())
        .filter(|pane| !pane.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            RunnerError::Refused("new workspace created, but its root pane was not returned".into())
        })
}

/// Run the launch line in `pane` and start (or, on the `launch.sh` route,
/// detect and rename) the agent there. A seat with a `command` always takes
/// the `launch.sh` route; one without takes it when Herdr must not type its
/// native args ([`native_args_can_be_typed`](super::platform::native_args_can_be_typed)). A sandboxed reader always
/// takes it, and the pane sources a script that runs `launch.sh` inside the
/// sandbox ([`reader_sandbox`]): Herdr's own `agent start` cannot be
/// wrapped. Never needs the fleet lock: the dispatch already holds its
/// reservation, and this can wait minutes.
/// A start that ends at a trust or permission screen gets the dispatch's one
/// extension ([`wait_at_start_screen`]) unless `extended` says it is spent.
pub(super) fn start_agent_in_pane<S: DispatchStore, H: Herdr>(
    store: &mut S,
    herdr: &mut H,
    launch: &PreparedLaunch,
    pane: &str,
    timing: &Timing,
    extended: &mut bool,
) -> Result<(), RunnerError> {
    // Checked again at every start, the never-started retry included. It
    // refuses a kind with no launch line below, so a sandboxed launch never
    // reaches the `agent start` route.
    let hub_root = store.hub_root().ok().flatten();
    let sandbox = reader_sandbox::prepare(store.reader_sandbox(), launch, hub_root.as_deref())?;
    let guard_dir = lane_guard_dir(launch)?;
    // Nothing has been typed into the pane yet, so an error here means that no
    // agent starts without the wrappers.
    if let Some(guard) = store.ssh_guard(&guard_dir) {
        write_ssh_guard(&guard_dir, &guard).map_err(|error| {
            RunnerError::Refused(format!(
                "cannot write the lane's ssh wrappers, which keep it off the build host and \
                 production hosts; the lane was not started: {error}"
            ))
        })?;
    }
    let cd = format!("cd {}", quote(&launch.cwd.to_string_lossy()));
    let mut vars: Vec<_> = launch.clear_auth.iter().map(String::as_str).collect();
    vars.push("MULTIVERSE_NEXUS_TOKEN");
    let launch_line = if let Some(command) = &launch.command {
        Some(command_launch_line_with_cd(
            &cd,
            command,
            &launch.native_args,
            store.lane_env_file(),
        )?)
    } else if sandbox.is_none() && store.can_type_native_args(launch) {
        None
    } else {
        native_program(&launch.kind).map(|program| {
            native_launch_line(
                &cd,
                program,
                &launch.native_args,
                &vars,
                store.lane_env_file(),
            )
        })
    };
    if let Some(launch_line) = launch_line {
        let mut script = write_launch_script(launch, &launch_line)?;
        if let Some(sandbox) = &sandbox {
            script = reader_sandbox::write_launcher(&lane_guard_dir(launch)?, sandbox, &script)?;
        }
        let line = format!("{cd} && . {}", quote(&script.to_string_lossy()));
        checked(herdr, pane_run_checked(pane, &line)?, COMMAND_TIMEOUT)?;
        // Herdr has to *notice* the agent before it can be renamed; that
        // is not immediate for a command run in a pane's own shell
        // (finding 2).
        let detected = wait_detected(herdr, pane, timing).or_else(|timeout| {
            reprobe_once(herdr, timing, timeout, |herdr, once| {
                wait_detected(herdr, pane, once)
            })
        });
        if let Err(error) = detected {
            wait_at_start_screen(
                store,
                herdr,
                launch,
                pane,
                timing,
                Duration::ZERO,
                extended,
                error,
                |herdr, once| wait_detected(herdr, pane, once),
            )?;
        }
        checked(
            herdr,
            argv::agent_rename(pane, &launch.agent_name),
            COMMAND_TIMEOUT,
        )?;
    } else {
        let script = environment_setup_line(&cd, &vars, store.lane_env_file());
        // Card `20261220-b-b69dd6`: this route has no `launch.sh`, so the
        // typed setup line sources the lane guard's environment file;
        // `agent start` runs in this same pane shell.
        let guard = install_lane_guard(launch)?;
        let script = format!("{script} && {}", lane_guard_setup_line(&guard));
        checked(herdr, pane_run_checked(pane, &script)?, COMMAND_TIMEOUT)?;
        let result = herdr.call(
            &argv::agent_start(
                &launch.agent_name,
                &launch.kind,
                pane,
                Some(60_000),
                &launch.native_args,
            ),
            Duration::from_secs(65),
        )?;
        let result = if result.ok() {
            result
        } else {
            // `agent start` can race a shell that has not finished
            // coming up yet; retry it for a few seconds before giving up
            // (finding 9).
            retry_agent_start(
                herdr,
                launch,
                pane,
                timing,
                store.shell_ready_retry(),
                result,
            )?
        };
        if !result.ok() {
            let ready = |herdr: &mut H, once: &Timing| {
                wait_ready_for(herdr, &launch.agent_name, pane, &launch.kind, once).map(|_| ())
            };
            let screen = visible(herdr, &launch.agent_name, pane, &launch.kind);
            let error = if let Err(error @ RunnerError::NeedsAttention { .. }) = screen {
                error
            } else {
                let code = result.error_code();
                let error = if matches!(
                    code,
                    Some(HerdrErrorCode::AgentNotReady | HerdrErrorCode::AgentBlocked)
                ) {
                    attention(&launch.agent_name, pane, result.message())
                } else {
                    RunnerError::Refused(result.message())
                };
                // `agent start` has its own startup deadline; the agent may
                // be up by now.
                if matches!(
                    code,
                    Some(HerdrErrorCode::AgentNotReady | HerdrErrorCode::Timeout)
                ) {
                    match reprobe_once(herdr, timing, error, ready) {
                        Err(error) => error,
                        up => return up,
                    }
                } else {
                    error
                }
            };
            return wait_at_start_screen(
                store,
                herdr,
                launch,
                pane,
                timing,
                Duration::ZERO,
                extended,
                error,
                ready,
            );
        }
    }
    Ok(())
}

/// The one bounded start retry (cards `20261122-b-b8c4b7` and
/// `20261124-b-976ac1`). It runs on [`wait_ready`](super::wait_ready)'s never-started timeout
/// and on [`wait_detected`]'s command-route miss. Every other failure
/// class is left as it was, including a detected-but-busy agent, a dialog,
/// a prompt that never submitted, a bad command, and a spawn failure.
///
/// The steps, in order:
/// 1. Save the dead pane's evidence as `<task>-never-started-first-pane.txt`,
///    so the final failed-to-start capture cannot overwrite it. If the
///    dispatch was interrupted by the end of that, `first` is returned
///    unchanged and the pane is left as it is.
/// 2. Close that pane. This departs from `keep_pane_on_failure`: the
///    pane is blank or agentless, so it holds nothing a human needs, and
///    closing it frees the agent name for the restart. If the close
///    fails, `first` is returned unchanged and nothing is retried. A pane
///    that is the root of a workspace this dispatch opened
///    (`owned_workspace`) is closed with that workspace, which holds
///    nothing else.
/// 3. Open a fresh pane (which re-checks the fleet halt and appends a
///    second `event=pane` routing-log line) under the fleet lock, release
///    it, then start the agent there. The lock is taken here unless the
///    caller still holds it ([`FleetLock::AlreadyHeld`]).
///
/// [`DispatchStore::recheck_admission`] is deliberately not re-run here.
/// In the real store it rebinds a task id whose branch already exists,
/// which here is this dispatch's own, and it would settle this very
/// dispatch as a collision predecessor. It would also count this
/// dispatch's own open slot against it. The fresh pane replaces the
/// closed one one for one, so fleet occupancy does not change.
#[allow(clippy::too_many_arguments)]
fn restart_never_started<S: DispatchStore>(
    store: &mut S,
    herdr: &mut impl Herdr,
    launch: &PreparedLaunch,
    dead_pane: &str,
    placement: &PanePlacement,
    timing: &Timing,
    first: RunnerError,
    owned_pane: &mut Option<String>,
    owned_workspace: &mut Option<String>,
    lock: FleetLock,
    extended: &mut bool,
) -> Result<String, RunnerError> {
    capture_failed_to_start_evidence(
        store,
        herdr,
        launch,
        dead_pane,
        "never-started",
        "never-started-first-pane",
    );
    // The caller checked before the capture, whose Herdr calls take time.
    if herdr.interrupted() {
        return Err(first);
    }
    let close = match owned_workspace.as_deref() {
        Some(workspace) => argv::workspace_close(workspace),
        None => argv::pane_close(dead_pane),
    };
    if let Err(cleanup) = checked(herdr, close, COMMAND_TIMEOUT) {
        store.warn(&format!(
            "could not close never-started pane {dead_pane}; not retrying: {cleanup}"
        ));
        return Err(first);
    }
    *owned_pane = None;
    *owned_workspace = None;
    store.warn(&format!(
        "task {:?}: {first}; closed it and retrying once in a fresh pane",
        launch.task_id
    ));
    if herdr.interrupted() {
        return Err(RunnerError::Interrupted);
    }
    let fleet = match lock {
        FleetLock::Acquire => Some(store.lock_fleet()?),
        FleetLock::AlreadyHeld => None,
    };
    store.enter_fleet_phase("retry pane");
    let mut owned_agent = None;
    let pane = create_pane(
        store,
        herdr,
        launch,
        placement,
        owned_pane,
        &mut owned_agent,
        owned_workspace,
    )?;
    drop(fleet);
    start_agent_in_pane(store, herdr, launch, &pane, timing, extended)?;
    Ok(pane)
}

/// Readiness wait, lane setup, and prompt — Python's post-`_fleet_lock`
/// span (`runner.py:2735-2777`). The fleet lock must already have been
/// dropped by the caller (or by [`start_dispatch`] when it acquired it).
/// A pane whose agent never started is retried once in a fresh pane
/// (`restart_never_started`), which takes the fleet lock to open that
/// pane. If that one never starts either, the dispatch fails with
/// `reason=never-started`. A command-routed never-detected pane is
/// retried earlier, in [`launch_reserved`].
pub fn prompt_dispatch(
    store: &mut impl DispatchStore,
    herdr: &mut impl Herdr,
    started: StartedDispatch,
    timing: &Timing,
) -> Result<Dispatched, RunnerError> {
    let StartedDispatch {
        launch,
        pane,
        brief,
        started_at,
        own_dir,
        placement,
        workspace,
        screen_extended: mut extended,
        interrupt,
    } = started;
    let mut owned_pane = Some(pane.clone());
    let owned_agent = Some(launch.agent_name.clone());
    let mut owned_workspace = workspace;
    let mut progress = StartProgress {
        in_lane_setup: true,
        launch_id: mv_state::tasks::read_launch_id(&task_dir(&launch)),
        held: None,
    };
    let dispatched = Some(launch.clone());
    let attempt = (|| {
        let herdr = &mut Watched {
            herdr: &mut *herdr,
            interrupt: &interrupt,
        };
        interrupt.check()?;
        store.setup_lane(&launch)?;
        progress.in_lane_setup = false;
        let mut pane = pane;
        let baseline_seq = match start_check(store, herdr, &launch, &pane, timing, &mut extended) {
            Err(first) if is_never_started(&first) && !herdr.interrupted() => {
                pane = restart_never_started(
                    store,
                    herdr,
                    &launch,
                    &pane,
                    &placement,
                    timing,
                    first,
                    &mut owned_pane,
                    &mut owned_workspace,
                    FleetLock::Acquire,
                    &mut extended,
                )?;
                start_check(store, herdr, &launch, &pane, timing, &mut extended)?
            }
            other => other?,
        };
        let mut task = Dispatched {
            launch,
            pane,
            baseline_seq,
            warnings: Vec::new(),
            started_at,
            own_dir,
        };
        deliver_prompt(herdr, &task, &brief, timing)?;
        // The last look: once the lane is recorded as started, an interrupt
        // must leave it alone.
        interrupt.check()?;
        // The prompt landing is what "started" means (finding 4; Python's
        // `_append_started_record`, written only after `_prompt_once`
        // returns without raising).
        if let Err(error) = store.record_started(&task.launch, &task.pane, task.started_at) {
            task.warnings.push(error.to_string());
        }
        Ok(task)
    })();
    // Kept apart from the error, which an interrupt replaces.
    progress.held = attempt
        .as_ref()
        .err()
        .and_then(input_line::held_start_reason);
    let attempt = or_interrupted(attempt, &interrupt);
    // Nothing relaunches this dispatch's agent from here on, so no launch
    // line sources the snapshot again (card `20261218-b-ff0aed`).
    store.release_lane_env();
    let settled = finalize_dispatch_attempt(
        store,
        herdr,
        owned_pane,
        owned_agent,
        owned_workspace,
        dispatched,
        progress,
        attempt,
    );
    if settled.is_ok() {
        store.release_interrupts();
    }
    settled
}

// Unix only: each test starts an agent or runs a shell. See `windows_tests` for the
// refusal.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::platform::{command_launch_line, quote_command_words};
    use crate::runner::test_support::{
        agy_fixture, closed_panes, evidence, fixture, grok_fixture, guarded_launch_script,
        seed_agy_settings, start_native_args, timing, transport_command, transport_fixture,
        Sandbox, Store,
    };
    use crate::runner::waits::wait_for_result;
    use crate::runner::{prune_lane_trust, ProcessHerdr};
    use mv_herdr::envelope::AgentState;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn dispatch_filters_a_nexus_token_and_unsets_inherited_tokens_before_start() {
        let (_sandbox, mut store, mut fake) = fixture();
        store
            .launch
            .environment
            .push(("MULTIVERSE_NEXUS_TOKEN".into(), "parent-token".into()));
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let split = &fake.called("pane", "split")[0].argv;
        assert!(!split
            .iter()
            .any(|s| s.starts_with("MULTIVERSE_NEXUS_TOKEN=")));
        let runs = fake.called("pane", "run");
        assert!(runs[0].argv[4].contains("unset OPENAI_API_KEY MULTIVERSE_NEXUS_TOKEN"));
        let line = command_launch_line(
            std::path::Path::new("/"),
            "sh",
            &[
                "-c".into(),
                "test -z \"${MULTIVERSE_NEXUS_TOKEN+x}\"".into(),
            ],
        )
        .unwrap();
        assert!(std::process::Command::new("/bin/sh")
            .args(["-c", &line])
            .env("MULTIVERSE_NEXUS_TOKEN", "parent-token")
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn dispatch_passes_its_own_task_id_to_the_pane_instead_of_inheriting_one() {
        let (_sandbox, mut store, mut fake) = fixture();
        store
            .launch
            .environment
            .push(("MULTIVERSE_TASK_ID".into(), "parent-task".into()));
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let split = &fake.called("pane", "split")[0].argv;
        let task_env: Vec<_> = split
            .windows(2)
            .filter(|pair| pair[0] == "--env" && pair[1].starts_with("MULTIVERSE_TASK_ID="))
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(
            task_env,
            vec![format!("MULTIVERSE_TASK_ID={}", task.launch.task_id)]
        );
    }

    /// `heavy run` reads this to apply the lane's own project policy from any
    /// cwd. Revert note: dropping the export, or keeping an inherited value,
    /// fails every route.
    #[test]
    fn dispatch_passes_its_own_project_to_the_pane_on_every_route() {
        for command_route in [false, true] {
            for new_workspace in [false, true] {
                let (_sandbox, mut store, mut fake) = fixture();
                store.launch.project = "example".into();
                store
                    .launch
                    .environment
                    .push(("MULTIVERSE_PROJECT".into(), "parent-project".into()));
                if command_route {
                    store.launch.command = Some("wrapper".into());
                }
                let (placement, group, action) = if new_workspace {
                    // The in-process fake has no workspaces.
                    fake.subprocess = true;
                    let label = "example".into();
                    (PanePlacement::NewWorkspace { label }, "workspace", "create")
                } else {
                    (PanePlacement::Beside("w52:p1".into()), "pane", "split")
                };
                reserve_dispatch_at(&mut store, &mut fake, &placement, FleetLock::Acquire).unwrap();
                let created = &fake.called(group, action)[0].argv;
                let exported: Vec<_> = created
                    .windows(2)
                    .filter(|pair| pair[0] == "--env" && pair[1].starts_with("MULTIVERSE_PROJECT="))
                    .map(|pair| pair[1].as_str())
                    .collect();
                assert_eq!(
                    exported,
                    ["MULTIVERSE_PROJECT=example"],
                    "command route {command_route}, new workspace {new_workspace}"
                );
            }
        }
    }

    #[test]
    fn dispatch_records_the_pane_durably_the_instant_it_exists() {
        // Scout 67a619 finding 1: the routing-log append this proves must
        // happen before rename/start/prompt, since a host kill anywhere in
        // that span is exactly the crash window the fix closes — see
        // `close_stranded_leaves_a_live_pane_alone_when_only_event_pane_was_recorded`
        // (`mv_state::tasks`) for the read side this write enables.
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(
            store.panes,
            vec![(task.launch.agent_name.clone(), task.pane.clone())]
        );
        assert!(task.warnings.is_empty());
    }

    #[test]
    fn a_failed_pane_recording_is_only_a_warning_and_never_aborts_the_dispatch() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.panes_fails = true;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.panes.len(), 1);
        assert!(
            store
                .warnings
                .iter()
                .any(|w| w.contains("could not record pane")),
            "{:?}",
            store.warnings
        );
    }

    #[test]
    fn fake_dispatch_writes_brief_before_prompt_and_releases_lock_before_wait() {
        let (_sandbox, mut store, mut fake) = fixture();
        // Kept on the real `fake-herdr` subprocess (card `20261117-b-29aedd`):
        // this is the one test that drives split/start/prompt/wait_for_result
        // through the actual binary + wrapper script + `mv_herdr::run::run`,
        // so a drift between that real pipeline and `fake_in_process_call`'s
        // in-process mirror still has somewhere to show up.
        fake.subprocess = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.released, 0);
        assert!(task.warnings.is_empty());
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert_eq!(fake.called("agent", "get").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(
            wait_for_result(&mut fake, &task, Duration::ZERO, Duration::ZERO).unwrap(),
            (Some(crate::gateway::TaskStatus::Done), AgentState::Done)
        );
        let split = &fake.called("pane", "split")[0].argv;
        assert!(split.iter().any(|s| s.starts_with("CODEX_HOME=")));
        assert!(split.iter().any(|s| s == "--no-focus"));
        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        assert_eq!(&start[boundary + 1..], task.launch.native_args.as_slice());
        assert!(!start.iter().any(|s| s == "--env"));
        assert_eq!(
            fs::metadata(task_dir(&task.launch))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(fake.called("pane", "close").len(), 0);
    }

    /// Card `20261122-b-b8c4b7`: a pane that stays unreadable is retried
    /// in a fresh pane exactly once, never a third time, and the second
    /// failure is `never-started`. Both dead panes are closed, each after
    /// its own evidence is saved.
    #[test]
    fn an_unreadable_pane_is_retried_once_then_never_prompted_and_closed() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.unreadable = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("never started"), "{error}");
        assert_eq!(fake.called("pane", "split").len(), 2);
        assert_eq!(fake.called("agent", "start").len(), 2);
        assert_eq!(
            closed_panes(&fake),
            [store.panes[0].1.as_str(), store.panes[1].1.as_str()]
        );
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.panes.len(), 2);
        assert_ne!(store.panes[0].1, store.panes[1].1);
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].1, store.panes[1].1);
        assert_eq!(store.failed_to_start[0].2, "never-started");
        assert_eq!(store.released, 1);
        let first = evidence(&store, "never-started-first-pane")
            .expect("the closed first pane must leave its own evidence");
        assert!(first.starts_with("reason: never-started\n"), "{first}");
        let last = evidence(&store, "failed-to-start").expect("final evidence");
        assert!(last.starts_with("reason: never-started\n"), "{last}");
    }

    #[test]
    fn an_interrupt_abandons_a_herdr_call_that_does_not_return() {
        let dir = transport_fixture();
        let command = transport_command(&dir.path().join("herdr"), "sleep 60");
        let signal = Arc::new(AtomicUsize::new(0));
        let interrupt = Interrupt::new(signal.clone());
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            signal.store(15, Ordering::SeqCst);
        });
        let start = Instant::now();
        let error = Watched {
            herdr: &mut ProcessHerdr,
            interrupt: &interrupt,
        }
        .call(&command, Duration::from_secs(60))
        .unwrap_err();
        assert!(matches!(error, RunnerError::Interrupted), "{error:?}");
        assert!(start.elapsed() < Duration::from_secs(45));
        sender.join().unwrap();
    }

    /// Card `20261122-b-b8c4b7`: the first pane comes up blank, the retry
    /// comes up fine, and the brief is delivered there, once. Both panes
    /// reach the routing log (`event=pane` via `record_pane`).
    #[test]
    fn a_blank_first_pane_is_retried_once_in_a_fresh_pane_and_the_dispatch_starts() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.blank_starts = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("pane", "split").len(), 2);
        assert_eq!(fake.called("agent", "start").len(), 2);
        assert_eq!(store.panes.len(), 2, "both attempts are in the routing log");
        let (first, second) = (store.panes[0].1.clone(), store.panes[1].1.clone());
        assert_ne!(first, second);
        let closed: Vec<_> = fake
            .called("pane", "close")
            .iter()
            .map(|c| c.argv[3].clone())
            .collect();
        assert_eq!(closed, [first]);
        assert_eq!(task.pane, second);
        assert_eq!(fake.agent_pane("example-builder"), second);
        assert_eq!(store.started, ["example-builder"]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(store.released, 0);
        let prompts = fake.called("agent", "prompt");
        assert_eq!(prompts.len(), 1);
        let start_index = fake
            .calls
            .iter()
            .rposition(|c| c.argv[1] == "agent" && c.argv[2] == "start")
            .unwrap();
        let prompt_index = fake
            .calls
            .iter()
            .position(|c| c.argv[1] == "agent" && c.argv[2] == "prompt")
            .unwrap();
        assert!(prompt_index > start_index, "prompted only after the retry");
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("retrying once in a fresh pane")));
        assert!(evidence(&store, "never-started-first-pane").is_some());
        assert!(evidence(&store, "failed-to-start").is_none());
    }

    /// Card `20261122-b-b8c4b7`: Herdr accepts `agent start` but the agent
    /// never shows up in `agent list`, on both attempts. That is retried
    /// once and then fails `never-started`, not `not-ready-timeout`.
    #[test]
    fn an_agent_that_never_appears_is_retried_once_then_fails_never_started() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.entryless_starts = 2;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no agent list entry ever appeared"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "start").len(), 2);
        assert_eq!(fake.called("pane", "close").len(), 2);
        assert_eq!(store.panes.len(), 2);
        assert!(fake.called("agent", "prompt").is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "never-started");
    }

    /// Card `20261122-b-b8c4b7`: only a never-started pane is retried. A
    /// trust dialog, a detected-but-busy agent, and a brief that never
    /// submitted all fail on the one pane they had.
    #[test]
    fn a_trust_dialog_a_busy_agent_or_an_unsubmitted_prompt_is_never_retried() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.trust = true;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(fake.called("agent", "start").len(), 1);
        assert_eq!(fake.called("pane", "split").len(), 1);
        assert!(fake.called("pane", "close").is_empty());

        let (_sandbox, mut store, mut fake) = fixture();
        fake.never_ready = true;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(fake.called("agent", "start").len(), 1);
        assert_eq!(fake.called("pane", "split").len(), 1);
        assert_eq!(store.failed_to_start[0].2, "not-ready-timeout");

        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = usize::MAX;
        fake.enter_submits = false;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            error.to_string().contains("still shows the prompt"),
            "{error}"
        );
        assert!(
            !error.to_string().contains("still open"),
            "the pane was closed: {error}"
        );
        assert_eq!(fake.called("agent", "start").len(), 1);
        assert_eq!(fake.called("pane", "split").len(), 1);
        assert_eq!(closed_panes(&fake), [store.panes[0].1.as_str()]);
        assert_eq!(store.panes.len(), 1);
    }

    #[test]
    fn setup_failure_does_not_prompt_and_routing_failure_is_only_a_warning() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.setup_failed = true;
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing())
            .unwrap_err()
            .to_string()
            .contains("lane-setup-failed"));
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("pane", "close").is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        let (_sandbox2, mut store, mut fake) = fixture();
        store.routing_failed = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(task.warnings, ["routing unavailable"]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn command_route_uses_pane_run_and_rename_with_native_args() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert!(fake.called("agent", "start").is_empty());
        assert_eq!(fake.called("agent", "rename")[0].argv[3], task.pane);
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert!(
            script.contains("CACHE='1' 'test-wrapper' '--model' 'test-model' '--effort' 'high'")
        );
        assert!(script.contains("'\"'\"'"));
        assert!(pane_label(&task.launch).contains(" · test-wrapper · "));
    }

    /// Card `20261124-b-258fad`: a command-routed codex seat carries the
    /// fleet permission table in its native args, a launch line of several
    /// KB. Herdr refuses to type any line of 1024 bytes or more, so the
    /// full line goes to `launch.sh` — byte-for-byte the line that used to
    /// be typed — and `pane run` only types a short line sourcing it.
    #[test]
    fn command_route_sources_a_launch_script_instead_of_typing_a_long_line() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("CACHE=1 codex-wrapper".into());
        store
            .launch
            .native_args
            .extend(["-c".to_string(), format!("extra={}", "x".repeat(4096))]);
        fake.command_route = true;
        fake.composer_kind = Some("codex");
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let cwd = quote(&task.launch.cwd.to_string_lossy());
        let joined = format!(
            "cd {cwd} && unset MULTIVERSE_NEXUS_TOKEN && {} {}",
            quote_command_words("CACHE=1 codex-wrapper").unwrap(),
            task.launch
                .native_args
                .iter()
                .map(|s| quote(s))
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert!(joined.len() > argv::PANE_RUN_LINE_LIMIT, "{}", joined.len());
        assert!(task
            .launch
            .native_args
            .iter()
            .any(|arg| arg.starts_with("permissions.fleet")));
        let path = task_dir(&task.launch).join("launch.sh");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            guarded_launch_script(&task.launch, &joined)
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "launch.sh mode was {mode:o}");
        let runs = fake.called("pane", "run");
        assert_eq!(runs.len(), 1);
        let line = &runs[0].argv[4];
        assert_eq!(
            line,
            &format!("cd {cwd} && . {}", quote(&path.to_string_lossy()))
        );
        assert!(line.len() < argv::PANE_RUN_LINE_LIMIT, "{}", line.len());
    }

    /// Card `20261124-b-258fad`: the non-command route still types its own
    /// short `cd ... && unset ...` line and writes no launch script.
    #[test]
    fn non_command_route_still_types_its_auth_clear_line() {
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let runs = fake.called("pane", "run");
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].argv[4],
            format!(
                "cd {} && unset OPENAI_API_KEY MULTIVERSE_NEXUS_TOKEN && {}",
                quote(&task.launch.cwd.to_string_lossy()),
                lane_guard_setup_line(&lane_guard_dir(&task.launch).unwrap())
            )
        );
        assert!(!task_dir(&task.launch).join("launch.sh").exists());
        assert_eq!(fake.called("agent", "start").len(), 1);
    }

    #[test]
    fn command_route_waits_for_detection_before_renaming() {
        // Finding 2: Herdr has to notice a seat-command pane before
        // `agent rename` can target it. A fake-herdr backend never
        // classifies a pane on its own, so this fixture's `Fake` wrapper
        // synthesizes the detection poll itself; `claude_detect_delay`
        // makes the first poll miss, forcing a real retry.
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        fake.claude_detect_delay = 1;
        let patient = Timing {
            readiness: Duration::from_millis(200),
            prompt: Duration::ZERO,
            poll: Duration::from_millis(1),
        };
        let task = dispatch(&mut store, &mut fake, "w52:p1", &patient).unwrap();
        let split_index = fake
            .calls
            .iter()
            .position(|c| c.argv[1] == "pane" && c.argv[2] == "split")
            .unwrap();
        let rename_index = fake
            .calls
            .iter()
            .position(|c| c.argv[1] == "agent" && c.argv[2] == "rename")
            .unwrap();
        let list_calls_between = fake.calls[split_index..rename_index]
            .iter()
            .filter(|c| c.argv[1] == "agent" && c.argv[2] == "list")
            .count();
        assert_eq!(
            list_calls_between, 2,
            "must poll twice (miss, then detect) before renaming"
        );
        assert_eq!(fake.called("agent", "rename")[0].argv[3], task.pane);
    }

    /// Card `20261124-b-976ac1`: a command-routed pane Herdr never
    /// detects is retried once in a fresh pane, and the brief is delivered
    /// there. Both panes reach the routing log (`event=pane` via
    /// `record_pane`).
    #[test]
    fn a_command_route_never_detected_first_pane_is_retried_once_and_the_dispatch_starts() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        // Two intercepted misses exhaust `timing()`'s zero readiness budget
        // and its one re-probe; the retry's `wait_detected` then sees the
        // fresh pane.
        fake.claude_detect_delay = 2;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("pane", "split").len(), 2);
        assert!(fake.called("agent", "start").is_empty());
        assert_eq!(fake.called("agent", "rename").len(), 1);
        assert_eq!(store.panes.len(), 2, "both attempts are in the routing log");
        let (first, second) = (store.panes[0].1.clone(), store.panes[1].1.clone());
        assert_ne!(first, second);
        let closed: Vec<_> = fake
            .called("pane", "close")
            .iter()
            .map(|c| c.argv[3].clone())
            .collect();
        assert_eq!(closed, [first]);
        assert_eq!(task.pane, second);
        assert_eq!(fake.called("agent", "rename")[0].argv[3], second);
        assert_eq!(store.started, ["example-builder"]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("retrying once in a fresh pane")));
        assert!(evidence(&store, "never-started-first-pane").is_some());
        assert!(evidence(&store, "failed-to-start").is_none());
    }

    /// Card `20261124-b-976ac1`: both command-routed panes go undetected.
    /// That is retried once and then fails `never-started`, not `start-error`.
    #[test]
    fn a_command_route_never_detected_pane_is_retried_once_then_fails_never_started() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        fake.claude_detect_delay = usize::MAX;
        let impatient = Timing {
            readiness: Duration::from_millis(5),
            prompt: Duration::ZERO,
            poll: Duration::from_millis(1),
        };
        let error = dispatch(&mut store, &mut fake, "w52:p1", &impatient).unwrap_err();
        assert!(error.to_string().contains("never detected"), "{error}");
        assert!(fake.called("agent", "rename").is_empty());
        assert!(fake.called("agent", "start").is_empty());
        assert_eq!(fake.called("pane", "split").len(), 2);
        assert_eq!(fake.called("pane", "close").len(), 2);
        assert_eq!(store.panes.len(), 2);
        assert!(fake.called("agent", "prompt").is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "never-started");
        let first = evidence(&store, "never-started-first-pane")
            .expect("the closed first pane must leave its own evidence");
        assert!(first.starts_with("reason: never-started\n"), "{first}");
        let last = evidence(&store, "failed-to-start").expect("final evidence");
        assert!(last.starts_with("reason: never-started\n"), "{last}");
    }

    /// Card `20261124-b-976ac1`: only a never-detected miss is retried on
    /// the command route. A pane-run spawn failure is `start-error` on the
    /// one pane it had.
    #[test]
    fn a_command_route_start_error_is_not_retried() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        fake.fail = Some("run");
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert_eq!(fake.called("pane", "split").len(), 1);
        assert_eq!(closed_panes(&fake), [store.panes[0].1.as_str()]);
        assert!(fake.called("agent", "rename").is_empty());
        assert!(fake.called("agent", "prompt").is_empty());
        assert_eq!(store.panes.len(), 1);
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "start-error");
        assert!(store
            .warnings
            .iter()
            .all(|w| !w.contains("retrying once in a fresh pane")));
    }

    /// Card `20261218-b-ff0aed`: the store's snapshot is released exactly
    /// once per dispatch — after the prompt landed, and on a failed
    /// admission, agent start, or prompt too.
    #[test]
    fn lane_env_snapshot_is_released_once_after_the_prompt_and_on_failure() {
        let (_sandbox, mut store, mut fake) = fixture();
        let path = store.launch.project_root.join("snapshot.env");
        store.lane_env_file = Some(path.clone());
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper".into());
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.lane_env_released, 1);
        assert!(fs::read_to_string(task_dir(&task.launch).join("launch.sh"))
            .unwrap()
            .contains(&format!(". {};", quote(&path.to_string_lossy()))));

        for failure in ["admission", "start", "setup"] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.lane_env_file = Some(path.clone());
            store.admission_failed = failure == "admission";
            store.setup_failed = failure == "setup";
            fake.fail = (failure == "start").then_some("start");
            dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert_eq!(store.lane_env_released, 1, "{failure}");
        }
    }

    /// A pane whose agent never came up is relaunched from
    /// `prompt_dispatch`, after the start phase ended. Revert: release the
    /// lane environment once the agent has started, and the second setup
    /// line no longer sources it.
    #[test]
    fn a_prompt_phase_restart_still_sources_the_lane_env_snapshot() {
        let (_sandbox, mut store, mut fake) = fixture();
        let path = store.launch.project_root.join("snapshot.env");
        store.lane_env_file = Some(path.clone());
        fake.blank_starts = 1;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let sourced = format!(". {};", quote(&path.to_string_lossy()));
        let runs = fake.called("pane", "run");
        assert_eq!(runs.len(), 2, "the first launch and its retry");
        for run in runs {
            assert!(run.argv[4].contains(&sourced), "{}", run.argv[4]);
        }
        assert_eq!(store.lane_env_released, 1);
    }

    /// Herdr can take minutes to detect an agent, and every other dispatch
    /// and queue drain waits only 30 seconds for the fleet lock. Revert:
    /// hold the lock through the agent start, and the calls after the
    /// launch line are made with it held.
    #[test]
    fn the_fleet_lock_is_free_from_the_launch_line_to_the_prompt() {
        for command_route in [false, true] {
            let (_sandbox, mut store, mut fake) = fixture();
            if command_route {
                store.launch.kind = "claude".into();
                store.launch.command = Some("wrapper".into());
                fake.command_route = true;
                fake.claude_detect_delay = 1;
            }
            let patient = Timing {
                readiness: Duration::from_millis(200),
                prompt: Duration::ZERO,
                poll: Duration::from_millis(1),
            };
            dispatch(&mut store, &mut fake, "w52:p1", &patient).unwrap();
            let launch_line = fake
                .calls
                .iter()
                .position(|c| c.argv[1] == "pane" && c.argv[2] == "run")
                .unwrap();
            let (reserving, starting) = fake.fleet_held.split_at(launch_line);
            assert!(reserving.iter().all(|held| *held), "{reserving:?}");
            assert!(starting.iter().all(|held| !held), "{starting:?}");
        }
    }

    /// The never-detected retry takes the lock again, only to open its
    /// fresh pane: neither pane's detection wait runs under it.
    #[test]
    fn a_never_detected_retry_locks_only_to_open_its_fresh_pane() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper".into());
        fake.command_route = true;
        // The first wait's one probe and its re-probe both miss.
        fake.claude_detect_delay = 2;
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("pane", "split").len(), 2);
        let first_line = fake
            .calls
            .iter()
            .position(|c| c.argv[1] == "pane" && c.argv[2] == "run")
            .unwrap();
        let locked: Vec<_> = fake.calls[first_line..]
            .iter()
            .zip(&fake.fleet_held[first_line..])
            .filter(|(_, held)| **held)
            .map(|(call, _)| format!("{} {}", call.argv[1], call.argv[2]))
            .collect();
        assert!(locked.iter().any(|call| call == "pane split"), "{locked:?}");
        assert!(
            locked.iter().all(|call| matches!(
                call.as_str(),
                "pane layout" | "pane split" | "pane resize" | "pane rename"
            )),
            "{locked:?}"
        );
    }

    /// The reservation is on record before the lock is dropped, so other
    /// admissions count it while the agent starts, and a failed start
    /// records the outcome that frees it.
    #[test]
    fn a_reservation_is_recorded_before_launch_and_a_failed_launch_releases_it() {
        let (_sandbox, mut store, mut fake) = fixture();
        let placement = PanePlacement::Beside("w52:p1".into());
        let reserved =
            reserve_dispatch_at(&mut store, &mut fake, &placement, FleetLock::Acquire).unwrap();
        assert_eq!(store.locks.load(Ordering::SeqCst), 0, "lock dropped");
        assert_eq!(store.dispatched, ["example-builder"]);
        assert_eq!(store.panes.len(), 1);
        assert!(store.failed_to_start.is_empty());
        assert!(fake.called("pane", "run").is_empty());
        assert!(fake.called("agent", "start").is_empty());

        fake.fail = Some("start");
        assert!(launch_reserved(
            &mut store,
            &mut fake,
            reserved,
            &timing(),
            FleetLock::Acquire
        )
        .is_err());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].0, "example-builder");
        assert_eq!(store.failed_to_start[0].1, store.panes[0].1);
        assert_eq!(store.released, 1);
    }

    /// Card `20261225-b-639769`: a halt set after the reservation starts no
    /// agent, closes the unused pane, and is recorded as a halt before the
    /// pane is. Revert: drop `launch_reserved`'s halt check and the agent
    /// starts.
    #[test]
    fn a_halt_set_after_the_reservation_releases_it_without_starting_the_agent() {
        let (_sandbox, mut store, mut fake) = fixture();
        let placement = PanePlacement::Beside("w52:p1".into());
        let reserved =
            reserve_dispatch_at(&mut store, &mut fake, &placement, FleetLock::Acquire).unwrap();

        store.halt_failed = true;
        let error = launch_reserved(
            &mut store,
            &mut fake,
            reserved,
            &timing(),
            FleetLock::Acquire,
        )
        .err()
        .expect("a halted launch is refused");
        assert!(error.to_string().contains("project halt active"), "{error}");
        assert!(fake.called("pane", "run").is_empty());
        assert!(fake.called("agent", "start").is_empty());
        let closed = fake.called("pane", "close");
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].argv[3], store.panes[0].1);
        assert_eq!(
            store.failed_to_start,
            [(
                "example-builder".to_string(),
                String::new(),
                "start-error".to_string()
            )]
        );
        assert_eq!(store.released, 1);
        assert_eq!(store.lane_env_released, 1);
    }

    /// The unused pane of a halted launch that will not close stays named
    /// on the record, and the halt is still the error reported.
    #[test]
    fn a_halted_launch_whose_pane_will_not_close_records_that_pane() {
        let (_sandbox, mut store, mut fake) = fixture();
        let placement = PanePlacement::Beside("w52:p1".into());
        let reserved =
            reserve_dispatch_at(&mut store, &mut fake, &placement, FleetLock::Acquire).unwrap();

        store.halt_failed = true;
        fake.fail = Some("close");
        let error = launch_reserved(
            &mut store,
            &mut fake,
            reserved,
            &timing(),
            FleetLock::Acquire,
        )
        .err()
        .expect("a halted launch is refused");
        assert!(error.to_string().contains("project halt active"), "{error}");
        assert!(fake.called("agent", "start").is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].1, store.panes[0].1);
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("could not close unused pane")));
    }

    #[test]
    fn missing_wrapper_and_unsafe_ids_or_roles_refuse_before_pane_creation() {
        for (field, value) in [
            ("kind", "claude"),
            ("task", "../escape"),
            ("role", "fixer"),
            ("auth", "TOKEN;exit"),
        ] {
            let (_sandbox, mut store, mut fake) = fixture();
            match field {
                "kind" => store.launch.kind = value.into(),
                "task" => store.launch.task_id = value.into(),
                "role" => store.launch.role = value.into(),
                "auth" => store.launch.clear_auth = vec![value.into()],
                _ => unreachable!(),
            }
            assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
            assert!(fake.called("pane", "split").is_empty());
        }
    }

    /// Give the fixture the lane a real dispatch has: trust is only written
    /// ahead of admission, and recorded, for one of the project's own.
    fn use_task_lane(store: &mut Store) {
        store.launch.cwd = store
            .launch
            .project_root
            .join(".multiverse/worktrees")
            .join(&store.launch.task_id);
    }

    /// How many lanes have a trust record in the fixture's fleet state.
    fn trust_records(sandbox: &Sandbox) -> usize {
        fn count(dir: &Path) -> usize {
            fs::read_dir(dir).map_or(0, |entries| {
                entries
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        if path.is_dir() {
                            count(&path)
                        } else {
                            1
                        }
                    })
                    .sum()
            })
        }
        count(&sandbox.0.join("runtime/lane-trust"))
    }

    /// Card `20261229-b-fce3b7`: a dispatch killed while its lane was
    /// tentative left the entry, and the next one to prepare the lane is
    /// refused. Revert: own only an entry this attempt added and it stays.
    #[test]
    fn a_refusal_withdraws_the_entry_a_killed_dispatch_left_for_the_same_lane() {
        for kind in ["codex", "grok", "antigravity"] {
            let (sandbox, mut store, mut fake) = agy_fixture();
            store.launch.kind = kind.into();
            let config = sandbox.0.join("config").display().to_string();
            store.launch.environment.extend([
                ("CODEX_HOME".into(), config.clone()),
                ("GROK_HOME".into(), config),
            ]);
            seed_agy_settings(&sandbox, json!([store.launch.project_root]));
            let path = sandbox.0.join(match kind {
                "codex" => "config/config.toml",
                "grok" => "config/trusted_folders.toml",
                _ => "home/.gemini/antigravity-cli/settings.json",
            });
            let task = store.launch.task_id.clone();
            let trusted = || fs::read_to_string(&path).unwrap().contains(&task);
            fs::create_dir_all(&store.launch.cwd).unwrap();
            drop(TentativeTrust::write(&store.launch).unwrap());
            fs::remove_dir_all(&store.launch.cwd).unwrap();
            assert!(trusted(), "{kind}: killed before it could withdraw");

            store.admission_failed = true;
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(error.to_string().contains("admission"), "{kind}: {error}");
            assert!(!trusted(), "{kind}");
            assert_eq!(trust_records(&sandbox), 0, "{kind}");
            assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        }
    }

    /// An admitted dispatch's entry is recorded even when none was written
    /// ahead of admission, under the lane's own name for an `--into` round,
    /// and goes once the worktree does. Revert: pass no records from
    /// `ensure_codex_trust` or `ensure_grok_trust` and it stays for good.
    #[test]
    fn an_admitted_lanes_entry_is_recorded_and_goes_with_its_worktree() {
        for (kind, home, file) in [
            ("codex", "CODEX_HOME", "config.toml"),
            ("grok", "GROK_HOME", "trusted_folders.toml"),
        ] {
            let (sandbox, mut store, _fake) = fixture();
            let config = sandbox.0.join("config");
            store.launch.kind = kind.into();
            store.launch.cwd = sandbox.0.join(".multiverse/worktrees/owner");
            store
                .launch
                .environment
                .retain(|(key, _)| key == "MULTIVERSE_STATE_DIR");
            store
                .launch
                .environment
                .push((home.into(), config.display().to_string()));
            fs::create_dir_all(&store.launch.cwd).unwrap();
            let launch = store.launch.clone();
            trust_launch_directories(&mut store, &launch).unwrap();
            assert_eq!(trust_records(&sandbox), 1, "{kind}: only the lane's");

            let state = sandbox.0.join("runtime");
            let kept = prune_lane_trust(&state, &sandbox.0, None, None).unwrap();
            assert!(kept.is_empty(), "{kept:?}");
            fs::remove_dir_all(&launch.cwd).unwrap();
            let cleanups = prune_lane_trust(&state, &sandbox.0, None, None).unwrap();

            assert_eq!(cleanups.len(), 1, "{kind}");
            assert_eq!(cleanups[0].lane, "owner");
            assert_eq!(cleanups[0].removed, [config.join(file)]);
            let text = fs::read_to_string(config.join(file)).unwrap();
            assert!(!text.contains("worktrees/owner"), "{text}");
            let root = format!("\"{}\"", sandbox.0.display());
            assert!(text.contains(&root), "{text}");
        }
    }

    /// Finding 5: concurrency/project/seat-cap admission is re-verified
    /// against *current* fleet state right after the fleet lock is taken,
    /// not trusted from plan time. Card `20261225-b-fcf91a`: the lane
    /// prepared before it, and that lane's trust entry, go again.
    #[test]
    fn a_refused_admission_leaves_no_lane_and_no_trust_entry() {
        for (kind, home, trust_store) in [
            ("codex", "CODEX_HOME", "config.toml"),
            ("grok", "GROK_HOME", "trusted_folders.toml"),
        ] {
            let (sandbox, mut store, mut fake) = fixture();
            store.launch.kind = kind.into();
            use_task_lane(&mut store);
            let config = sandbox.0.join("config");
            store
                .launch
                .environment
                .retain(|(key, _)| key == "MULTIVERSE_STATE_DIR");
            store
                .launch
                .environment
                .push((home.into(), config.display().to_string()));
            store.admission_failed = true;
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(error.to_string().contains("admission"));
            assert!(fake.called("pane", "split").is_empty());
            assert_eq!(store.prepared_under_fleet, [false]);
            assert!(!store.launch.cwd.exists(), "{kind}: the lane must be gone");
            // The store exists, so the lane was in it until the refusal.
            let trust = fs::read_to_string(config.join(trust_store)).unwrap();
            assert_eq!(trust, "", "{kind}");
            assert_eq!(trust_records(&sandbox), 0, "{kind}");
            assert!(store.dispatched.is_empty());
            assert!(store.failed_to_start.is_empty());
            assert_eq!(store.released, 1);
            assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        }
    }

    /// Revert: withdraw after every successful trust write, not only one that
    /// added the lane, and the Codex and Grok entries are gone.
    #[test]
    fn a_refused_admission_keeps_a_trust_entry_the_lane_already_had() {
        for kind in ["codex", "grok", "antigravity"] {
            let (sandbox, mut store, mut fake) = agy_fixture();
            store.launch.kind = kind.into();
            let lane = store.launch.cwd.clone();
            let config = sandbox.0.join("config");
            let seed = |variable: &str, file: &str, entry: String| {
                let path = config.join(file);
                fs::write(&path, &entry).unwrap();
                let home = (variable.to_owned(), config.display().to_string());
                (vec![home], path, entry.into_bytes())
            };
            let (environment, path, before) = match kind {
                "codex" => seed(
                    "CODEX_HOME",
                    "config.toml",
                    format!(
                        "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                        lane.display()
                    ),
                ),
                "grok" => seed(
                    "GROK_HOME",
                    "trusted_folders.toml",
                    format!(
                        "[folders.\"{}\"]\ntrusted = true\ndecided_at = 1\n",
                        lane.display()
                    ),
                ),
                _ => {
                    let folders = json!([store.launch.project_root, lane]);
                    let (path, before) = seed_agy_settings(&sandbox, folders);
                    (Vec::new(), path, before)
                }
            };
            store.launch.environment.extend(environment);
            store.admission_failed = true;
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(error.to_string().contains("admission"), "{kind}: {error}");
            assert_eq!(store.prepared_under_fleet, [false]);
            assert!(!lane.exists(), "{kind}: the lane must be gone");
            assert_eq!(fs::read(&path).unwrap(), before, "{kind}");
            assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        }
    }

    /// Card `20261225-b-fcf91a`. Revert: prepare after `lock_fleet` and the
    /// first case reports the lock held.
    #[test]
    fn the_lane_is_prepared_before_the_fleet_lock_when_the_store_allows_it() {
        for (tentative, lane_stands, held) in [
            (true, true, vec![false]),
            (false, true, vec![true]),
            // Something took its task id while it waited for the lock.
            (true, false, vec![false, true]),
        ] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.tentative = tentative;
            store.lane_stands = lane_stands;
            let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            assert_eq!(store.prepared_under_fleet, held);
            assert!(task_dir(&task.launch).join("brief.md").is_file());
            assert_eq!(store.dispatched, ["example-builder"]);
        }
    }

    /// Card `20261225-b-fcf91a`, a queue drain's start: the caller takes the
    /// fleet lock after the lane is ready. A start that is refused, or whose
    /// lane is gone, prepares nothing under that lock, and the lane and its
    /// trust entry stay until the caller has released it. Revert: fall back
    /// to preparing under the lock and the second case starts.
    #[test]
    fn a_caller_that_takes_the_lock_itself_starts_only_the_lane_it_prepared() {
        for (lane_stands, interrupted, refusal) in [
            (true, false, None),
            (false, false, Some("removed or replaced")),
            (true, true, Some("interrupted")),
        ] {
            let (sandbox, mut store, mut fake) = fixture();
            use_task_lane(&mut store);
            store.lane_stands = lane_stands;
            if interrupted {
                store.signal.store(15, Ordering::SeqCst);
            }
            let placement = PanePlacement::Beside("w52:p1".into());
            let config = sandbox.0.join("config/config.toml");
            let task = store.launch.task_id.clone();
            let trusted = || fs::read_to_string(&config).unwrap().contains(&task);

            let mut lane = prepare_tentative_lane(&mut store).unwrap().unwrap();
            assert!(trusted(), "{refusal:?}");
            let result = {
                let _fleet = store.lock_fleet().unwrap();
                reserve_tentative_at(&mut store, &mut fake, &placement, &mut lane)
            };
            assert_eq!(store.prepared_under_fleet, [false], "{refusal:?}");
            let Some(refusal) = refusal else {
                result.unwrap();
                assert_eq!(store.dispatched, ["example-builder"]);
                assert!(trusted(), "a recorded lane keeps its entry");
                continue;
            };
            let error = result.err().unwrap().to_string();
            assert!(error.contains(refusal), "{error}");
            assert!(store.dispatched.is_empty());
            assert!(trusted(), "taken back only once the lock is free");
            lane.discard(&mut store);
            assert!(!store.launch.cwd.exists());
            assert!(!trusted());
            assert!(fake.called("pane", "split").is_empty());
        }
    }

    /// Whether the lane could be prepared never decides what admission says.
    #[test]
    fn a_failed_tentative_lane_is_removed_and_reported_only_after_admission() {
        for (admission_failed, reported) in [(true, "admission"), (false, "worktree create")] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.prepare_failed = true;
            store.admission_failed = admission_failed;
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(error.to_string().contains(reported), "{error}");
            assert_eq!(store.prepared_under_fleet, [false]);
            assert!(!store.launch.cwd.exists());
            assert!(store.dispatched.is_empty());
            assert_eq!(store.released, 1);
        }
    }

    #[test]
    fn halt_recheck_refuses_immediately_before_pane_creation() {
        // Finding 5: the fleet could have been halted after planning
        // finished; this is the last check before a pane actually exists,
        // run after naming (so the dispatch is still on record) but before
        // `pane split`.
        let (_sandbox, mut store, mut fake) = fixture();
        store.halt_failed = true;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("halt"));
        assert!(fake.called("pane", "split").is_empty());
        assert_eq!(store.dispatched, ["example-builder"]);
        assert_eq!(store.failed_to_start.len(), 1);
    }

    #[test]
    fn codex_claude_and_grok_dispatch_argv_logs_are_unchanged() {
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let start = &fake.called("agent", "start")[0].argv;
        assert_eq!(
            start[start.iter().position(|s| s == "--kind").unwrap() + 1],
            "codex"
        );
        assert_eq!(start_native_args(&fake), task.launch.native_args);
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert!(fake.called("agent", "start").is_empty());
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert!(
            script.contains("CACHE='1' 'test-wrapper' '--model' 'test-model' '--effort' 'high'")
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());

        let (_sandbox, mut store, mut fake) = grok_fixture();
        store.launch.native_args =
            argv::native_args("test-model", "grok", Some("low"), &store.launch.cwd);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let start = &fake.called("agent", "start")[0].argv;
        assert_eq!(
            start[start.iter().position(|s| s == "--kind").unwrap() + 1],
            "grok"
        );
        assert_eq!(start_native_args(&fake), task.launch.native_args);
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::runner::test_support::{fixture, timing, Fake, Sandbox, Store};

    fn assert_untouched(sandbox: &Sandbox, store: &Store, fake: &Fake) {
        assert!(fake.calls.is_empty(), "{:?}", fake.calls);
        assert!(store.prepared_under_fleet.is_empty(), "no lane");
        assert!(store.dispatched.is_empty(), "no record");
        assert!(store.failed_to_start.is_empty(), "no record");
        assert!(!store.launch.cwd.exists());
        assert!(!sandbox.0.join("runtime").join("lane-guard").exists());
        assert!(!sandbox.0.join(".multiverse").exists());
    }

    /// One clear error, before a lane, a guard, a record or a pane exists.
    #[test]
    fn windows_refuses_a_dispatch_before_it_writes_anything() {
        let (sandbox, mut store, mut fake) = fixture();
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("starting an agent is not supported on Windows yet"),
            "{error}"
        );
        assert!(error.contains("20261229-b-ca0f0b"), "{error}");
        assert_untouched(&sandbox, &store, &fake);
        // A snapshot of the lane environment made before the dispatch goes.
        assert_eq!(store.lane_env_released, 1);
    }

    /// A queue drain prepares its lane ahead of the fleet lock, and may hold
    /// that lock itself.
    #[test]
    fn windows_refuses_a_queue_drains_start_before_it_writes_anything() {
        let (sandbox, mut store, mut fake) = fixture();
        let error = prepare_tentative_lane(&mut store).unwrap().err().unwrap();
        assert!(error.to_string().contains("not supported on Windows yet"));
        for lock in [FleetLock::Acquire, FleetLock::AlreadyHeld] {
            let placement = PanePlacement::NewWorkspace {
                label: "queue".into(),
            };
            let error = reserve_dispatch_at(&mut store, &mut fake, &placement, lock)
                .err()
                .unwrap();
            assert!(error.to_string().contains("not supported on Windows yet"));
        }
        assert_untouched(&sandbox, &store, &fake);
    }
}
