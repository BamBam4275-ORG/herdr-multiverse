//! Runs a planned dispatch: acquires the fleet lock, starts the
//! Herdr agent, releases before the readiness wait.
//!
//! The planner, lock, and worktree modules are separate ownership lanes.
//! [`DispatchStore`] is their required adapter: it must allocate/rebind the
//! task under the project lock and create/adopt/verify writer worktrees.
//! Neither this module nor a Herdr state alone declares a task successful.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, SystemTime};

use mv_herdr::argv::HerdrCommand;
use mv_herdr::envelope::CommandResult;
use time::OffsetDateTime;

use crate::limits;

mod access;
mod agy_trust;
mod delivery;
mod failed_start;
mod guards;
#[cfg(windows)]
mod lane_launch;
pub(crate) mod lane_trust;
mod orchestration;
mod pane_layout;
mod platform;
mod reader_sandbox;
mod screens;
#[cfg(test)]
mod test_support;
mod waits;

pub use access::{configured_hub_root, TentativeTrust};
pub use delivery::{deliver_brief_to, deliver_heartbeat, deliver_prompt_to, Heartbeat};
pub use guards::{
    lane_guard_path_line, lane_guard_scripts, lane_guard_task_dir, launchctl_guard_script,
    launchd_guard_script, remove_lane_guard, ssh_guard_scripts, systemctl_guard_script,
    write_lane_guard, write_ssh_guard, BuildHostGuard, BuildHostRule, LaneGuardBinaries,
    LaneGuardHooks, ProductionHost, ProductionHostRule, SshGuard, BUILD_HOST_REFUSED_EXIT,
    LANE_GUARD_DIR, LANE_GUARD_REFUSED_EXIT, LAUNCHCTL_PATH, LAUNCHCTL_READ_ONLY, SYSTEMCTL_PATH,
    SYSTEMCTL_READ_ONLY,
};
#[cfg(windows)]
pub use lane_launch::{
    cmd_lane_line, powershell_lane_line, LaneFileError, LaneLaunch, LaneProcess, LANE_FILE_ENV,
    LANE_PROGRAM_ENV, LANE_RUN,
};
pub use lane_trust::{prune_lane_trust, LaneTrustCleanup};
pub use orchestration::{
    dispatch, launch_reserved, prepare_tentative_lane, prompt_dispatch, reserve_dispatch_at,
    reserve_tentative_at, start_dispatch, start_dispatch_at, FleetLock, PanePlacement,
    ReservedDispatch, StartedDispatch, TentativeLane,
};
pub use pane_layout::teardown;
pub use platform::{
    command_launch_line, command_launch_line_with_env, environment_setup_line, host_load_per_cpu,
    pane_label,
};
use platform::{native_args_can_be_typed, OwnTaskDir};
pub use reader_sandbox::{applies as reader_sandbox_applies, SANDBOX_EXEC_PATH};
pub(crate) use screens::{
    attention, composer_marker, distinctive_tail, is_antigravity_kind, strip_composer_noise,
    visible,
};
pub use screens::{
    attention_reason, attention_reason_for, dialog_or_menu_reason, human_dialog,
    pane_has_open_menu, parked_prompt, DIALOG_MENU_MARKERS, PICKER_PROMPT,
};
pub(crate) use waits::wait_agy_ready_for_seed;
pub use waits::{
    agent_snapshot, load_multiplier, no_status_reason, wait_for_result, wait_ready, NoStatusReason,
    Timing, TurnGate, LOAD_MULTIPLIER_CAP,
};

/// Errors produced while preparing, starting, or driving a dispatch.
#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    /// A dispatch was refused outright, with a human-readable reason (e.g.
    /// a failed admission check or an exhausted agent-name budget).
    #[error("{0}")]
    Refused(String),
    /// A lower-level Herdr protocol/transport call failed.
    #[error("{0}")]
    Herdr(#[from] mv_herdr::error::HerdrError),
    /// A filesystem or process I/O call failed.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// The pane is up but showing something (a dialog, a menu) a human must
    /// resolve before the runner can continue.
    #[error("agent {agent} in pane {pane} needs attention: {reason}")]
    NeedsAttention {
        agent: String,
        pane: String,
        reason: String,
    },
    /// A signal told this process to stop before the lane was recorded as
    /// started. See [`DispatchStore::hold_interrupts`].
    #[error("dispatch interrupted")]
    Interrupted,
}

/// Whether this process was told to stop while a dispatch held its signals
/// ([`DispatchStore::hold_interrupts`]). The default never is.
#[derive(Debug, Clone, Default)]
pub struct Interrupt(Arc<AtomicUsize>);

impl Interrupt {
    /// An interrupt that is set once `signal` holds a signal number.
    pub fn new(signal: Arc<AtomicUsize>) -> Self {
        Self(signal)
    }

    /// Whether a signal has arrived.
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst) != 0
    }

    fn check(&self) -> Result<(), RunnerError> {
        if self.is_set() {
            return Err(RunnerError::Interrupted);
        }
        Ok(())
    }
}

/// Fully bound launch, returned by `DispatchStore::prepare` while both locks
/// are held. `native_args` starts with native model/effort arguments from
/// `mv-herdr` and provider permission/deny rules `prepare` already applied;
/// [`dispatch`] appends the Codex `fleet` profile definition to it (see
/// `apply_codex_worktree_permissions`) so the `default_permissions="fleet"`
/// select `native_args` already carried is never an undefined profile.
#[derive(Debug, Clone)]
pub struct PreparedLaunch {
    pub project_root: PathBuf,
    /// Configured project name, the `<name>` of its `[projects.<name>]`.
    pub project: String,
    pub cwd: PathBuf,
    pub task_id: String,
    pub agent_name: String,
    pub role: String,
    pub kind: String,
    pub model: String,
    pub seat: String,
    pub brief: String,
    pub native_args: Vec<String>,
    /// Account environment; `dispatch` binds MULTIVERSE_TASK_ID to this task
    /// and MULTIVERSE_PROJECT to its project.
    pub environment: Vec<(String, String)>,
    pub clear_auth: Vec<String>,
    /// Trusted configuration command, including any leading env assignments.
    pub command: Option<String>,
}

/// State integration boundary, with no permissive production default.
/// Guards must own their locks and unlock on drop. All callbacks from
/// `recheck_admission` up through `record_pane` run with the fleet lock
/// held, except that `prepare` and `lane_prepared` run before it is taken
/// when `begin_tentative_lane` allows it. Both always hold the project
/// lock. The agent itself starts after the fleet lock is released, so
/// `record_dispatch` is what reserves the seat, the fleet slot, and the
/// agent name for it until an outcome is recorded. `prepare` must preserve
/// review/exclusion decisions, bind a free task id, verify the lane, and
/// copy inputs before returning. Policy and Git lifecycle stay in
/// their owning modules rather than being guessed here.
pub trait DispatchStore {
    /// Lock guard type returned by [`lock_fleet`](Self::lock_fleet) and
    /// [`lock_project`](Self::lock_project); dropping it releases the lock.
    type Guard;
    /// Acquire the fleet-wide lock, held until the returned guard drops.
    fn lock_fleet(&mut self) -> Result<Self::Guard, RunnerError>;
    /// Acquire the per-project lock, held until the returned guard drops.
    fn lock_project(&mut self) -> Result<Self::Guard, RunnerError>;
    /// Slow, fleet-wide work owed before admission, run without the fleet
    /// lock: a pass over every configured project can take minutes, and
    /// every other dispatch gives up on that lock after 30 seconds (card
    /// `20261225-b-e067c8`). Nothing it learns may be trusted by
    /// [`recheck_admission`](Self::recheck_admission), which counts again
    /// under the lock. Only [`FleetLock::Acquire`] calls it. An `Err`
    /// refuses the dispatch as an admission refusal does.
    fn converge_before_admission(&mut self) -> Result<(), RunnerError> {
        Ok(())
    }
    /// Re-verify concurrency, project floors/ceilings, and the selected
    /// seat's own cap against *current* fleet state — a fresh chain walk,
    /// not the plan-time answer — while the fleet lock is held and before
    /// the project lock/[`prepare`](Self::prepare) even runs. Python's
    /// `concurrency_or_raise` + `project_slots_or_raise` +
    /// `recheck_seat_cap` (`runner.py:2440-2452`). The default is a no-op:
    /// a store with nothing to recheck yet must not start refusing every
    /// dispatch; a real adapter overrides this with
    /// `crate::dispatch::check_fleet_capacity` and a fresh selector chain
    /// walk.
    fn recheck_admission(&mut self) -> Result<(), RunnerError> {
        Ok(())
    }
    /// Whether to prepare the lane now, before the fleet lock is taken. It
    /// is tentative until admission: creating a worktree takes minutes on a
    /// loaded host, and every other dispatch gives up on that lock after 30
    /// seconds (card `20261225-b-fcf91a`). A store that returns `true` must
    /// implement [`discard_tentative_lane`](Self::discard_tentative_lane)
    /// and [`tentative_lane_trusted`](Self::tentative_lane_trusted), and
    /// keep the lane's task id through
    /// [`recheck_admission`](Self::recheck_admission). `false`, the
    /// default, prepares it under the lock instead. Only
    /// [`FleetLock::Acquire`] and [`prepare_tentative_lane`] ask.
    fn begin_tentative_lane(&mut self) -> bool {
        false
    }
    /// Bind and prepare a launch for a planned dispatch, with the project
    /// lock held — see the trait-level doc above for everything this must do
    /// before returning.
    fn prepare(&mut self) -> Result<PreparedLaunch, RunnerError>;
    /// The task directory now holds the brief and this run's launch id, and
    /// nothing is recorded yet. The project lock [`prepare`](Self::prepare)
    /// ran under is still held: once it is free, a queue drain may replace
    /// the lane, and the launch id on disk is then the replacement's (card
    /// `20261229-b-ff08a8`). Do nothing slow here, and take no other lock.
    fn lane_prepared(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError> {
        let _ = launch;
        Ok(())
    }
    /// `trust` was written for the tentative lane just prepared. The store
    /// keeps it, and withdraws it only where it removes that lane, by the
    /// same ownership decision under the same project lock: a replacement
    /// under the same task id has the same lane path, and so the same entry.
    fn tentative_lane_trusted(&mut self, trust: TentativeTrust) {
        let _ = trust;
    }
    /// Asked under the fleet lock once admission has passed: whether the
    /// tentative lane is still this dispatch's own. `false` when something
    /// else took its task id in the meantime; the store has then removed
    /// what was still its own already, and the lane is prepared again under
    /// the lock.
    fn tentative_lane_stands(&mut self) -> bool {
        true
    }
    /// Remove everything [`prepare`](Self::prepare) and the brief left
    /// behind for a tentative lane that was refused, or that could not be
    /// prepared: worktree, branch, task directory, and the trust entry of
    /// [`tentative_lane_trusted`](Self::tentative_lane_trusted). Called
    /// without the fleet lock. A lane something else replaced or recorded is
    /// kept, with its trust entry.
    fn discard_tentative_lane(&mut self) {}
    /// The work that starts now is `phase` of the fleet lock's hold, for a
    /// store that reports long holds.
    fn enter_fleet_phase(&mut self, phase: &'static str) {
        let _ = phase;
    }
    /// Worker-only environment path the launch line sources: a private
    /// snapshot of the bytes [`prepare`](Self::prepare) validated, never the
    /// live configured path (card `20261218-b-ff0aed`). Other launchers
    /// leave it unset.
    fn lane_env_file(&self) -> Option<&Path> {
        None
    }
    /// The `sandbox-exec` that critic and scout launches must run under, or
    /// `None` when the project's `reader_sandbox` switch is off. With one
    /// set, a launch that cannot be sandboxed is refused.
    fn reader_sandbox(&self) -> Option<&Path> {
        None
    }
    /// What the `ssh`, `scp` and `sftp` wrappers in the lane guard directory
    /// `dir` enforce, or `None` when neither a build host nor a production
    /// host is configured. Asked at every start, without the fleet lock.
    fn ssh_guard(&mut self, dir: &Path) -> Option<SshGuard> {
        let _ = dir;
        None
    }
    /// Remove the [`lane_env_file`](Self::lane_env_file) snapshot. Called
    /// once per dispatch: when [`prompt_dispatch`] ends, since its
    /// never-started retry sources the snapshot again, or when an earlier
    /// phase fails.
    fn release_lane_env(&mut self) {}
    /// Hub root resolved from this dispatch's already loaded configuration.
    /// Stores without a configured hub grant no additional access. Never load
    /// ambient configuration here; the adapter owns the dispatch's inputs.
    fn hub_root(&self) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }
    /// Names of agents with no terminal outcome recorded yet, used as the
    /// starting "taken" set for [`unique_agent_name`](Self::unique_agent_name)
    /// so a freshly minted name can't collide with one still running. It must
    /// include every dispatch whose agent is still starting: that happens
    /// outside the fleet lock, before Herdr lists the name.
    fn unfinished_agent_names(&mut self) -> Result<HashSet<String>, RunnerError>;
    /// Recompute collision names from the original project/role/seat when
    /// available, including the shorter project budget for each instance.
    fn unique_agent_name(
        &self,
        base: &str,
        taken: &HashSet<String>,
    ) -> Result<String, RunnerError> {
        unique_agent_name(base, taken)
    }
    /// Hold the signals that would end this process, and return what tells
    /// the runner one arrived. Called right before
    /// [`record_dispatch`](Self::record_dispatch): from there until
    /// [`record_started`](Self::record_started), dying on the spot would
    /// leave a reservation, and soon an idle pane, that nobody owns. The
    /// runner instead closes the pane, records the failure, and calls
    /// [`release_interrupts`](Self::release_interrupts). The default holds
    /// nothing.
    fn hold_interrupts(&mut self) -> Interrupt {
        Interrupt::default()
    }
    /// Give the held signals their default action back, and let one that
    /// arrived meanwhile end this process. Called once the dispatch has an
    /// outcome, started or failed, and also when nothing was held.
    fn release_interrupts(&mut self) {}
    /// Append the `event=dispatch` routing-log line before any pane exists
    /// — Python's `append_routing_log` (`runner.py:2628-2635`), called
    /// right after the agent's name is minted so the record names the
    /// agent that will actually run. Unlike [`record_started`](Self::record_started),
    /// a failure here is not best-effort in Python: `append_routing_log` is
    /// called with no exception guard there, so a real adapter should let
    /// this propagate. The default `Ok(())` only covers a store with no
    /// routing log wired in yet.
    ///
    /// The task directory already exists, with the brief and this run's
    /// launch id in it. An adapter copies that id
    /// ([`mv_state::tasks::read_launch_id`]) onto the line as `launch_id=`,
    /// so readers in other processes can tell this run's directory from an
    /// earlier one's.
    fn record_dispatch(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError> {
        let _ = launch;
        Ok(())
    }
    /// Re-read the fleet halt immediately before the pane is created, in
    /// case the fleet was halted mid-plan. Python's equivalent check runs
    /// in the CLI just before calling the runner (`cli.py:3708-3726`);
    /// `crate::dispatch::check_halt_before_pane_creation`'s own doc
    /// comment places this port's call site here instead — "immediately
    /// before the runner would create a pane" — since this port's CLI does
    /// not call the runner yet. The default `Ok(())` only covers a store
    /// with no halt file wired in yet.
    fn check_halt_before_pane_creation(&mut self) -> Result<(), RunnerError> {
        Ok(())
    }
    /// Re-read the halt immediately before a reserved seat's agent starts
    /// ([`launch_reserved`]). A council opens every seat's pane before its
    /// first agent starts, so a halt set while the earlier seats start is
    /// past [`check_halt_before_pane_creation`](Self::check_halt_before_pane_creation)
    /// (card `20261225-b-639769`). The default `Ok(())` leaves every other
    /// launch with that check alone.
    fn check_halt_before_launch(&mut self) -> Result<(), RunnerError> {
        Ok(())
    }
    /// Append the `event=pane` routing-log line the instant the pane
    /// exists — before it is renamed, before the agent is started, before
    /// `deliver_prompt` ever runs — so a hard kill anywhere between pane
    /// creation and [`record_started`](Self::record_started)'s own append
    /// still leaves this task's pane durably known (Scout 67a619 finding
    /// 1). Without this, a kill in that span leaves `started_pane` and
    /// `result_pane` both unset forever, `SweepTask::pane` reads `None`,
    /// and `is_awaiting`/`close_stranded` (`mv_state::tasks`) treat a
    /// `None` pane as unconditionally gone — fabricating a terminal
    /// status onto a pane Herdr still reports live under this task's own
    /// agent. Best effort like `record_started`, not propagated: the pane
    /// already exists by the time this runs, so a logging failure here
    /// must not tear down a pane that is otherwise fine. The default
    /// `Ok(())` only covers a store with no routing log wired in yet.
    fn record_pane(&mut self, launch: &PreparedLaunch, pane: &str) -> Result<(), RunnerError> {
        let _ = (launch, pane);
        Ok(())
    }
    /// Append-only started/routing record; failures become warnings.
    /// `started_at` is this run's own staleness floor (`Dispatched::started_at`,
    /// captured before the prompt was ever sent), logged as `event=started`'s
    /// own timestamp rather than the wall time a store happens to call this
    /// at. A fast agent's `prompt` can write its status file before this
    /// append runs; stamping the log with "now" instead of `started_at` can
    /// then land the logged second *after* that write's own second, and
    /// every other reader of this line (`read_writer_status`'s `since`
    /// cutoff, `supersede_collision_predecessor` among them) would misread
    /// that already-written status as a stale leftover from an earlier
    /// occupant of this task id and default its outcome away from what
    /// actually happened.
    fn record_started(
        &mut self,
        launch: &PreparedLaunch,
        pane: &str,
        started_at: SystemTime,
    ) -> Result<(), RunnerError>;
    /// Record this dispatch as `failed-to-start` once a start or prompt
    /// never lands, so `tasks.resolve` sees a terminal outcome instead of
    /// AWAITING forever and the fleet-cap slot it held is released.
    /// Python's `_record_failed_to_start` (`runner.py:2388-2401`), called
    /// from every failure point between `event=dispatch` and
    /// `event=started` — including a blocked/needs-attention pane, which
    /// Python records the same way since it has no separate case for it.
    /// `pane` is empty when the failure happened before a pane existed.
    /// Best effort like `record_started`: a logging failure here must not
    /// replace the dispatch error that caused it. The default `Ok(())`
    /// only covers a store with no routing log wired in yet.
    fn record_failed_to_start(
        &mut self,
        launch: &PreparedLaunch,
        pane: &str,
    ) -> Result<(), RunnerError> {
        let _ = (launch, pane);
        Ok(())
    }
    /// Tag a `failed-to-start` record with a short, sanitized reason — a
    /// human reading routing.log can then filter on
    /// `reason=not-ready-timeout` directly rather than re-deriving it from
    /// the diagnostic text ("agent ... did not become readable and ready",
    /// [`wait_ready`]) that is otherwise only ever printed to the CLI and
    /// lost the moment that process exits. The default delegates to
    /// [`record_failed_to_start`](Self::record_failed_to_start) and drops
    /// `reason`, so a store that has not been updated to log it keeps
    /// compiling and behaving exactly as before this method existed.
    fn record_failed_to_start_reason(
        &mut self,
        launch: &PreparedLaunch,
        pane: &str,
        reason: &str,
    ) -> Result<(), RunnerError> {
        let _ = reason;
        self.record_failed_to_start(launch, pane)
    }
    /// Trip the pool backing `launch`'s seat, given a settled/failed pane's
    /// own vendor-exhaustion [`limits::Verdict`] and the pane text it was
    /// read from. Python's one production call site for an automatic trip
    /// — `_maybe_trip_breaker`'s `breaker.trip(...)` (`runner.py:3119-3141`),
    /// reached from both of `dispatch()`'s own failure paths
    /// (`runner.py:2908-2920`'s `except Exception`, which is this crate's
    /// `dispatch`'s own failure branch below). `breaker::trip`'s
    /// `TripRequest` already derives the cooldown from `verdict.kind`,
    /// escalates repeated trips of `verdict.rule`, and writes `pane_text` as
    /// evidence given a project root — a real adapter only has to resolve
    /// `launch.seat`/`launch.kind` to a pool/vendor and a breaker config
    /// directory, none of which this crate has a type for. Returns whether a
    /// trip actually happened (`Ok(true)`), so a caller can log/report it;
    /// the default `Ok(false)` only covers a store with no breaker wired in
    /// yet — a verdict was still correctly classified either way, so this is
    /// never treated as an error on its own.
    ///
    /// Tripping the breaker here is this port's whole answer to "fall back
    /// to the next seat in the chain": Python's `dispatch()` never retries
    /// itself with a different seat either (confirmed against
    /// `runner.py:2908-3176` — no reselect call anywhere in
    /// `_maybe_trip_breaker` or its callers). A tripped pool is simply
    /// skipped by the *next* chain walk (`selector::select`'s
    /// `BreakerQuery`, already breaker-aware), the same way Python's own
    /// `AccountSelector.select` skips it afterward.
    fn trip_breaker(
        &mut self,
        launch: &PreparedLaunch,
        verdict: &limits::Verdict,
        pane_text: &str,
        now: OffsetDateTime,
    ) -> Result<bool, RunnerError> {
        let _ = (launch, verdict, pane_text, now);
        Ok(false)
    }
    /// Run configured setup outside the locks. The adapter owns its bounded
    /// subprocess and redacted lane-setup.log. Failure prevents prompting.
    fn setup_lane(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError>;
    /// Release any half-open trial on a failed start, exactly once. Storage
    /// errors must not replace the original dispatch error.
    fn release_trial(&mut self) -> Result<(), RunnerError>;
    /// Surface best-effort cleanup failures without masking the launch error.
    fn warn(&mut self, message: &str);
    /// Tell the operator about something that went as intended, such as a
    /// failed start's pane closed. A store with nowhere better to put it
    /// warns.
    fn note(&mut self, message: &str) {
        self.warn(message);
    }
    /// Whether a failed dispatch should leave its pane open for a human to
    /// read — Python's `DispatchRunner.keep_pane_on_failure`, which
    /// defaults to `True` (`runner.py:2344-2346`): the screen is often the
    /// only evidence of what went wrong, and closing it is destructive.
    /// Distinct from `close_pane_when_done`, a success-only flag this crate
    /// does not own yet. A pane recorded `failed-to-start` whose screen has
    /// been saved is closed all the same (`close_failed_start_pane`), unless
    /// it shows a dialog waiting for a human. One whose brief was held back
    /// for text in its input line, or that has a person's text there when it
    /// would be closed, stays open whatever this says.
    fn keep_pane_on_failure(&self) -> bool {
        true
    }
    /// How long to retry `agent start` against a shell that has not
    /// finished coming up — Python's `SHELL_READY_RETRY_SECONDS`
    /// (`runner.py:127`), 5 seconds in production. A store overrides this
    /// downward only for tests; production has no reason to.
    fn shell_ready_retry(&self) -> Duration {
        Duration::from_secs(5)
    }
    /// How much longer, once per dispatch, a start check waits for a pane
    /// still showing a folder-trust or permission screen when its own wait
    /// ends (`start_screen_wait_seconds`). The default zero gives no extra
    /// wait: a store with no config keeps failing such a pane as before.
    fn start_screen_wait(&self) -> Duration {
        Duration::ZERO
    }
    /// Whether Herdr may type this launch's native args into the pane
    /// itself (`agent start ... -- <args>`) instead of sourcing them from
    /// `launch.sh`. A store overrides this only for tests of the `agent
    /// start` route; production has no reason to.
    fn can_type_native_args(&self, launch: &PreparedLaunch) -> bool {
        native_args_can_be_typed(&launch.kind, &launch.native_args)
    }
}

/// Seam between this module and the Herdr CLI, so tests can swap in a fake
/// without spawning a real `herdr` process.
pub trait Herdr {
    /// Run one Herdr command and return its parsed result.
    fn call(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
    ) -> Result<CommandResult, RunnerError>;
    /// [`call`](Self::call), given up on once `interrupt` is set. The
    /// default runs the command to its end.
    fn call_until(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
        interrupt: &Interrupt,
    ) -> Result<CommandResult, RunnerError> {
        let _ = interrupt;
        self.call(command, timeout)
    }
    /// Whether the dispatch making these calls was interrupted, so a wait
    /// loop that ignores failed calls ends at once.
    fn interrupted(&self) -> bool {
        false
    }
}

/// How soon a wait notices an interrupt.
const INTERRUPT_POLL: Duration = Duration::from_millis(100);

/// Production [`Herdr`] impl: shells out to the real `herdr` binary via
/// [`mv_herdr::run::run`].
pub struct ProcessHerdr;

impl Herdr for ProcessHerdr {
    fn call(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
    ) -> Result<CommandResult, RunnerError> {
        Ok(mv_herdr::run::run(command, Some(timeout))?)
    }

    /// `agent start` alone can take 65 seconds, longer than whoever sent the
    /// signal is likely to wait before a KILL. The abandoned command is left
    /// to end by itself; its pane is about to be closed.
    fn call_until(
        &mut self,
        command: &HerdrCommand,
        timeout: Duration,
        interrupt: &Interrupt,
    ) -> Result<CommandResult, RunnerError> {
        let (reply, replied) = mpsc::channel();
        let command = command.clone();
        thread::spawn(move || {
            let _ = reply.send(mv_herdr::run::run(&command, Some(timeout)));
        });
        loop {
            match replied.recv_timeout(INTERRUPT_POLL) {
                Ok(result) => return Ok(result?),
                Err(mpsc::RecvTimeoutError::Timeout) => interrupt.check()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(RunnerError::Refused(
                        "the Herdr call ended without a reply".into(),
                    ))
                }
            }
        }
    }
}

/// A started, prompted dispatch, returned once the pane exists and the
/// prompt has been sent — everything a caller needs to watch it run.
#[derive(Debug)]
pub struct Dispatched {
    pub launch: PreparedLaunch,
    pub pane: String,
    pub baseline_seq: u64,
    pub warnings: Vec<String>,
    /// Wall-clock time this run's brief was written — [`wait_for_result`]'s
    /// staleness floor when the task directory is no longer `own_dir`.
    /// Mirrors Python's `_status_predates_run` (`tasks.py:811-839`): a
    /// status file older than this run's own start is a leftover from a
    /// previous occupant of this task id, never this run's own result
    /// (`critic-history-compat.md` finding 6).
    pub started_at: SystemTime,
    own_dir: OwnTaskDir,
}

pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn checked(
    herdr: &mut impl Herdr,
    command: HerdrCommand,
    timeout: Duration,
) -> Result<CommandResult, RunnerError> {
    let result = herdr.call(&command, timeout)?;
    if !result.ok() {
        return Err(RunnerError::Refused(format!(
            "{}: {}",
            command.purpose,
            result.message()
        )));
    }
    if command.expects_json
        && !result
            .payload
            .as_ref()
            .is_some_and(|p| p["result"].is_object())
    {
        return Err(RunnerError::Refused(format!(
            "{}: missing JSON result",
            command.purpose
        )));
    }
    Ok(result)
}

#[path = "naming.rs"]
pub mod naming;

/// Pick `base`, or the first `base-2`, `base-3`, ... not already in `taken`.
pub fn unique_agent_name(base: &str, taken: &HashSet<String>) -> Result<String, RunnerError> {
    naming::first_free_name(taken, |instance| {
        Ok(if instance == 1 {
            base.to_owned()
        } else {
            format!("{base}-{instance}")
        })
    })?
    .ok_or_else(|| RunnerError::Refused(format!("no free agent name for {base}")))
}

#[cfg(test)]
#[path = "../../../tests/support/manifest_dir.rs"]
pub(crate) mod manifest_dir;

/// The `RUSTC` for a test helper's nested `env!("CARGO")` build of
/// `fake-herdr`, shared by this module's and `council`'s `fake_binary()`.
///
/// Card 20261219-b-7609e9 (mirrors card 20261219-b-08bc38's mv-cli fix):
/// `env!("CARGO")` is the toolchain's own cargo, not the rustup proxy, so
/// the nested build does not get the `RUSTUP_TOOLCHAIN` that the proxy
/// exports. When this test binary was not started by a proxied cargo (run
/// directly, or by a launcher that bypasses the proxy), that variable is
/// absent. Cargo then calls the `rustc` proxy once per unit, and rustup
/// resolves the toolchain from that unit's cwd: workspace crates get the
/// `rust-toolchain.toml` pin, but registry crates compile from their own
/// package root and get the rustup default. Those foreign-rustc rlibs are
/// fingerprinted as the pin, so this build and every later one in the same
/// build-dir fail with E0514. Use the rustc that sits beside this cargo,
/// which is the compiler that built this test. An explicitly set `RUSTC` is
/// inherited unchanged, because the outer build used it too.
#[cfg(test)]
pub(crate) fn nested_build_rustc() -> Option<PathBuf> {
    if std::env::var_os("RUSTC").is_some() {
        return None;
    }
    let rustc =
        Path::new(env!("CARGO")).with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    rustc.is_file().then_some(rustc)
}

// Unix only: a shell script stands in for Herdr.
#[cfg(all(test, unix))]
mod tests {
    use super::platform::quote;
    use super::test_support::{transport_command, transport_fixture};
    use super::*;
    use mv_herdr::argv;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn process_herdr_output_caps_reach_checked_as_typed_errors() {
        let dir = transport_fixture();
        let data = dir.path().join("huge-output");
        let limit = argv::MAX_OUTPUT_BYTES;
        fs::write(&data, vec![b'x'; limit + 1]).unwrap();
        for redirect in ["", " >&2"] {
            let command = transport_command(
                &dir.path().join("herdr"),
                &format!("cat {}{redirect}", quote(&data.to_string_lossy())),
            );
            let purpose = command.purpose.clone();
            let error = checked(&mut ProcessHerdr, command, Duration::from_secs(5)).unwrap_err();
            assert!(error
                .to_string()
                .contains(&format!("more than {limit} bytes")));
            match error {
                RunnerError::Herdr(mv_herdr::error::HerdrError::OutputTooLarge {
                    purpose: actual,
                    limit_bytes,
                }) => {
                    assert_eq!(actual, purpose);
                    assert_eq!(limit_bytes, limit);
                }
                other => panic!("expected typed output-cap error, got {other:?}"),
            }
        }
    }

    #[test]
    fn process_herdr_timeout_reaches_checked_as_a_typed_error() {
        let dir = transport_fixture();
        let command = transport_command(&dir.path().join("herdr"), "sleep 30");
        let purpose = command.purpose.clone();
        let timeout = Duration::from_millis(50);
        let error = checked(&mut ProcessHerdr, command, timeout).unwrap_err();
        assert!(error.to_string().contains("was killed"));
        match error {
            RunnerError::Herdr(mv_herdr::error::HerdrError::Timeout {
                purpose: actual,
                timeout_secs,
            }) => {
                assert_eq!(actual, purpose);
                assert_eq!(timeout_secs, timeout.as_secs_f64());
            }
            other => panic!("expected typed timeout, got {other:?}"),
        }
    }

    #[test]
    fn process_herdr_spawn_failures_reach_checked_with_binary_diagnostics() {
        let dir = transport_fixture();
        let script = dir.path().join("herdr");
        let command = transport_command(&script, "exit 0");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o600)).unwrap();
        for expected in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::NotFound,
        ] {
            let error =
                checked(&mut ProcessHerdr, command.clone(), Duration::from_secs(2)).unwrap_err();
            assert!(error.to_string().contains(script.to_str().unwrap()));
            assert!(error.to_string().contains("HERDR_BIN_PATH"));
            match error {
                RunnerError::Herdr(mv_herdr::error::HerdrError::MissingBinary {
                    binary,
                    source,
                }) => {
                    assert_eq!(binary, script.to_string_lossy());
                    assert_eq!(source.kind(), expected);
                }
                other => panic!("expected typed spawn failure, got {other:?}"),
            }
            if script.exists() {
                fs::remove_file(&script).unwrap();
            }
        }
    }

    #[test]
    fn process_herdr_failed_replies_reach_checked_as_diagnostic_refusals() {
        let dir = transport_fixture();
        for (body, diagnostic) in [
            (
                "printf 'herdr: socket unavailable\\n' >&2; exit 1",
                "herdr: socket unavailable",
            ),
            (
                r#"printf '%s' '{"result":{"agents":['"#,
                "returned non-JSON output",
            ),
        ] {
            let command = transport_command(&dir.path().join("herdr"), body);
            let purpose = command.purpose.clone();
            let error = checked(&mut ProcessHerdr, command, Duration::from_secs(2)).unwrap_err();
            match error {
                RunnerError::Refused(message) => {
                    assert!(message.starts_with(&format!("{purpose}: ")), "{message}");
                    assert!(message.contains(diagnostic), "{message}");
                }
                other => panic!("expected diagnostic refusal, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn checked_retains_a_transient_spawn_failure_diagnostic() {
        struct ResourceFailure;
        impl Herdr for ResourceFailure {
            fn call(
                &mut self,
                command: &HerdrCommand,
                _: Duration,
            ) -> Result<CommandResult, RunnerError> {
                Err(mv_herdr::error::HerdrError::SpawnFailed {
                    binary: command.argv[0].clone(),
                    source: std::io::Error::from(std::io::ErrorKind::WouldBlock),
                }
                .into())
            }
        }
        let command = HerdrCommand::new(vec!["isolated-fake-herdr".into()]);
        let error = checked(&mut ResourceFailure, command, Duration::from_secs(2)).unwrap_err();
        assert!(error.to_string().contains("transient host condition"));
        match error {
            RunnerError::Herdr(mv_herdr::error::HerdrError::SpawnFailed { binary, source }) => {
                assert_eq!(binary, "isolated-fake-herdr");
                assert_eq!(source.kind(), std::io::ErrorKind::WouldBlock);
            }
            other => panic!("expected transient spawn failure, got {other:?}"),
        }
    }
}
