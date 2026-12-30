//! Runs a planned dispatch: acquires the fleet lock, starts the
//! Herdr agent, releases before the readiness wait.
//!
//! The planner, lock, and worktree modules are separate ownership lanes.
//! [`DispatchStore`] is their required adapter: it must allocate/rebind the
//! task under the project lock and create/adopt/verify writer worktrees.
//! Neither this module nor a Herdr state alone declares a task successful.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use mv_config::load::LaneRemote;
use mv_herdr::argv::{self, HerdrCommand};
use mv_herdr::envelope::{pane_id_from, AgentState, CommandResult, HerdrErrorCode};
use mv_state::heavy_store::{self, ResolvedBuildHost};
use serde_json::Value;
use time::OffsetDateTime;

use crate::blocking_prompt;
use crate::codex_trust;
use crate::codex_worktree_permissions;
use crate::grok_trust;
use crate::input_line::{self, InputLine, Sending, Target};
use crate::limits;
use crate::sweep_nudges::dispatch_brief_prompt;

mod agy_trust;
pub(crate) mod lane_trust;
mod reader_sandbox;

pub use lane_trust::{prune_lane_trust, LaneTrustCleanup};
use lane_trust::{LaneEntry, LaneRecords};
pub use reader_sandbox::{applies as reader_sandbox_applies, SANDBOX_EXEC_PATH};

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

/// The 1-minute load average from `/proc/loadavg` (`0.52 0.58 0.59 1/389
/// 12345`) or macOS `sysctl -n vm.loadavg` (`{ 1.88 2.01 2.10 }`): the
/// first number either way.
fn parse_loadavg(text: &str) -> Option<f64> {
    text.trim()
        .trim_start_matches('{')
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// This host's 1-minute load average divided by its CPU count, or `None`
/// when either cannot be read. Production only; tests pass a load to
/// [`Timing::scaled_for_load`] instead and never read the real host.
pub fn host_load_per_cpu() -> Option<f64> {
    let text = fs::read_to_string("/proc/loadavg").ok().or_else(|| {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    })?;
    let cpus = thread::available_parallelism().ok()?.get();
    Some(parse_loadavg(&text)? / cpus as f64)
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

/// The task directory [`write_brief`] created exclusively for this run.
/// Holding it open keeps its inode from being reused, so a directory that
/// later matches it by device and inode is the same one.
#[derive(Debug)]
struct OwnTaskDir(File);

impl OwnTaskDir {
    fn is_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;

        match (self.0.metadata(), fs::metadata(path)) {
            (Ok(own), Ok(found)) => own.dev() == found.dev() && own.ino() == found.ino(),
            _ => false,
        }
    }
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

fn task_dir(launch: &PreparedLaunch) -> PathBuf {
    launch.cwd.join(".multiverse/tasks").join(&launch.task_id)
}

/// Fresh task directories prevent accidental overwrite on redispatch. The
/// store must rebind collisions while holding its project lock. Fsync the
/// brief and its directory before any pane or prompt can observe it. The
/// launch id goes in first, so a directory with a brief always has one.
fn write_brief(launch: &PreparedLaunch) -> Result<(PathBuf, OwnTaskDir), RunnerError> {
    let state = launch.cwd.join(".multiverse");
    let tasks = state.join("tasks");
    for path in [&state, &tasks] {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(path)?.is_dir() {
                    return Err(RunnerError::Refused(
                        "task parent is not a real directory".into(),
                    ));
                }
                // Critic finding 11: Python always `chmod(0o700)`s `tasks/`
                // and the task dir, even when they already existed — a
                // pre-existing 0755 `.multiverse`/`tasks` (e.g. the shared
                // checkout a reader uses) must not stay world-readable just
                // because this dispatch did not create it.
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let directory = task_dir(launch);
    DirBuilder::new().mode(0o700).create(&directory)?;
    mv_state::tasks::write_launch_id(&directory)?;
    let brief = directory.join("brief.md");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&brief)?;
    file.write_all(launch.brief.as_bytes())?;
    file.sync_all()?;
    let own_dir = File::open(&directory)?;
    own_dir.sync_all()?;
    File::open(&tasks)?.sync_all()?;
    File::open(&state)?.sync_all()?;
    File::open(&launch.cwd)?.sync_all()?;
    Ok((brief, OwnTaskDir(own_dir)))
}

/// Card `20261124-b-258fad`: the command route's full launch line —
/// `cd`, env-prefix words, the seat command and every native arg, the
/// Codex fleet permission table included — runs to several KB, past the
/// 1024-byte line Herdr will type into a canonical-mode terminal. Write it
/// to `launch.sh` in the task directory instead, byte-for-byte the line
/// that used to be typed, and source it from a short `pane run` line:
/// sourcing (not `exec sh`) keeps today's semantics — same interactive
/// shell, same env and cwd, and a configured shell-function wrapper still
/// resolves. Holds nothing the typed line did not already carry, in the
/// same owner-only task directory as `brief.md`. Rewritten (not
/// `create_new`) so the never-started retry can reuse it — atomically,
/// and kept at `0700`.
///
/// Card `20261220-b-b69dd6`: the script's first line prepends the lane
/// guard (see [`install_lane_guard`]) to `PATH` and installs shell startup
/// hooks via a sourced setup file; `line` follows unchanged
/// on the second, so the dispatch preview's [`command_launch_line`] is
/// still that line byte-for-byte.
fn write_launch_script(launch: &PreparedLaunch, line: &str) -> Result<PathBuf, RunnerError> {
    let guard = install_lane_guard(launch)?;
    let path = task_dir(launch).join("launch.sh");
    let script = format!("{}\n{line}\n", lane_guard_setup_line(&guard));
    // Replaced by rename with `0700` already set on the temp fd before
    // fsync and rename, so a pane sourcing `launch.sh` never sees a
    // truncated script or a non-executable `0600` window.
    mv_core::atomic::write_atomic_with_mode(&path, script.as_bytes(), 0o700)?;
    Ok(path)
}

/// The lane guard directory's name below fleet state (card
/// `20261220-b-b69dd6`).
pub const LANE_GUARD_DIR: &str = "guard-bin";

/// Read-only Herdr forwarding wrapper, outside the lane's writable tree.
const LANE_HERDR_FILE: &str = "herdr-proxy";

/// Exit status of every refused guard call: "found but not executable",
/// so a script can tell a refusal from a missing command (127).
pub const LANE_GUARD_REFUSED_EXIT: i32 = 126;

/// The real `launchctl` a guard wrapper hands read-only calls to.
pub const LAUNCHCTL_PATH: &str = "/bin/launchctl";

/// The default real `systemctl`; [`LaneGuardBinaries::for_host`] searches
/// further when it is absent.
pub const SYSTEMCTL_PATH: &str = "/usr/bin/systemctl";

/// `launchctl` subcommands a lane may still run: queries only.
pub const LAUNCHCTL_READ_ONLY: &[&str] = &[
    "print",
    "list",
    "print-disabled",
    "print-cache",
    "blame",
    "version",
    "help",
    "procinfo",
    "hostinfo",
];

/// `systemctl` verbs a lane may still run: queries only.
pub const SYSTEMCTL_READ_ONLY: &[&str] = &[
    "show",
    "status",
    "is-active",
    "is-enabled",
    "is-failed",
    "cat",
    "list-units",
    "list-unit-files",
    "list-timers",
    "help",
];

/// `systemctl` options that never take a separate value. systemctl's
/// option parser permutes, so a value-taking option given as two words
/// (`-p status stop x`) would hide the real verb from the wrapper; any
/// other option must be spelled `--name=value` or it is refused.
const SYSTEMCTL_GUARD_FLAGS: &[&str] = &[
    "--user",
    "--system",
    "--global",
    "--no-pager",
    "--no-legend",
    "--no-ask-password",
    "--quiet",
    "-q",
    "--all",
    "-a",
    "--full",
    "-l",
    "--plain",
    "--failed",
    "--value",
    "--recursive",
    "-r",
    "--show-types",
    "--reverse",
    "--after",
    "--before",
    "--with-dependencies",
];

/// The real binaries a lane guard's wrappers exec for allowed calls.
/// Written into each generated wrapper as an absolute path by the
/// generator, never read from a variable the lane controls; tests pass a
/// fake recorder here instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGuardBinaries {
    pub launchctl: PathBuf,
    pub systemctl: PathBuf,
}

impl LaneGuardBinaries {
    /// This host's binaries: [`LAUNCHCTL_PATH`], and the first executable
    /// `systemctl` among [`SYSTEMCTL_PATH`], `/bin/systemctl`, then the
    /// absolute `PATH` entries that are not a lane guard directory.
    /// Falls back to [`SYSTEMCTL_PATH`] so an allowed call on a host
    /// without systemd fails as "not found" rather than recursing.
    pub fn for_host(guard_dir: &Path) -> Self {
        Self {
            launchctl: PathBuf::from(LAUNCHCTL_PATH),
            systemctl: find_systemctl(guard_dir, std::env::var_os("PATH").as_deref()),
        }
    }
}

/// Every name a lane guard directory may wrap, with or without a build host.
const LANE_GUARD_WRAPPED: &[&str] = &["launchctl", "systemctl", "launchd", "ssh", "scp", "sftp"];

/// What the shell startup hooks compare with, fixed when they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGuardHooks {
    /// `PATH` entries that hold real programs: the guard goes directly in
    /// front of the first one, and behind whatever the caller put before it.
    pub program_dirs: Vec<PathBuf>,
    /// The Herdr that the lane's proxy starts, by each name it is known by.
    /// The hooks replace no other `HERDR_BIN_PATH`.
    pub herdr: Vec<PathBuf>,
}

impl LaneGuardHooks {
    /// The system directories and every absolute entry of `path` in which
    /// one of `LANE_GUARD_WRAPPED` is a real program, and `herdr` with the
    /// file a bare command name stands for in `path`.
    pub fn resolve(guard_dir: &Path, herdr: PathBuf, path: Option<&std::ffi::OsStr>) -> Self {
        let mut program_dirs: Vec<PathBuf> = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
            .map(PathBuf::from)
            .into();
        for name in LANE_GUARD_WRAPPED {
            for candidate in outside_lane_guards(guard_dir, path, name) {
                let Some(dir) = candidate.parent().filter(|_| is_real_program(&candidate)) else {
                    continue;
                };
                if !program_dirs.iter().any(|known| known == dir) {
                    program_dirs.push(dir.to_path_buf());
                }
            }
        }
        let found = herdr
            .to_str()
            .filter(|name| !name.contains('/'))
            .and_then(|name| {
                outside_lane_guards(guard_dir, path, name)
                    .find(|candidate| is_real_program(candidate))
            });
        Self {
            program_dirs,
            herdr: std::iter::once(herdr).chain(found).collect(),
        }
    }
}

fn is_lane_guard_dir(dir: &Path) -> bool {
    dir.file_name() == Some(LANE_GUARD_DIR.as_ref())
        && dir
            .components()
            .any(|c| c.as_os_str() == ".multiverse" || c.as_os_str() == "lane-guard")
}

fn find_systemctl(guard_dir: &Path, path: Option<&std::ffi::OsStr>) -> PathBuf {
    let fixed = [
        PathBuf::from(SYSTEMCTL_PATH),
        PathBuf::from("/bin/systemctl"),
    ];
    fixed
        .into_iter()
        .chain(outside_lane_guards(guard_dir, path, "systemctl"))
        .find(|candidate| is_real_program(candidate))
        .unwrap_or_else(|| PathBuf::from(SYSTEMCTL_PATH))
}

/// `name` in each absolute `path` entry that is not a lane guard directory.
fn outside_lane_guards<'a>(
    guard_dir: &'a Path,
    path: Option<&'a std::ffi::OsStr>,
    name: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(move |dir| dir.is_absolute() && dir != guard_dir && !is_lane_guard_dir(dir))
        .map(move |dir| dir.join(name))
}

/// Whether `candidate` is an executable file and not a lane guard's wrapper.
fn is_real_program(candidate: &Path) -> bool {
    let executable = fs::metadata(candidate)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    let guarded = fs::canonicalize(candidate)
        .ok()
        .and_then(|real| real.parent().map(is_lane_guard_dir))
        .unwrap_or(true);
    executable && !guarded
}

/// Shared head of every guard wrapper: shebang, provenance, and the
/// `refuse` function that exits [`LANE_GUARD_REFUSED_EXIT`] without
/// running anything.
fn lane_guard_head(tool: &str, real: Option<&Path>) -> String {
    let real = real
        .map(|path| format!("real={}\n", quote(&path.to_string_lossy())))
        .unwrap_or_default();
    format!(
        "#!/bin/sh\n\
         # Generated by multiverse dispatch (lane guard); rewritten on every launch.\n\
         # A multiverse lane never changes the service manager: only read-only\n\
         # {tool} calls reach the real binary, and everything else exits \
         {LANE_GUARD_REFUSED_EXIT}.\n\
         {real}\
         refuse() {{\n\
         \x20 printf 'multiverse: %s refused in a multiverse lane (%s)\\n' \"{tool} $1\" \"$2\" >&2\n\
         \x20 exit {LANE_GUARD_REFUSED_EXIT}\n\
         }}\n\
         [ \"$#\" -gt 0 ] || refuse '' 'no subcommand'\n"
    )
}

/// The `launchctl` wrapper: [`LAUNCHCTL_READ_ONLY`] subcommands exec
/// `real` with argv intact. Anything else — a state-changing or unknown
/// subcommand, no subcommand, an empty argument, or an argument ending in
/// `/` (a domain-only target such as `gui/501/` from an empty variable) —
/// is refused.
pub fn launchctl_guard_script(real: &Path) -> String {
    format!(
        "{head}sub=$1\n\
         for arg in \"$@\"; do\n\
         \x20 case $arg in\n\
         \x20   '') refuse \"$sub\" 'empty argument' ;;\n\
         \x20   */) refuse \"$sub\" \"domain-only target $arg\" ;;\n\
         \x20 esac\n\
         done\n\
         case $sub in\n\
         \x20 {allowed}) exec \"$real\" \"$@\" ;;\n\
         esac\n\
         refuse \"$sub\" 'not a read-only subcommand'\n",
        head = lane_guard_head("launchctl", Some(real)),
        allowed = LAUNCHCTL_READ_ONLY.join("|"),
    )
}

/// The `systemctl` wrapper: the verb is the first non-option argument,
/// and only [`SYSTEMCTL_READ_ONLY`] verbs exec `real`. Refused like
/// [`launchctl_guard_script`], plus any option that is neither a known
/// no-value flag nor spelled `--name=value`.
pub fn systemctl_guard_script(real: &Path) -> String {
    format!(
        "{head}verb=\n\
         for arg in \"$@\"; do\n\
         \x20 case $arg in\n\
         \x20   '') refuse \"$verb\" 'empty argument' ;;\n\
         \x20   */) refuse \"$verb\" \"domain-only target $arg\" ;;\n\
         \x20   --*=*) ;;\n\
         \x20   {flags}) ;;\n\
         \x20   -*) refuse \"$verb\" \"option $arg is not read-only; spell a value as --name=value\" ;;\n\
         \x20   *) [ -n \"$verb\" ] || verb=$arg ;;\n\
         \x20 esac\n\
         done\n\
         [ -n \"$verb\" ] || refuse '' 'no subcommand'\n\
         case $verb in\n\
         \x20 {allowed}) exec \"$real\" \"$@\" ;;\n\
         esac\n\
         refuse \"$verb\" 'not a read-only subcommand'\n",
        head = lane_guard_head("systemctl", Some(real)),
        flags = SYSTEMCTL_GUARD_FLAGS.join("|"),
        allowed = SYSTEMCTL_READ_ONLY.join("|"),
    )
}

/// The `launchd` wrapper: `/sbin/launchd` is the one other launchd tool
/// reachable by name, and a lane has no reason to run it at all.
pub fn launchd_guard_script() -> String {
    format!(
        "{}refuse \"$1\" 'launchd is never run from a lane'\n",
        lane_guard_head("launchd", None)
    )
}

/// Every wrapper a lane guard directory holds, by file name.
pub fn lane_guard_scripts(binaries: &LaneGuardBinaries) -> [(&'static str, String); 3] {
    [
        ("launchctl", launchctl_guard_script(&binaries.launchctl)),
        ("systemctl", systemctl_guard_script(&binaries.systemctl)),
        ("launchd", launchd_guard_script()),
    ]
}

/// (Re)writes the fleet-state guard directory (`0700`), `0755` wrappers,
/// and `0600` startup files through no-follow directory descriptors. Refuses symlinked or
/// replaced components rather than redirecting dispatch's writes.
pub fn write_lane_guard(
    dir: &Path,
    binaries: &LaneGuardBinaries,
    hooks: &LaneGuardHooks,
) -> Result<(), RunnerError> {
    let mut scripts: Vec<_> = lane_guard_scripts(binaries)
        .into_iter()
        .map(|(name, script)| (name, script, 0o755))
        .collect();
    scripts.extend(lane_guard_startup_scripts(dir, hooks));
    let files: Vec<_> = scripts
        .iter()
        .map(|(name, script, mode)| (*name, script.as_bytes(), *mode))
        .collect();
    mv_core::atomic::write_atomic_files_nofollow(dir, &files)?;
    Ok(())
}

/// Exit status of a refused connection to the build host or a production host.
pub const BUILD_HOST_REFUSED_EXIT: i32 = 2;

/// How long one launch waits for each local `ssh -G <host>`.
const BUILD_HOST_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// `[heavy] build_host` and the `lane_remote` setting of the lane's project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHostRule {
    pub alias: String,
    pub policy: LaneRemote,
}

/// The build host as the `ssh` wrapper compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHostGuard {
    pub rule: BuildHostRule,
    /// What `ssh -G <alias>` printed.
    pub resolved: ResolvedBuildHost,
}

/// The `production_hosts` of every configured project, and the ones that
/// this lane was dispatched with `--allow-production-host` for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductionHostRule {
    pub hosts: Vec<String>,
    pub allowed: Vec<String>,
}

/// A production host as the `ssh` wrapper compares it, on every port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductionHost {
    /// As listed, and as the refusal names it.
    pub name: String,
    /// What `ssh -G <name>` printed, unless an allowed host has that one too.
    pub hostname: Option<String>,
}

/// Everything the `ssh`, `scp` and `sftp` wrappers need, fixed when the guard
/// is written: a wrapper never searches `PATH` and never reads the
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshGuard {
    pub build_host: Option<BuildHostGuard>,
    pub production: Vec<ProductionHost>,
    pub ssh: PathBuf,
    pub scp: PathBuf,
    pub sftp: PathBuf,
}

impl SshGuard {
    /// Find the real programs in `path` outside every lane guard, falling
    /// back to `/usr/bin`, and resolve each host with one local `ssh -G`,
    /// which never connects. If that fails, the wrappers compare with the
    /// name itself, a build host on port 22, and a warning says why.
    pub fn resolve(
        guard_dir: &Path,
        build_host: Option<BuildHostRule>,
        production: &ProductionHostRule,
        path: Option<&std::ffi::OsStr>,
    ) -> (Self, Vec<String>) {
        let find = |name: &str| {
            let default = Path::new("/usr/bin").join(name);
            outside_lane_guards(guard_dir, path, name)
                .find(|candidate| is_real_program(candidate))
                .unwrap_or(default)
        };
        let ssh = find("ssh");
        let mut warnings = Vec::new();
        let mut resolve = |setting: &str, name: &str| {
            resolve_build_host(&ssh, name).unwrap_or_else(|error| {
                warnings.push(format!(
                    "could not resolve {setting} {name:?}: {error}; this lane's ssh wrapper \
                     knows the host only by that name"
                ));
                ResolvedBuildHost {
                    hostname: name.to_ascii_lowercase(),
                    port: 22,
                }
            })
        };
        let build_host = build_host.map(|rule| BuildHostGuard {
            resolved: resolve("[heavy] build_host", &rule.alias),
            rule,
        });
        let resolved = production
            .hosts
            .iter()
            .map(|name| (name, resolve("production host", name).hostname))
            .collect();
        let guard = Self {
            build_host,
            production: refused_production_hosts(resolved, &production.allowed),
            scp: find("scp"),
            sftp: find("sftp"),
            ssh,
        };
        (guard, warnings)
    }
}

/// The hosts a lane may not reach. An allowed host is reachable by its name
/// and its address, also when the address is listed as well; another name
/// for it stays refused as a name, because it was not the one allowed.
fn refused_production_hosts(
    resolved: Vec<(&String, String)>,
    allowed: &[String],
) -> Vec<ProductionHost> {
    let open: Vec<String> = resolved
        .iter()
        .filter(|(name, _)| allowed.contains(name))
        .map(|(_, hostname)| hostname.clone())
        .collect();
    let is_open = |host: &str| open.iter().any(|known| known.eq_ignore_ascii_case(host));
    resolved
        .into_iter()
        .filter(|(name, _)| !allowed.contains(name) && !is_open(name))
        .map(|(name, hostname)| ProductionHost {
            name: name.clone(),
            hostname: (!is_open(&hostname)).then_some(hostname),
        })
        .collect()
}

fn resolve_build_host(ssh: &Path, alias: &str) -> Result<ResolvedBuildHost, String> {
    let output = mv_core::proc::run_bounded(
        std::process::Command::new(ssh).args(["-G", alias]),
        None,
        mv_core::proc::Limits::within(BUILD_HOST_RESOLVE_TIMEOUT),
    )
    .map_err(|error| format!("{}: {error}", ssh.display()))?;
    match output.status {
        None => Err("ssh -G timed out".into()),
        Some(status) if !status.success() => Err(format!("ssh -G: {status}")),
        Some(_) => heavy_store::parse_ssh_g(&String::from_utf8_lossy(&output.stdout)),
    }
}

/// Shared head of the `ssh`, `scp` and `sftp` wrappers. The variables carry a
/// prefix because assigning to a name the lane exported would change what the
/// real program inherits.
fn ssh_guard_head(real: &Path) -> String {
    format!(
        r#"#!/bin/sh
# Generated by multiverse dispatch (lane guard); rewritten on every launch.
# Refuses production_hosts and applies [heavy] lane_remote to connections to
# the build host. This stops accidents; it is not a security boundary.
mv_real={}
if [ ! -f "$mv_real" ] || [ ! -x "$mv_real" ]; then
  printf 'multiverse: the real program is missing: %s\n' "$mv_real" >&2
  exit 127
fi
"#,
        quote(&real.to_string_lossy())
    )
}

/// The `ssh` wrapper's look at where the call goes. It execs the real `ssh`
/// for a call that connects to nothing.
///
/// `ssh` accepts options after the host too, so the search for the caller's
/// own `-G` reads them twice, as `ssh` does. `-V` and `-Q` need no search:
/// with them, the added `-G` prints no `hostname`.
const SSH_GUARD_LOOK: &str = r#"mv_nl='
'
# -G prints the settings ssh would use and never connects.
mv_found=$("$mv_real" -G "$@" </dev/null 2>/dev/null) || exec "$mv_real" "$@"
mv_found=$mv_nl$mv_found$mv_nl
case $mv_found in *"${mv_nl}hostname "*) ;; *) exec "$mv_real" "$@" ;; esac
mv_has() {
  case $mv_found in *"$mv_nl$1$mv_nl"*) return 0 ;; esac
  return 1
}
# Whether "$1" accepts one of the hosts on the way. -G lists them as written.
mv_jumps_through() {
  case $mv_found in *"${mv_nl}proxyjump "*) ;; *) return 1 ;; esac
  mv_jumps=${mv_found#*"${mv_nl}proxyjump "}
  mv_jumps=${mv_jumps%%"$mv_nl"*},
  while [ -n "$mv_jumps" ]; do
    mv_jump=${mv_jumps%%,*}
    mv_jumps=${mv_jumps#*,}
    mv_jump=${mv_jump#ssh://}
    mv_jump=${mv_jump##*@}
    if "$1" "$mv_jump"; then return 0; fi
  done
  return 1
}
mv_options=:1246ab:c:e:fgi:kl:m:no:p:qstvxAB:CD:E:F:GI:J:KL:MNO:P:Q:R:S:TVw:W:XYy
mv_prints_config() {
  for _ in 1 2; do
    OPTIND=1
    while getopts "$mv_options" mv_option; do
      [ "$mv_option" != G ] || return 0
    done
    shift "$((OPTIND - 1))"
    [ "$#" -gt 0 ] || return 1
    shift
  done
  return 1
}
if mv_prints_config "$@"; then exec "$mv_real" "$@"; fi
"#;

/// The `ssh` wrapper's test for a production host: by the host name that `-G`
/// prints, by the destination as written, and by each jump, on every port. It
/// comes before the build host's and before what `heavy run` allowed.
const PRODUCTION_GUARD_BODY: &str = r#"mv_meets_production() {
  mv_line=${mv_found#*"${mv_nl}hostname "}
  if mv_is_production "${mv_line%%"$mv_nl"*}"; then return 0; fi
  if mv_jumps_through mv_is_production; then return 0; fi
  OPTIND=1
  while getopts "$mv_options" mv_option; do :; done
  shift "$((OPTIND - 1))"
  mv_is_production "${1-}"
}
"#;

const BUILD_HOST_GUARD_BODY: &str = r#"mv_is_build_jump() {
  case $1 in
    "$mv_alias" | "$mv_alias:$mv_port") return 0 ;;
    "$mv_host" | "$mv_host:$mv_port") return 0 ;;
    "[$mv_host]" | "[$mv_host]:$mv_port") return 0 ;;
  esac
  return 1
}
mv_is_build_host() {
  if mv_has "hostname $mv_host" && mv_has "port $mv_port"; then return 0; fi
  mv_jumps_through mv_is_build_jump
}
if ! mv_is_build_host; then exec "$mv_real" "$@"; fi
"#;

/// `multiverse heavy run` has already applied `lane_remote` to what it starts.
const HEAVY_RUN_PASSES: &str = "[ -z \"${MULTIVERSE_HEAVY_HOST-}\" ] || exec \"$mv_real\" \"$@\"\n";

/// A `case` pattern for `host` in any letter case, also with the dot that may
/// end a full name.
fn host_pattern(host: &str) -> String {
    let mut pattern = String::new();
    for c in host.strip_suffix('.').unwrap_or(host).chars() {
        if c.is_ascii_alphabetic() {
            let (lower, upper) = (c.to_ascii_lowercase(), c.to_ascii_uppercase());
            pattern.push_str(&format!("[{lower}{upper}]"));
        } else {
            pattern.push_str(&quote(&c.to_string()));
        }
    }
    format!("{pattern}|{pattern}.")
}

/// The production host part of the `ssh` wrapper: refuse, or fall through.
fn production_guard(hosts: &[ProductionHost]) -> String {
    let cases: String = hosts
        .iter()
        .map(|host| {
            let patterns: Vec<_> = std::iter::once(&host.name)
                .chain(&host.hostname)
                .map(|name| host_pattern(name))
                .collect();
            let (pattern, name) = (patterns.join("|"), quote(&host.name));
            format!("    {pattern}) mv_name={name} ;;\n")
        })
        .collect();
    format!(
        r#"# Sets mv_name when "$1", [ssh://][user@]host[:port], is a production host.
mv_is_production() {{
  mv_at=${{1#ssh://}}
  mv_at=${{mv_at##*@}}
  mv_at=${{mv_at%%/*}}
  case $mv_at in
    "["*)
      mv_at=${{mv_at#"["}}
      mv_at=${{mv_at%%"]"*}}
      ;;
    *:*:*) ;;
    *) mv_at=${{mv_at%%:*}} ;;
  esac
  case $mv_at in
{cases}    *) return 1 ;;
  esac
}}
{PRODUCTION_GUARD_BODY}if mv_meets_production "$@"; then
  printf 'multiverse: task "%s": production_hosts forbids ssh to the production host "%s" from a dispatched lane; only a dispatch with --allow-production-host %s allows it; nothing was sent\n' "${{MULTIVERSE_TASK_ID-}}" "$mv_name" "$mv_name" >&2
  exit {BUILD_HOST_REFUSED_EXIT}
fi
"#
    )
}

/// The build host part of the `ssh` wrapper: exec the real `ssh`, after one
/// warning if the call goes to the build host, or refuse. The user is not
/// compared, since `build_host` cannot name one.
fn build_host_guard(guard: &BuildHostGuard) -> String {
    let verdict = match guard.rule.policy {
        LaneRemote::Refuse => format!(
            r#"printf 'multiverse: task "%s": lane_remote = "refuse" forbids ssh to the build host from a dispatched lane; list the remote check as owed in result.md for the Nexus; nothing was sent\n' "${{MULTIVERSE_TASK_ID-}}" >&2
exit {BUILD_HOST_REFUSED_EXIT}
"#
        ),
        LaneRemote::Allow => r#"printf 'multiverse: warning: task "%s" is connecting to the build host with lane_remote = "allow"\n' "${MULTIVERSE_TASK_ID-}" >&2
exec "$mv_real" "$@"
"#
        .to_owned(),
    };
    format!(
        "mv_alias={alias}\nmv_host={host}\nmv_port={port}\n{BUILD_HOST_GUARD_BODY}{verdict}",
        alias = quote(&guard.rule.alias),
        host = quote(&guard.resolved.hostname),
        port = guard.resolved.port,
    )
}

/// The `ssh` wrapper: compares what the real `ssh -G` prints for the caller's
/// arguments with the resolved hosts. Everything it does not refuse execs the
/// real `ssh` with the caller's arguments.
fn ssh_guard_script(guard: &SshGuard) -> String {
    let mut script = ssh_guard_head(&guard.ssh);
    if guard.production.is_empty() {
        script.push_str(HEAVY_RUN_PASSES);
        script.push_str(SSH_GUARD_LOOK);
    } else {
        script.push_str(SSH_GUARD_LOOK);
        script.push_str(&production_guard(&guard.production));
        script.push_str(HEAVY_RUN_PASSES);
    }
    script.push_str(&match &guard.build_host {
        Some(build_host) => build_host_guard(build_host),
        None => "exec \"$mv_real\" \"$@\"\n".to_owned(),
    });
    script
}

/// The `scp` or `sftp` wrapper: both have `/usr/bin/ssh` built in, so name
/// the `ssh` wrapper instead. The last `-S` wins, so the caller's own one
/// still applies.
fn ssh_client_guard_script(real: &Path, ssh_wrapper: &Path) -> String {
    format!(
        "{}exec \"$mv_real\" -S {} \"$@\"\n",
        ssh_guard_head(real),
        quote(&ssh_wrapper.to_string_lossy())
    )
}

/// The `ssh`, `scp` and `sftp` wrappers of the guard directory `dir`.
pub fn ssh_guard_scripts(dir: &Path, guard: &SshGuard) -> [(&'static str, String); 3] {
    let ssh_wrapper = dir.join("ssh");
    [
        ("ssh", ssh_guard_script(guard)),
        ("scp", ssh_client_guard_script(&guard.scp, &ssh_wrapper)),
        ("sftp", ssh_client_guard_script(&guard.sftp, &ssh_wrapper)),
    ]
}

/// (Re)writes the `ssh`, `scp` and `sftp` wrappers into the guard directory
/// `dir`, `0555` and through the same no-follow writer as the lane's Herdr
/// proxy.
pub fn write_ssh_guard(dir: &Path, guard: &SshGuard) -> Result<(), RunnerError> {
    let scripts = ssh_guard_scripts(dir, guard);
    let files: Vec<_> = scripts
        .iter()
        .map(|(name, script)| (*name, script.as_bytes(), 0o555))
        .collect();
    mv_core::atomic::write_atomic_files_nofollow(dir, &files)?;
    Ok(())
}

/// Bind the guard to dispatch's resolved fleet state, never ambient config.
/// The project key is a stable encoding of the absolute root, split into
/// components so even long paths fit filesystem component limits.
fn lane_guard_dir(launch: &PreparedLaunch) -> Result<PathBuf, RunnerError> {
    let state = launch_state_dir(launch)?;
    Ok(lane_guard_task_dir(&state, &launch.project_root, &launch.task_id)?.join(LANE_GUARD_DIR))
}

/// The absolute fleet state directory dispatch bound to this launch.
fn launch_state_dir(launch: &PreparedLaunch) -> Result<PathBuf, RunnerError> {
    launch
        .environment
        .iter()
        .find(|(key, _)| key == "MULTIVERSE_STATE_DIR")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            RunnerError::Refused(
                "lane guard requires an absolute MULTIVERSE_STATE_DIR in the launch environment"
                    .into(),
            )
        })
}

/// The task's fleet-state guard directory, shared by installation and cleanup.
/// Resolve only the trusted state prefix; guard components remain no-follow.
/// Project key components retain dispatch's stable hex encoding.
pub fn lane_guard_task_dir(state: &Path, project: &Path, task: &str) -> std::io::Result<PathBuf> {
    lane_guard_paths(state, project, task).map(|(_, dir)| dir)
}

/// Return the guard root and task directory from one canonical state lookup.
fn lane_guard_paths(
    state: &Path,
    project: &Path,
    task: &str,
) -> std::io::Result<(PathBuf, PathBuf)> {
    if !is_single_name(task) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid lane guard path",
        ));
    }
    let (root, tasks) = project_state_dirs("lane guard", state, project)?;
    Ok((root, tasks.join(task)))
}

/// Whether `name` is one plain path component.
fn is_single_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(_)))
        && parts.next().is_none()
        && !name.contains('/')
}

/// Return the fleet-state directory for `kind`, such as `lane-guard` for
/// "lane guard", and `project`'s `tasks` directory in it, from one canonical
/// state lookup.
fn project_state_dirs(
    kind: &str,
    state: &Path,
    project: &Path,
) -> std::io::Result<(PathBuf, PathBuf)> {
    use std::os::unix::ffi::OsStrExt;
    if !state.is_absolute() || !project.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {kind} path"),
        ));
    }
    let state = fs::canonicalize(state).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("cannot canonicalize {kind} state directory: {error}"),
        )
    })?;
    let root = state.join(kind.replace(' ', "-"));
    let mut dir = root.clone();
    let key: String = project
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    for chunk in key.as_bytes().chunks(120) {
        dir.push(std::str::from_utf8(chunk).expect("hex project key"));
    }
    Ok((root, dir.join("tasks")))
}

/// Remove only a removed lane's task guard and its empty project parents.
/// Missing guards are harmless; symlinks at or below the guard root are refused.
pub fn remove_lane_guard(state: &Path, project: &Path, task: &str) -> std::io::Result<bool> {
    let (root, dir) = lane_guard_paths(state, project, task)?;
    mv_core::atomic::remove_dir_tree_nofollow(&dir, &root)
}

/// Install accidental-call protection outside the lane worktree. Both launch
/// routes prepend this directory to the environment supplied to the vendor.
fn install_lane_guard(launch: &PreparedLaunch) -> Result<PathBuf, RunnerError> {
    let dir = lane_guard_dir(launch)?;
    let path = std::env::var_os("PATH");
    let hooks = LaneGuardHooks::resolve(&dir, lane_herdr_binary(launch)?, path.as_deref());
    write_lane_guard(&dir, &LaneGuardBinaries::for_host(&dir), &hooks)?;
    Ok(dir)
}

/// The Herdr command the lane's proxy starts.
fn lane_herdr_binary(launch: &PreparedLaunch) -> std::io::Result<PathBuf> {
    let binary = launch
        .environment
        .iter()
        .find(|(key, _)| key == "HERDR_BIN_PATH")
        .map(|(_, value)| value.clone())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(argv::herdr_binary);
    // A relative executable path was relative to dispatch's cwd, not the
    // lane's. Bare command names keep the usual PATH lookup; the proxy has
    // a different name, so prepending the guard cannot recurse into it.
    if !Path::new(&binary).is_absolute() && binary.contains('/') {
        Ok(std::env::current_dir()?.join(binary))
    } else {
        Ok(PathBuf::from(binary))
    }
}

/// Keep lane-side CLI calls working without exposing the original Herdr path
/// as a writable test-stub destination. The fleet-state guard is read-only in
/// the lane sandbox; mode 0555 also refuses an ordinary same-user redirect.
fn write_lane_herdr_proxy(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    let guard = lane_guard_dir(launch)?;
    let cwd = fs::canonicalize(&launch.cwd)?;
    // A shared-checkout reader has no lane worktree. Its fleet state can
    // live below the project root without being inside a writable lane.
    if cwd != fs::canonicalize(&launch.project_root)? && guard.starts_with(&cwd) {
        return Err(RunnerError::Refused(
            "lane Herdr wrapper must be outside the worktree".into(),
        ));
    }
    let binary = lane_herdr_binary(launch)?;
    let script = format!(
        "#!/bin/sh\nexec {} \"$@\"\n",
        quote(&binary.to_string_lossy())
    );
    mv_core::atomic::write_atomic_files_nofollow(
        &guard,
        &[(LANE_HERDR_FILE, script.as_bytes(), 0o555)],
    )?;
    Ok(())
}

/// The shell words that put `guard` first on `PATH` and export it, unless it
/// already is. An empty or unset `PATH` gains no trailing `:`, which would
/// otherwise add the current directory to the search.
pub fn lane_guard_path_line(guard: &Path) -> String {
    let guard = quote(&guard.to_string_lossy());
    format!(
        "case ${{PATH-}} in {guard}|{guard}:*) ;; *) PATH={guard}\"${{PATH:+:$PATH}}\" ;; esac; \
         export PATH"
    )
}

/// Move the guard directly in front of the first entry of `PATH` that holds
/// real programs. What stands before that entry keeps its place, so a fake
/// `ssh` that a test put first is still the one that runs. Without such an
/// entry `PATH` stays as it is: whoever set it chose it.
///
/// Every shell sources this, so it starts no program and no subshell, and
/// neither word splitting nor globbing touches an entry.
fn lane_guard_path_hook(guard: &Path, program_dirs: &[PathBuf]) -> String {
    let pattern = |dir: &Path| {
        let dir = dir.to_string_lossy();
        format!("{}|{}", quote(&dir), quote(&format!("{dir}/")))
    };
    let programs: Vec<_> = program_dirs.iter().map(|dir| pattern(dir)).collect();
    format!(
        r#"mv_lane_rest=${{PATH:+"${{PATH}}:"}}
mv_lane_path=
mv_lane_found=
while [ -n "$mv_lane_rest" ]; do
  mv_lane_dir=${{mv_lane_rest%%:*}}
  mv_lane_rest=${{mv_lane_rest#*:}}
  case $mv_lane_dir in
    {guard}) continue ;;
    {programs})
      if [ -z "$mv_lane_found" ]; then
        mv_lane_path=${{mv_lane_path}}{place}:
        mv_lane_found=1
      fi ;;
  esac
  mv_lane_path=${{mv_lane_path}}${{mv_lane_dir}}:
done
if [ -n "$mv_lane_found" ]; then
  PATH=${{mv_lane_path%:}}
  export PATH
fi
unset mv_lane_rest mv_lane_path mv_lane_found mv_lane_dir
"#,
        guard = pattern(guard),
        programs = programs.join("|"),
        place = quote(&guard.to_string_lossy()),
    )
}

/// Bind `HERDR_BIN_PATH` to the lane's proxy when it is unset or empty, or
/// when a user's startup file exported the real Herdr again. Any other value
/// is somebody's own choice, such as a test's fake.
fn lane_guard_herdr_hook(proxy: &str, herdr: &[PathBuf]) -> String {
    let mut test = "[ -z \"${HERDR_BIN_PATH-}\" ]".to_owned();
    for binary in herdr {
        let quoted = quote(&binary.to_string_lossy());
        test.push_str(&format!(" || [ \"$HERDR_BIN_PATH\" = {quoted} ]"));
        if binary.is_absolute() {
            test.push_str(&format!(" || [ \"$HERDR_BIN_PATH\" -ef {quoted} ]"));
        }
    }
    format!("if {test}; then\n{proxy}\nfi\n")
}

/// Source one short setup path on both launch routes, keeping the native
/// pane line below Herdr's terminal limit even for long fleet-state paths.
fn lane_guard_setup_line(guard: &Path) -> String {
    format!(". {}", quote(&guard.join("lane-env.sh").to_string_lossy()))
}

/// Reapply PATH after system and user startup files. Keep the user's original
/// startup directory/hook for chaining, including when setup is sourced again.
/// Noninteractive sh ignores ENV, and interactive bash ignores BASH_ENV.
///
/// `MULTIVERSE_LANE_ZDOTDIR` stays unset while the user has no `ZDOTDIR`, and
/// unexported while theirs is: a child then reads its own `HOME`, which a
/// test may have replaced. `eval` hides zsh's `${(t)...}` from other shells.
fn lane_guard_startup_scripts(
    guard: &Path,
    hooks: &LaneGuardHooks,
) -> Vec<(&'static str, String, u32)> {
    let directory = quote(&guard.to_string_lossy());
    let bash_env = quote(&guard.join("bash-env.sh").to_string_lossy());
    let proxy = format!(
        "HERDR_BIN_PATH={}\nexport HERDR_BIN_PATH",
        quote(&guard.join(LANE_HERDR_FILE).to_string_lossy())
    );
    let first = lane_guard_path_line(guard);
    let herdr = lane_guard_herdr_hook(&proxy, &hooks.herdr);
    let path = lane_guard_path_hook(guard, &hooks.program_dirs);
    let mut scripts = vec![
        (
            "lane-env.sh",
            format!(
                r#"if [ "${{ZDOTDIR-}}" != {directory} ]; then
  unset MULTIVERSE_LANE_ZDOTDIR
  if [ -n "${{ZDOTDIR+set}}" ]; then
    MULTIVERSE_LANE_ZDOTDIR=$ZDOTDIR
    export MULTIVERSE_LANE_ZDOTDIR
    if [ -n "${{ZSH_VERSION-}}" ]; then
      eval 'case ${{(t)ZDOTDIR}} in *export*) ;; *) unset MULTIVERSE_LANE_ZDOTDIR ;; esac'
    fi
  fi
fi
if [ "${{BASH_ENV-}}" != {bash_env} ]; then
  MULTIVERSE_LANE_BASH_ENV=${{BASH_ENV-}}
fi
ZDOTDIR={directory}
BASH_ENV={bash_env}
export MULTIVERSE_LANE_BASH_ENV ZDOTDIR BASH_ENV
{proxy}
{first}
"#
            ),
            0o600,
        ),
        (
            "bash-env.sh",
            format!(
                r#"if [ -n "${{MULTIVERSE_LANE_BASH_ENV-}}" ] &&
  [ "$MULTIVERSE_LANE_BASH_ENV" != {bash_env} ] &&
  [ -r "$MULTIVERSE_LANE_BASH_ENV" ]; then
  . "$MULTIVERSE_LANE_BASH_ENV" || :
fi
BASH_ENV={bash_env}
export BASH_ENV
{herdr}{path}"#
            ),
            0o600,
        ),
    ];
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        // macOS /etc/zshrc chooses history while ZDOTDIR still names the guard.
        // Its earlier .zkbd lookup also sees the guard, but only reads a rare cache.
        let history = if name == ".zshrc" {
            format!(
                r#"if [ "${{HISTFILE-}}" = {directory}/.zsh_history ]; then
  HISTFILE=${{ZDOTDIR-$HOME}}/.zsh_history
fi
"#
            )
        } else {
            String::new()
        };
        scripts.push((
            name,
            format!(
                r#"unset ZDOTDIR
if [ -n "${{MULTIVERSE_LANE_ZDOTDIR+set}}" ]; then
  ZDOTDIR=$MULTIVERSE_LANE_ZDOTDIR
  eval 'case ${{(t)MULTIVERSE_LANE_ZDOTDIR}} in *export*) export ZDOTDIR ;; esac'
fi
{history}if [ "${{ZDOTDIR-$HOME}}" != {directory} ] && [ -r "${{ZDOTDIR-$HOME}}/{name}" ]; then
  . "${{ZDOTDIR-$HOME}}/{name}" || :
fi
unset MULTIVERSE_LANE_ZDOTDIR
if [ -n "${{ZDOTDIR+set}}" ]; then
  MULTIVERSE_LANE_ZDOTDIR=$ZDOTDIR
  eval 'case ${{(t)ZDOTDIR}} in *export*) export MULTIVERSE_LANE_ZDOTDIR ;; esac'
fi
ZDOTDIR={directory}
export ZDOTDIR
{herdr}{path}"#
            ),
            0o600,
        ));
    }
    scripts
}

/// [`argv::pane_run`], refused with a clear reason instead of handing
/// Herdr a line its canonical-mode terminal would reject (card
/// `20261124-b-258fad`).
fn pane_run_checked(pane: &str, script: &str) -> Result<HerdrCommand, RunnerError> {
    if !argv::pane_run_fits(script) {
        return Err(RunnerError::Refused(format!(
            "launch line for pane {pane} is {} bytes; Herdr refuses a typed line of {} \
             bytes or more",
            script.len(),
            argv::PANE_RUN_LINE_LIMIT
        )));
    }
    Ok(argv::pane_run(pane, script))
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

fn quote(value: &str) -> String {
    argv::posix_quote(value)
}

/// Shell quote removal and escapes only: expansions, operators and comment
/// markers remain literal data for `quote_command_words` to quote safely.
/// Kept local so this runner-only fix needs no manifest or lockfile changes.
fn command_words(command: &str) -> Result<Vec<String>, RunnerError> {
    let invalid =
        |reason| RunnerError::Refused(format!("config error: invalid launch command: {reason}"));
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quoted = None,
            (Some('\''), _) => word.push(c),
            (Some('"'), '\\') => {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`' | '\n')) {
                    let escaped = chars.next().expect("peeked escape");
                    if escaped != '\n' {
                        word.push(escaped);
                    }
                } else {
                    word.push(c);
                }
            }
            (Some(_), _) => word.push(c),
            (None, '\'' | '"') => {
                quoted = Some(c);
                started = true;
            }
            (None, '\\') => {
                let escaped = chars.next().ok_or_else(|| invalid("trailing escape"))?;
                if escaped != '\n' {
                    word.push(escaped);
                    started = true;
                }
            }
            (None, _) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, _) => {
                word.push(c);
                started = true;
            }
        }
    }
    match quoted {
        Some('\'') => return Err(invalid("unbalanced single quote")),
        Some(_) => return Err(invalid("unbalanced double quote")),
        None => {}
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// Quotes a config `command` word by word before it is spliced into a
/// `pane run` script (Herdr's own argv takes a single script string; there
/// is no argv seam to hand it instead). A bare `NAME=value` prefix — the
/// documented env-wrapper syntax, e.g. `CACHE=1 claude-interactive` — must
/// keep its `NAME=` unquoted for the shell to recognize it as an
/// assignment at all: quoting the whole word (`'NAME=value'`) makes the
/// shell look for a program literally named that instead of setting a
/// variable. Quoting only the value still blocks injection through it.
/// Every word once the prefix ends, including the binary/function name
/// itself, is quoted in full, the same way `native_args` already are —
/// quoting survives function-name lookup (quote removal happens before a
/// command word is resolved), so a configured shell-function wrapper still
/// runs. Shell quotes and escapes are removed before re-quoting each word;
/// malformed quoting is a configuration error, never a whitespace fallback.
fn quote_command_words(command: &str) -> Result<String, RunnerError> {
    let mut quoted = Vec::new();
    let mut in_prefix = true;
    for word in command_words(command)? {
        if in_prefix {
            if let Some((name, value)) = word.split_once('=') {
                if is_shell_identifier(name) {
                    quoted.push(format!("{name}={}", quote(value)));
                    continue;
                }
            }
            in_prefix = false;
        }
        quoted.push(quote(&word));
    }
    Ok(quoted.join(" "))
}

#[cfg(test)]
type CommandLaunchLineHook = fn(&str, &str, &[String]) -> Result<String, RunnerError>;

#[cfg(test)]
std::thread_local! {
    static COMMAND_LAUNCH_LINE_HOOK: std::cell::Cell<Option<CommandLaunchLineHook>> =
        const { std::cell::Cell::new(None) };
}

/// Builds the command route's `launch.sh` line from an already-formatted
/// `cd <cwd>` prefix so `start_agent_in_pane` builds `cd` once and reuses it
/// for both `launch.sh` and the `pane run` sourcing line.
fn command_launch_line_with_cd(
    cd: &str,
    command: &str,
    native_args: &[String],
    lane_env_file: Option<&Path>,
) -> Result<String, RunnerError> {
    #[cfg(test)]
    if let Some(hook) = COMMAND_LAUNCH_LINE_HOOK.get() {
        return hook(cd, command, native_args);
    }
    let command = quote_command_words(command)?;
    let args = native_args
        .iter()
        .map(|s| quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let setup = environment_setup_line(cd, &["MULTIVERSE_NEXUS_TOKEN"], lane_env_file);
    Ok(format!("{setup} && {command} {args}"))
}

/// The command route's full launch line — `cd`, the shell-quoted
/// `command` words and every quoted native arg — byte-for-byte what
/// `start_agent_in_pane` writes to the task's `launch.sh` (card
/// `20261207-b-942d0e`). Public so the dispatch dry-run preview prints this
/// exact line, and refuses malformed quoting with the same error, instead
/// of re-deriving it.
pub fn command_launch_line(
    cwd: &Path,
    command: &str,
    native_args: &[String],
) -> Result<String, RunnerError> {
    let cd = format!("cd {}", quote(&cwd.to_string_lossy()));
    command_launch_line_with_cd(&cd, command, native_args, None)
}

/// The shared preview/runner launch builder with an optional project file.
/// Only its quoted path is included; values never enter a Herdr command.
pub fn command_launch_line_with_env(
    cwd: &Path,
    command: &str,
    native_args: &[String],
    lane_env_file: Option<&Path>,
) -> Result<String, RunnerError> {
    let cd = format!("cd {}", quote(&cwd.to_string_lossy()));
    command_launch_line_with_cd(&cd, command, native_args, lane_env_file)
}

/// Whether `agent start ... -- <args>` is safe for these args (card
/// `20261225-b-0d968f`). Herdr types the agent's command line into the pane
/// itself, and a canonical-mode terminal drops everything past its line
/// limit: a codex permission table or a grok `--deny` list, several KB
/// long, is then cut inside a quoted word, and the shell waits at `quote>`
/// for the rest. The line is measured fully quoted, the longest form Herdr
/// could type. How Herdr quotes is not ours to check, so an apostrophe or a
/// control character (a typed newline submits the line) never goes that way.
fn native_args_can_be_typed(kind: &str, args: &[String]) -> bool {
    let line = std::iter::once(argv::herdr_kind(kind))
        .chain(args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    argv::pane_run_fits(&line)
        && !args
            .iter()
            .any(|arg| arg.chars().any(|c| c == '\'' || c.is_control()))
}

/// The program `agent start --kind <kind>` runs, for the vendors dispatch
/// passes native args to. `None` for any other kind, which keeps `agent
/// start`: its program name would be a guess.
fn native_program(kind: &str) -> Option<&'static str> {
    match argv::herdr_kind(kind) {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "grok" => Some("grok"),
        "agy" => Some("agy"),
        _ => None,
    }
}

/// The `launch.sh` line for a seat with no `command` whose args Herdr must
/// not type: the setup the `agent start` route types, then the program it
/// would have started with the same args. `program` is a fixed name from
/// [`native_program`], left bare so an alias in the pane's shell applies as
/// it does to a typed command.
fn native_launch_line(
    cd: &str,
    program: &str,
    native_args: &[String],
    clear: &[&str],
    lane_env_file: Option<&Path>,
) -> String {
    let args = native_args
        .iter()
        .map(|s| quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let setup = environment_setup_line(cd, clear, lane_env_file);
    format!("{setup} && {program} {args}")
}

/// Shell setup shared by command launches and Herdr's agent-start route.
/// The group keeps sourcing conditional on a successful cd and refuses the
/// agent unless the snapshot is readable and sourced successfully.
pub fn environment_setup_line(cd: &str, clear: &[&str], lane_env_file: Option<&Path>) -> String {
    let mut line = format!("{cd} && {}", argv::clear_auth_script(clear));
    if let Some(path) = lane_env_file {
        let path = quote(&path.to_string_lossy());
        // A missing dot operand can exit non-interactive POSIX shells before
        // an error branch runs. Check readability first for a fixed diagnostic.
        line.push_str(&format!(
            " && {{ if [ -r {path} ] && set -a && . {path}; then set +a; \
             else printf '%s\\n' 'multiverse: cannot source lane environment snapshot' >&2; false; fi; }}"
        ));
    }
    line
}

fn is_shell_identifier(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Human-readable pane title: the running program (the first word of
/// `launch.command` that isn't an env assignment, falling back to `kind`),
/// alongside the agent/model/seat/role/task identifiers. Words are split by
/// the same shell-aware `command_words` the launch line uses, so a quoted
/// assignment value (`ENV='a b' tool`) is never mistaken for the program
/// (card `20261207-b-942d0e`); an assignment is a word
/// `quote_command_words` keeps as one, a shell-identifier `NAME=`.
pub fn pane_label(launch: &PreparedLaunch) -> String {
    let program = launch
        .command
        .as_deref()
        .and_then(|command| command_words(command).ok())
        .and_then(|words| {
            words.into_iter().find(|word| {
                !word
                    .split_once('=')
                    .is_some_and(|(name, _)| is_shell_identifier(name))
            })
        })
        .unwrap_or_else(|| launch.kind.clone());
    format!(
        "{} · {} · {} · {} · {} {}",
        launch.agent_name, program, launch.model, launch.seat, launch.role, launch.task_id
    )
}

/// Python's `_start_agent` (`runner.py:3526-3534`): persists Codex's own
/// directory-trust decision for this launch's worktree and project root
/// before the process is started, so the launch never parks on Codex's
/// interactive trust prompt. A no-op for any other `kind`. `launch.
/// environment` always carries `(account.config_dir_var, account.
/// config_dir value)` as its first pair (`RealDispatchStore::prepare`),
/// which for `kind == "codex"` is always `CODEX_HOME` — `mv_config::load`
/// refuses a codex account whose `config_dir_var` is anything else.
fn ensure_codex_trust(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    if launch.kind != "codex" {
        return Ok(());
    }
    let config_dir = launch
        .environment
        .iter()
        .find(|(key, _)| key == "CODEX_HOME")
        .map(|(_, value)| PathBuf::from(value))
        .ok_or_else(|| {
            RunnerError::Refused(format!(
                "codex launch for {:?} has no CODEX_HOME in its environment",
                launch.cwd
            ))
        })?;
    let refused = |error: String| {
        RunnerError::Refused(format!(
            "could not ensure Codex trust for {}: {error}",
            launch.cwd.display()
        ))
    };
    let records = LaneRecords::for_launch(launch).map_err(|e| refused(e.to_string()))?;
    codex_trust::ensure_codex_trusted(
        &config_dir,
        &launch.cwd,
        &launch.project_root,
        records.as_ref(),
    )
    .map(|_| ())
    .map_err(|e| refused(e.to_string()))
}

/// The Grok counterpart of [`ensure_codex_trust`] (card
/// `20261122-b-1961a6`): pre-writes Grok's folder-trust decision for this
/// launch's worktree and project root into the seat's own
/// `GROK_HOME/trusted_folders.toml` ([`grok_trust::ensure_grok_trusted`]),
/// so a first dispatch into a repo never parks on Grok's "Do you trust the
/// contents of this directory?" dialog. A no-op for any other `kind`, and
/// for a grok launch with no `GROK_HOME` in its environment —
/// `RealDispatchStore::prepare` always puts it there, and falling back to
/// Grok's own default home would mean writing a real `~/.grok` nobody
/// named; the dialog itself is still caught as needs-attention
/// ([`is_trust_dialog`]) if it ever appears.
fn ensure_grok_trust(launch: &PreparedLaunch) -> Result<(), RunnerError> {
    if launch.kind != "grok" {
        return Ok(());
    }
    let Some(grok_home) = launch
        .environment
        .iter()
        .find(|(key, _)| key == "GROK_HOME")
        .map(|(_, value)| PathBuf::from(value))
    else {
        return Ok(());
    };
    let refused = |error: String| {
        RunnerError::Refused(format!(
            "could not ensure Grok folder trust for {}: {error}",
            launch.cwd.display()
        ))
    };
    let records = LaneRecords::for_launch(launch).map_err(|e| refused(e.to_string()))?;
    grok_trust::ensure_grok_trusted(
        &grok_home,
        &launch.cwd,
        &launch.project_root,
        records.as_ref(),
    )
    .map(|_| ())
    .map_err(|e| refused(e.to_string()))
}

/// The HOME whose settings an Antigravity launch reads, when this module may
/// pre-trust there. Antigravity shares HOME rather than the account's dummy
/// config-dir variable. Custom commands can select a different HOME/settings
/// file; leave those to the normal trust-dialog path.
fn agy_trust_home(launch: &PreparedLaunch) -> Option<PathBuf> {
    if !is_antigravity_kind(&launch.kind) || launch.command.is_some() {
        return None;
    }
    launch
        .environment
        .iter()
        .rev()
        .find(|(key, _)| key == "HOME")
        .map(|(_, value)| PathBuf::from(value))
        .or_else(mv_config::load::resolve_home_dir)
        .filter(|home| home.is_absolute())
}

/// Pre-write failures must never answer a dialog or stop the existing
/// needs-attention behavior.
fn ensure_agy_trust(store: &mut impl DispatchStore, launch: &PreparedLaunch) {
    let Some(home) = agy_trust_home(launch) else {
        return;
    };
    let hub_root = resolve_dispatch_hub_root(store);
    let hub_root = prepare_dispatch_hub_mail(store, hub_root);
    let trusted = LaneRecords::for_launch(launch)
        .map_err(|error| error.to_string())
        .and_then(|records| {
            agy_trust::ensure_trusted_with_warning(
                &home,
                &launch.cwd,
                &launch.project_root,
                &launch.task_id,
                hub_root.as_deref(),
                records.as_ref(),
                &mut |warning| store.warn(warning),
            )
            .map_err(|error| error.to_string())
        });
    if let Err(error) = trusted {
        store.warn(&format!(
            "could not pre-trust Antigravity lane {}: {error}; leaving any trust dialog for a human",
            launch.cwd.display()
        ));
    }
}

/// The trust entry a tentative lane has before its dispatch is admitted.
/// It covers the lane's own path only: the project root's entry is shared
/// with every other dispatch there, so none of them could take it back.
/// `trust_launch_directories` writes that one after admission.
///
/// The entry is recorded in fleet state before the vendor's store has it. A
/// dispatch killed before [`Self::withdraw`] therefore leaves an entry that
/// the next dispatch or drain to prepare the lane owns again, and that
/// [`prune_lane_trust`] removes once the lane is gone.
pub struct TentativeTrust {
    records: LaneRecords,
    entry: LaneEntry,
}

impl TentativeTrust {
    /// Pre-trust `launch`'s lane, or `None` when the store then holds no
    /// entry of Multiverse's own for it: there is none to write, or one was
    /// already there that Multiverse has no record of adding, which is not
    /// this attempt's to withdraw. A failure is left for
    /// [`trust_launch_directories`], which meets it again once the dispatch
    /// is admitted and reports it.
    fn write(launch: &PreparedLaunch) -> Option<Self> {
        let records = LaneRecords::for_launch(launch).ok()??;
        let lane = records.lane();
        let environment = |name: &str| {
            launch
                .environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| PathBuf::from(value))
        };
        let entry = match launch.kind.as_str() {
            "codex" => {
                let home = environment("CODEX_HOME")?;
                codex_trust::ensure_codex_trusted(&home, lane, lane, Some(&records)).ok()?
            }
            "grok" => {
                let home = environment("GROK_HOME")?;
                grok_trust::ensure_grok_trusted(&home, lane, lane, Some(&records)).ok()?
            }
            _ => {
                let (_, entry) = agy_trust::ensure_trusted_with_warning(
                    &agy_trust_home(launch)?,
                    lane,
                    &launch.project_root,
                    &launch.task_id,
                    None,
                    Some(&records),
                    &mut |_| {},
                )
                .ok()?;
                entry
            }
        }?;
        Some(Self { records, entry })
    }

    /// Take the entry back, and then its record. Only for a lane proven to
    /// be still the one this was written for, with the project lock held
    /// since that was proven.
    pub fn withdraw(self, store: &mut impl DispatchStore) {
        let wait = Some(mv_core::lock::LOCK_ACQUIRE_TIMEOUT);
        if let Err(error) = lane_trust::remove(&self.records, &self.entry, wait) {
            store.warn(&format!(
                "could not withdraw the trust entry of {}: {error}; the next `worktrees --prune --yes` tries again",
                self.records.lane().display()
            ));
        }
    }
}

/// Persist trust for an admitted launch's lane and project root in its
/// seat's own store, whatever its kind.
fn trust_launch_directories(
    store: &mut impl DispatchStore,
    launch: &PreparedLaunch,
) -> Result<(), RunnerError> {
    ensure_codex_trust(launch)?;
    ensure_grok_trust(launch)?;
    ensure_agy_trust(store, launch);
    Ok(())
}

/// Port of Python's `_launch_commands` applying `herdr.
/// codex_worktree_permissions` to `agent_args` (`runner.py:3474-3478`): a
/// no-op for any other `kind`. The filesystem table is `None` only for a
/// plan-time call (`codex_worktree_permissions`'s own doc comment) or when
/// canonicalize fails — by this point in [`dispatch`], `launch.cwd` is the
/// lane (or, for a reader, the project root) `store.prepare()` already
/// resolved, so the override is computed here rather than at `prepare`
/// time, when the worktree the override describes may not exist yet.
/// `launch.task_id` is passed so a reader dispatch can write
/// `.multiverse/tasks/<task-id>` without a whole-root `write`. The
/// writable gitdir and branch ref come from the target worktree (`git
/// rev-parse --git-dir` / `git symbolic-ref HEAD`), not from that id, so
/// a `dispatch --into` round can still commit (card `20261204-b-50ab0a`).
/// Appended after whatever `prepare` already put in `native_args`, the
/// same order Python's `[*agent_args, "-c", permissions]` uses.
///
/// Card `20261122-b-4971ad` plus card `20261122-b-a8b112`: `native_args`
/// always selects `-c default_permissions="fleet"`. Codex refuses an
/// undefined profile, so this function always defines `fleet` via
/// [`codex_worktree_permissions::CODEX_FLEET_PROFILE_EXTENDS`] even when
/// the filesystem table cannot be built. The select and the profile
/// therefore cannot diverge. A table that cannot be expressed (card
/// `20261124-b-2498b4`) refuses the launch instead of running without it.
/// `MULTIVERSE_STATE_DIR` on the launch environment is passed through as
/// `fleet_state` so every role can write `<state>/heavy`.
fn apply_codex_worktree_permissions(
    store: &mut impl DispatchStore,
    launch: &mut PreparedLaunch,
) -> Result<(), RunnerError> {
    if launch.kind != "codex" {
        return Ok(());
    }
    launch.native_args.push("-c".to_string());
    launch
        .native_args
        .push(codex_worktree_permissions::CODEX_FLEET_PROFILE_EXTENDS.to_string());
    let hub_root = resolve_dispatch_hub_root(store);
    let hub_root = prepare_dispatch_hub_mail(store, hub_root);
    let fleet_state = launch
        .environment
        .iter()
        .find(|(key, _)| key == "MULTIVERSE_STATE_DIR")
        .map(|(_, value)| PathBuf::from(value));
    if let Some(permissions) = codex_worktree_permissions::codex_worktree_permissions(
        &launch.cwd,
        &launch.project_root,
        &launch.task_id,
        hub_root.as_deref(),
        fleet_state.as_deref(),
    )
    .map_err(|e| RunnerError::Refused(e.to_string()))?
    {
        launch.native_args.push("-c".to_string());
        launch.native_args.push(permissions);
    }
    Ok(())
}

/// Resolve mail access from the same loaded config that selected the project.
/// `mv-config` already supplies the pathless hub's default root.
///
/// # Errors
///
/// Returns an error if the configured hub is unresolved or cannot be canonicalized.
pub fn configured_hub_root(config: &mv_config::load::Config) -> Result<Option<PathBuf>, String> {
    let Some(project) = config.projects.get(mv_state::activity::HUB_PROJECT_NAME) else {
        return Ok(None);
    };
    let root = project
        .path
        .value()
        .ok_or_else(|| "hub project has no usable configured root".to_string())?;
    Path::new(root)
        .canonicalize()
        .map(Some)
        .map_err(|error| error.to_string())
}

/// An absent hub needs no grant or warning. Resolution failures use the same
/// dispatch warning channel as other launch preparation failures.
fn resolve_dispatch_hub_root(store: &mut impl DispatchStore) -> Option<PathBuf> {
    match store.hub_root() {
        Ok(root) => root,
        Err(error) => {
            store.warn(&format!(
                "could not resolve hub mail root: {error}; granting no extra hub access"
            ));
            None
        }
    }
}

/// Prepare the hub's live mail directory before granting sandbox access,
/// including when the lane belongs to the hub project itself.
fn prepare_dispatch_hub_mail(
    store: &mut impl DispatchStore,
    hub_root: Option<PathBuf>,
) -> Option<PathBuf> {
    let hub = hub_root?;
    let mail = hub.join(".multiverse").join(mv_state::log::HUB_MAIL_SUBDIR);
    let (reason, tail) = match mv_state::log::prepare_hub_mail_dir(&hub) {
        Ok(dir) if dir == mail => return Some(hub),
        Ok(dir) => (
            format!("the live log remains in {}", dir.display()),
            format!(
                "fix permissions on {} or {}",
                hub.join(".multiverse")
                    .join(mv_state::log::ROUTING_LOG_LOCK_FILENAME)
                    .display(),
                mail.display()
            ),
        ),
        Err(error) if mv_state::log::is_forked_hub_log_error(&error) => (
            error.to_string(),
            "stop old binaries and reconcile both logs".to_string(),
        ),
        Err(error) => (
            error.to_string(),
            "the lane will not be able to mail home until a non-sandboxed caller migrates the hub"
                .to_string(),
        ),
    };
    store.warn(&format!(
        "could not prepare hub mail directory {}: {reason}; granting no extra hub access; {tail}",
        mail.display()
    ));
    None
}

#[derive(Debug, Clone)]
struct Rectangle {
    pane: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

fn rectangles(result: &CommandResult) -> Option<Vec<Rectangle>> {
    let panes = result.payload.as_ref()?["result"]["layout"]["panes"].as_array()?;
    panes
        .iter()
        .map(|p| {
            // Card `20261102-b-01b66f`: each pane's geometry is nested under
            // its own `rect` object (Python's `herdr.pane_layout`/
            // `_where_to_split`/`_row_panes` all read `pane.get("rect")`,
            // never a flat `x`/`y`/`width`/`height` on the pane entry
            // itself) — reading the flat fields silently finds nothing,
            // which always sent `placement`/`equalize` down their
            // layout-unavailable fallback: every dispatch split "right" off
            // the caller's own pane forever, which is exactly the operator's report
            // of panes piling up in the hub tab instead of stacking in a
            // column.
            let rect = &p["rect"];
            let rectangle = Rectangle {
                pane: p["pane_id"].as_str()?.into(),
                x: rect["x"].as_f64()?,
                y: rect["y"].as_f64()?,
                width: rect["width"].as_f64()?,
                height: rect["height"].as_f64()?,
            };
            (rectangle.x.is_finite()
                && rectangle.y.is_finite()
                && rectangle.width.is_finite()
                && rectangle.height.is_finite()
                && rectangle.width > 0.0
                && rectangle.height > 0.0)
                .then_some(rectangle)
        })
        .collect()
}

/// A new pane below this many rows leaves Codex start-up failing with "did
/// not become readable and ready" (card `20261108-b-35a7f8`): five or more
/// dispatches were lost to a right column that kept splitting its own
/// most-recently-created (and already smallest) pane, squashing it toward
/// nothing with every new worker.
const MIN_PANE_ROWS: f64 = 12.0;

/// A new pane narrower than this many columns is crowded: an agent's
/// composer and tool output wrap every few words, and a width split halves
/// the pane it splits. Unlike `MIN_PANE_ROWS`, this floor never stops a
/// split — a worker always gets a pane in the caller's own tab, never a new
/// tab (card `20261212-b-f5b6ea`) — it only makes dispatch warn that the
/// tab is crowded.
const MIN_PANE_COLS: f64 = 40.0;

/// `placement`'s decision: which pane to split in two, and which way.
/// There is deliberately no new-tab outcome (card `20261212-b-f5b6ea`):
/// every worker pane is a split in the caller's own tab.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Placement {
    /// `None` pane means "split `--current`", matching Python's own `None`
    /// return from `_where_to_split` (`runner.py:728-794`) for both of its
    /// own believe-neither-the-layout-nor-our-id cases: the origin pane
    /// missing from the layout here mirrors Python's `mine not in rects`.
    Split(Option<String>, &'static str),
}

/// Where to put the next pane: always a split in the origin's own tab,
/// never a new tab (card `20261212-b-f5b6ea`).
///
/// Herdr lays a tab out as a binary split tree: a split divides one pane
/// in two and nothing else. A `"right"` split never makes a full-height
/// column, only two panes side by side in the split pane's own row band,
/// and a `"down"` split only stacks two panes in its own column band. So
/// the target is chosen across every worker pane — every pane right of
/// the origin — never by column (card `20261212-b-051b18`): picking "the
/// rightmost column" kept choosing the pane the last right split made,
/// crowding every later worker into that one row while the other rows
/// kept their full width.
///
/// While any worker pane can be halved without either half dropping
/// below `MIN_PANE_ROWS`, the one with the largest area gets a down split
/// — never the smallest or most recently created pane, which is exactly
/// what squashed a live builder to 4 rows (card `20261108-b-35a7f8`).
/// Equal areas resolve to the tallest, then the rightmost, then the lowest
/// pane. Otherwise the widest worker pane gets a right split, whatever
/// its width (`crowding_warning` reports a split under `MIN_PANE_COLS`);
/// equal widths resolve to the largest area, then the rightmost, then the
/// lowest pane. Each order is total over distinct panes, so the choice
/// never depends on the order Herdr lists panes in. With no worker pane
/// yet, the first split is a width split of the origin itself, so no
/// pane's row count is ever at risk.
fn placement(current: &str, layout: &[Rectangle]) -> Placement {
    let Some(origin) = layout.iter().find(|r| r.pane == current) else {
        return Placement::Split(None, "right");
    };
    let workers = layout
        .iter()
        .filter(|r| r.x >= origin.x + origin.width - 1.0);
    let area = |r: &&Rectangle| r.width * r.height;
    if let Some(roomiest) = workers
        .clone()
        .filter(|r| r.height >= 2.0 * MIN_PANE_ROWS)
        .max_by(|a, b| {
            area(a)
                .total_cmp(&area(b))
                .then(a.height.total_cmp(&b.height))
                .then(a.x.total_cmp(&b.x))
                .then(a.y.total_cmp(&b.y))
        })
    {
        return Placement::Split(Some(roomiest.pane.clone()), "down");
    }
    let widest = workers.max_by(|a, b| {
        a.width
            .total_cmp(&b.width)
            .then(area(a).total_cmp(&area(b)))
            .then(a.x.total_cmp(&b.x))
            .then(a.y.total_cmp(&b.y))
    });
    match widest {
        Some(widest) => Placement::Split(Some(widest.pane.clone()), "right"),
        None => Placement::Split(Some(current.into()), "right"),
    }
}

/// The one dispatch warning line for a width split whose halves fall under
/// `MIN_PANE_COLS`. The split still happens — a worker is never sent to a
/// new tab (card `20261212-b-f5b6ea`) — but the tab is now crowded, and
/// the warning names the pane being split and the size of each half.
/// `None` for a down split, a split of `--current` (nothing to measure),
/// or halves at or above the floor.
fn crowding_warning(decision: &Placement, layout: &[Rectangle]) -> Option<String> {
    let Placement::Split(Some(pane), "right") = decision else {
        return None;
    };
    let rect = layout.iter().find(|r| r.pane == *pane)?;
    let half = rect.width / 2.0;
    (half < MIN_PANE_COLS).then(|| {
        format!(
            "the Nexus tab is crowded: splitting pane {pane} ({:.0}x{:.0}) right \
             leaves two {half:.0}x{:.0} panes, under the {MIN_PANE_COLS:.0}-column floor",
            rect.width, rect.height, rect.height
        )
    })
}

fn equalize(herdr: &mut impl Herdr, pane: &str) {
    // Cosmetic, bounded, and fail-open: neither an older Herdr without the
    // layout surface nor a resize refusal should lose a running dispatch.
    for _ in 0..10 {
        let Ok(result) = checked(herdr, argv::pane_layout(pane), COMMAND_TIMEOUT) else {
            return;
        };
        let Some(mut layout) = rectangles(&result) else {
            return;
        };
        for _ in 0..4 {
            let Some(target) = layout.iter().find(|r| r.pane == pane) else {
                return;
            };
            let rows: Vec<_> = layout
                .iter()
                .filter(|r| (r.x - target.x).abs() <= 1.0)
                .collect();
            if rows.len() < 2 {
                return;
            }
            let total: f64 = rows.iter().map(|r| r.height).sum();
            let share = total / rows.len() as f64;
            let Some(row) = rows.iter().max_by(|a, b| {
                (share - a.height)
                    .abs()
                    .total_cmp(&(share - b.height).abs())
            }) else {
                return;
            };
            let delta = share - row.height;
            if delta.abs() <= 1.0 {
                return;
            }
            let Ok(resized) = checked(
                herdr,
                argv::pane_resize(&row.pane, "down", delta / total),
                COMMAND_TIMEOUT,
            ) else {
                return;
            };
            let Some(resize) = resized.payload.as_ref().map(|p| &p["result"]["resize"]) else {
                return;
            };
            if resize["changed"].as_bool() != Some(true) {
                return;
            }
            let synthetic = CommandResult {
                payload: Some(serde_json::json!({"result": {"layout": resize["layout"]}})),
                ..resized.clone()
            };
            let Some(next) = rectangles(&synthetic) else {
                break;
            };
            layout = next;
        }
    }
}

/// Panes sharing `anchor`'s row, sorted left to right — Python's
/// `_row_panes` (`runner.py:803-825`). Exact `y` equality, not the
/// tolerance-based grouping `equalize` above uses for columns: Python reads
/// the same rects a fresh `pane layout` or resize reply reports, with no
/// slack of its own. `None` when `anchor` is not in `layout` at all,
/// mirroring Python's own `anchor_pane not in rects` case.
fn row_panes(layout: &[Rectangle], anchor: &str) -> Option<Vec<Rectangle>> {
    let anchor_y = layout.iter().find(|r| r.pane == anchor)?.y;
    let mut row: Vec<Rectangle> = layout
        .iter()
        .filter(|r| r.y == anchor_y)
        .map(|r| Rectangle {
            pane: r.pane.clone(),
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        })
        .collect();
    row.sort_by(|a, b| a.x.total_cmp(&b.x));
    Some(row)
}

/// Evens out the widths of every pane sharing `anchor`'s row — Python's
/// `equalize_row` (`runner.py:829-920`). Best-effort, same posture as
/// `equalize` above: a bad reply, a row of one, or herdr itself missing is
/// a silent no-op, never a reason to fail the dispatch this tidies up
/// after. Never touches a pane outside `anchor`'s own row.
///
/// One `pane layout` read seeds the row; every pass after that reads the
/// row straight back off each resize's own reply, never re-polling
/// layout, same as Python. Each pass walks the row left to right one
/// boundary at a time: the first resize on a boundary uses the whole
/// row's width as its distance estimate (a deliberate undershoot per
/// Python's own comment, since a boundary's containing split is narrower
/// than the full row for every pane but the first), and each resize after
/// that recalibrates from how far the previous one actually moved the
/// divider. Stops once every width is within 1 column of an equal share,
/// a resize comes back `changed: false`, or 10 passes have run.
fn equalize_row(herdr: &mut impl Herdr, anchor: &str) {
    equalize_widths(herdr, anchor, |layout| row_panes(layout, anchor));
}

/// The worker panes crossing `anchor`'s vertical midpoint, sorted left to
/// right: one pane per worker column at that height, and never `origin`
/// (the caller's own pane, the Nexus) or anything left of it. `None` when
/// either pane is missing from `layout`.
fn worker_row(layout: &[Rectangle], origin: &str, anchor: &str) -> Option<Vec<Rectangle>> {
    let home = layout.iter().find(|r| r.pane == origin)?;
    let target = layout.iter().find(|r| r.pane == anchor)?;
    let edge = home.x + home.width - 1.0;
    let middle = target.y + target.height / 2.0;
    let mut row: Vec<Rectangle> = layout
        .iter()
        .filter(|r| r.x >= edge && r.y <= middle && middle < r.y + r.height)
        .cloned()
        .collect();
    row.sort_by(|a, b| a.x.total_cmp(&b.x));
    Some(row)
}

/// Evens out the widths of the worker columns right of `origin`, measured
/// across the row `anchor` (the pane just split off) sits in — card
/// `20261212-b-f5b6ea`'s re-balance after a right split, as `equalize`
/// evens row heights within a column after a down split. `origin`'s own
/// width is never touched: the row starts at the first worker column's
/// left edge, and only dividers between worker panes move. Same bounded,
/// fail-open loop as `equalize_row`: a resize refusal never loses the
/// dispatch.
fn equalize_columns(herdr: &mut impl Herdr, origin: &str, anchor: &str) {
    equalize_widths(herdr, anchor, |layout| worker_row(layout, origin, anchor));
}

/// The resize loop behind `equalize_row` and `equalize_columns`: `select`
/// picks the row to even out of each layout read, and a reply whose row
/// changes length ends it.
fn equalize_widths(
    herdr: &mut impl Herdr,
    anchor: &str,
    select: impl Fn(&[Rectangle]) -> Option<Vec<Rectangle>>,
) {
    let Ok(result) = checked(herdr, argv::pane_layout(anchor), COMMAND_TIMEOUT) else {
        return;
    };
    let Some(layout) = rectangles(&result) else {
        return;
    };
    let Some(mut row) = select(&layout) else {
        return;
    };
    if row.len() < 2 {
        return;
    }

    for _ in 0..10 {
        let count = row.len();
        let left_edge = row[0].x;
        let last = &row[count - 1];
        let total_width = last.x + last.width - left_edge;
        let target_share = total_width / count as f64;
        if row.iter().all(|p| (p.width - target_share).abs() <= 1.0) {
            return;
        }

        for i in 0..count - 1 {
            let target_boundary = (left_edge + (i + 1) as f64 * total_width / count as f64).round();
            let mut span = total_width;
            for _ in 0..4 {
                let delta = target_boundary - row[i + 1].x;
                if delta.abs() <= 1.0 {
                    break;
                }
                // `--amount` must be positive: `direction` alone says which
                // way the divider goes. Move it with the pane on the side
                // it travels toward, whose own edge it is.
                let (pane, direction) = if delta > 0.0 {
                    (row[i].pane.clone(), "right")
                } else {
                    (row[i + 1].pane.clone(), "left")
                };
                let amount = (delta.abs() / span).min(0.5);
                let before = row[i + 1].x;
                let Ok(resized) = checked(
                    herdr,
                    argv::pane_resize(&pane, direction, amount),
                    COMMAND_TIMEOUT,
                ) else {
                    break;
                };
                let Some(resize) = resized.payload.as_ref().map(|p| &p["result"]["resize"]) else {
                    break;
                };
                if resize["changed"].as_bool() == Some(false) {
                    break;
                }
                let synthetic = CommandResult {
                    payload: Some(serde_json::json!({"result": {"layout": resize["layout"]}})),
                    ..resized.clone()
                };
                let Some(new_layout) = rectangles(&synthetic) else {
                    break;
                };
                let Some(new_row) = select(&new_layout) else {
                    break;
                };
                if new_row.len() != count {
                    break;
                }
                row = new_row;
                let moved = (row[i + 1].x - before).abs();
                if moved == 0.0 {
                    break;
                }
                span = moved / amount;
            }
        }
    }
}

/// Close `pane`, then best-effort tidy whatever row it leaves behind —
/// Python's `DispatchRunner.teardown` + `equalize_row` (`runner.py:3208-3225`,
/// `:829-920`), called once a `--wait` dispatch or council turn settles with
/// a usable `done` result (`self.close_pane_when_done and live.status is
/// TaskStatus.DONE`). `anchor` is the caller's own long-lived pane
/// (`HERDR_PANE_ID`); an empty anchor skips the tidy read, the same way
/// Python's own `if ":" in mine` guard does. The closed pane's own row can
/// no longer be read by its id once it is gone (`pane layout` takes
/// `--pane`, and there is no `--tab`), so this equalizes from the
/// orchestrator's own long-lived pane instead — the same anchor
/// `_where_to_split` already trusts for the same reason.
/// One fresh styled read checks both background work and the input line.
/// Keeping a pane does not change the successful result or its exit code.
pub fn teardown(herdr: &mut impl Herdr, dispatched: &Dispatched, anchor: &str) {
    let pane = &dispatched.pane;
    let styled = checked(herdr, argv::pane_read_styled(pane), COMMAND_TIMEOUT)
        .ok()
        .map(|read| read.stdout);
    let brief = dispatch_brief_prompt(&task_dir(&dispatched.launch).join("brief.md"));
    let check = input_line::finished_pane_check(
        styled.as_deref(),
        &dispatched.launch.kind,
        &[brief],
        false,
        true,
    );
    if let Some(reason) = check.kept_because() {
        eprintln!(
            "  kept {} (pane={pane}): {reason}",
            dispatched.launch.task_id
        );
        return;
    }
    close_and_equalize(herdr, pane, anchor);
}

fn close_and_equalize(herdr: &mut impl Herdr, pane: &str, anchor: &str) {
    let _ = checked(herdr, argv::pane_close(pane), COMMAND_TIMEOUT);
    if anchor.is_empty() {
        return;
    }
    equalize_row(herdr, anchor);
}

/// Python's `_DIALOG_MENU_MARKERS`, verbatim: the fixed vocabulary an open
/// `AskUserQuestion` picker's own footer shows, however Herdr classifies the
/// pane's `agent_status` (card `20261102-b-5b1325` — such a pane reads
/// `done`, not `blocked`, so the trust/approval needles in
/// [`attention_reason`] never catch it on their own).
pub const DIALOG_MENU_MARKERS: &[&str] = &[
    "enter to select",
    "esc to cancel",
    "enter confirm",
    "esc not now",
    "↑/↓ choose",
];

/// Python's `_DIALOG_MENU_TAIL_LINES`: only the pane's last few non-blank
/// lines are scanned, so a pane that merely scrolled past this vocabulary
/// earlier is not mistaken for one still parked on it.
const DIALOG_MENU_TAIL_LINES: usize = 6;

/// Whether `c` is a non-empty Unicode Braille pattern used by Antigravity's
/// live generating spinner (`⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⣾⣽⣻⢿⡿⣟⣯⣷`, etc.).
fn is_braille_spinner(c: char) -> bool {
    ('\u{2801}'..='\u{28FF}').contains(&c)
}

/// Whether `line` is Antigravity's active progress/generating status line
/// above the composer — e.g. `⣾  Target scope ... 4s` (braille spinner
/// followed by status text) or a `Generating...` / `Generating…` line.
fn is_agy_generating_status_line(line: &str) -> bool {
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if is_braille_spinner(first) {
        let rest = chars.as_str();
        return rest.starts_with(char::is_whitespace) && !rest.trim().is_empty();
    }
    let lower = trimmed.to_lowercase();
    let body = lower
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .trim_start();
    let rest_after_gen = body
        .strip_prefix("generating...")
        .or_else(|| body.strip_prefix("generating…"));
    if let Some(after) = rest_after_gen {
        let after = after.trim();
        return after.is_empty()
            || after
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, 's' | 'm' | 'h' | '(' | ')' | ' '));
    }
    false
}

/// Whether `line` is Antigravity's two-column generating footer row
/// (`esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000`):
/// starts with `esc to cancel`, followed by a column gap (at least two
/// spaces) and right-hand session telemetry (separated by ` · ` or naming
/// `AI Credits:`), never a `·`-prefixed menu hint like
/// `Esc to cancel · ↑/↓ to navigate`.
fn is_agy_generating_footer_row(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    let Some(rest) = lower.strip_prefix("esc to cancel") else {
        return false;
    };
    if !rest.starts_with("  ") {
        return false;
    }
    let right = rest.trim_start();
    !right.is_empty()
        && !right.starts_with('·')
        && (right.contains(" · ") || right.contains("ai credits:"))
}

/// Whether an `esc to cancel` line in an Antigravity pane tail is the live
/// generating footer rather than a real interactive menu/dialog footer
/// (backlog `20261206-b-5d8b7b`).
fn is_agy_generating_cancel_line(line: &str, tail: &[&str]) -> bool {
    if is_agy_generating_footer_row(line) {
        return true;
    }
    let lower = line.trim().to_lowercase();
    let Some(rest) = lower.strip_prefix("esc to cancel") else {
        return false;
    };
    let footer_shaped = rest.is_empty() || {
        let right = rest.trim_start();
        rest.starts_with("  ")
            && !right.starts_with('·')
            && !right.contains("enter")
            && !right.contains("navigate")
            && !right.contains("select")
            && !right.contains("confirm")
    };
    footer_shaped
        && tail
            .iter()
            .any(|other| is_agy_generating_status_line(other))
}

/// Whether `text`'s last few non-blank lines show an open question-menu
/// footer — Python's `dialog_or_menu_reason` menu-tail scan
/// (`tasks.py:1884-1893`), vendor-aware for Antigravity (backlog
/// `20261206-b-5d8b7b`). `text` is already the candidate dialog region
/// (or a short stub with no turn-end/composer).
///
/// Antigravity 1.5.25 shows `esc to cancel` in its footer the whole time it
/// is generating; when `kind` is Antigravity (`"antigravity"` / `"agy"`),
/// ignore an `esc to cancel` line that matches Antigravity's generating
/// footer shape or pairs with a live spinner / `Generating...` line, while
/// still treating any real menu marker or non-generating `esc to cancel`
/// menu (and all other vendors' `esc to cancel` menus) as a menu.
fn menu_reason_for(text: &str, kind: &str) -> bool {
    let tail: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = tail.len().saturating_sub(DIALOG_MENU_TAIL_LINES);
    let tail = &tail[start..];
    if !is_antigravity_kind(kind) {
        let joined = tail.join("\n").to_lowercase();
        return DIALOG_MENU_MARKERS
            .iter()
            .any(|marker| joined.contains(marker));
    }
    tail.iter().any(|line| {
        let lower = line.to_lowercase();
        DIALOG_MENU_MARKERS.iter().any(|&marker| {
            if !lower.contains(marker) {
                return false;
            }
            if marker == "esc to cancel" {
                !is_agy_generating_cancel_line(line, tail)
            } else {
                true
            }
        })
    })
}

/// Whether `text`'s last few non-blank lines show an open question-menu
/// footer ([`DIALOG_MENU_MARKERS`]). `kind` is the vendor (`"antigravity"` /
/// `"agy"` suppress Antigravity's generating `esc to cancel` footer).
/// Read-only: never a reason to type into the pane.
pub fn pane_has_open_menu(text: &str, kind: &str) -> bool {
    menu_reason_for(text, kind)
}

#[cfg(test)]
fn menu_reason(text: &str) -> bool {
    menu_reason_for(text, "")
}

/// [`attention_reason`]'s reason for a folder/workspace trust dialog —
/// Claude's "Do you trust the files in this folder?", codex's "Trust this
/// folder?", grok's "Do you trust the contents of this directory? y/n".
/// [`is_trust_dialog`] keys off it.
const TRUST_DIALOG: &str = "trust dialog";

/// [`RunnerError::NeedsAttention`] reason when an Antigravity pane never
/// accepted the dispatch brief after one retry (card `20261204-b-5c4414`).
/// [`is_brief_not_delivered`] and [`failed_to_start_reason`] key off it.
const BRIEF_NOT_DELIVERED: &str = "brief-not-delivered";

const TRUST_NEEDLES: &[&str] = &[
    "do you trust",
    // Grok Build 1.0.92's first-run dialog (card `20261122-b-1961a6`,
    // `tests/fixtures/sandbox-dialog/grok-trust-directory.txt`).
    // "do you trust" above already matches it; named on its own so a
    // rewording of that lead-in still lands here.
    "trust the contents of this directory",
    "trust this folder",
    "trust this workspace",
    "trust the files",
    "trust this directory",
    "trust project",
    "workspace trust",
];

const APPROVAL_NEEDLES: &[&str] = &[
    "permission required",
    "approve this",
    "allow this",
    "requires approval",
    "select an option",
    "choose an option",
    "would you like to proceed",
    "would you like to allow",
    "press enter to continue",
];

fn line_has_yn(lower: &str) -> bool {
    lower.contains("y/n") || lower.contains("yes/no")
}

fn line_is_numbered_option(line: &str) -> bool {
    let trimmed = line
        .trim_start()
        .trim_start_matches(['│', '┃', '›', '>', ' ']);
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    let after = &trimmed[digits..];
    after.starts_with('.') || after.starts_with(')') || after.starts_with(" (")
}

/// A dialog shape in `region`: a question line matching `needles` (the
/// stub captures used across this crate are the question line alone), or
/// a needle line plus a y/n / numbered-option line, never a bare
/// substring of prose. Grok's `… directory? y/n` is both on one line.
fn region_has_shaped_dialog(region: &str, needles: &[&str]) -> bool {
    let mut saw_question = false;
    let mut saw_needle = false;
    let mut saw_options = false;
    for line in region.lines() {
        let lower = line.to_lowercase();
        let has_needle = needles.iter().any(|needle| lower.contains(needle));
        if has_needle {
            saw_needle = true;
            if lower.contains('?') || line_has_yn(&lower) {
                saw_question = true;
            }
        }
        if line_has_yn(&lower) || line_is_numbered_option(line) {
            saw_options = true;
        }
    }
    saw_question || (saw_needle && saw_options)
}

/// Scan already-cut dialog-region text. Tests use this on the whole pane
/// as the revert check for card `20261122-b-8ad25a`.
fn attention_reason_in(region: &str, kind: &str) -> Option<&'static str> {
    if region_has_shaped_dialog(region, TRUST_NEEDLES) {
        Some(TRUST_DIALOG)
    } else if region_has_shaped_dialog(region, APPROVAL_NEEDLES) {
        Some("approval dialog or menu")
    } else if menu_reason_for(region, kind) {
        Some("menu")
    } else {
        None
    }
}

/// Vendor-aware [`attention_reason`]: suppresses Antigravity's generating
/// footer (`esc to cancel` alongside a spinner / `Generating...` line or
/// session telemetry row) when `kind` is `"antigravity"` or `"agy"`
/// (backlog `20261206-b-5d8b7b`), while preserving real Antigravity
/// dialogs/menus and every other vendor's `esc to cancel` menu detection.
pub fn attention_reason_for(text: &str, kind: &str) -> Option<&'static str> {
    attention_reason_in(blocking_prompt::dialog_region(text), kind)
}

/// Return a reason to leave the pane open for a human. Never send keystrokes
/// to trust/approval dialogs or an interactive menu. Only the
/// [`blocking_prompt::dialog_region`] is read, and only a dialog shape
/// matches — a report that merely mentions "Do you trust" above an idle
/// composer is not a live dialog (card `20261122-b-8ad25a`).
///
/// Callers that know the account's vendor `kind` should prefer
/// [`attention_reason_for`] so Antigravity's generating footer is not
/// misclassified as an interactive menu.
pub fn attention_reason(text: &str) -> Option<&'static str> {
    attention_reason_for(text, "")
}

/// The vendor-specific half of Python's `tasks.dialog_or_menu_reason`
/// (`tasks.py:1854-1894`): a billing, model-switch, sandbox-approval, or CLI
/// update dialog [`attention_reason`]'s own generic trust/approval wording
/// does not recognise. `kind` is `PreparedLaunch::kind` ("codex"/"claude"/
/// "grok"); same fail-open contract as [`blocking_prompt::classify_prompt`]
/// itself — an unrecognised `kind` or no matching shape yields `None`.
/// The menu-tail scan half of `dialog_or_menu_reason` lives in
/// [`attention_reason`] (via [`menu_reason`]) so every `visible` caller —
/// reseed, first prompt, heartbeat, sweep nudge — refuses an open
/// AskUserQuestion picker. `_codex_trust_prompt` is already covered by
/// [`attention_reason`]'s own "trust dialog" branch for every `kind`, not
/// just codex.
fn vendor_dialog_reason(text: &str, kind: &str) -> Option<String> {
    blocking_prompt::classify_prompt(text, kind).map(|prompt| format!("dialog ({})", prompt.rule))
}

/// Python's `tasks.dialog_or_menu_reason` (`tasks.py:1854-1894`): vendor
/// billing/model-switch/approval shapes first, then the generic
/// trust/approval/menu scan. A nudge (and any other "about to type into
/// this pane" caller) uses this *before* `agent prompt`, so a parked
/// dialog is never sent keystrokes.
pub fn dialog_or_menu_reason(text: &str, kind: &str) -> Option<String> {
    if let Some(reason) = vendor_dialog_reason(text, kind) {
        return Some(reason);
    }
    match attention_reason_for(text, kind) {
        Some("menu") => Some("menu".into()),
        Some(other) => Some(format!("dialog ({other})")),
        None => None,
    }
}

/// Usage-limit wording that, asked as a question or followed by options, is a
/// prompt [`blocking_prompt::classify_prompt`] has no exact shape for.
const USAGE_LIMIT_NEEDLES: &[&str] = &[
    "request increase",
    "limit to reset",
    "usage limit",
    "upgrade your plan",
    "buy more credits",
];

/// Wording only a sign-in screen shows. `tests/fixtures` has no capture of
/// one, so this list is not checked against a real screen. One phrase is
/// enough for [`human_dialog`], where it only keeps a failed start's pane open;
/// [`parked_prompt`] can meet the same words in a healthy pane's last answer
/// and needs a [`login_form`].
const LOGIN_NEEDLES: &[&str] = &[
    "select login method",
    "sign in with chatgpt",
    "sign in with google",
    "log in with google",
    "login with google",
    "finish signing in",
    "use the url below to sign in",
    "paste code here if prompted",
    "how would you like to authenticate",
    "waiting for authentication",
    "authentication required",
    "enter your api key",
    "please run /login",
];

/// Whether the last line of `text` is a shell waiting for a command, or for
/// the rest of one that was cut (`quote>`). A lone `>` is not counted: a
/// vendor's own input box can look the same.
fn at_shell_prompt(text: &str) -> bool {
    let Some(line) = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return false;
    };
    let cut = line.split_once('>').is_some_and(|(open, _)| {
        !open.trim().is_empty()
            && open
                .split_whitespace()
                .all(|word| matches!(word, "quote" | "dquote" | "bquote" | "cmdsubst" | "heredoc"))
    });
    cut || line == "%" || line.ends_with(" %") || line.ends_with('$')
}

/// [`blocking_prompt::classify_prompt`]'s exact captured shapes, named for the
/// operator. An empty `kind` tries every vendor.
fn classified_dialog(text: &str, kind: &str) -> Option<String> {
    let prompt = if kind.is_empty() {
        ["codex", "grok"]
            .into_iter()
            .find_map(|vendor| blocking_prompt::classify_prompt(text, vendor))
    } else {
        blocking_prompt::classify_prompt(text, kind)
    }?;
    Some(match prompt.rule.as_str() {
        rule if rule.ends_with("_limit_reached") => "usage-limit prompt".to_owned(),
        rule if rule.ends_with("_permission_request") => "permission dialog".to_owned(),
        "codex_model_switch_offer" => "model-switch prompt".to_owned(),
        "codex_cli_update_prompt" => "update prompt".to_owned(),
        rule => format!("prompt ({rule})"),
    })
}

/// The vendor dialog `text` shows waiting for a human, named for the
/// operator: a usage-limit, login, trust or permission prompt, or any other
/// dialog or menu [`dialog_or_menu_reason`] knows. `None` for a dead launch
/// pane: an empty one, a cut launch line, or a shell, even one with a dialog
/// left above its prompt by an agent that has since exited. An empty `kind`
/// tries every vendor.
pub fn human_dialog(text: &str, kind: &str) -> Option<String> {
    if at_shell_prompt(text) {
        return None;
    }
    if let Some(prompt) = classified_dialog(text, kind) {
        return Some(prompt);
    }
    let region = blocking_prompt::dialog_region(text);
    if region_has_shaped_dialog(region, USAGE_LIMIT_NEEDLES) {
        return Some("usage-limit prompt".to_owned());
    }
    let lower = region.to_lowercase();
    if LOGIN_NEEDLES.iter().any(|needle| lower.contains(needle)) {
        return Some("login prompt".to_owned());
    }
    attention_reason_for(text, kind).map(str::to_owned)
}

/// [`parked_prompt`]'s name for a question menu.
pub const PICKER_PROMPT: &str = "picker";

/// Whether `row` starts with a menu's cursor.
fn has_menu_cursor(row: &str) -> bool {
    row.trim_start_matches(['│', '┃', ' '])
        .starts_with(['❯', '›', '>'])
}

/// The row a menu starts at: the last option numbered 1, else, for a menu
/// without numbers, the first row with a cursor.
fn menu_start(rows: &[&str]) -> Option<usize> {
    let first_option = |row: &&str| {
        row.trim_start_matches(['│', '┃', '❯', '›', '>', ' '])
            .strip_prefix('1')
            .is_some_and(|rest| rest.starts_with(['.', ')']))
    };
    rows.iter()
        .rposition(first_option)
        .or_else(|| rows.iter().position(|row| has_menu_cursor(row)))
}

/// Whether `row` is a key hint under a menu, not a sentence.
fn is_key_hint(row: &str) -> bool {
    let lower = row.trim().to_lowercase();
    ["press enter to continue", "press enter to confirm"]
        .iter()
        .any(|hint| lower.starts_with(hint))
        // Grok's two footer rows.
        || ["↑/↓ navigate", "tab:next "]
            .iter()
            .chain(DIALOG_MENU_MARKERS)
            .any(|marker| lower.contains(marker))
}

/// The rows of `text`'s dialog region that are not blank, not even inside a
/// box's borders.
fn dialog_rows(text: &str) -> Vec<&str> {
    blocking_prompt::dialog_region(text)
        .lines()
        .filter(|line| !line.replace(['│', '┃'], " ").trim().is_empty())
        .collect()
}

/// Whether the option at `rows[last]` is at the bottom of the pane: under it
/// there are only its own description, indented past its start, and key hints.
fn is_last_on_screen(rows: &[&str], last: usize) -> bool {
    let option = rows[last].chars().position(char::is_alphanumeric);
    rows[last + 1..].iter().all(|row| {
        let text = row.chars().position(|c| !matches!(c, '│' | '┃' | ' '));
        is_key_hint(row) || (text > option && !has_menu_cursor(row))
    })
}

/// Whether the last numbered option in `rows` is at the bottom of the pane.
/// For a screen its wording already identifies: Grok numbers its options
/// without a dot and shows no cursor, so [`is_live_menu`] misses them.
fn options_end_pane(rows: &[&str]) -> bool {
    let is_option = |row: &&str| {
        let row = row.trim_start_matches(['│', '┃', '❯', '›', '>', ' ']);
        let rest = row.trim_start_matches(|c: char| c.is_ascii_digit());
        rest.len() < row.len() && rest.starts_with(['.', ')', ' '])
    };
    rows.iter()
        .rposition(is_option)
        .is_some_and(|last| is_last_on_screen(rows, last))
}

/// Whether `menu` (non-blank rows from [`menu_start`] on) is the numbered menu
/// the pane is on now: it has a cursor, and its last option is at the bottom.
/// A menu quoted in an answer has more text, or an input box, below it.
fn is_live_menu(menu: &[&str]) -> bool {
    let is_option =
        |row: &&str| line_is_numbered_option(row.trim_start_matches(['│', '┃', '❯', ' ']));
    let Some(last) = menu.iter().rposition(is_option) else {
        return false;
    };
    menu.iter()
        .any(|row| is_option(row) && has_menu_cursor(row))
        && is_last_on_screen(menu, last)
}

/// Whether `rows` end in Grok's weekly-limit menu as a live pane draws it,
/// `1 (○) Upgrade tier`. [`classified_dialog`] knows only its plain form.
fn grok_limit_menu(rows: &[&str]) -> bool {
    let shows = |start: &str| {
        rows.iter().any(|row| {
            row.trim_start_matches(['│', '┃', ' '])
                .to_lowercase()
                .starts_with(start)
        })
    };
    shows("you hit your weekly limit.") && shows("2 (○) buy more credits") && options_end_pane(rows)
}

/// Whether `rows` end in a folder-trust screen without numbered options:
/// Grok's y/n question, or Antigravity's two answers.
fn unnumbered_trust_screen(rows: &[&str]) -> bool {
    let find = |start: &str| {
        rows.iter()
            .rposition(|row| row.trim().to_lowercase().starts_with(start))
    };
    let grok = find("do you trust the contents of this directory?").is_some()
        && rows
            .last()
            .is_some_and(|row| row.trim().to_lowercase().starts_with("y:trust"));
    let antigravity = find("> yes, i trust this folder").is_some_and(|yes| {
        find("no, i don't trust this folder")
            .is_some_and(|no| no == yes + 1 && is_last_on_screen(rows, no))
    });
    grok || antigravity
}

/// Whether `rows` (the non-blank rows of the dialog region) end in a vendor's
/// own sign-in screen: the `Select login method` menu, Codex's sign-in menu,
/// or Claude's request for the browser's code.
fn login_form(rows: &[&str]) -> bool {
    let lower = |row: &str| row.trim().to_lowercase();
    let asks_for_code = rows
        .iter()
        .rev()
        .find(|row| !is_key_hint(row))
        .is_some_and(|row| lower(row).starts_with("paste code here if prompted"))
        && rows
            .iter()
            .any(|row| lower(row).contains("use the url below to sign in"));
    let menu = menu_start(rows).is_some_and(|start| {
        let (above, menu) = rows.split_at(start);
        let titled = above
            .last()
            .is_some_and(|row| lower(row).trim_end_matches(':') == "select login method");
        let codex = lower(menu[0]).ends_with("1. sign in with chatgpt")
            && menu
                .iter()
                .any(|row| lower(row).contains("provide your own api key"));
        (titled || codex) && is_live_menu(menu)
    });
    asks_for_code || menu
}

/// The prompt `text` shows when it carries a vendor's own marks, so that it
/// cannot be a decision picker with similar wording: a [`login_form`], or a
/// live usage, trust or permission menu whose options or key hints are the
/// vendor's. [`classified_dialog`] has the exact captured shapes.
fn vendor_prompt(rows: &[&str], kind: &str) -> Option<&'static str> {
    if login_form(rows) {
        return Some("login prompt");
    }
    if unnumbered_trust_screen(rows) {
        return Some(TRUST_DIALOG);
    }
    if grok_limit_menu(rows) {
        return Some("usage-limit prompt");
    }
    let (above, menu) = rows.split_at(menu_start(rows)?);
    if !is_live_menu(menu) {
        return None;
    }
    let menu = menu
        .iter()
        .flat_map(|row| row.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let offers = |marks: &[&str]| marks.iter().any(|mark| menu.contains(mark));
    let asks = |questions: &[&str]| {
        above.iter().any(|row| {
            let row = row.trim_start_matches(['│', '┃', ' ']).to_lowercase();
            questions.iter().any(|question| row.starts_with(question))
        })
    };
    if offers(&["stop and wait for limit to reset"]) {
        return Some("usage-limit prompt");
    }
    if offers(&["yes, i trust this folder"])
        || (asks(&["do you trust the ", "trust this folder?"])
            && offers(&["trust and continue", "no, exit", "no, quit"]))
    {
        return Some(TRUST_DIALOG);
    }
    let permission = match kind {
        "claude" => {
            asks(CLAUDE_PERMISSION_NEEDLES)
                && offers(&[
                    "tab to amend",
                    "yes, and don't ask again",
                    "tell claude what to do differently",
                ])
        }
        "codex" => {
            asks(CODEX_PERMISSION_NEEDLES)
                && offers(&[
                    "yes, grant these permissions",
                    "yes, and don't ask again",
                    "tell codex what to do differently",
                ])
        }
        _ => false,
    };
    permission.then_some("permission dialog")
}

/// The kind of prompt a Nexus pane is parked on, never its text. Only a prompt
/// at the bottom of the pane counts: wording alone, or a prompt quoted above
/// more text or an input box, is an ordinary answer. A screen with a vendor's
/// own marks is that vendor's prompt. Any other menu is a [`PICKER_PROMPT`],
/// even one worded like a permission or usage question, so that a decision
/// picker keeps its detailed report. `None` for a shell and for any screen
/// with no prompt.
pub fn parked_prompt(text: &str, kind: &str) -> Option<String> {
    if at_shell_prompt(text) {
        return None;
    }
    let rows = dialog_rows(text);
    let classified = classified_dialog(text, kind);
    if classified.is_some() && options_end_pane(&rows) {
        return classified;
    }
    if let Some(prompt) = vendor_prompt(&rows, kind) {
        return Some(prompt.to_owned());
    }
    let region = blocking_prompt::dialog_region(text);
    let open_menu =
        menu_reason_for(region, kind) && rows.last().is_some_and(|row| is_key_hint(row));
    // A menu whose footer is not drawn yet counts only when it asks for something.
    let asks = || {
        region_has_shaped_dialog(region, USAGE_LIMIT_NEEDLES)
            || attention_reason_for(text, kind).is_some()
            || start_screen(text, kind) == Some(StartScreen::Permission)
    };
    let live_menu = || menu_start(&rows).is_some_and(|start| is_live_menu(&rows[start..]));
    (open_menu || (asks() && live_menu())).then(|| PICKER_PROMPT.to_owned())
}

/// Whether `error` is a pane parked on a folder/workspace trust dialog,
/// whichever read caught it: [`visible`]'s bare [`TRUST_DIALOG`] or
/// [`dialog_or_menu_reason`]'s `dialog (trust dialog)`. Card
/// `20261122-b-1961a6`: such a pane is waiting on one human keypress, not
/// failed — the agent is alive behind it — so a dispatch waits for it to
/// clear ([`wait_for_trust_dialog_to_clear`]) and re-delivers its brief,
/// and [`finalize_dispatch_attempt`] never records it `failed-to-start`
/// while the dialog is still up.
fn is_trust_dialog(error: &RunnerError) -> bool {
    matches!(
        error,
        RunnerError::NeedsAttention { reason, .. }
            if reason == TRUST_DIALOG || reason == &format!("dialog ({TRUST_DIALOG})")
    )
}

/// A screen a starting agent waits at until a human answers it. The start
/// check counts a pane showing one as still starting
/// ([`wait_at_start_screen`]). Recognition only: nothing here answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartScreen {
    FolderTrust,
    Permission,
}

impl StartScreen {
    /// The `<screen>` in the dispatch output's `waiting at <screen>`.
    fn name(self) -> &'static str {
        match self {
            Self::FolderTrust => "folder-trust screen",
            Self::Permission => "permission prompt",
        }
    }

    /// The [`RunnerError::NeedsAttention`] reason for a pane showing it.
    fn reason(self) -> &'static str {
        match self {
            Self::FolderTrust => TRUST_DIALOG,
            Self::Permission => "approval dialog or menu",
        }
    }
}

/// Claude Code's permission questions: a shell command, a new file, an
/// edit, and a network connection out of its sandbox.
const CLAUDE_PERMISSION_NEEDLES: &[&str] = &[
    "do you want to proceed?",
    "do you want to create ",
    "do you want to make this edit",
    "do you want to allow this connection",
];

/// Codex's approval questions, from its TUI's `approval_overlay.rs`.
const CODEX_PERMISSION_NEEDLES: &[&str] = &[
    "would you like to run the following command?",
    "would you like to make the following edits?",
    "would you like to grant these permissions?",
    "do you want to approve network access to",
];

/// The folder-trust or permission screen `text` shows for vendor `kind`, if
/// any. Narrower than [`dialog_or_menu_reason`] on purpose: a billing,
/// update or model-switch dialog, or a question menu, is not a start screen
/// and fails the start check at once, as it always has. A permission
/// question counts only when numbered options show with it.
fn start_screen(text: &str, kind: &str) -> Option<StartScreen> {
    if attention_reason_for(text, kind) == Some(TRUST_DIALOG) {
        return Some(StartScreen::FolderTrust);
    }
    let asks = |needles: &[&str]| {
        let region = blocking_prompt::dialog_region(text);
        let lower = region.to_lowercase();
        needles.iter().any(|needle| lower.contains(needle))
            && region.lines().any(line_is_numbered_option)
    };
    let permission = match kind {
        "claude" => asks(CLAUDE_PERMISSION_NEEDLES),
        "codex" => asks(CODEX_PERMISSION_NEEDLES),
        // Grok's tool approval has no question line, only its options.
        "grok" => blocking_prompt::classify_prompt(text, kind)
            .is_some_and(|prompt| prompt.rule == "grok_sandbox_permission_request"),
        _ => false,
    };
    permission.then_some(StartScreen::Permission)
}

/// [`start_screen`] on a fresh read of `pane`; an unreadable pane shows none.
fn start_screen_in_pane(herdr: &mut impl Herdr, pane: &str, kind: &str) -> Option<StartScreen> {
    start_screen(&read_for_classification(herdr, pane)?, kind)
}

fn is_brief_not_delivered(error: &RunnerError) -> bool {
    matches!(
        error,
        RunnerError::NeedsAttention { reason, .. } if reason == BRIEF_NOT_DELIVERED
    )
}

pub(crate) fn is_antigravity_kind(kind: &str) -> bool {
    matches!(kind, "antigravity" | "agy")
}

/// Antigravity shows a lone `>` composer, `> Auto mode` on one line, or
/// the idle footer's `? for shortcuts` and `Auto mode` lines. Require
/// markers at the start of their lines, whitespace before the inline mode
/// label, and whitespace or a colon after it so prose is not readiness
/// evidence. [`visible`] refuses
/// dialogs first.
fn agy_idle_prompt_visible(text: &str) -> bool {
    let mut shortcuts = false;
    let mut auto_mode = false;
    for line in text.lines().map(str::trim) {
        if line == ">" {
            return true;
        }
        if line.strip_prefix('>').is_some_and(|rest| {
            rest.starts_with(char::is_whitespace)
                && rest
                    .trim_start()
                    .strip_prefix("Auto mode")
                    .is_some_and(|hint| {
                        hint.is_empty()
                            || hint.starts_with(char::is_whitespace)
                            || hint.starts_with(':')
                    })
        }) {
            return true;
        }
        shortcuts |= line.starts_with("? for shortcuts");
        let mode_line = line.strip_prefix("> ").unwrap_or(line);
        auto_mode |= mode_line == "Auto mode"
            || mode_line.starts_with("Auto mode ")
            || mode_line.starts_with("Auto mode:");
    }
    shortcuts && auto_mode
}

/// Whether `prompt` actually reached the pane — wrapping and box-drawing
/// stripped, same as [`prompt_still_in_composer`], but over the whole
/// screen: an accepted brief may sit in the composer *or* have already
/// scrolled into the turn.
fn agy_prompt_accepted(text: &str, prompt: &str) -> bool {
    let haystack = strip_composer_noise(text);
    haystack.contains(&strip_composer_noise(prompt))
        || haystack.contains(&strip_composer_noise(distinctive_tail(prompt)))
}

fn update_screen(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "update available",
        "updating codex",
        "update codex",
        "new version of codex",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(crate) fn attention(agent: &str, pane: &str, reason: impl Into<String>) -> RunnerError {
    RunnerError::NeedsAttention {
        agent: agent.into(),
        pane: pane.into(),
        reason: reason.into(),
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

fn snapshot(value: &Value, agent: &str, pane: &str) -> Option<(AgentState, u64)> {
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
fn pause(herdr: &impl Herdr, start: Instant, budget: Duration, poll: Duration) -> bool {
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

/// `pub(crate)` (card `20261102-b-b4ede0`) so `crate::sweep_nudges` can
/// reuse this exact dialog-or-unreadable gate — the same read, the same
/// [`attention_reason_for`] classification — before it ever sends a canned
/// nudge into a pane, rather than re-deriving a second copy of it.
pub(crate) fn visible(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    kind: &str,
) -> Result<String, RunnerError> {
    let result = checked(
        herdr,
        argv::pane_read(pane, Some("visible"), None),
        COMMAND_TIMEOUT,
    )?;
    if let Some(reason) = attention_reason_for(&result.stdout, kind) {
        return Err(attention(agent, pane, reason));
    }
    if result.stdout.trim().is_empty() {
        return Err(RunnerError::Refused("pane is unreadable".into()));
    }
    Ok(result.stdout)
}

/// Refuse a first prompt until the pane is clear of a billing, model-switch,
/// or other vendor dialog [`visible`]'s own generic trust/approval check
/// does not recognise. Python's `_wait_for_prompt_pane` (`runner.py:3607-
/// 3651`), minus its own retry loop: by the time this runs, [`wait_ready`]
/// has already retried/waited for a readable pane Herdr itself reports
/// ready, so this is one more read rather than a second poll loop. Only
/// called from [`dispatch`]'s own first-prompt path — Python's own call
/// site is just as singular (`_start_agent`'s caller, never `_prompt_once`'s
/// own mid-retry dialog check, which has no equivalent here; see
/// [`deliver_prompt_to`]'s doc comment).
fn refuse_if_parked_on_dialog(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    kind: &str,
) -> Result<(), RunnerError> {
    let text = visible(herdr, agent, pane, kind)?;
    if let Some(reason) = vendor_dialog_reason(&text, kind) {
        return Err(attention(agent, pane, reason));
    }
    Ok(())
}

/// A plain, best-effort pane read for breaker classification, mirroring
/// `_maybe_trip_breaker`'s own `herdr.agent_read` (`runner.py:3061-3071`): a
/// read failure or empty text is "nothing to classify", not a dispatch
/// failure in its own right, so this returns `None` rather than propagating
/// a [`RunnerError`] — the caller already has its own dispatch error to
/// report and must not have it replaced by a diagnostic read's own failure.
fn read_for_classification(herdr: &mut impl Herdr, pane: &str) -> Option<String> {
    let result = checked(
        herdr,
        argv::pane_read(pane, Some("visible"), None),
        COMMAND_TIMEOUT,
    )
    .ok()?;
    (!result.stdout.trim().is_empty()).then_some(result.stdout)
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

fn wait_ready_for(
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
fn reprobe_once<H: Herdr, T>(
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
/// fail while it shows a [`StartScreen`]: that agent is still starting, held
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
fn wait_at_start_screen<S: DispatchStore, H: Herdr, T>(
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
/// came up. [`is_never_started`] and [`failed_to_start_reason`] look for it.
const NEVER_STARTED: &str = "never started";

/// The phrase [`wait_detected`] puts in its error when Herdr never lists
/// an agent in a command-routed pane. [`is_never_started`] treats that
/// miss as the same class as [`wait_ready`]'s never-started timeout.
const NEVER_DETECTED: &str = "never detected";

/// Whether `error` is a never-started pane: [`wait_ready`]'s timeout, or
/// [`wait_detected`]'s command-route miss. That is the one failure class
/// retried in a fresh pane ([`prompt_dispatch`] and [`start_dispatch`]).
fn is_never_started(error: &RunnerError) -> bool {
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
/// [`deliver_prompt_to`] must compare against. Never sends a key: the
/// dialog is a human's to answer. A blank, unreadable, or failed read
/// keeps polling (a TUI redraw between the dialog and its composer can
/// read blank); a *different* dialog or menu is returned as its own
/// [`RunnerError::NeedsAttention`] at once; a budget that ends with the
/// dialog still up (or the pane never readable) returns `dialog`, the
/// error that started the wait, unchanged.
fn wait_for_trust_dialog_to_clear(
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
/// fresh pane by [`start_dispatch`] (card `20261124-b-976ac1`).
fn wait_detected(herdr: &mut impl Herdr, pane: &str, timing: &Timing) -> Result<(), RunnerError> {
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
fn retry_agent_start(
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

/// The glyph each supported `kind`'s own idle composer opens a line with.
/// `codex` draws `›`; `claude` and `grok` both draw `❯` — confirmed for
/// grok against its own bordered composer in
/// `tests/fixtures/rate-limit/grok-weekly-quota-remaining.txt`, where a
/// lone `❯` sits inside the input box. Any other/unrecognised `kind`
/// falls back to the same `❯`, the majority shape — `PreparedLaunch::kind`
/// only ever carries one of the three above in practice.
pub(crate) fn composer_marker(kind: &str) -> &'static str {
    match kind {
        "codex" => "›",
        _ => "❯",
    }
}

/// The last `COMPOSER_TAIL_CHARS` characters of `prompt`, char-boundary
/// safe. `prompt` is a single line with no newlines of its own to anchor
/// a line-based match, so when a composer's finite height has scrolled
/// its opening line out of view, this distinctive tail — it always ends
/// in three real, backtick-quoted file paths — is what's left to look
/// for.
const COMPOSER_TAIL_CHARS: usize = 48;

pub(crate) fn distinctive_tail(prompt: &str) -> &str {
    match prompt.char_indices().rev().nth(COMPOSER_TAIL_CHARS - 1) {
        Some((at, _)) => &prompt[at..],
        None => prompt,
    }
}

/// Below this length, [`nudge_stuck_composer`] never presses the bare
/// Enter it would otherwise offer a stuck composer — no matter what a
/// fresh read shows. `distinctive_tail` above leans on a long prompt
/// always ending in three real, backtick-quoted file paths: nothing else
/// would coincidentally reproduce that, so a composer-text match is
/// trustworthy evidence the prompt is still sitting there, unsubmitted.
/// A short prompt carries no such distinctive content, and Claude Code
/// can offer a ghost (inline, not-yet-accepted) suggestion at a fresh
/// idle composer that repeats a just-run short nudge verbatim (card
/// `20261106-b-e08cef`) — that reads, in the composer's own region,
/// exactly like the same nudge still sitting there unsubmitted, and pane
/// text alone cannot tell the two apart. Reusing `COMPOSER_TAIL_CHARS` as
/// the cutoff ties the two together: the same length below which a
/// composer match stops being distinctive is where it stops being
/// trustworthy enough to act on, too. Below it, a genuinely stuck short
/// paste is left unresolved rather than risk re-submitting a nudge that
/// already ran.
const GHOST_ECHO_RISK_CHARS: usize = COMPOSER_TAIL_CHARS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerState {
    HoldsPrompt,
    Clear,
    Unknown,
}

fn has_paste_placeholder(region: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    region.split("[Pastedtext#").skip(1).any(|tail| {
        let Some((paste, _)) = tail.split_once(']') else {
            return false;
        };
        match paste.split_once('+') {
            None => digits(paste),
            Some((id, lines)) => digits(id) && lines.strip_suffix("lines").is_some_and(digits),
        }
    })
}

fn composer_has_paste_placeholder(text: &str, kind: &str) -> bool {
    text.rfind(composer_marker(kind))
        .is_some_and(|start| has_paste_placeholder(&strip_composer_noise(&text[start..])))
}

fn submitted_composer(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
) -> Result<ComposerState, RunnerError> {
    let text = if prompt.chars().count() < GHOST_ECHO_RISK_CHARS {
        visible(herdr, name, pane, kind)?
    } else {
        // A successful but blank read has no marker either. Keep it unknown
        // so a Working agent can exhaust the budget without a false failure.
        checked(
            herdr,
            argv::pane_read(pane, Some("visible"), None),
            COMMAND_TIMEOUT,
        )?
        .stdout
    };
    if let Some(reason) = dialog_or_menu_reason(&text, kind) {
        return Err(attention(name, pane, reason));
    }
    Ok(prompt_still_in_composer(
        &text,
        prompt,
        kind,
        placeholder_before_send,
    ))
}

/// Composer-specific evidence that `prompt` has not yet been submitted:
/// not "appears anywhere in the pane" but "appears in the input-box
/// region" — the pane's own text from the *last* occurrence of `kind`'s
/// own composer marker onward. Reviewer HOLD `20261106-reviewer-731eab`:
/// a brief retained in scrollback after a real submission still satisfies
/// a whole-pane `contains`, so the one bare Enter below it unlocks can
/// land on whatever the agent's *next* turn shows at its own fresh
/// prompt — including editor ghost text. Scrollback sits *above* the
/// pane's last marker, never after it, so it is excluded by construction
/// once the search starts there instead of at byte 0.
///
/// No marker means unknown, not clear. A collapsed paste placeholder is
/// evidence for a long prompt only when none was present just before this
/// send. Otherwise it may be a human's draft and also reads as unknown.
/// Callers without a before-send reading must pass `true` for that guard.
///
/// Card `20261109-b-620eeb`: claude's own composer (like grok's, both
/// drawing the shared `❯` marker — see `composer_marker`) is boxed, not
/// the bare unbounded line codex's own `›` composer is. A prompt long
/// enough to wrap — every dispatch brief is, by construction of three
/// backtick-quoted paths, several of them longer than a realistic box's
/// own inner width on their own — lands across several of that box's own
/// rows, each one broken from the last by a real line break *and* a `│`
/// border character, landing wherever the box's own fixed width falls,
/// not only at one of the brief's own spaces. A literal `contains` over
/// that region never matches a wrapped brief at all, so a lane dispatched
/// to claude could have its prompt accepted as "submitted" while still
/// sitting, unsubmitted, in its own composer.
/// [`strip_composer_noise`] drops the border and every wrap-inserted line
/// break — never replacing either with a space, since a hard wrap lands
/// wherever the box's own width runs out, including mid-path, not only at
/// an original space — from both sides before they are compared, so the
/// match still finds the brief regardless of where the box happened to
/// break it.
pub(crate) fn prompt_still_in_composer(
    text: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
) -> ComposerState {
    let Some(start) = text.rfind(composer_marker(kind)) else {
        return ComposerState::Unknown;
    };
    let region = strip_composer_noise(&text[start..]);
    if prompt.chars().count() >= GHOST_ECHO_RISK_CHARS && has_paste_placeholder(&region) {
        return if placeholder_before_send {
            ComposerState::Unknown
        } else {
            ComposerState::HoldsPrompt
        };
    }
    if region.contains(&strip_composer_noise(prompt))
        || region.contains(&strip_composer_noise(distinctive_tail(prompt)))
    {
        ComposerState::HoldsPrompt
    } else {
        ComposerState::Clear
    }
}

/// Drops a composer's own box-drawing border (`│╭╮╰╯─`) and all
/// whitespace, including every line break a box's own word- or
/// character-wrap inserts partway through a dispatch prompt (see
/// [`deliver_prompt`]) — never replacing a dropped break with a space,
/// since a hard wrap can land mid-path, not only at one of the prompt's
/// own spaces, and inserting one there would corrupt the very match this
/// exists to make possible. Dropping real spaces on both sides of a
/// comparison is harmless: [`prompt_still_in_composer`] applies this to
/// `prompt`/`distinctive_tail(prompt)` exactly the same way, so whatever
/// whitespace either side loses, it loses identically. A no-op on codex's
/// own unbounded, unbordered composer line, which already has neither.
pub(crate) fn strip_composer_noise(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '╭' | '╮' | '╰' | '╯' | '─'))
        .collect()
}

/// Hand `task`'s brief to the agent Herdr just started, and verify it was
/// actually submitted — not merely that `agent prompt` returned, and not
/// merely that `state_change_seq` moved.
///
/// Card `20261106-b-19efc6`: a codex pane dispatched by the Python fleet
/// binary sat idle ~70 minutes with the brief still sitting, unsubmitted,
/// in its own input box. `agent prompt` had returned success and
/// `state_change_seq` had already moved — Python's own `_prompt_landed`
/// doc (`runner.py:3660-3680`) names exactly this shape: a composer can
/// produce a lifecycle change from the keystrokes alone and never submit.
/// No status file was ever written, and nothing here would have noticed.
///
/// A thin formatter over [`deliver_brief_to`], which carries every safety
/// rule this needs — the composer-specific landing check, the fresh-idle
/// gate before a bare Enter, the vendor-dialog refusal — so a first
/// dispatch and a later nudge/reprompt (card `20261106-b-f174b0`) share one
/// implementation instead of two that can drift.
fn deliver_prompt(
    herdr: &mut impl Herdr,
    task: &Dispatched,
    brief: &Path,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let prompt = format!("Read `{}` and execute it. Follow its write scope exactly. Write your findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
        brief.display(), brief.with_file_name("result.md").display(), brief.with_file_name("status").display());
    deliver_brief_to(
        herdr,
        &task.launch.agent_name,
        &task.pane,
        &prompt,
        &task.launch.kind,
        task.baseline_seq,
        timing,
    )
}

/// How long one `agent prompt` or `agent send-keys` may take.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// First-dispatch brief for Antigravity (card `20261204-b-5c4414`): send
/// via `agent prompt`, confirm the pane left idle for working *or* the
/// screen shows the brief, and retry that send once if it did not land.
/// Never presses a key — a trust dialog is reported, not answered. Two
/// failed sends become [`BRIEF_NOT_DELIVERED`].
///
/// Card `20261207-b-c5c711`: takes plain arguments rather than a
/// [`Dispatched`], so [`deliver_prompt_to`] routes every Antigravity prompt
/// here — a first dispatch and a later reseed, nudge, grant, or wrap
/// prompt alike. Before the first send it reads the agent's own pre-send
/// [`agent_snapshot`]: the confirmation baseline is the later of that
/// sequence and `baseline_seq`, so a caller's stale or zero baseline can
/// never turn an old sequence into evidence, and the pre-send state lets
/// [`confirm_agy_delivered`] refuse a `Working` that was already there.
#[allow(clippy::too_many_arguments)]
fn deliver_agy_brief(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    sending: Sending,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let before = agent_snapshot(herdr, name, pane);
    let pre_state = before.map(|(state, _)| state);
    let baseline_seq = before.map_or(baseline_seq, |(_, seq)| seq.max(baseline_seq));
    for attempt in 0..2 {
        let target = Target { name, pane, kind };
        let sent = input_line::send_prompt(herdr, target, prompt, sending, PROMPT_TIMEOUT)
            .map_err(|error| match attempt {
                0 => error,
                _ => input_line::before_resend(error),
            })?;
        match sent.reply {
            Ok(result)
                if matches!(
                    result.error_code(),
                    Some(HerdrErrorCode::AgentBlocked | HerdrErrorCode::AgentNotReady)
                ) =>
            {
                return Err(attention(name, pane, result.message()));
            }
            Ok(_) | Err(_) => {}
        }
        match confirm_agy_delivered(herdr, name, pane, prompt, pre_state, baseline_seq, timing) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return Err(error),
        }
    }
    Err(attention(name, pane, BRIEF_NOT_DELIVERED))
}

/// Consecutive extra reads [`confirm_agy_delivered`] gives a non-trust
/// needs-attention screen (a `menu`) before believing it, one `timing.poll`
/// apart — about 8 s at the default 2 s poll. Card `20261206-b-f80020`:
/// right after the brief lands, Antigravity's generating footer (`esc to
/// cancel`) reads as a question menu until Herdr reports the agent
/// `Working`, so the first such read alone is not grounds for
/// `failed-to-start`.
const AGY_ATTENTION_RECHECKS: u32 = 4;

/// Whether the Antigravity pane picked up `prompt`: `Working`, a sequence
/// move into idle/done, or the brief visible on the screen. `Ok(false)`
/// means the budget observed no such evidence — retry, do not press Enter.
///
/// Card `20261207-b-c5c711`: `Working` counts on its own only as a
/// transition — `pre_state` read before the send was known and not
/// `Working`. An agent that was already working, or whose pre-send state
/// could not be read, needs `state_change_seq` past `baseline_seq` or the
/// prompt on screen instead.
///
/// Card `20261207-b-5484f2`: for that same already-working (or unknown)
/// agent, a sequence move into idle/done is *not* delivery — it is the
/// previous turn finishing, not the new prompt starting. Its sequence is
/// recorded and polling continues; only a later `Working` reading whose
/// `state_change_seq` is past that recorded idle/done sequence, or the
/// prompt on screen, confirms delivery, and a budget that sees neither is
/// `Ok(false)` so the caller retries. When `pre_state` was known and not
/// `Working`, a move into idle/done still counts (a turn fast enough to
/// finish between polls).
///
/// A trust dialog is returned at once. Any other needs-attention screen is
/// re-read up to [`AGY_ATTENTION_RECHECKS`] more times, even past
/// `timing.prompt` (card `20261206-b-f80020`): the brief visible on that
/// same screen, or Herdr reporting `Working`, still confirms delivery; only
/// a screen that stays needs-attention throughout is returned as such.
fn confirm_agy_delivered(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    pre_state: Option<AgentState>,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<bool, RunnerError> {
    let start = Instant::now();
    let mut attention_reads = 0;
    let was_working = pre_state.is_none_or(|state| state == AgentState::Working);
    // The sequence of the latest idle/done reading past `baseline_seq` while
    // `was_working` — the previous turn ending, never this prompt's evidence.
    let mut finished_seq = None;
    loop {
        if let Ok(result) = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            {
                let moved = seq > finished_seq.unwrap_or(baseline_seq);
                if state == AgentState::Working && (moved || !was_working) {
                    return Ok(true);
                }
                if moved && matches!(state, AgentState::Idle | AgentState::Done) {
                    if !was_working {
                        return Ok(true);
                    }
                    finished_seq = Some(seq);
                }
            }
        }
        let screen = read_for_classification(herdr, pane);
        let accepted = screen
            .as_deref()
            .is_some_and(|text| agy_prompt_accepted(text, prompt));
        match screen
            .as_deref()
            .and_then(|text| attention_reason_for(text, "antigravity"))
        {
            Some(TRUST_DIALOG) => return Err(attention(name, pane, TRUST_DIALOG)),
            _ if accepted => return Ok(true),
            Some(reason) => {
                attention_reads += 1;
                if attention_reads > AGY_ATTENTION_RECHECKS {
                    return Err(attention(name, pane, reason));
                }
                thread::sleep(timing.poll);
                continue;
            }
            None => attention_reads = 0,
        }
        if !pause(&*herdr, start, timing.prompt, timing.poll) {
            return Ok(false);
        }
    }
}

/// Whether `prompt` has actually landed with `name`/`pane`: the agent is
/// `Working` or `state_change_seq` has moved past `baseline_seq`, and
/// the composer reads clear. Whole-pane text can retain a prompt after a real
/// submission (reviewer HOLD `20261106-reviewer-731eab`). A moved sequence
/// alone is not enough — see [`deliver_prompt_to`]'s own doc comment (cards
/// `20261106-b-19efc6`, `20261106-b-f174b0`). `kind` lets a vendor-specific
/// dialog that replaced the prompt (so it no longer reads as landed) be
/// recognised as exactly that, not mistaken for a landed turn.
///
/// `Ok(false)` is a claim that the polling budget actually observed the
/// agent and saw it not yet landed — never a stand-in for "nothing could be
/// read." Second Critic HOLD `20261106-reviewer-f7aaf4`: a budget whose
/// every `agent get` failed has zero successful reads, not negative
/// evidence, and [`deliver_prompt_to`] treats `Ok(false)` as grounds to go
/// on and consider a bare Enter — so a budget that never once read the
/// agent's state returns `Err` instead of silently passing for "not
/// submitted".
/// An unknown composer keeps polling. If the last poll still shows Working
/// with an unknown composer when the budget ends, that activity confirms
/// submission. Short prompts retain the earlier no-marker behavior.
#[allow(clippy::too_many_arguments)]
fn confirm_submitted(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<bool, RunnerError> {
    let start = Instant::now();
    let mut read_ever_succeeded = false;
    loop {
        let mut working_unknown = false;
        if let Ok(result) = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            {
                read_ever_succeeded = true;
                // A working agent whose composer no longer holds `prompt` is
                // enough even when Codex freezes seq. Working alone is not
                // (card `20261122-b-3acaeb`): under load a claude or grok
                // agent can report Working (startup, hooks, a settle) with
                // the brief still sitting, unsubmitted, in its own boxed
                // composer. Keep polling instead; if it never clears,
                // `nudge_stuck_composer` decides on Enter from its own fresh
                // read once the budget runs out.
                if state == AgentState::Working {
                    match submitted_composer(
                        herdr,
                        name,
                        pane,
                        prompt,
                        kind,
                        placeholder_before_send,
                    )? {
                        ComposerState::Clear => return Ok(true),
                        ComposerState::Unknown => {
                            if prompt.chars().count() < GHOST_ECHO_RISK_CHARS {
                                return Ok(true);
                            }
                            working_unknown = true;
                        }
                        ComposerState::HoldsPrompt => {}
                    }
                }
                if seq > baseline_seq && state.is_terminal_for_turn() {
                    // Failed reads propagate. Dialogs replacing the brief
                    // must never pass for a cleared composer either.
                    let composer = submitted_composer(
                        herdr,
                        name,
                        pane,
                        prompt,
                        kind,
                        placeholder_before_send,
                    )?;
                    if composer == ComposerState::Clear
                        || (composer == ComposerState::Unknown
                            && prompt.chars().count() < GHOST_ECHO_RISK_CHARS)
                    {
                        return Ok(true);
                    }
                    // Still sitting there, unsubmitted — the sequence moved
                    // from the keystrokes alone (card `20261106-b-19efc6`).
                }
            }
        }
        if !pause(&*herdr, start, timing.prompt / 2, timing.poll) {
            if !read_ever_succeeded {
                return Err(RunnerError::Refused(format!(
                    "prompt not submitted — could not read agent {name:?} state in pane \
                     {pane:?} at all while confirming submission; nothing further was sent.\n\
                     The pane is still open; read it to see what the agent is showing."
                )));
            }
            return Ok(working_unknown);
        }
    }
}

/// Deliver `prompt` to the already-running agent `name` in `pane` and
/// confirm it actually landed — not merely that `agent prompt` returned,
/// and not merely that `state_change_seq` moved.
///
/// The "prompt-landing confirmation primitive usable outside dispatch" card
/// `20261102-b-a01bbc` found missing — two-attempt retry, `visible`/
/// `attention` dialog-or-blocked detection before sending — plus the same
/// composer-specific submission check `deliver_prompt` itself relies on
/// (`confirm_submitted`, one bare-Enter nudge via `nudge_stuck_composer`
/// when a send is accepted but never lands). `deliver_prompt` is a formatter
/// over this function, not a second copy of it (card `20261106-b-f174b0`):
/// before this function grew `kind` and the same check, a stuck paste on
/// either of its own call sites — `commands::activity::nudge_one`'s nudge
/// and `commands::start`'s `--reseed` re-point — could sit unsubmitted
/// exactly like the codex pane card `20261106-b-19efc6` describes, with
/// nothing here to notice. `kind` (`PreparedLaunch::kind`/`Account::kind`)
/// is what makes that verification possible for a shared primitive: it lets
/// a vendor-specific (billing/model-switch) dialog be refused before ever
/// pressing Enter, the same way a first dispatch already could.
///
/// A trust dialog that opens *after* a send (card `20261122-b-1961a6`: a
/// grok pane's first-run "Do you trust the contents of this directory?
/// y/n" swallowed the brief, and once a human pressed `y` the pane came up
/// at a bare prompt with nothing in it) is never answered either. Instead
/// this waits for a later read to show it gone and the agent idle
/// (`wait_for_trust_dialog_to_clear`), re-sends `prompt` against the
/// fresh sequence that read returned, and continues the normal
/// `confirm_submitted`/`nudge_stuck_composer` path. Bounded: one such
/// re-send per call, which does not use up one of the two ordinary
/// attempts; a dialog that reappears, or never clears within
/// `timing.readiness`, is returned as needs-attention. A trust dialog
/// already up *before* anything was sent is refused at once, unchanged, so
/// a nudge/reseed caller skips a parked pane instead of blocking on it —
/// [`prompt_dispatch`] does its own wait for that case.
///
/// An Antigravity `kind` goes to `deliver_agy_brief` instead (card
/// `20261207-b-c5c711`): its `>` composer has no `composer_marker` arm,
/// so the composer check above could never see a stuck prompt and a send
/// that never landed would come back `Ok`. That path needs positive
/// evidence — `Working`, a moved sequence, or the prompt on screen — and
/// reports `BRIEF_NOT_DELIVERED` after two sends without it.
///
/// Every send goes through [`input_line::send_prompt`] (card
/// `20261229-b-39a0c4`): an input box that already holds text, or that
/// cannot be recognised, gets nothing, and the error says so
/// ([`input_line::nothing_was_sent`]).
pub fn deliver_prompt_to(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let sending = Sending::Advisory;
    deliver_as(
        herdr,
        name,
        pane,
        prompt,
        kind,
        sending,
        baseline_seq,
        timing,
    )
}

/// [`deliver_prompt_to`] for the dispatcher's own first brief. The one
/// difference: an input box that cannot be recognised does not hold it back.
/// One that holds text still does.
pub fn deliver_brief_to(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let sending = Sending::FirstBrief;
    deliver_as(
        herdr,
        name,
        pane,
        prompt,
        kind,
        sending,
        baseline_seq,
        timing,
    )
}

#[allow(clippy::too_many_arguments)]
fn deliver_as(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    sending: Sending,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    if is_antigravity_kind(kind) {
        return deliver_agy_brief(
            herdr,
            name,
            pane,
            prompt,
            kind,
            sending,
            baseline_seq,
            timing,
        );
    }
    let mut last_error = "prompt did not land".to_string();
    let mut baseline_seq = baseline_seq;
    let mut trust_resend_left = true;
    let mut attempts = 0;
    let mut sent_before = false;
    while attempts < 2 {
        attempts += 1;
        let target = Target { name, pane, kind };
        let sent = input_line::send_prompt(herdr, target, prompt, sending, PROMPT_TIMEOUT)
            .map_err(|error| {
                if sent_before {
                    input_line::before_resend(error)
                } else {
                    error
                }
            })?;
        sent_before = true;
        // Without a marker, absence of a human's collapsed draft cannot be
        // established. Only a readable composer without one authorizes a
        // later placeholder as evidence for this send.
        let placeholder_before_send = sent.screen.rfind(composer_marker(kind)).is_none()
            || composer_has_paste_placeholder(&sent.screen, kind);
        let accepted = match sent.reply {
            Ok(result) => {
                if matches!(
                    result.error_code(),
                    Some(HerdrErrorCode::AgentBlocked | HerdrErrorCode::AgentNotReady)
                ) {
                    return Err(attention(name, pane, result.message()));
                }
                if result.ok() {
                    true
                } else {
                    last_error = result.message();
                    false
                }
            }
            // A transport timeout can occur after delivery. Observe
            // activity before retrying, so a landed turn is not submitted
            // twice.
            Err(error) => {
                last_error = error.to_string();
                false
            }
        };

        let outcome = match confirm_submitted(
            herdr,
            name,
            pane,
            prompt,
            kind,
            placeholder_before_send,
            baseline_seq,
            timing,
        ) {
            Ok(true) => Ok(()),
            // Herdr never even accepted this send: nothing was typed, so a
            // second full attempt (if one remains) is the right mitigation.
            Ok(false) if !accepted => continue,
            // Herdr accepted the send, yet the agent never left idle and the
            // composer never emptied within the landing window. Give it one
            // chance to submit with a bare Enter — never a second full
            // retype — and return whatever that decides; there is no further
            // outer retry once a send has actually been accepted.
            Ok(false) => nudge_stuck_composer(
                herdr,
                name,
                pane,
                prompt,
                kind,
                placeholder_before_send,
                baseline_seq,
                timing,
            ),
            Err(error) => Err(error),
        };
        match outcome {
            Err(dialog) if trust_resend_left && is_trust_dialog(&dialog) => {
                // The send landed in a trust dialog, not the composer. Wait
                // for a human to clear it, then re-send once from the top of
                // this loop against the post-dialog sequence.
                trust_resend_left = false;
                baseline_seq =
                    wait_for_trust_dialog_to_clear(herdr, name, pane, kind, timing, dialog)?;
                attempts -= 1;
            }
            other => return other,
        }
    }
    Err(RunnerError::Refused(last_error))
}

/// Give a composer that accepted `prompt`'s keystrokes but never landed one
/// chance to submit, and decide — never guess — whether it is safe to press
/// Enter into it. Shared by [`deliver_prompt`] (via [`deliver_prompt_to`])
/// so both the first dispatch and every later nudge/reprompt enforce the
/// same rules instead of risking a second, drifting copy (card
/// `20261106-b-f174b0`).
///
/// Reads the pane fresh: a trust/billing/model-switch dialog or an open menu
/// ([`dialog_or_menu_reason`]) is never answered with a key, and a composer
/// that no longer shows `prompt` in its own region
/// ([`prompt_still_in_composer`]) needs nothing further — scrollback can
/// retain a submitted prompt indefinitely (reviewer HOLD
/// `20261106-reviewer-731eab`), so only the composer's own region counts.
///
/// A composer still showing `prompt` is not, on its own, licence to press
/// Enter (Second Critic HOLD `20261106-reviewer-f7aaf4`): a *fresh*
/// `agent get`, taken just before the pane read, must show the agent
/// genuinely idle/done first, and that read, the last call before the key,
/// must show the prompt and nothing else in the box
/// ([`input_line::holds_only`]). `Working` on that fresh read is *not* landed (card
/// `20261122-b-4530a3`): this point is only reached once the composer has
/// been seen still holding `prompt`, and [`confirm_submitted`] no longer
/// trusts Working while it does (card `20261122-b-3acaeb`) — under load a
/// claude or grok agent can report Working (startup, hooks, a settle) with
/// the brief still unsubmitted. So a Working read re-polls, within
/// `timing.prompt / 2`, re-reading the pane each time: a composer that has
/// moved on needs nothing further, and an idle read with `prompt` still
/// there earns the one guarded Enter. A budget that ends still Working with
/// `prompt` in the composer fails plainly — never `Ok(())`. Any other
/// state, or a read that fails outright, refuses the Enter and fails loudly
/// instead of gambling a keystroke into whatever the agent is actually
/// doing.
///
/// Nor is a composer match licence to press Enter when `prompt` is short
/// (card `20261106-b-e08cef`, [`GHOST_ECHO_RISK_CHARS`]): a Claude Code
/// ghost suggestion that repeats a just-run short nudge verbatim, once its
/// own turn has already completed, reads in the composer's own region
/// exactly like that same nudge still sitting there unsubmitted — pane
/// text alone cannot tell the two apart. Below that length this function
/// never touches the key at all, no matter what the fresh read shows.
/// An unknown composer never earns Enter. Idle with unreadable input is a
/// refusal; Working keeps polling and confirms at the budget's end only
/// when that last fresh state is still Working and the input still unknown.
#[allow(clippy::too_many_arguments)]
fn nudge_stuck_composer(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let start = Instant::now();
    loop {
        let fresh_state = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT)
            .ok()
            .and_then(|result| {
                result
                    .payload
                    .as_ref()
                    .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            })
            .map(|(state, _)| state);
        // Read last, so that nothing sits between this screen and the Enter it
        // may earn (card `20261229-b-39a0c4`).
        let styled = match checked(herdr, argv::pane_read_styled(pane), COMMAND_TIMEOUT)
            .ok()
            .map(|result| result.stdout)
            .filter(|text| {
                !text.trim().is_empty() || prompt.chars().count() >= GHOST_ECHO_RISK_CHARS
            }) {
            Some(styled) => styled,
            None => {
                return Err(RunnerError::Refused(format!(
                    "prompt not submitted — could not read agent {name:?} in pane {pane:?} \
                     to confirm whether the prompt ever reached its own turn; nothing \
                     further was sent.\n\
                     The pane is still open; read it to see what the agent is showing."
                )));
            }
        };
        let text = input_line::plain(&styled);
        if let Some(reason) = dialog_or_menu_reason(&text, kind) {
            // Never press Enter into a trust/billing/model-switch dialog or an
            // open menu — only the agent's own unanswered composer, still
            // showing exactly the prompt it was handed, earns a nudge.
            return Err(attention(name, pane, reason));
        }
        if prompt.chars().count() < GHOST_ECHO_RISK_CHARS {
            // Too short to trust a composer-text match at all (see
            // `GHOST_ECHO_RISK_CHARS`): a ghost suggestion echoing a just-run
            // nudge this size is plausible, and nothing else here can tell
            // that apart from a genuine stuck paste. Never gamble the
            // keystroke — nothing further is sent, same as a composer that has
            // already moved on.
            return Ok(());
        }
        let composer = if input_line::input_line(&styled, kind) == InputLine::Empty {
            // Only a grey suggestion, even one that repeats the prompt.
            ComposerState::Clear
        } else {
            prompt_still_in_composer(&text, prompt, kind, placeholder_before_send)
        };
        if composer == ComposerState::Clear {
            // The composer moved on between the poll above and this read — a
            // slow settle, or a Working agent that submitted it while this
            // re-polled, not a stuck paste. Nothing further to send.
            return Ok(());
        }

        match fresh_state {
            Some(state) if state.is_ready_for_input() => {
                if composer == ComposerState::Unknown {
                    let blank = if text.trim().is_empty() {
                        " to confirm whether the prompt ever reached its own turn"
                    } else {
                        ""
                    };
                    return Err(RunnerError::Refused(format!(
                        "prompt not submitted — agent {name:?} in pane {pane:?} is idle but its \
                         input box could not be read{blank}; Enter was not pressed; \
                         nothing further was sent.\n\
                         The pane is still open; read it to see what the agent is showing."
                    )));
                }
                // The prompt plus anything else is a person's draft around it.
                if !input_line::holds_only(&styled, prompt, kind, !placeholder_before_send) {
                    return Err(RunnerError::Refused(format!(
                        "prompt not submitted — the input box of agent {name:?} in pane {pane:?} \
                         holds more than the prompt, so Enter was not pressed; nothing further \
                         was sent.\n\
                         The pane is still open; read it to see what the agent is showing."
                    )));
                }
                break;
            }
            Some(AgentState::Working) => {
                if !pause(&*herdr, start, timing.prompt / 2, timing.poll) {
                    if composer == ComposerState::Unknown {
                        return Ok(());
                    }
                    return Err(RunnerError::Refused(format!(
                        "prompt not submitted — agent {name:?} in pane {pane:?} stayed Working \
                         with the prompt still sitting in its own input box and never turned \
                         idle, so Enter was not pressed; nothing further was sent.\n\
                         The pane is still open; read it to see what the agent is showing."
                    )));
                }
            }
            Some(state) => {
                return Err(attention(
                    name,
                    pane,
                    format!(
                        "agent state is {state}, not idle; refusing to press Enter into its own composer"
                    ),
                ));
            }
            None => {
                return Err(RunnerError::Refused(format!(
                    "prompt not submitted — could not confirm agent {name:?} in pane {pane:?} is \
                     idle before pressing Enter; nothing further was sent.\n\
                     The pane is still open; read it to see what the agent is showing."
                )));
            }
        }
    }

    let sent = herdr.call(&argv::agent_send_keys(name, &["Enter"]), PROMPT_TIMEOUT)?;
    // A server error envelope is a refusal even when the process exits zero.
    let error = serde_json::from_str::<Value>(&sent.stderr)
        .ok()
        .filter(|payload| payload.get("error").is_some())
        .or_else(|| {
            sent.payload
                .clone()
                .filter(|payload| payload.get("error").is_some())
        });
    if !sent.ok() || error.is_some() {
        let message = error
            .as_ref()
            .and_then(|payload| payload["error"]["message"].as_str())
            .filter(|message| !message.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| sent.message());
        return Err(RunnerError::Refused(format!(
            "prompt not submitted — Enter retry for agent {name:?} in pane {pane:?} \
             was refused: {message}; nothing further was sent"
        )));
    }
    if confirm_submitted(
        herdr,
        name,
        pane,
        prompt,
        kind,
        placeholder_before_send,
        baseline_seq,
        timing,
    )? {
        return Ok(());
    }

    Err(RunnerError::Refused(format!(
        "prompt not submitted — agent {name:?} in pane {pane:?} still shows the prompt \
         sitting in its own input box after the prompt and one Enter; nothing further \
         was sent.\n\
         The pane is still open; read it to see what the agent is showing."
    )))
}

/// Whether a no-resend heartbeat landed, or only went unconfirmed —
/// [`deliver_heartbeat`]'s result. Unlike [`deliver_prompt_to`], an
/// unconfirmed landing is not an error: the send already happened and must
/// never be repeated, so there is nothing left to retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heartbeat {
    /// The agent picked up the heartbeat (seen `Working`, or its
    /// state-change sequence moved past the baseline into a terminal state).
    Landed,
    /// The wait ran out before landing was confirmed; the send itself still
    /// happened and is not retried. Carries the last observed agent state.
    Unconfirmed { last_status: String },
}

/// Deliver `prompt` to the already-idle/done agent `name` in `pane` exactly
/// once, then only watch for it landing — never a second `agent prompt`
/// call. Card `20261102-b-4f86db` (finding 1): `sweep --tick`'s hub
/// heartbeat, ported from Python's `_sweep_tick_orchestrator`
/// (`cli.py:11281-11480`), which sends `SWEEP_TICK_PROMPT` at most once
/// per project per tick and is explicit that an unconfirmed landing still
/// "counts as ticked: no re-send, no keys" — a repeating hub-cron heartbeat
/// is exactly the case where [`deliver_prompt_to`]'s own two-attempt retry
/// (right for a one-shot dispatch/reseed prompt) would risk typing the tick
/// text into a live pane twice.
///
/// Shares [`deliver_prompt_to`]'s own dialog, menu and input-box guard
/// ([`input_line::send_prompt`]) before sending, and its own landing condition
/// (`Working`, or `state_change_seq` past `baseline_seq` and terminal-for-
/// turn) while watching — just without the retry loop around either.
pub fn deliver_heartbeat(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<Heartbeat, RunnerError> {
    let target = Target { name, pane, kind };
    let sent =
        input_line::send_prompt(herdr, target, prompt, Sending::Advisory, PROMPT_TIMEOUT)?.reply?;
    if matches!(
        sent.error_code(),
        Some(HerdrErrorCode::AgentBlocked | HerdrErrorCode::AgentNotReady)
    ) {
        return Err(attention(name, pane, sent.message()));
    }
    if !sent.ok() {
        return Err(RunnerError::Refused(sent.message()));
    }

    let start = Instant::now();
    let mut last_status = "unknown".to_string();
    loop {
        if let Ok(result) = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            {
                last_status = state.as_str().to_string();
                if state == AgentState::Working
                    || (seq > baseline_seq && state.is_terminal_for_turn())
                {
                    return Ok(Heartbeat::Landed);
                }
            }
        }
        if !pause(&*herdr, start, timing.prompt, timing.poll) {
            break;
        }
    }
    Ok(Heartbeat::Unconfirmed { last_status })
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
/// prepared is already removed.
pub fn prepare_tentative_lane(
    store: &mut impl DispatchStore,
) -> Option<Result<TentativeLane, RunnerError>> {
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
fn create_pane<S: DispatchStore>(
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
/// native args ([`native_args_can_be_typed`]). A sandboxed reader always
/// takes it, and the pane sources a script that runs `launch.sh` inside the
/// sandbox ([`reader_sandbox`]): Herdr's own `agent start` cannot be
/// wrapped. Never needs the fleet lock: the dispatch already holds its
/// reservation, and this can wait minutes.
/// A start that ends at a trust or permission screen gets the dispatch's one
/// extension ([`wait_at_start_screen`]) unless `extended` says it is spent.
fn start_agent_in_pane<S: DispatchStore, H: Herdr>(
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
fn start_check<S: DispatchStore, H: Herdr>(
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

/// The one bounded start retry (cards `20261122-b-b8c4b7` and
/// `20261124-b-976ac1`). It runs on [`wait_ready`]'s never-started timeout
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

/// Short, sanitized tag for routing.log's own `reason=` field — cheap
/// enough to recompute from the error already in hand rather than
/// threading a second value through every failure path that can reach
/// [`finalize_dispatch_attempt`]. Deliberately coarse: a filter a human can
/// grep routing.log for, not a copy of the free-text CLI message.
fn failed_to_start_reason(error: &RunnerError) -> &'static str {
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
fn capture_failed_to_start_evidence(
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
        match DirBuilder::new().mode(0o700).create(path) {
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

const FAILED_START_PANE_FILE: &str = "failed-start-pane.txt";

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
        match DirBuilder::new().mode(0o700).create(path) {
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
struct StartProgress {
    /// Whether it ended in the configured lane setup, whose failure is
    /// recorded `lane-setup-failed`, never `failed-to-start`.
    in_lane_setup: bool,
    /// The launch id in the run's task directory before its agent was
    /// prompted, so a status file found later is known to be this run's.
    launch_id: Option<String>,
    /// The reason to record when the brief was held back because of the
    /// pane's input line ([`input_line::held_start_reason`]). A person's text
    /// may be in that pane, so nothing here closes it.
    held: Option<&'static str>,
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
fn or_interrupted<T>(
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
fn finalize_dispatch_attempt<T>(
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

#[cfg(test)]
mod tests {
    use super::*;
    use mv_herdr::shapes::{pre_rename_agent, Shape};
    use serde_json::{json, Map};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
    use std::sync::{Arc, OnceLock};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "mv-runner-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(fs::canonicalize(path).unwrap())
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn transport_fixture() -> tempfile::TempDir {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("target/fake-herdr/runner");
        fs::create_dir_all(&root).unwrap();
        tempfile::tempdir_in(root).unwrap()
    }

    fn transport_command(path: &Path, body: &str) -> HerdrCommand {
        crate::usage::test_scripts::write_script(path, format!("#!/bin/sh\n{body}\n"), 0o700);
        let mut command = argv::agent_list();
        command.argv[0] = path.to_string_lossy().into_owned();
        command
    }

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

    struct Guard {
        locks: Arc<AtomicU8>,
        bit: u8,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            assert_ne!(
                self.locks.fetch_and(!self.bit, Ordering::SeqCst) & self.bit,
                0
            );
        }
    }
    struct Store {
        launch: PreparedLaunch,
        lane_env_file: Option<PathBuf>,
        /// [`DispatchStore::reader_sandbox`]; `None` is the switch off.
        reader_sandbox: Option<PathBuf>,
        /// [`DispatchStore::ssh_guard`]'s answer.
        ssh_guard: Option<SshGuard>,
        /// [`DispatchStore::release_lane_env`] calls this store received.
        lane_env_released: usize,
        /// The answer to [`DispatchStore::begin_tentative_lane`].
        tentative: bool,
        /// The answer to [`DispatchStore::tentative_lane_stands`].
        lane_stands: bool,
        prepare_failed: bool,
        /// Whether the fleet lock was held at each [`DispatchStore::prepare`].
        prepared_under_fleet: Vec<bool>,
        /// Whether `prepare` created the lane, for the discard to remove.
        created_lane: bool,
        /// [`DispatchStore::tentative_lane_trusted`]'s entry.
        trust: Option<TentativeTrust>,
        hub_root: Result<Option<PathBuf>, String>,
        locks: Arc<AtomicU8>,
        released: usize,
        setup_failed: bool,
        release_failed: bool,
        routing_failed: bool,
        taken: HashSet<String>,
        warnings: Vec<String>,
        admission_failed: bool,
        halt_failed: bool,
        keep_on_failure: bool,
        shell_retry: Duration,
        /// [`DispatchStore::start_screen_wait`]'s answer.
        screen_wait: Duration,
        /// Keep the `agent start` route whatever the native args look like.
        /// `fixture()` sets it, since its codex permission table would
        /// otherwise always select `launch.sh`; the route's own tests clear
        /// it to use the production rule.
        always_agent_start: bool,
        dispatched: Vec<String>,
        /// The launch id on disk at each [`DispatchStore::record_dispatch`].
        launch_ids: Vec<String>,
        started: Vec<String>,
        /// `(agent_name, pane)` for every [`DispatchStore::record_pane`]
        /// call this store received.
        panes: Vec<(String, String)>,
        panes_fails: bool,
        /// `(agent_name, pane, reason)` for every
        /// [`DispatchStore::record_failed_to_start_reason`] call this store
        /// received.
        failed_to_start: Vec<(String, String, String)>,
        failed_to_start_fails: bool,
        /// `(agent_name, verdict.rule, verdict.interactive)` for every
        /// [`DispatchStore::trip_breaker`] call this store received.
        trips: Vec<(String, String, bool)>,
        trip_fails: bool,
        /// Every [`DispatchStore::note`] this store received.
        notes: Vec<String>,
        /// Nonzero once this dispatch is interrupted.
        signal: Arc<AtomicUsize>,
        /// [`DispatchStore::release_interrupts`] calls after a hold.
        holds_released: usize,
        holding: bool,
        /// Interrupt the dispatch during [`DispatchStore::setup_lane`].
        interrupt_setup: bool,
        /// Interrupt the dispatch as [`DispatchStore::record_started`]
        /// writes its record.
        interrupt_started: bool,
    }
    impl DispatchStore for Store {
        type Guard = Guard;
        fn hold_interrupts(&mut self) -> Interrupt {
            assert!(self.dispatched.is_empty(), "held before the reservation");
            self.holding = true;
            Interrupt::new(self.signal.clone())
        }
        fn release_interrupts(&mut self) {
            if std::mem::take(&mut self.holding) {
                self.holds_released += 1;
            }
        }
        fn lane_env_file(&self) -> Option<&Path> {
            self.lane_env_file.as_deref()
        }
        fn reader_sandbox(&self) -> Option<&Path> {
            self.reader_sandbox.as_deref()
        }
        fn ssh_guard(&mut self, _dir: &Path) -> Option<SshGuard> {
            self.ssh_guard.clone()
        }
        fn release_lane_env(&mut self) {
            self.lane_env_released += 1;
            self.lane_env_file = None;
        }
        fn lock_fleet(&mut self) -> Result<Guard, RunnerError> {
            assert_eq!(self.locks.swap(1, Ordering::SeqCst), 0);
            Ok(Guard {
                locks: self.locks.clone(),
                bit: 1,
            })
        }
        fn lock_project(&mut self) -> Result<Guard, RunnerError> {
            assert_eq!(self.locks.fetch_or(2, Ordering::SeqCst) & 2, 0);
            Ok(Guard {
                locks: self.locks.clone(),
                bit: 2,
            })
        }
        fn converge_before_admission(&mut self) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 0);
            Ok(())
        }
        fn recheck_admission(&mut self) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 1);
            if self.admission_failed {
                return Err(RunnerError::Refused("fleet admission exceeded".into()));
            }
            Ok(())
        }
        fn prepare(&mut self) -> Result<PreparedLaunch, RunnerError> {
            let locks = self.locks.load(Ordering::SeqCst);
            assert_eq!(locks & 2, 2);
            self.prepared_under_fleet.push(locks & 1 == 1);
            // Simulate the missing state adapter's worktree creation step.
            // This prepare only: a re-dispatch on the same store must not
            // inherit a previous prepare's claim, or a failed write_brief
            // discards a lane that dispatch already recorded.
            self.created_lane = !self.launch.cwd.exists();
            fs::create_dir_all(&self.launch.cwd)?;
            if self.prepare_failed {
                return Err(RunnerError::Refused("worktree create failed".into()));
            }
            Ok(self.launch.clone())
        }
        fn begin_tentative_lane(&mut self) -> bool {
            assert_eq!(self.locks.load(Ordering::SeqCst), 0);
            self.tentative
        }
        fn tentative_lane_trusted(&mut self, trust: TentativeTrust) {
            self.trust = Some(trust);
        }
        fn tentative_lane_stands(&mut self) -> bool {
            assert_eq!(self.locks.load(Ordering::SeqCst), 1);
            if !self.lane_stands {
                fs::remove_dir_all(&self.launch.cwd).unwrap();
                self.created_lane = false;
            }
            self.lane_stands
        }
        fn discard_tentative_lane(&mut self) {
            assert_eq!(self.locks.load(Ordering::SeqCst), 0);
            if let Some(trust) = self.trust.take() {
                trust.withdraw(self);
            }
            if std::mem::take(&mut self.created_lane) {
                fs::remove_dir_all(&self.launch.cwd).unwrap();
            }
        }
        fn hub_root(&self) -> Result<Option<PathBuf>, String> {
            self.hub_root.clone()
        }
        fn unfinished_agent_names(&mut self) -> Result<HashSet<String>, RunnerError> {
            Ok(self.taken.clone())
        }
        fn record_dispatch(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 1);
            self.dispatched.push(launch.agent_name.clone());
            self.launch_ids
                .extend(mv_state::tasks::read_launch_id(&task_dir(launch)));
            Ok(())
        }
        fn check_halt_before_pane_creation(&mut self) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 1);
            if self.halt_failed {
                return Err(RunnerError::Refused("fleet halt active".into()));
            }
            Ok(())
        }
        fn check_halt_before_launch(&mut self) -> Result<(), RunnerError> {
            if self.halt_failed {
                return Err(RunnerError::Refused("project halt active".into()));
            }
            Ok(())
        }
        fn record_pane(&mut self, launch: &PreparedLaunch, pane: &str) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 1);
            self.panes
                .push((launch.agent_name.clone(), pane.to_owned()));
            if self.panes_fails {
                return Err(RunnerError::Refused("routing unavailable".into()));
            }
            Ok(())
        }
        fn record_started(
            &mut self,
            launch: &PreparedLaunch,
            _: &str,
            _: SystemTime,
        ) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 0);
            assert!(task_dir(launch).join("brief.md").is_file());
            self.started.push(launch.agent_name.clone());
            if self.interrupt_started {
                self.signal.store(15, Ordering::SeqCst);
            }
            if self.routing_failed {
                return Err(RunnerError::Refused("routing unavailable".into()));
            }
            Ok(())
        }
        fn record_failed_to_start_reason(
            &mut self,
            launch: &PreparedLaunch,
            pane: &str,
            reason: &str,
        ) -> Result<(), RunnerError> {
            self.failed_to_start.push((
                launch.agent_name.clone(),
                pane.to_owned(),
                reason.to_owned(),
            ));
            if self.failed_to_start_fails {
                return Err(RunnerError::Refused("routing unavailable".into()));
            }
            Ok(())
        }
        fn trip_breaker(
            &mut self,
            launch: &PreparedLaunch,
            verdict: &limits::Verdict,
            _pane_text: &str,
            _now: OffsetDateTime,
        ) -> Result<bool, RunnerError> {
            self.trips.push((
                launch.agent_name.clone(),
                verdict.rule.clone(),
                verdict.interactive,
            ));
            if self.trip_fails {
                return Err(RunnerError::Refused("breaker store unavailable".into()));
            }
            Ok(true)
        }
        fn setup_lane(&mut self, _: &PreparedLaunch) -> Result<(), RunnerError> {
            assert_eq!(self.locks.load(Ordering::SeqCst), 0);
            if self.setup_failed {
                return Err(RunnerError::Refused("lane-setup-failed".into()));
            }
            if self.interrupt_setup {
                self.signal.store(15, Ordering::SeqCst);
            }
            Ok(())
        }
        fn release_trial(&mut self) -> Result<(), RunnerError> {
            self.released += 1;
            if self.release_failed {
                return Err(RunnerError::Refused("trial storage unavailable".into()));
            }
            Ok(())
        }
        fn warn(&mut self, message: &str) {
            self.warnings.push(message.into());
        }
        fn note(&mut self, message: &str) {
            self.notes.push(message.into());
        }
        fn keep_pane_on_failure(&self) -> bool {
            self.keep_on_failure
        }
        fn shell_ready_retry(&self) -> Duration {
            self.shell_retry
        }
        fn start_screen_wait(&self) -> Duration {
            self.screen_wait
        }
        fn can_type_native_args(&self, launch: &PreparedLaunch) -> bool {
            self.always_agent_start || native_args_can_be_typed(&launch.kind, &launch.native_args)
        }
    }

    fn fake_binary() -> &'static Path {
        static BINARY: OnceLock<PathBuf> = OnceLock::new();
        BINARY.get_or_init(|| {
            // Another package's binary is not refreshed by `cargo test`.
            // Let Cargo check freshness, then use its artifact path so custom
            // target directories and profiles do not require path guesses.
            let mut build = Command::new(env!("CARGO"));
            if let Some(rustc) = nested_build_rustc() {
                build.env("RUSTC", rustc);
            }
            let output = build
                .args([
                    "build",
                    "-p",
                    "mv-herdr",
                    "--bin",
                    "fake-herdr",
                    "--locked",
                    "--message-format=json",
                ])
                .current_dir(manifest_dir::resolve(env!("CARGO_MANIFEST_DIR")).join("../.."))
                .output()
                .expect("build fake-herdr with Cargo");
            assert!(
                output.status.success(),
                "fake-herdr build failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let binary = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find_map(|artifact| {
                    (artifact["reason"] == "compiler-artifact"
                        && artifact["target"]["name"] == "fake-herdr")
                        .then(|| artifact["executable"].as_str().map(PathBuf::from))
                        .flatten()
                })
                .expect("Cargo must report the fake-herdr executable");
            assert!(
                binary.is_file(),
                "fake-herdr must exist; never fall back to Herdr"
            );
            binary
        })
    }

    /// One-shot override for the *second* `agent get` read following a
    /// non-empty `agent prompt` send — the fresh idle check `deliver_prompt`
    /// takes immediately before its own bare-Enter nudge (Second Critic HOLD
    /// `20261106-reviewer-f7aaf4`). The first such read is confirm_submitted's
    /// own initial poll; the second is this fresh check, the one this fixture
    /// targets.
    #[derive(Clone, Copy)]
    enum GetOverride {
        Fail,
        Working,
        Blocked,
    }

    struct Fake {
        script: PathBuf,
        state: PathBuf,
        locks: Arc<AtomicU8>,
        /// Whether a call this fixture does not itself intercept falls
        /// through to the real `fake-herdr` subprocess (`script`) or to
        /// [`fake_in_process_call`]'s in-memory equivalent. `fixture()`
        /// defaults this to `false`: real-subprocess coverage (argv/env/
        /// timeout fidelity) is opted into per test by setting this `true`,
        /// per card `20261117-b-29aedd`.
        subprocess: bool,
        calls: Vec<HerdrCommand>,
        /// Whether the fleet lock was held at each of `calls`.
        fleet_held: Vec<bool>,
        fail: Option<&'static str>,
        trust: bool,
        unreadable: bool,
        fail_reads_after_prompt: bool,
        prompted: bool,
        stalled_prompts: usize,
        start_not_ready: bool,
        /// The error code `start_not_ready` fails `agent start` with.
        start_error_code: &'static str,
        /// Freeze the newly-started agent at `agent_status: "working"`
        /// instead of the backend's default `"idle"`, so it is detected and
        /// readable but never reports ready — exercising [`wait_ready`]'s
        /// own timeout rather than [`wait_detected`]'s or a startup error.
        never_ready: bool,
        /// Card `20261225-b-d9cf34`: with `never_ready`, how many `agent
        /// list` reads after `agent start` still miss before the next one
        /// finds the agent idle.
        ready_after_lists: Option<usize>,
        /// How many leading `agent start` calls fail with a generic,
        /// uncoded "shell not ready" error before succeeding (finding 9).
        start_failures: usize,
        /// How many leading successful `agent start` calls leave their pane
        /// blank for good — an agent Herdr lists but whose screen never
        /// shows a byte (card `20261122-b-b8c4b7`).
        blank_starts: usize,
        /// How many leading successful `agent start` calls leave no `agent
        /// list` entry behind — Herdr accepted the start but never shows
        /// the agent (card `20261122-b-b8c4b7`).
        entryless_starts: usize,
        /// Command-route (Claude) fixtures only: once a pane has been
        /// split and before it has been detected once, synthesize `agent
        /// list` responses instead of asking the real fake-herdr backend,
        /// which (unlike real Herdr) never classifies a pane on its own —
        /// only `agent start`/`rename` ever add an entry for it.
        /// `claude_detect_delay` polls show the pane as not yet detected
        /// before the next one shows it (finding 2). Interception stops
        /// for good once detection succeeds once, so the later readiness
        /// wait sees the real (by-then-renamed) agent instead of the
        /// synthetic, permanently-`unknown` stand-in.
        command_route: bool,
        claude_detect_delay: usize,
        split_done: bool,
        detected_once: bool,
        /// Pane text to show once the agent starts/renames, overriding the
        /// default "Ready >", for a vendor-exhaustion/dialog fixture test —
        /// same injection point `trust`/`unreadable` already use below.
        banner: Option<&'static str>,
        /// How many leading non-empty `agent prompt` sends land as a
        /// composer that accepted the keystrokes (`state_change_seq`
        /// advances) without ever submitting (`agent_status` stays `idle`,
        /// the pane still shows the brief verbatim) — card
        /// `20261106-b-19efc6`'s "pasted but never submitted" codex pane.
        stuck_pastes: usize,
        /// Optional screen replacing the literal text of a stuck paste.
        stuck_composer_text: Option<&'static str>,
        /// Command-routed Codex fixtures are detected as Claude by the
        /// backend; their successful screen must still use Codex's marker.
        composer_kind: Option<&'static str>,
        /// Whether a follow-up `agent send-keys Enter` (the bare-Enter
        /// nudge `deliver_prompt` sends when a stuck paste never clears)
        /// actually submits it. `false` simulates an agent whose composer
        /// does not respond to Enter either, so the dispatch must fail
        /// loudly instead of declaring victory.
        enter_submits: bool,
        /// A process failure or server error envelope from the Enter retry.
        enter_error: Option<CommandResult>,
        /// One-shot: the next non-empty `agent prompt` lands for real, but
        /// the brief stays visible in scrollback while a *fresh* composer
        /// (unrelated ghost text) opens underneath it — reviewer HOLD
        /// `20261106-reviewer-731eab` regression (a). A whole-pane
        /// `contains` would misread the scrolled-up brief as still
        /// unsubmitted and press Enter into the ghost text; composer-scoped
        /// evidence must not.
        leave_scrollback_ghost: bool,
        /// One-shot: the next non-empty `agent prompt` lands for real (same
        /// as `leave_scrollback_ghost`), but the fresh composer underneath
        /// the scrolled-up brief echoes the *same* text back as a ghost
        /// suggestion, instead of unrelated tail text — card
        /// `20261106-b-e08cef`: a Claude Code ghost suggestion that repeats
        /// a just-run short nudge verbatim reads, in the composer's own
        /// region, exactly like that nudge still sitting there unsubmitted.
        /// `prompt_still_in_composer` is (correctly) fooled by this one;
        /// `nudge_stuck_composer`'s own length gate (`GHOST_ECHO_RISK_CHARS`)
        /// is what must refuse the bare Enter here, not composer-text
        /// matching.
        leave_scrollback_ghost_echo: bool,
        /// One-shot: the next non-empty `agent prompt` is accepted, then a
        /// dialog opens before any Enter nudge would be considered —
        /// reviewer HOLD `20261106-reviewer-731eab` regression (b). Holds
        /// the dialog's own pane text.
        dialog_after_paste: Option<&'static str>,
        /// How many more times `dialog_after_paste` re-arms after firing —
        /// card `20261122-b-1961a6`'s "the trust dialog came back after
        /// the one re-send" bound.
        dialog_after_paste_repeats: usize,
        /// Card `20261122-b-1961a6`: once a pane shows a trust dialog (or a
        /// vendor's permission prompt, [`start_screen`]), how many `pane read`s still see it before the next one finds it
        /// cleared — a human pressed `y` — with the agent back at an idle
        /// composer (`Ready >`, `agent_status: "idle"`, sequence advanced).
        /// One-shot; `None` leaves the dialog up for good.
        trust_clears_after_reads: Option<usize>,
        /// How many more times `trust_clears_after_reads` re-arms (at
        /// `Some(1)`) after a clear, so a dialog that comes back can be
        /// cleared again.
        trust_clear_repeats: usize,
        /// Second Critic HOLD `20261106-reviewer-f7aaf4` regressions: applied
        /// to the second `agent get` read after the next non-empty `agent
        /// prompt` send — the fresh idle check immediately before
        /// `deliver_prompt`'s own bare-Enter nudge — then cleared.
        second_get_override: Option<GetOverride>,
        /// `agent get` reads observed since the most recent `agent prompt`
        /// send of either kind, used to find the "second" read
        /// `second_get_override` targets.
        gets_since_prompt: usize,
        /// Card `20261204-b-5c4414`: how many `pane read`s still show a
        /// starting-up Antigravity screen (no idle `>` prompt) before the
        /// next one finds the idle composer. `None` leaves the start-time
        /// banner as-is.
        agy_ready_after_reads: Option<usize>,
        /// How many leading `agent prompt` sends return success without
        /// changing pane text or agent state — the brief never reached
        /// Antigravity's TUI (card `20261204-b-5c4414`).
        drop_prompts: usize,
        /// Card `20261206-b-f80020`: the next `agent prompt` leaves the
        /// agent `idle` at its old sequence with a real Antigravity menu
        /// ([`AGY_MENU`]) on screen, and Herdr reports `working` only after
        /// this many more `pane read`s. `usize::MAX` keeps the menu up for
        /// good.
        agy_menu_after_prompt: Option<usize>,
        /// With `agy_menu_after_prompt`, also echo the brief above that
        /// footer, wrapped as the observed pane wrapped it.
        agy_menu_echoes_brief: bool,
        /// `pane read`s left before an armed `agy_menu_after_prompt`
        /// reports `working`.
        agy_menu_reads: Option<usize>,
        /// Optional path to read at the exact moment `pane close` is called
        /// (card `20261204-b-693616`), proving a capture exists on disk
        /// before the pane is closed.
        observe_on_pane_close: Option<PathBuf>,
        /// Contents of `observe_on_pane_close` observed on each `pane close`.
        seen_at_pane_close: Vec<Option<String>>,
    }
    impl Fake {
        fn edit(&self, change: impl FnOnce(&mut Value)) {
            let mut state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
            change(&mut state);
            fs::write(&self.state, serde_json::to_vec(&state).unwrap()).unwrap();
        }
        fn panes(&self) -> usize {
            serde_json::from_slice::<Value>(&fs::read(&self.state).unwrap()).unwrap()["panes"]
                .as_array()
                .unwrap()
                .len()
        }
        fn called(&self, group: &str, action: &str) -> Vec<&HerdrCommand> {
            self.calls
                .iter()
                .filter(|c| c.argv[1] == group && c.argv[2] == action)
                .collect()
        }
        fn agent_pane(&self, name: &str) -> String {
            let state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
            state["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"].as_str() == Some(name))
                .expect("agent must exist")["pane_id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
        /// Advance `state_change_seq` from the keystrokes alone, leaving
        /// `agent_status` at `idle` and the pane showing `text` still
        /// sitting behind the agent's own composer marker — a stuck paste
        /// that never reached its own turn, in a shape
        /// `prompt_still_in_composer` can actually read as
        /// a composer.
        fn leave_pasted_and_unsubmitted(&self, name: &str, text: &str) {
            let pane = self.agent_pane(name);
            self.edit(|state| {
                let agent = state["agents"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|a| a["pane_id"] == pane)
                    .expect("agent must exist");
                let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
                agent["state_change_seq"] = json!(seq);
                agent["agent_status"] = json!("idle");
                let kind = agent["agent"].as_str().unwrap_or("codex");
                let composer = if kind == "codex" {
                    format!("› {text}")
                } else {
                    boxed_composer(text, kind, 60)
                };
                state["text"][&pane] = json!(self.stuck_composer_text.unwrap_or(&composer));
                if state.get("pending_prompts").is_none() {
                    state["pending_prompts"] = json!({});
                }
                state["pending_prompts"][&pane] = json!(text);
            });
        }
        /// Leave `name`'s pane showing `brief` only in scrollback — above a
        /// *fresh*, empty composer prompt showing `tail` (a ghost-text
        /// suggestion, say) — simulating a turn that already submitted and
        /// moved on. `agent_status` is left `idle`/seq-advanced exactly
        /// like a landed turn, because that is what this models: regression
        /// (a) for reviewer HOLD `20261106-reviewer-731eab`, where a
        /// whole-pane `contains` would wrongly read the scrolled-up brief
        /// as still unsubmitted and press Enter into `tail`.
        fn leave_submitted_with_scrollback_and_fresh_composer(
            &self,
            name: &str,
            brief: &str,
            tail: &str,
        ) {
            let pane = self.agent_pane(name);
            self.edit(|state| {
                let agent = state["agents"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|a| a["pane_id"] == pane)
                    .expect("agent must exist");
                let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
                agent["state_change_seq"] = json!(seq);
                agent["agent_status"] = json!("idle");
                state["text"][&pane] = json!(format!("{brief}\n\nTask completed.\n\n› {tail}"));
            });
        }
        /// Leave `name`'s pane `blocked` on `dialog` right after an
        /// accepted paste — a trust/approval dialog opening before any
        /// Enter nudge would be considered. Regression (b) for reviewer
        /// HOLD `20261106-reviewer-731eab`: `deliver_prompt` must recognise
        /// it and never answer it with a bare Enter.
        fn leave_dialog_after_paste(&self, name: &str, dialog: &str) {
            let pane = self.agent_pane(name);
            self.edit(|state| {
                let agent = state["agents"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|a| a["pane_id"] == pane)
                    .expect("agent must exist");
                let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
                agent["state_change_seq"] = json!(seq);
                agent["agent_status"] = json!("blocked");
                state["text"][&pane] = json!(dialog);
            });
        }
    }
    impl Herdr for Fake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let action = command.argv[2].as_str();
            if matches!((command.argv[1].as_str(), action), ("pane", "split")) {
                assert_eq!(
                    self.locks.load(Ordering::SeqCst),
                    1,
                    "fleet lock must cover pane creation"
                );
            }
            if matches!(
                (command.argv[1].as_str(), action),
                ("pane", "run")
                    | ("pane", "read")
                    | ("agent", "start" | "rename" | "get" | "prompt" | "send-keys")
            ) {
                assert_eq!(
                    self.locks.load(Ordering::SeqCst),
                    0,
                    "no fleet lock during agent start, readiness, or prompt"
                );
            }
            self.calls.push(command.clone());
            self.fleet_held.push(self.locks.load(Ordering::SeqCst) != 0);
            if command.argv[1] == "pane" && action == "close" {
                if let Some(path) = &self.observe_on_pane_close {
                    self.seen_at_pane_close.push(fs::read_to_string(path).ok());
                }
            }
            if command.argv[1] == "agent"
                && action == "list"
                && self.command_route
                && self.split_done
                && !self.detected_once
            {
                let state: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
                let pane = state["panes"].as_array().unwrap().last().unwrap()["pane_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let agents = if self.claude_detect_delay > 0 {
                    self.claude_detect_delay -= 1;
                    Vec::new()
                } else {
                    self.detected_once = true;
                    vec![json!({"pane_id": pane, "agent_status": "unknown"})]
                };
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(json!({"result": {"agents": agents}})),
                    protocol_error: None,
                });
            }
            if action == "prompt" && self.stalled_prompts > 0 {
                self.stalled_prompts -= 1;
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 1,
                    stdout: String::new(),
                    stderr: "injected stalled prompt".into(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if command.argv[1] == "agent"
                && action == "list"
                && !self.called("agent", "start").is_empty()
            {
                match self.ready_after_lists {
                    Some(0) => {
                        self.ready_after_lists = None;
                        self.edit(|state| {
                            state["agents"].as_array_mut().unwrap().last_mut().unwrap()
                                ["agent_status"] = json!("idle");
                        });
                    }
                    Some(left) => self.ready_after_lists = Some(left - 1),
                    None => {}
                }
            }
            if action == "get" {
                self.gets_since_prompt += 1;
                if self.gets_since_prompt == 2 {
                    if let Some(override_) = self.second_get_override.take() {
                        let name = command.argv[3].clone();
                        return Ok(match override_ {
                            GetOverride::Fail => CommandResult {
                                argv: command.argv.clone(),
                                returncode: 1,
                                stdout: String::new(),
                                stderr: "injected get failure".into(),
                                payload: None,
                                protocol_error: None,
                            },
                            GetOverride::Working | GetOverride::Blocked => {
                                let pane = self.agent_pane(&name);
                                let status = if matches!(override_, GetOverride::Working) {
                                    "working"
                                } else {
                                    "blocked"
                                };
                                CommandResult {
                                    argv: command.argv.clone(),
                                    returncode: 0,
                                    stdout: String::new(),
                                    stderr: String::new(),
                                    payload: Some(json!({"result": {"agent": {
                                        "name": name,
                                        "pane_id": pane,
                                        "agent_status": status,
                                        "state_change_seq": 0,
                                    }}})),
                                    protocol_error: None,
                                }
                            }
                        });
                    }
                }
            }
            if action == "send-keys" {
                if let Some(mut error) = self.enter_error.take() {
                    error.argv = command.argv.clone();
                    return Ok(error);
                }
            }
            if action == "send-keys" && !self.enter_submits {
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                });
            }
            // Submission-verification fixtures (card `20261106-b-19efc6`):
            // Intercept the original paste so the pane can sit stuck;
            // fake-herdr's send-keys then submits the pending composer.
            if action == "prompt" {
                self.prompted = true;
                // Second Critic HOLD `20261106-reviewer-f7aaf4` fixtures key
                // `second_get_override` off "the second `get` read after a
                // prompt send"; start counting fresh from every send.
                self.gets_since_prompt = 0;
                if self.drop_prompts > 0 {
                    self.drop_prompts -= 1;
                    return Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    });
                }
                if let Some(reads) = self.agy_menu_after_prompt.take() {
                    self.agy_menu_reads = Some(reads);
                    let pane = self.agent_pane(&command.argv[3]);
                    let screen = if self.agy_menu_echoes_brief {
                        let chars: Vec<char> = command.argv[4].chars().collect();
                        let wrapped: Vec<String> = chars
                            .chunks(60)
                            .map(|row| format!("  {}", row.iter().collect::<String>()))
                            .collect();
                        format!("> {}\n\n{AGY_MENU}", wrapped.join("\n").trim_start())
                    } else {
                        AGY_MENU.to_owned()
                    };
                    self.edit(|state| state["text"][&pane] = json!(screen));
                    return Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    });
                }
                let name = &command.argv[3];
                let text = &command.argv[4];
                if !text.is_empty() && self.stuck_pastes > 0 {
                    self.stuck_pastes -= 1;
                    self.leave_pasted_and_unsubmitted(name, text);
                    return Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    });
                }
                if self.leave_scrollback_ghost {
                    self.leave_scrollback_ghost = false;
                    self.leave_submitted_with_scrollback_and_fresh_composer(
                        name,
                        text,
                        "finish the remaining regression tests",
                    );
                    return Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    });
                }
                if self.leave_scrollback_ghost_echo {
                    self.leave_scrollback_ghost_echo = false;
                    self.leave_submitted_with_scrollback_and_fresh_composer(name, text, text);
                    return Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    });
                }
                if let Some(dialog) = self.dialog_after_paste.take() {
                    if self.dialog_after_paste_repeats > 0 {
                        self.dialog_after_paste_repeats -= 1;
                        self.dialog_after_paste = Some(dialog);
                    }
                    self.leave_dialog_after_paste(name, dialog);
                    return Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    });
                }
            }
            if command.argv[1] == "pane" && action == "read" {
                match self.agy_menu_reads {
                    Some(0) => {
                        self.agy_menu_reads = None;
                        let pane = command.argv[3].clone();
                        self.edit(|state| {
                            if let Some(agent) = state["agents"]
                                .as_array_mut()
                                .unwrap()
                                .iter_mut()
                                .find(|a| a["pane_id"] == pane)
                            {
                                agent["agent_status"] = json!("working");
                            }
                        });
                    }
                    Some(left) => self.agy_menu_reads = Some(left - 1),
                    None => {}
                }
                if let Some(left) = self.agy_ready_after_reads {
                    let pane = command.argv[3].clone();
                    if left > 0 {
                        self.agy_ready_after_reads = Some(left - 1);
                    } else {
                        self.agy_ready_after_reads = None;
                        self.edit(|state| {
                            state["text"][&pane] = json!(AGY_IDLE);
                        });
                    }
                }
                if let Some(left) = self.trust_clears_after_reads {
                    let pane = command.argv[3].clone();
                    let state: Value =
                        serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
                    let showing = state["text"][&pane].as_str().is_some_and(|text| {
                        ["claude", "codex", "grok"]
                            .iter()
                            .any(|kind| start_screen(text, kind).is_some())
                    });
                    if showing && left > 0 {
                        self.trust_clears_after_reads = Some(left - 1);
                    } else if showing {
                        self.trust_clears_after_reads = None;
                        if self.trust_clear_repeats > 0 {
                            self.trust_clear_repeats -= 1;
                            self.trust_clears_after_reads = Some(1);
                        }
                        self.edit(|state| {
                            if let Some(agent) = state["agents"]
                                .as_array_mut()
                                .unwrap()
                                .iter_mut()
                                .find(|a| a["pane_id"] == pane)
                            {
                                let seq = agent["state_change_seq"].as_u64().unwrap_or(0) + 1;
                                agent["state_change_seq"] = json!(seq);
                                agent["agent_status"] = json!("idle");
                                let ready = format!(
                                    "Ready >\n{} \n",
                                    composer_marker(agent["agent"].as_str().unwrap())
                                );
                                state["text"][&pane] = json!(ready);
                            }
                        });
                    }
                }
            }
            if action == "start" && self.start_failures > 0 {
                self.start_failures -= 1;
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 1,
                    stdout: String::new(),
                    stderr: "pane is not an available shell".into(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if self.fail == Some(action)
                || (action == "read" && self.prompted && self.fail_reads_after_prompt)
            {
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 1,
                    stdout: String::new(),
                    stderr: "injected failure".into(),
                    payload: None,
                    protocol_error: None,
                });
            }
            if action == "prompt" {
                // `self.prompted` is already set by the interception above;
                // only the real-delegate assertions remain here. A
                // `deliver_prompt_to` nudge/reprompt caller sends arbitrary
                // text with no brief path to check; only `dispatch`'s own
                // formatted brief-reading prompt names one in backticks.
                let prompt = &command.argv[4];
                if let Some(brief) = prompt.split('`').nth(1) {
                    assert_eq!(fs::read_to_string(brief).unwrap(), "scoped task\n");
                }
                assert!(!command.argv.iter().any(|a| a == "--wait"));
            }
            let result = if self.subprocess {
                let mut redirected = command.clone();
                redirected.argv[0] = self.script.to_string_lossy().into_owned();
                mv_herdr::run::run(&redirected, Some(timeout))?
            } else {
                fake_in_process_call(&self.state, command)
            };
            // Command-routed Codex fixtures are detected as Claude by
            // the backend; use the launched kind's composer for them.
            if let Some(kind) = self
                .composer_kind
                .filter(|_| matches!(action, "prompt" | "send-keys") && result.ok())
            {
                let pane = self.agent_pane(&command.argv[3]);
                self.edit(|state| {
                    if state["text"][&pane]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Task completed.\n"))
                    {
                        let marker = composer_marker(kind);
                        state["text"][&pane] = json!(format!("Task completed.\n{marker} \n"));
                    }
                });
            }
            if action == "split" {
                self.split_done = true;
            }
            if action == "start" || (command.argv[1] == "agent" && action == "rename") {
                let trust = self.trust;
                let blank = action == "start" && self.blank_starts > 0;
                self.blank_starts -= usize::from(blank);
                let entryless = action == "start" && self.entryless_starts > 0;
                self.entryless_starts -= usize::from(entryless);
                let unreadable = self.unreadable || blank;
                let banner = self.banner;
                let never_ready = self.never_ready;
                let agy_starting = self.agy_ready_after_reads.is_some();
                let composer_kind = self.composer_kind;
                self.edit(|state| {
                    let agent = state["agents"].as_array_mut().unwrap().last_mut().unwrap();
                    let pane = agent["pane_id"].as_str().unwrap().to_owned();
                    if never_ready {
                        agent["agent_status"] = json!("working");
                    }
                    let ready = format!(
                        "Ready >\n{} \n",
                        composer_marker(
                            composer_kind.unwrap_or_else(|| agent["agent"].as_str().unwrap())
                        )
                    );
                    state["text"][pane] = json!(if trust {
                        "Do you trust the files in this folder?"
                    } else if unreadable {
                        ""
                    } else if agy_starting {
                        "Starting Antigravity..."
                    } else {
                        banner.unwrap_or(&ready)
                    });
                    if entryless {
                        state["agents"].as_array_mut().unwrap().pop();
                    }
                });
            }
            if action == "start" && self.start_not_ready {
                return Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 1,
                    stdout: String::new(),
                    stderr:
                        json!({"error": {"code": self.start_error_code, "message": "startup dialog"}})
                            .to_string(),
                    payload: None,
                    protocol_error: None,
                });
            }
            Ok(result)
        }
    }

    // --- Fake's in-process backend (card `20261117-b-29aedd`) --------------
    //
    // The command/response shapes `fake-herdr`'s own `State::execute`
    // produces (crates/mv-herdr/src/bin/fake-herdr.rs), computed directly
    // against the shared on-disk JSON state instead of spawning that
    // binary as a subprocess for every call — the dominant cost of this
    // module's test suite. `pane layout` is never implemented by
    // `fake-herdr` either (confirmed by reading it: no such arm exists),
    // so every dispatch through `fixture()`'s `Fake` already takes
    // `Placement::Split(None, "right")` and never reaches `pane resize`
    // (dispatch never calls `tab create` at all); only the actions below
    // are ever exercised here.
    // `Shape::record`/`Shape::envelope`/`pre_rename_agent` are reused
    // directly from `mv_herdr::shapes` so record defaults, template
    // fields, and shape validation stay identical to the real fake.

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().expect("literal object").clone()
    }

    /// Field-for-field what `fake-herdr`'s own `State::default()` writes
    /// on its first mutating call.
    fn default_fake_state() -> Value {
        json!({
            "workspaces": Shape::Workspace.records(),
            "panes": Shape::Pane.records(),
            "agents": Shape::Agent.records(),
            "tabs": Shape::Tab.records(),
            "next_pane": 100,
            "next_workspace": 100,
            "sequence": 5000,
            "text": {},
            "pending_text": [],
            "pending_prompts": {},
        })
    }

    fn load_fake_state(path: &Path) -> Value {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(default_fake_state)
    }

    fn save_fake_state(path: &Path, state: &Value) {
        fs::write(path, serde_json::to_vec(state).unwrap()).unwrap();
    }

    fn fake_pane_index(state: &Value, id: &str) -> Option<usize> {
        state["panes"]
            .as_array()
            .unwrap()
            .iter()
            .position(|p| p["pane_id"] == id)
    }

    fn fake_agent_index(state: &Value, name: &str) -> Option<usize> {
        state["agents"]
            .as_array()
            .unwrap()
            .iter()
            .position(|a| a["name"] == name || a["pane_id"] == name)
    }

    fn fake_err(argv: &[String], message: impl Into<String>) -> CommandResult {
        CommandResult {
            argv: argv.to_vec(),
            returncode: 1,
            stdout: String::new(),
            stderr: json!({"error": {"code": "fake_herdr_error", "message": message.into()}})
                .to_string(),
            payload: None,
            protocol_error: None,
        }
    }

    fn fake_ok_json(argv: &[String], group: &str, action: &str, fields: Value) -> CommandResult {
        let mut result = object(fields);
        result.insert("type".into(), json!(format!("{group}_{action}")));
        CommandResult {
            argv: argv.to_vec(),
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
            payload: Some(json!({"id": format!("cli:{group}:{action}"), "result": result})),
            protocol_error: None,
        }
    }

    fn fake_ok_text(argv: &[String], text: impl Into<String>) -> CommandResult {
        CommandResult {
            argv: argv.to_vec(),
            returncode: 0,
            stdout: text.into(),
            stderr: String::new(),
            payload: None,
            protocol_error: None,
        }
    }

    /// Mirrors `fake-herdr`'s `classify_command_route`: a command-routed
    /// (vendor-CLI wrapper) script gets a nameless, `agent_status:
    /// "unknown"` stub agent that a later `agent rename` claims; the
    /// non-command dispatch's own `cd ...`/`cd ... && unset ...` script
    /// never does.
    fn fake_classify_command_route(state: &mut Value, pane_index: usize, script: &str) {
        let status = match script.split_once("&& ") {
            Some((_, rest)) if !rest.starts_with("unset ") => "unknown",
            Some(_) => return,
            None if !script.starts_with("cd ") => "idle",
            None => return,
        };
        let pane = state["panes"][pane_index].clone();
        let pane_id = pane["pane_id"].as_str().unwrap().to_owned();
        if fake_agent_index(state, &pane_id).is_some() {
            return;
        }
        let sequence = state["sequence"].as_u64().unwrap() + 1;
        state["sequence"] = json!(sequence);
        let agent = pre_rename_agent(object(json!({
            "pane_id": pane_id, "agent_status": status,
            "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
            "cwd": pane["cwd"], "foreground_cwd": pane["foreground_cwd"],
            "focused": pane["focused"], "terminal_id": pane["terminal_id"],
            "state_change_seq": sequence,
        })))
        .expect("fixture agent override must match the Herdr agent shape");
        state["agents"].as_array_mut().unwrap().push(agent);
    }

    /// Mirrors `fake-herdr`'s `brief_path`: the first backtick- or
    /// whitespace-delimited token naming an existing `brief.md`.
    fn fake_brief_path(prompt: &str) -> Option<PathBuf> {
        prompt
            .split('`')
            .chain(prompt.split_whitespace())
            .find_map(|token| {
                let path = Path::new(token.trim_end_matches(['.', ',']).trim_matches(['"', '\'']));
                (path.file_name().is_some_and(|name| name == "brief.md") && path.is_file())
                    .then(|| path.to_owned())
            })
    }

    /// Mirrors `fake-herdr`'s `complete_prompt`: settles the agent at
    /// `done`, advances its sequence, and — only when `prompt` names an
    /// existing `brief.md` — writes the sibling `result.md`/`status` a
    /// real dispatch's own prompt text would have the agent write.
    fn fake_complete_prompt(state: &mut Value, index: usize, prompt: &str) -> Value {
        if let Some(brief) = fake_brief_path(prompt) {
            if let Some(parent) = brief.parent() {
                let _ = fs::write(
                    parent.join("result.md"),
                    "# Fake Herdr result\n\nTask completed.\n",
                );
                let _ = fs::write(parent.join("status"), "done\n");
            }
        }
        let sequence = state["sequence"].as_u64().unwrap() + 1;
        state["sequence"] = json!(sequence);
        state["agents"][index]["agent_status"] = json!("done");
        state["agents"][index]["state_change_seq"] = json!(sequence);
        state["agents"][index]["completion_seq"] = json!(sequence);
        let pane_id = state["agents"][index]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let kind = state["agents"][index]["agent"].as_str().unwrap();
        state["text"][&pane_id] = json!(format!("Task completed.\n{} \n", composer_marker(kind)));
        if let Some(pane_index) = fake_pane_index(state, &pane_id) {
            state["panes"][pane_index]["agent_status"] = json!("done");
        }
        state["agents"][index].clone()
    }

    /// `Fake`'s default [`Herdr::call`] backend: every action it does not
    /// itself intercept, computed in-process against `state` instead of
    /// through the real `fake-herdr` subprocess. Assumes (as every
    /// fixture name, pane id, and prompt text in this module's tests
    /// does) that no positional value looks like a flag, so each
    /// command's own argv positions (established by `mv_herdr::argv`'s
    /// non-flag-name branch) can be read directly rather than reparsed.
    fn fake_in_process_call(state_path: &Path, command: &HerdrCommand) -> CommandResult {
        let argv = &command.argv;
        let group = argv[1].as_str();
        let action = argv[2].as_str();
        let mut state = load_fake_state(state_path);
        let result = match (group, action) {
            ("pane", "split") => {
                let mut pane_opt = None;
                let mut focus = false;
                let mut cwd = String::new();
                let mut i = 3;
                while i < argv.len() {
                    match argv[i].as_str() {
                        "--pane" => {
                            pane_opt = Some(argv[i + 1].clone());
                            i += 2;
                        }
                        "--current" => i += 1,
                        "--direction" => i += 2,
                        "--cwd" => {
                            cwd = argv[i + 1].clone();
                            i += 2;
                        }
                        "--env" => i += 2,
                        "--focus" => {
                            focus = true;
                            i += 1;
                        }
                        "--no-focus" => i += 1,
                        _ => i += 1,
                    }
                }
                let parent_index = match &pane_opt {
                    Some(id) => fake_pane_index(&state, id),
                    None => {
                        let panes = state["panes"].as_array().unwrap();
                        panes
                            .iter()
                            .position(|p| p["focused"] == true)
                            .or(if panes.is_empty() { None } else { Some(0) })
                    }
                };
                let Some(parent_index) = parent_index else {
                    return fake_err(argv, "no current pane");
                };
                let parent = state["panes"][parent_index].clone();
                let workspace = parent["workspace_id"].as_str().unwrap().to_owned();
                let mut next_pane = state["next_pane"].as_u64().unwrap();
                let mut id;
                loop {
                    id = format!("{workspace}:p{next_pane}");
                    next_pane += 1;
                    if fake_pane_index(&state, &id).is_none() {
                        break;
                    }
                }
                state["next_pane"] = json!(next_pane);
                let pane = Shape::Pane
                    .record(object(json!({
                        "pane_id": id, "workspace_id": workspace, "tab_id": parent["tab_id"],
                        "cwd": cwd, "focused": focus,
                        "agent_status": "unknown", "revision": 0, "terminal_id": format!("fake-{id}"),
                    })))
                    .expect("fixture pane override must match the Herdr pane shape");
                if focus {
                    for existing in state["panes"].as_array_mut().unwrap() {
                        existing["focused"] = json!(false);
                    }
                }
                state["panes"].as_array_mut().unwrap().push(pane.clone());
                fake_ok_json(argv, "pane", "split", json!({"pane": pane}))
            }
            ("pane", "list") => {
                let panes = state["panes"].clone();
                fake_ok_json(argv, "pane", "list", json!({"panes": panes}))
            }
            ("pane", "get") => {
                let id = &argv[3];
                match fake_pane_index(&state, id) {
                    Some(i) => {
                        fake_ok_json(argv, "pane", "get", json!({"pane": state["panes"][i]}))
                    }
                    None => fake_err(argv, format!("pane not found: {id}")),
                }
            }
            ("pane", "rename") => {
                let (id, label) = (&argv[3], &argv[4]);
                match fake_pane_index(&state, id) {
                    Some(i) => {
                        state["panes"][i]["label"] = json!(label);
                        fake_ok_text(argv, "")
                    }
                    None => fake_err(argv, format!("pane not found: {id}")),
                }
            }
            ("pane", "close") => {
                let id = &argv[3];
                match fake_pane_index(&state, id) {
                    Some(i) => {
                        state["panes"].as_array_mut().unwrap().remove(i);
                        state["agents"]
                            .as_array_mut()
                            .unwrap()
                            .retain(|a| a["pane_id"] != *id);
                        state["text"].as_object_mut().unwrap().remove(id);
                        fake_ok_text(argv, "")
                    }
                    None => fake_err(argv, format!("pane not found: {id}")),
                }
            }
            ("pane", "run") => {
                let (id, script) = (&argv[3], &argv[4]);
                match fake_pane_index(&state, id) {
                    Some(i) => {
                        fake_classify_command_route(&mut state, i, script);
                        fake_ok_text(argv, "")
                    }
                    None => fake_err(argv, format!("pane not found: {id}")),
                }
            }
            ("pane", "read") => {
                let id = &argv[3];
                match fake_pane_index(&state, id) {
                    Some(_) => {
                        let text = state["text"]
                            .get(id)
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        fake_ok_text(argv, text)
                    }
                    None => fake_err(argv, format!("pane not found: {id}")),
                }
            }
            ("agent", "start") => {
                let name = argv[3].clone();
                let mut kind = String::new();
                let mut pane_id = String::new();
                let mut i = 4;
                while i < argv.len() {
                    match argv[i].as_str() {
                        "--kind" => {
                            kind = argv[i + 1].clone();
                            i += 2;
                        }
                        "--pane" => {
                            pane_id = argv[i + 1].clone();
                            i += 2;
                        }
                        "--timeout" => i += 2,
                        _ => break,
                    }
                }
                if state["agents"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["name"] == name || a["pane_id"] == pane_id)
                {
                    fake_err(argv, format!("agent name or pane already occupied: {name}"))
                } else if let Some(pane_index) = fake_pane_index(&state, &pane_id) {
                    let sequence = state["sequence"].as_u64().unwrap() + 1;
                    state["sequence"] = json!(sequence);
                    state["panes"][pane_index]["agent"] = json!(kind);
                    state["panes"][pane_index]["agent_status"] = json!("idle");
                    state["text"][&pane_id] =
                        json!(format!("Ready >\n{} \n", composer_marker(&kind)));
                    let pane = state["panes"][pane_index].clone();
                    let agent = Shape::Agent
                        .record(object(json!({
                            "name": name, "agent": kind, "agent_status": "idle", "pane_id": pane_id,
                            "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
                            "cwd": pane["cwd"], "foreground_cwd": pane["foreground_cwd"],
                            "focused": pane["focused"], "terminal_id": pane["terminal_id"],
                            "state_change_seq": sequence,
                        })))
                        .expect("fixture agent override must match the Herdr agent shape");
                    state["agents"].as_array_mut().unwrap().push(agent.clone());
                    fake_ok_json(argv, "agent", "start", json!({"agent": agent}))
                } else {
                    fake_err(argv, format!("pane not found: {pane_id}"))
                }
            }
            ("agent", "rename") => {
                let (target, name) = (argv[3].clone(), argv[4].clone());
                if state["agents"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["name"] == name)
                {
                    fake_err(argv, format!("agent already exists: {name}"))
                } else if let Some(index) = fake_agent_index(&state, &target) {
                    state["agents"][index]["name"] = json!(name);
                    state["agents"][index]["agent_status"] = json!("idle");
                    let pane_id = state["agents"][index]["pane_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    if let Some(pane_index) = fake_pane_index(&state, &pane_id) {
                        state["panes"][pane_index]["agent_status"] = json!("idle");
                    }
                    let kind = state["agents"][index]["agent"].as_str().unwrap();
                    state["text"][&pane_id] =
                        json!(format!("Ready >\n{} \n", composer_marker(kind)));
                    fake_ok_text(argv, "")
                } else {
                    // Command-routed accounts run a wrapper in a pane, then
                    // rename it: `target` is the pane id `fake-herdr` never
                    // classified.
                    let start_argv = vec![
                        argv[0].clone(),
                        "agent".into(),
                        "start".into(),
                        name,
                        "--kind".into(),
                        "claude".into(),
                        "--pane".into(),
                        target,
                    ];
                    save_fake_state(state_path, &state);
                    let start = fake_in_process_call(
                        state_path,
                        &HerdrCommand {
                            argv: start_argv,
                            ..command.clone()
                        },
                    );
                    return if start.ok() {
                        fake_ok_text(argv, "")
                    } else {
                        start
                    };
                }
            }
            ("agent", "get") => {
                let name = &argv[3];
                match fake_agent_index(&state, name) {
                    Some(i) => {
                        fake_ok_json(argv, "agent", "get", json!({"agent": state["agents"][i]}))
                    }
                    None => fake_err(argv, format!("agent not found: {name}")),
                }
            }
            ("agent", "list") => {
                let agents = state["agents"].clone();
                fake_ok_json(argv, "agent", "list", json!({"agents": agents}))
            }
            ("agent", "prompt") => {
                let (name, text) = (argv[3].clone(), argv[4].clone());
                match fake_agent_index(&state, &name) {
                    Some(_) if text.is_empty() => fake_err(argv, "agent prompt must not be empty"),
                    Some(index) => {
                        let agent = fake_complete_prompt(&mut state, index, &text);
                        fake_ok_json(argv, "agent", "prompt", json!({"agent": agent}))
                    }
                    None => fake_err(argv, format!("agent not found: {name}")),
                }
            }
            ("agent", "send-keys") => {
                let name = &argv[3];
                match fake_agent_index(&state, name) {
                    Some(index) => {
                        let pane_id = state["agents"][index]["pane_id"]
                            .as_str()
                            .unwrap()
                            .to_owned();
                        let pending = state["pending_prompts"]
                            .as_object_mut()
                            .unwrap()
                            .remove(&pane_id);
                        match pending.and_then(|v| v.as_str().map(str::to_owned)) {
                            Some(prompt) => {
                                let agent = fake_complete_prompt(&mut state, index, &prompt);
                                fake_ok_json(argv, "agent", "send-keys", json!({"agent": agent}))
                            }
                            None => fake_ok_text(argv, ""),
                        }
                    }
                    None => fake_err(argv, format!("agent not found: {name}")),
                }
            }
            _ => fake_err(argv, format!("unsupported command: {group} {action}")),
        };
        save_fake_state(state_path, &state);
        result
    }

    fn fixture() -> (Sandbox, Store, Fake) {
        fixture_in(Sandbox::new())
    }

    fn fixture_in(sandbox: Sandbox) -> (Sandbox, Store, Fake) {
        let locks = Arc::new(AtomicU8::new(0));
        let state = sandbox.0.join("herdr.json");
        let script = sandbox.0.join("isolated-herdr");
        let config = sandbox.0.join("config");
        let runtime = sandbox.0.join("runtime");
        fs::create_dir(&config).unwrap();
        fs::create_dir(&runtime).unwrap();
        // The wrapper exports isolated state/HOME for the real fake executable.
        // Process-global environment is never changed by parallel unit tests.
        crate::usage::test_scripts::write_script(&script, format!("#!/bin/sh\nexport HERDR_BIN_PATH={}\nexport MV_FAKE_HERDR_STATE={}\nexport HOME={}\nexport HERDR_PLUGIN_CONFIG_DIR={}\nexport HERDR_PLUGIN_STATE_DIR={}\nexec {} \"$@\"\n",
            quote(&fake_binary().to_string_lossy()), quote(&state.to_string_lossy()), quote(&sandbox.0.to_string_lossy()),
            quote(&config.to_string_lossy()), quote(&runtime.to_string_lossy()), quote(&fake_binary().to_string_lossy())), 0o700);
        let cwd = sandbox.0.join("writer's lane");
        let launch = PreparedLaunch {
            project_root: sandbox.0.clone(),
            project: "sandbox".into(),
            cwd: cwd.clone(),
            task_id: "20261102-builder-abcdef".into(),
            agent_name: "example-builder".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "test-model".into(),
            seat: "test-seat".into(),
            brief: "scoped task\n".into(),
            native_args: argv::native_args("test-model", "codex", Some("high"), &cwd),
            environment: vec![
                ("CODEX_HOME".into(), config.to_string_lossy().into_owned()),
                (
                    "MULTIVERSE_STATE_DIR".into(),
                    runtime.to_string_lossy().into_owned(),
                ),
                (
                    "HERDR_BIN_PATH".into(),
                    script.to_string_lossy().into_owned(),
                ),
            ],
            clear_auth: vec!["OPENAI_API_KEY".into()],
            command: None,
        };
        let store = Store {
            launch,
            lane_env_file: None,
            reader_sandbox: None,
            ssh_guard: None,
            lane_env_released: 0,
            tentative: true,
            lane_stands: true,
            prepare_failed: false,
            prepared_under_fleet: Vec::new(),
            created_lane: false,
            trust: None,
            hub_root: Ok(None),
            locks: locks.clone(),
            released: 0,
            setup_failed: false,
            release_failed: false,
            routing_failed: false,
            taken: HashSet::new(),
            warnings: Vec::new(),
            admission_failed: false,
            halt_failed: false,
            keep_on_failure: true,
            // Zero by default so a persistently-failing `agent start` fails
            // fast instead of spinning for Python's real 5-second budget;
            // a test exercising the retry itself overrides this upward.
            shell_retry: Duration::ZERO,
            // Off unless a test is about the start-screen extension.
            screen_wait: Duration::ZERO,
            always_agent_start: true,
            dispatched: Vec::new(),
            launch_ids: Vec::new(),
            started: Vec::new(),
            panes: Vec::new(),
            panes_fails: false,
            failed_to_start: Vec::new(),
            failed_to_start_fails: false,
            trips: Vec::new(),
            trip_fails: false,
            notes: Vec::new(),
            signal: Arc::new(AtomicUsize::new(0)),
            holds_released: 0,
            holding: false,
            interrupt_setup: false,
            interrupt_started: false,
        };
        let fake = Fake {
            script,
            state,
            locks,
            subprocess: false,
            calls: Vec::new(),
            fleet_held: Vec::new(),
            fail: None,
            trust: false,
            unreadable: false,
            fail_reads_after_prompt: false,
            prompted: false,
            stalled_prompts: 0,
            start_not_ready: false,
            start_error_code: "agent_not_ready",
            never_ready: false,
            ready_after_lists: None,
            start_failures: 0,
            blank_starts: 0,
            entryless_starts: 0,
            command_route: false,
            claude_detect_delay: 0,
            split_done: false,
            detected_once: false,
            banner: None,
            stuck_pastes: 0,
            stuck_composer_text: None,
            composer_kind: None,
            enter_submits: true,
            enter_error: None,
            leave_scrollback_ghost: false,
            leave_scrollback_ghost_echo: false,
            dialog_after_paste: None,
            dialog_after_paste_repeats: 0,
            trust_clears_after_reads: None,
            trust_clear_repeats: 0,
            second_get_override: None,
            gets_since_prompt: 0,
            agy_ready_after_reads: None,
            drop_prompts: 0,
            agy_menu_after_prompt: None,
            agy_menu_echoes_brief: false,
            agy_menu_reads: None,
            observe_on_pane_close: None,
            seen_at_pane_close: Vec::new(),
        };
        (sandbox, store, fake)
    }
    fn timing() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        }
    }

    #[test]
    fn lane_env_accepted_values_reach_the_agent_literally_in_an_empty_environment() {
        let (_sandbox, store, _fake) = fixture();
        let values = [
            "",
            "=",
            ":",
            "/",
            "%",
            "+",
            ",",
            "@",
            "-",
            ".",
            "_",
            "abcXYZ019",
            "https://example.invalid/a:b@c",
            "a=b:/%+,@-._",
        ];
        fs::create_dir_all(task_dir(&store.launch)).unwrap();
        let env_path = store.launch.project_root.join("lane's environment.env");
        let contents: String = values
            .iter()
            .enumerate()
            .map(|(i, value)| format!("VALUE_{i}={value}\n"))
            .collect();
        fs::write(&env_path, &contents).unwrap();
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
        let file = File::open(&env_path).unwrap();
        use std::os::unix::fs::MetadataExt;
        let uid = file.metadata().unwrap().uid();
        assert_eq!(
            mv_config::lane_env::validate(&env_path, file, uid)
                .unwrap()
                .len(),
            values.len()
        );
        let references = (0..values.len())
            .map(|i| format!("\"$VALUE_{i}\""))
            .collect::<Vec<_>>()
            .join(" ");
        let native = vec!["-c".into(), format!("printf '%s\\0' {references}")];
        let expected: Vec<u8> = values
            .iter()
            .flat_map(|value| value.bytes().chain([0]))
            .collect();
        let line =
            command_launch_line_with_env(&store.launch.cwd, "/bin/sh", &native, Some(&env_path))
                .unwrap();
        assert!(!line.contains("https://example.invalid"));
        let script = write_launch_script(&store.launch, &line).unwrap();
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .arg(&script)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, expected);

        // Herdr's agent-start route first runs this setup in the pane shell.
        // A child must inherit exactly the same literal values there too.
        let setup = environment_setup_line(
            &format!("cd {}", quote(&store.launch.cwd.to_string_lossy())),
            &["MULTIVERSE_NEXUS_TOKEN"],
            Some(&env_path),
        );
        let fallback = format!("{setup} && /bin/sh -c {}", quote(&native[1]));
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .args(["-c", &fallback])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, expected);
    }

    #[test]
    fn lane_env_launch_requires_a_readable_successfully_sourced_snapshot() {
        let (_sandbox, store, _fake) = fixture();
        fs::create_dir_all(&store.launch.cwd).unwrap();
        let path = store.launch.project_root.join("lane's snapshot.env");
        let marker = store.launch.project_root.join("agent-ran");
        let agent = format!(
            "printf '%s' \"$TOKEN\"; : > {}",
            quote(&marker.to_string_lossy())
        );
        let command = command_launch_line_with_env(
            &store.launch.cwd,
            "/bin/sh",
            &["-c".into(), agent.clone()],
            Some(&path),
        )
        .unwrap();
        let setup = environment_setup_line(
            &format!("cd {}", quote(&store.launch.cwd.to_string_lossy())),
            &["MULTIVERSE_NEXUS_TOKEN"],
            Some(&path),
        );
        let agent_start = format!(
            "{setup} && case $- in *a*) exit 97;; esac && /bin/sh -c {}",
            quote(&agent)
        );
        for shell in ["/bin/sh", "dash"] {
            for line in [&command, &agent_start] {
                fs::write(&path, "TOKEN=validated-value\n").unwrap();
                let output = match std::process::Command::new(shell)
                    .env_clear()
                    .args(["-c", line])
                    .output()
                {
                    Err(error)
                        if shell == "dash" && error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        eprintln!("dash unavailable; /bin/sh is still required");
                        break;
                    }
                    result => result.unwrap(),
                };
                assert!(output.status.success(), "{shell}: {output:?}");
                assert!(output.stderr.is_empty(), "{shell}: {output:?}");
                assert_eq!(output.stdout, b"validated-value", "{shell}");
                assert!(marker.exists(), "{shell}: agent did not run");
                fs::remove_file(&marker).unwrap();

                for failure in ["source error", "missing", "unreadable"] {
                    match failure {
                        "missing" => fs::remove_file(&path).unwrap(),
                        "unreadable" => {
                            fs::write(&path, "TOKEN=validated-value\n").unwrap();
                            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
                            // Root can still read a mode-000 file.
                            if File::open(&path).is_ok() {
                                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                                    .unwrap();
                                continue;
                            }
                        }
                        _ => fs::write(&path, "TOKEN=validated-value\nfalse\n").unwrap(),
                    }
                    let output = std::process::Command::new(shell)
                        .env_clear()
                        .args(["-c", line])
                        .output()
                        .unwrap();
                    if path.exists() {
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    assert!(!output.status.success(), "{shell}, {failure}: {output:?}");
                    assert!(output.stdout.is_empty(), "{shell}, {failure}: {output:?}");
                    assert!(!marker.exists(), "{shell}, {failure}: agent ran");
                    assert_eq!(
                        output.stderr, b"multiverse: cannot source lane environment snapshot\n",
                        "{shell}, {failure}"
                    );
                }
            }
        }
    }

    #[test]
    fn lane_env_absent_keeps_launch_text_byte_identical() {
        assert_eq!(
            environment_setup_line("cd '/project'", &["MULTIVERSE_NEXUS_TOKEN"], None),
            "cd '/project' && unset MULTIVERSE_NEXUS_TOKEN"
        );
        assert_eq!(
            command_launch_line_with_env(
                Path::new("/project"),
                "wrapper --flag",
                &["two words".into()],
                None,
            )
            .unwrap(),
            "cd '/project' && unset MULTIVERSE_NEXUS_TOKEN && 'wrapper' '--flag' 'two words'"
        );
    }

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

    /// Critic finding 11: a pre-existing `.multiverse`/`tasks` (the shared
    /// checkout a reader dispatch runs in, or any lane dispatched into
    /// before this fix landed) must still end up `0o700`, not just a
    /// freshly created one — Python always `chmod`s both, whether or not
    /// it created them.
    #[test]
    fn a_pre_existing_state_dir_is_tightened_to_0700() {
        let (_sandbox, mut store, mut fake) = fixture();
        let state = store.launch.cwd.join(".multiverse");
        let tasks = state.join("tasks");
        fs::create_dir_all(&tasks).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&tasks, fs::Permissions::from_mode(0o755)).unwrap();

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        for path in [&state, &tasks] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700,
                "{path:?} must be tightened to 0o700 even though it already existed"
            );
        }
    }

    /// Card `20261102-b-07fc14`: a writer lane's own gitdir is outside
    /// Codex's automatic workspace allow-list, so `codex_worktree_
    /// permissions`'s `-c permissions.fleet.filesystem=...` override must
    /// reach the real `agent start` call, computed only once the worktree
    /// `prepare` created actually exists.
    #[test]
    fn codex_worktree_permissions_native_arg_is_appended_for_a_real_writer_lane() {
        let (_sandbox, mut store, mut fake) = fixture();
        let project_root = store.launch.project_root.clone();
        let lane = store.launch.cwd.clone();
        let git = |dir: &Path, args: &[&str]| {
            let output = mv_state::worktrees::test_support::git()
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&project_root, &["init", "-q"]);
        git(
            &project_root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
        git(
            &project_root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "multiverse/example-builder",
                lane.to_str().unwrap(),
            ],
        );

        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        let tail = &start[boundary + 1..];
        assert!(
            tail.windows(2)
                .any(|w| w[0] == "-c" && w[1].starts_with("permissions.fleet.filesystem=")),
            "{tail:?}"
        );
        // Card `20261122-b-4971ad`: the profile `default_permissions`
        // selects must be defined on the same launch, with its read
        // boundary — `native_args` names it, this override defines it.
        assert!(
            tail.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "default_permissions=\"fleet\""),
            "{tail:?}"
        );
        assert!(
            tail.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "permissions.fleet.extends=\":workspace\""),
            "{tail:?}"
        );
        assert!(
            !tail.iter().any(|arg| arg == "--sandbox" || arg == "-s"),
            "{tail:?}"
        );
        // The returned `Dispatched::launch` is the same mutated `launch`
        // `agent start` was actually called with, so it carries the
        // override too — unlike the earlier `record_dispatch` snapshot,
        // taken before this override is computed and so never sees it.
        assert_eq!(tail, task.launch.native_args.as_slice());
    }

    /// Card `20261204-b-50ab0a`: an `--into` dispatch's new task id is
    /// not the target lane's worktree or branch. The rendered fleet
    /// profile still grants that lane's gitdir and checked-out branch
    /// ref, and denies a sibling lane's gitdir. Fake Herdr only.
    #[test]
    fn into_dispatch_codex_profile_grants_the_target_lane_git_paths() {
        let (_sandbox, mut store, mut fake) = fixture();
        let project_root = store.launch.project_root.clone();
        let owner = "20261102-builder-owner01";
        let sibling = "20261102-builder-other01";
        let worktrees = project_root.join(".multiverse").join("worktrees");
        let lane = worktrees.join(owner);
        store.launch.cwd = lane.clone();
        store.launch.native_args = argv::native_args("test-model", "codex", Some("high"), &lane);
        assert_ne!(store.launch.task_id, owner);

        let git = |dir: &Path, args: &[&str]| {
            let output = mv_state::worktrees::test_support::git()
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&project_root, &["init", "-q"]);
        git(
            &project_root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
        for (name, dest) in [(owner, &lane), (sibling, &worktrees.join(sibling))] {
            git(
                &project_root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("multiverse/{name}"),
                    dest.to_str().unwrap(),
                ],
            );
        }

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        let tail = &start[boundary + 1..];
        let table = tail
            .windows(2)
            .find(|w| w[0] == "-c" && w[1].starts_with("permissions.fleet.filesystem="))
            .map(|w| w[1].as_str())
            .unwrap_or_else(|| panic!("missing filesystem table in {tail:?}"));

        let common = project_root.canonicalize().unwrap().join(".git");
        let own_gitdir = common.join("worktrees").join(owner);
        let other_gitdir = common.join("worktrees").join(sibling);
        let own_ref = common.join("refs/heads/multiverse").join(owner);
        let other_ref = common.join("refs/heads/multiverse").join(sibling);
        let new_id_ref = common
            .join("refs/heads/multiverse")
            .join(&store.launch.task_id);
        assert!(
            table.contains(&format!("\"{}\"=\"write\"", own_gitdir.display())),
            "{table}"
        );
        assert!(
            table.contains(&format!("\"{}\"=\"write\"", own_ref.display())),
            "{table}"
        );
        assert!(
            table.contains(&format!("\"{}\"=\"deny\"", other_gitdir.display())),
            "{table}"
        );
        assert!(
            !table.contains(&format!("\"{}\"=\"write\"", other_ref.display())),
            "{table}"
        );
        assert!(
            !table.contains(&format!("\"{}\"=\"write\"", new_id_ref.display())),
            "{table}"
        );
    }

    fn hub_resolution_fixture() -> (Sandbox, Store, PathBuf) {
        let (sandbox, mut store, _fake) = fixture();
        let config = sandbox.0.join("hub-config.toml");
        store.launch.cwd = store
            .launch
            .project_root
            .join(".multiverse/worktrees")
            .join(&store.launch.task_id);
        fs::create_dir_all(&store.launch.cwd).unwrap();
        store.launch.environment.extend([
            ("MULTIVERSE_CONFIG".into(), config.to_string_lossy().into()),
            (
                "HOME".into(),
                sandbox.0.join("home").to_string_lossy().into(),
            ),
        ]);
        (sandbox, store, config)
    }

    // Revert note: restoring ambient config lookup adds the hub warning to
    // the startup-failure fixture on a host with a populated HOME config.
    #[test]
    fn hub_default_fixture_dispatch_has_no_hub_warning() {
        let (_sandbox, mut store, mut fake) = fixture();
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    // Revert note: reloading launch.environment's MULTIVERSE_CONFIG reads
    // this conflicting, unresolved hub and breaks the no-warning assertion.
    #[test]
    fn hub_resolution_without_a_configured_hub_is_none_without_warnings() {
        let (sandbox, mut store, config) = hub_resolution_fixture();
        let loaded = mv_config::load::load_config_str("[projects]\n", &config).unwrap();
        assert_eq!(configured_hub_root(&loaded).unwrap(), None);
        fs::write(
            &config,
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                sandbox.0.join("missing-hub").to_str().unwrap()
            ),
        )
        .unwrap();
        for config_present in [true, false] {
            if !config_present {
                store
                    .launch
                    .environment
                    .retain(|(key, _)| key != "MULTIVERSE_CONFIG");
            }
            for kind in ["codex", "antigravity", "agy"] {
                let mut launch = store.launch.clone();
                launch.kind = kind.into();
                ensure_agy_trust(&mut store, &launch);
                apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
                assert!(store.warnings.is_empty(), "{kind}: {:?}", store.warnings);
            }
        }
    }

    // Revert note: ignoring the store's resolution error, reloading the
    // empty config file, or warning twice fails the exact one-warning check.
    #[test]
    fn hub_resolution_of_an_unresolvable_configured_hub_warns_once() {
        let (sandbox, mut store, config) = hub_resolution_fixture();
        fs::write(&config, "[projects]\n").unwrap();
        for content in [
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                sandbox.0.join("missing-hub").to_str().unwrap()
            ),
            "[projects.multiverse]\npath = \"<<PLACEHOLDER: hub root>>\"\n".into(),
        ] {
            let loaded = mv_config::load::load_config_str(&content, &config).unwrap();
            store.hub_root = configured_hub_root(&loaded);
            assert!(store.hub_root.is_err());
            for kind in ["codex", "antigravity", "agy"] {
                store.warnings.clear();
                let mut launch = store.launch.clone();
                launch.kind = kind.into();
                ensure_agy_trust(&mut store, &launch);
                apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
                assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
                assert!(store.warnings[0].starts_with("could not resolve hub mail root: "));
                assert!(store.warnings[0].ends_with("; granting no extra hub access"));
            }
        }
    }

    // Revert note: ignoring the supplied root (or rereading the conflicting
    // config on disk) drops the Codex mail grant and Antigravity allow rule.
    #[test]
    fn hub_root_from_loaded_dispatch_config_gets_mail_grants() {
        let (sandbox, mut store, config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        fs::create_dir(&hub).unwrap();
        let hub = hub.canonicalize().unwrap();
        let loaded = mv_config::load::load_config_str(
            &format!(
                "[projects.multiverse]\npath = {:?}\n",
                hub.to_str().unwrap()
            ),
            &config,
        )
        .unwrap();
        fs::write(&config, "[projects]\n").unwrap();
        store.hub_root = configured_hub_root(&loaded);
        assert_eq!(store.hub_root, Ok(Some(hub.clone())));
        let mail = hub.join(".multiverse/mail");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        let mut launch = store.launch.clone();
        apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
        let table = launch
            .native_args
            .iter()
            .find(|arg| arg.starts_with("permissions.fleet.filesystem="))
            .expect("Codex filesystem table");
        assert!(
            table.contains(&format!("\"{}\"=\"write\"", mail.display())),
            "{table}"
        );
        assert!(
            !table.contains(&format!(
                "\"{}\"=\"write\"",
                hub.join(".multiverse").display()
            )),
            "{table}"
        );
        assert!(
            mail.is_dir(),
            "the host must prepare the narrow mail directory"
        );
        for kind in ["antigravity", "agy"] {
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            let rule = Value::String(format!("write_file({})", mail.display()));
            assert!(doc["permissions"]["allow"]
                .as_array()
                .unwrap()
                .contains(&rule));
        }
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        fs::remove_dir_all(&hub).unwrap();
        assert!(configured_hub_root(&loaded).is_err());
    }

    // Revert note: granting mail/ after a permission-denied legacy fallback drops this warning and emits an inactive mail grant.
    #[test]
    fn legacy_hub_migration_fallback_warns_once_and_grants_no_mail_access() {
        use std::os::unix::fs::PermissionsExt;
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        let state = hub.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("routing.log"), b"legacy\n").unwrap();
        let lock = state.join("routing.log.lock");
        fs::write(&lock, b"").unwrap();
        let hub_root = hub.canonicalize().unwrap();
        store.hub_root = Ok(Some(hub_root.clone()));
        let expected_mail = hub_root.join(".multiverse").join("mail");
        let expected_lock = hub_root.join(".multiverse").join("routing.log.lock");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        for kind in ["codex", "antigravity", "agy"] {
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o400)).unwrap();
            // chmod 0o400 is the production "sandbox cannot open the legacy
            // lock" path (`is_sandbox_or_readonly_error` → `migrate_hub_mail`
            // returns Ok(legacy state_dir)). A directory or dangling symlink
            // at the lock fails open with EISDIR/ELOOP, which is a different
            // `prepare_dispatch_hub_mail` branch (host-migration tail).
            if OpenOptions::new().write(true).open(&lock).is_ok() {
                eprintln!(
                    "skipping legacy_hub_migration_fallback_warns_once_and_grants_no_mail_access: \
                     this process can still write routing.log.lock after chmod 0o400 \
                     (permission bits not enforced, e.g. uid 0)"
                );
                let _ = fs::set_permissions(&lock, fs::Permissions::from_mode(0o600));
                return;
            }
            store.warnings.clear();
            let mut launch = store.launch.clone();
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            let result = apply_codex_worktree_permissions(&mut store, &mut launch);
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
            result.unwrap();
            assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
            let warning = &store.warnings[0];
            assert!(
                warning.starts_with(&format!(
                    "could not prepare hub mail directory {}",
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(warning.contains("the live log remains in"), "{warning}");
            assert!(
                warning.contains("; granting no extra hub access; "),
                "{warning}"
            );
            assert!(
                warning.contains(&format!(
                    "fix permissions on {} or {}",
                    expected_lock.display(),
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(
                !warning.contains("until a non-sandboxed caller migrates"),
                "{warning}"
            );
            assert!(!state.join("mail").exists());
            assert!(!launch
                .native_args
                .iter()
                .any(|arg| arg.contains("/mail\"=\"write\"")));
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(doc["permissions"], json!({"deny": ["write_file(.env)"]}));
        }
    }

    // Revert note: bypassing preparation failures at either dispatch caller emits a mail grant or loses the warning.
    #[test]
    fn forked_hub_dispatch_warns_once_and_grants_no_mail_access() {
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        let mail = hub.join(".multiverse/mail");
        fs::create_dir_all(&mail).unwrap();
        fs::write(mail.join("routing.log"), b"migrated\n").unwrap();
        fs::write(hub.join(".multiverse/routing.log"), b"fork\n").unwrap();
        let hub_root = hub.canonicalize().unwrap();
        store.hub_root = Ok(Some(hub_root.clone()));
        let expected_mail = hub_root.join(".multiverse").join("mail");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        for kind in ["codex", "antigravity", "agy"] {
            store.warnings.clear();
            let mut launch = store.launch.clone();
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
            assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
            let warning = &store.warnings[0];
            assert!(
                warning.starts_with(&format!(
                    "could not prepare hub mail directory {}",
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(warning.contains("forked hub routing logs"), "{warning}");
            assert!(
                warning.contains("; granting no extra hub access; "),
                "{warning}"
            );
            assert!(
                warning.contains("stop old binaries and reconcile both logs"),
                "{warning}"
            );
            assert!(
                !warning.contains("until a non-sandboxed caller migrates"),
                "{warning}"
            );
            assert!(!launch
                .native_args
                .iter()
                .any(|arg| arg.contains(&format!("\"{}\"=\"write\"", expected_mail.display()))));
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(doc["permissions"], json!({"deny": ["write_file(.env)"]}));
        }
    }

    // Revert note: using the forked or fallback tail here hides a generic
    // prepare error behind the wrong remedy.
    #[test]
    fn hub_mail_prepare_error_warns_with_host_migration_tail() {
        use std::os::unix::fs::PermissionsExt;
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        let state = hub.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        let tomb = state.join("routing.log");
        fs::write(&tomb, b"").unwrap();
        fs::set_permissions(&tomb, fs::Permissions::from_mode(0o400)).unwrap();
        let hub_root = hub.canonicalize().unwrap();
        store.hub_root = Ok(Some(hub_root.clone()));
        let expected_mail = hub_root.join(".multiverse").join("mail");
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        for kind in ["codex", "antigravity", "agy"] {
            store.warnings.clear();
            let mut launch = store.launch.clone();
            launch.kind = kind.into();
            ensure_agy_trust(&mut store, &launch);
            apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
            assert_eq!(store.warnings.len(), 1, "{kind}: {:?}", store.warnings);
            let warning = &store.warnings[0];
            assert!(
                warning.starts_with(&format!(
                    "could not prepare hub mail directory {}",
                    expected_mail.display()
                )),
                "{warning}"
            );
            assert!(warning.contains("tombstone"), "{warning}");
            assert!(
                warning.contains("; granting no extra hub access; "),
                "{warning}"
            );
            assert!(
                warning.contains(
                    "the lane will not be able to mail home until a non-sandboxed caller migrates the hub"
                ),
                "{warning}"
            );
            assert!(!warning.contains("fix permissions on"), "{warning}");
            assert!(!launch
                .native_args
                .iter()
                .any(|arg| arg.contains(&format!("\"{}\"=\"write\"", expected_mail.display()))));
            let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            assert_eq!(doc["permissions"], json!({"deny": ["write_file(.env)"]}));
        }
    }

    // Revert note: skipping hub == project leaves its legacy log unmigrated and drops mail access for writer/reader Codex and Agy lanes.
    #[test]
    fn dispatch_into_hub_project_migrates_before_granting_mail() {
        for kind in ["codex", "antigravity", "agy"] {
            for reader in [false, true] {
                if reader && kind != "codex" {
                    continue;
                }
                let (sandbox, mut store, _config) = hub_resolution_fixture();
                let root = store.launch.project_root.canonicalize().unwrap();
                fs::write(root.join(".multiverse/routing.log"), b"legacy\n").unwrap();
                store.hub_root = Ok(Some(root.clone()));
                let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
                let mut launch = store.launch.clone();
                launch.kind = kind.into();
                if reader {
                    launch.cwd = root.clone();
                }
                ensure_agy_trust(&mut store, &launch);
                apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();
                let mail = root.join(".multiverse/mail");
                assert_eq!(fs::read(mail.join("routing.log")).unwrap(), b"legacy\n");
                assert!(fs::read(root.join(".multiverse/routing.log"))
                    .unwrap()
                    .is_empty());
                if kind == "codex" {
                    assert!(launch
                        .native_args
                        .iter()
                        .any(|arg| arg.contains(&format!("\"{}\"=\"write\"", mail.display()))));
                } else {
                    let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
                    assert_eq!(
                        doc["permissions"]["allow"],
                        json!([format!("write_file({})", mail.display())])
                    );
                }
                assert!(store.warnings.is_empty(), "{:?}", store.warnings);
            }
        }
    }

    // Revert note: discarding the malformed-policy warning or aborting the trust update breaks the dispatch warning/trust assertions.
    #[test]
    fn agy_malformed_hub_policy_warns_through_dispatch_and_keeps_lane_trust() {
        let (sandbox, mut store, _config) = hub_resolution_fixture();
        let hub = sandbox.0.join("hub");
        fs::create_dir(&hub).unwrap();
        store.hub_root = Ok(Some(hub.canonicalize().unwrap()));
        let root = store.launch.project_root.canonicalize().unwrap();
        let (settings, _) = seed_agy_settings(&sandbox, json!([root]));
        fs::write(
            &settings,
            serde_json::to_vec(
                &json!({"trustedWorkspaces": [root], "permissions": {"allow": false}}),
            )
            .unwrap(),
        )
        .unwrap();
        let mut launch = store.launch.clone();
        launch.kind = "agy".into();
        ensure_agy_trust(&mut store, &launch);
        let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        assert!(doc["trustedWorkspaces"]
            .as_array()
            .unwrap()
            .contains(&json!(launch.cwd.canonicalize().unwrap())));
        assert_eq!(doc["permissions"], json!({"allow": false}));
        assert_eq!(store.warnings.len(), 1);
        assert!(store.warnings[0].contains("malformed permissions/allow/ask/deny"));
    }

    /// Card `20261122-b-a8b112`: `native_args` always selects
    /// `default_permissions="fleet"`, but the filesystem table is `None`
    /// when `cwd` does not exist. Codex refuses an undefined profile, so
    /// apply must still define `fleet` via the extends override. Restoring
    /// the None branch to a no-op fails this test.
    #[test]
    fn a_missing_codex_cwd_still_defines_the_fleet_profile_native_args_selects() {
        let (sandbox, mut store, _fake) = fixture();
        let missing = sandbox.0.join("not-created-yet");
        let mut launch = PreparedLaunch {
            project_root: sandbox.0.clone(),
            project: "sandbox".into(),
            cwd: missing.clone(),
            task_id: "20261122-builder-a8b112".into(),
            agent_name: "example-builder".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "test-model".into(),
            seat: "test-seat".into(),
            brief: String::new(),
            native_args: argv::native_args("test-model", "codex", None, &missing),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };
        assert!(
            !missing.exists(),
            "this test is the None path: cwd must not exist"
        );
        apply_codex_worktree_permissions(&mut store, &mut launch).unwrap();

        let selected = launch
            .native_args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "default_permissions=\"fleet\"");
        let defined = launch
            .native_args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "permissions.fleet.extends=\":workspace\"");
        assert!(selected, "{:?}", launch.native_args);
        assert!(defined, "{:?}", launch.native_args);
        assert!(
            !launch
                .native_args
                .iter()
                .any(|a| a.starts_with("permissions.fleet.filesystem=")),
            "a missing cwd cannot describe a filesystem table: {:?}",
            launch.native_args
        );
        assert!(
            !launch
                .native_args
                .iter()
                .any(|a| a == "--sandbox" || a == "-s"),
            "{:?}",
            launch.native_args
        );
    }

    /// Card `20261117-b-249af1`: Codex has no flag that restricts what it
    /// can *read* on macOS, so the only enforceable mitigation is pinning
    /// its working root with `-C`/`--cd` to the lane `prepare` already
    /// created, rather than letting it inherit the pane's shell `cd`
    /// alone. Asserts against the argv `agent start` actually received,
    /// the same fake-herdr round trip as the permissions-override test
    /// above — proving the pin without ever invoking real Codex.
    #[test]
    fn codex_is_launched_with_its_worktree_pinned_as_the_root() {
        let (_sandbox, mut store, mut fake) = fixture();
        let lane = store.launch.cwd.clone();

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let start = &fake.called("agent", "start")[0].argv;
        let boundary = start.iter().position(|s| s == "--").unwrap();
        let tail = &start[boundary + 1..];
        let dash_c = tail
            .iter()
            .position(|s| s == "-C")
            .expect("a codex lane must pin its root with -C");
        assert_eq!(tail[dash_c + 1], lane.to_str().unwrap());
    }

    #[test]
    fn a_dispatched_brief_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (_sandbox, mut store, mut fake) = fixture();

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let brief = task_dir(&store.launch).join("brief.md");
        let mode = fs::metadata(&brief).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "brief.md mode was {mode:o}");
    }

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

    fn closed_panes(fake: &Fake) -> Vec<&str> {
        fake.called("pane", "close")
            .into_iter()
            .map(|call| call.argv[3].as_str())
            .collect()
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

    #[test]
    fn a_parked_prompt_is_named_by_kind_and_a_question_picker_is_always_a_picker() {
        let picker =
            include_str!("../../../tests/fixtures/sandbox-dialog/ask-user-question-menu.txt");
        let about_limits = picker.replace("ship first?", "ship after the usage limit resets?");
        for (kind, screen, expected) in [
            (
                "claude",
                include_str!(
                    "../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt"
                ),
                Some("permission dialog"),
            ),
            (
                "codex",
                include_str!(
                    "../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
                ),
                Some("permission dialog"),
            ),
            (
                "claude",
                include_str!("../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
                Some("trust dialog"),
            ),
            (
                "codex",
                include_str!("../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
                Some("update prompt"),
            ),
            (
                "claude",
                "Select login method:\n\n❯ 1. Claude account with subscription\n  \
                 2. Anthropic Console account\n",
                Some("login prompt"),
            ),
            ("codex", CODEX_TRUST, Some("trust dialog")),
            ("grok", GROK_TRUST, Some("trust dialog")),
            ("antigravity", AGY_TRUST, Some("trust dialog")),
            ("grok", GROK_APPROVAL, Some("permission dialog")),
            ("codex", CODEX_MODEL_SWITCH, Some("model-switch prompt")),
            ("codex", CODEX_EXHAUSTED, Some("usage-limit prompt")),
            ("grok", GROK_EXHAUSTED, Some("usage-limit prompt")),
            (
                "grok",
                include_str!("../../../tests/fixtures/rate-limit/grok-weekly-limit-live-pane.txt"),
                Some("usage-limit prompt"),
            ),
            // Its last option wraps.
            (
                "codex",
                "Would you like to make the following edits?\n\n› 1. Yes, proceed (y)\n  \
                 2. No, and tell Codex what to do differently\n     (esc)\n",
                Some("permission dialog"),
            ),
            ("claude", picker, Some(PICKER_PROMPT)),
            ("claude", about_limits.as_str(), Some(PICKER_PROMPT)),
            // Its footer is not drawn yet.
            (
                "claude",
                "Do you want to proceed?\n❯ 1. Ship now\n  2. Wait\n",
                Some(PICKER_PROMPT),
            ),
            ("claude", CLAUDE_IDLE_TRUST_PROSE, None),
            (
                "claude",
                "Select login method:\nagent@host sandbox % \n",
                None,
            ),
        ] {
            assert_eq!(
                parked_prompt(screen, kind).as_deref(),
                expected,
                "{kind}: {screen}"
            );
        }
    }

    /// Task `20261229-builder-246584`: a vendor's own sign-in screen at the
    /// bottom of the pane is a login prompt; the same words, or the same
    /// screen with an answer's text or an input box under it, are not.
    #[test]
    fn only_a_vendors_own_sign_in_screen_is_a_parked_login_prompt() {
        // Revert mutation: match any of `LOGIN_NEEDLES` in `parked_prompt`
        // (the quotes), or drop `login_form` from `vendor_prompt` (the forms).
        const CLAUDE_MENU: &str = "Select login method:\n\n\
            ❯ 1. Claude account with subscription · Pro, Max, Team, or\n     Enterprise\n\n  \
            2. Anthropic Console account · API usage billing\n     Billed by use\n";
        const CODEX_MENU: &str = "Welcome to Codex\n\n\
            > 1. Sign in with ChatGPT\n     Usage included with paid plans\n\n  \
            2. Provide your own API key\n     Pay for what you use\n";
        const CLAUDE_CODE: &str = "Browser didn't open? Use the url below to sign in\n\n\
            https://example.com/oauth\n\nPaste code here if prompted >\n";
        for form in [CLAUDE_MENU, CODEX_MENU, CLAUDE_CODE] {
            for hint in ["", "\n  Press enter to continue\n", "\n Esc to cancel\n"] {
                let screen = format!("⏺ An earlier answer.\n\n{form}{hint}");
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    assert_eq!(
                        parked_prompt(&screen, kind).as_deref(),
                        Some("login prompt"),
                        "{kind}: {screen}"
                    );
                }
            }
            for below in ["I left it for you.\n", ">\n────────\n", "> \n"] {
                let screen = format!("⏺ The pane shows:\n\n{form}\n{below}");
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    assert_eq!(parked_prompt(&screen, kind), None, "{kind}: {screen}");
                }
            }
        }
        for needle in LOGIN_NEEDLES {
            let screen = format!("⏺ The pane said \"{needle}\". Shall I retry?\n  1. Yes\n");
            assert_eq!(parked_prompt(&screen, "claude"), None, "{screen}");
            // A failed start's pane is still kept on the words alone.
            assert_eq!(
                human_dialog(&screen, "claude").as_deref(),
                Some("login prompt"),
                "{screen}"
            );
        }
    }

    /// Task `20261229-builder-22ba82`: a real prompt quoted above an answer's
    /// text or an input box is not one the pane is parked on, for any vendor.
    #[test]
    fn a_quoted_vendor_prompt_is_not_a_parked_prompt() {
        // Revert mutation: drop `options_end_pane`, `is_live_menu`
        // or `unnumbered_trust_screen`'s bottom check, or `open_menu`'s last
        // row check.
        for screen in [
            include_str!("../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt"),
            include_str!("../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
            include_str!("../../../tests/fixtures/sandbox-dialog/ask-user-question-menu.txt"),
            include_str!("../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
            CODEX_TRUST,
            CODEX_APPROVAL,
            CODEX_MODEL_SWITCH,
            CODEX_EXHAUSTED,
            GROK_TRUST,
            GROK_APPROVAL,
            GROK_EXHAUSTED,
            include_str!("../../../tests/fixtures/rate-limit/grok-weekly-limit-live-pane.txt"),
            AGY_TRUST,
            "What do you want to do?\n\n❯ 1. Stop and wait for limit to reset\n  \
             2. Upgrade your plan\n\nEnter to confirm · Esc to cancel\n",
        ] {
            for below in ["I left it for you.\n", ">\n────────\n", "│ > │\n"] {
                let screen = format!("⏺ The pane shows:\n\n{screen}\n{below}");
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    assert_eq!(parked_prompt(&screen, kind), None, "{kind}: {screen}");
                }
            }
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

    fn evidence(store: &Store, name: &str) -> Option<String> {
        fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-{name}.txt", store.launch.task_id)),
        )
        .ok()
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

    /// [`Fake`], with the dispatch interrupted right after the first call
    /// of `at` returns.
    struct InterruptAfter {
        fake: Fake,
        at: (&'static str, &'static str),
        signal: Arc<AtomicUsize>,
        /// How many calls had been made once it was interrupted.
        interrupted_at: Option<usize>,
    }
    impl InterruptAfter {
        fn new(store: &Store, fake: Fake, at: (&'static str, &'static str)) -> Self {
            Self {
                fake,
                at,
                signal: store.signal.clone(),
                interrupted_at: None,
            }
        }
        /// `group action target` of every call after the interrupt.
        fn calls_after(&self) -> Vec<String> {
            let from = self.interrupted_at.expect("the interrupt was never sent");
            self.fake.calls[from..]
                .iter()
                .map(|call| call.argv[1..].join(" "))
                .collect()
        }
    }
    impl Herdr for InterruptAfter {
        fn call(
            &mut self,
            command: &HerdrCommand,
            timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let result = self.fake.call(command, timeout);
            if self.interrupted_at.is_none()
                && command.argv[1] == self.at.0
                && command.argv[2..].iter().any(|arg| arg == self.at.1)
            {
                self.signal.store(15, Ordering::SeqCst);
                self.interrupted_at = Some(self.fake.calls.len());
            }
            result
        }
    }

    fn assert_interrupted(store: &Store, error: &RunnerError, pane: &str) {
        assert!(matches!(error, RunnerError::Interrupted), "{error:?}");
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        let (_, recorded_pane, reason) = &store.failed_to_start[0];
        assert_eq!(recorded_pane, pane);
        assert_eq!(reason, "dispatch interrupted");
        assert_eq!(store.released, 1);
        assert_eq!(store.holds_released, 1);
        assert_eq!(store.locks.load(Ordering::SeqCst), 0);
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

    /// A wait loop ignores failed calls, so it has to see the interrupt
    /// itself. The 10-minute budget only runs out if it does not.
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

    /// Card `20261225-b-d9cf34`: an agent that comes up just after the
    /// readiness deadline is found by the one re-probe, in the pane it
    /// already had, and the dispatch is recorded started.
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

    /// Card `20261225-b-d9cf34`: a command-routed pane Herdr detects just
    /// after the deadline keeps its agent instead of being closed for a
    /// fresh one.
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

    // --- Task `20261225-builder-440360`: a trust or permission screen counts
    // as still starting, and earns one bounded extension of the start check.

    /// Every start screen recognised, per vendor.
    const START_SCREENS: &[(&str, &str, StartScreen)] = &[
        (
            "claude",
            include_str!("../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
            StartScreen::FolderTrust,
        ),
        (
            "claude",
            include_str!("../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt"),
            StartScreen::Permission,
        ),
        ("codex", CODEX_TRUST, StartScreen::FolderTrust),
        ("codex", CODEX_APPROVAL, StartScreen::Permission),
        ("grok", GROK_TRUST, StartScreen::FolderTrust),
        ("grok", GROK_APPROVAL, StartScreen::Permission),
    ];
    const CODEX_TRUST: &str =
        include_str!("../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt");
    const CODEX_APPROVAL: &str =
        include_str!("../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt");
    const GROK_APPROVAL: &str =
        include_str!("../../../tests/fixtures/sandbox-dialog/grok-reviewer-tool-approval.txt");

    /// Long enough that only a screen that never clears reaches its end.
    const LONG_SCREEN_WAIT: Duration = Duration::from_secs(30);
    const SHORT_SCREEN_WAIT: Duration = Duration::from_millis(30);

    /// [`fixture`] for a `kind` agent whose pane opens on `screen`.
    fn start_screen_fixture(
        kind: &str,
        screen: &'static str,
        wait: Duration,
    ) -> (Sandbox, Store, Fake) {
        let private = Sandbox(mv_core::test_support::private_tempdir().keep());
        let (sandbox, mut store, mut fake) = fixture_in(private);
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

    fn waiting_reports(store: &Store) -> Vec<&String> {
        store
            .warnings
            .iter()
            .filter(|warning| warning.contains("waiting at "))
            .collect()
    }

    #[test]
    fn each_vendors_trust_and_permission_screens_are_start_screens() {
        for (kind, text, screen) in START_SCREENS {
            assert_eq!(start_screen(text, kind), Some(*screen), "{kind}: {text}");
        }
        for (kind, question) in [
            ("claude", "Do you want to create notes.md?"),
            ("claude", "Do you want to make this edit to notes.md?"),
            ("claude", "Do you want to allow this connection?"),
            ("codex", "Would you like to make the following edits?"),
            ("codex", "Would you like to grant these permissions?"),
            (
                "codex",
                "Do you want to approve network access to \"example.com\"?",
            ),
        ] {
            let text = format!("{question}\n\n  1. Yes\n  2. No\n");
            assert_eq!(
                start_screen(&text, kind),
                Some(StartScreen::Permission),
                "{text}"
            );
            assert_eq!(
                start_screen(question, kind),
                None,
                "a question with no options is prose: {question}"
            );
        }
    }

    #[test]
    fn other_dialogs_and_quoted_prompts_are_not_start_screens() {
        for (kind, text) in [
            (
                "codex",
                include_str!("../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
            ),
            ("codex", CODEX_MODEL_SWITCH),
            ("codex", CODEX_EXHAUSTED),
            ("grok", GROK_EXHAUSTED),
            (
                "claude",
                include_str!(
                    "../../../tests/fixtures/sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt"
                ),
            ),
            (
                "claude",
                "Which plan?\n1. Keep\n2. Pause\nEnter to select · Esc to cancel\n",
            ),
        ] {
            assert_eq!(start_screen(text, kind), None, "{kind}: {text}");
        }
    }

    /// The start wait is zero here, so only the extension can see the
    /// screen clear.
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

    #[test]
    fn failed_pane_read_cannot_prove_prompt_landed() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail_reads_after_prompt = true;
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        // No screen could be saved, so the pane is still the only evidence.
        assert!(fake.called("pane", "close").is_empty());
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("its screen could not be saved")));
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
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

    /// Card `20261206-b-c52281` (c): a retry's rewrite of `launch.sh`
    /// replaces it by rename and keeps it `0700`. A reader holding the
    /// earlier script open still reads all of it, never an empty or
    /// half-written file. Revert check: put back the `truncate(true)` open
    /// and the held reader sees the rewritten line instead.
    #[test]
    fn launch_script_rewrite_is_atomic_and_stays_executable() {
        use std::io::Read;

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("first-wrapper".into());
        fake.command_route = true;
        fake.composer_kind = Some("codex");
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let path = task_dir(&task.launch).join("launch.sh");
        let earlier = fs::read_to_string(&path).unwrap();
        assert!(earlier.contains("first-wrapper"), "{earlier}");
        let mut held = File::open(&path).unwrap();

        assert_eq!(
            write_launch_script(&task.launch, "second line").unwrap(),
            path
        );

        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, earlier);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            guarded_launch_script(&task.launch, "second line")
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "launch.sh mode was {mode:o}");
    }

    /// Card `20261206-b-c52281`: `launch.sh` must already be `0700` at the
    /// instant the rename publishes it, with no post-rename `chmod`
    /// window. Falsifier: change `write_launch_script` to call
    /// `write_atomic` then `fs::set_permissions(&path, from_mode(0o700))`,
    /// and the concurrent reader observes `0o600` during the post-rename
    /// window.
    #[test]
    fn launch_script_publishes_already_executable_without_post_rename_chmod() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("first-wrapper".into());
        fake.command_route = true;
        fake.composer_kind = Some("codex");
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let path = task_dir(&task.launch).join("launch.sh");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let done = Arc::new(AtomicBool::new(false));
        let observations = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let reader_path = path.clone();
        let reader_done = Arc::clone(&done);
        let reader_observations = Arc::clone(&observations);
        let reader_barrier = Arc::clone(&barrier);
        let reader = std::thread::spawn(move || {
            let mut wrong_modes = Vec::new();
            reader_barrier.wait();
            while !reader_done.load(Ordering::Acquire) {
                match fs::metadata(&reader_path) {
                    Ok(meta) => {
                        let mode = meta.permissions().mode() & 0o777;
                        reader_observations.fetch_add(1, Ordering::Relaxed);
                        if mode != 0o700 {
                            wrong_modes.push(mode);
                        }
                    }
                    Err(e) => panic!("launch.sh disappeared during atomic rewrite: {e}"),
                }
            }
            wrong_modes
        });

        barrier.wait();
        for i in 0..25 {
            write_launch_script(&task.launch, &format!("attempt {i}")).unwrap();
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);

        let wrong_modes = reader.join().unwrap();
        assert!(
            observations.load(Ordering::Relaxed) > 0,
            "reader observed no stats during rewrites"
        );
        let distinct_wrong: Vec<_> = wrong_modes
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|m| format!("{m:04o}"))
            .collect();
        assert!(
            wrong_modes.is_empty(),
            "observed {} transient stat(s) with mode other than 0700 on launch.sh: {:?}",
            wrong_modes.len(),
            distinct_wrong
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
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

    /// A Herdr that records every call and lists one unnamed agent in
    /// `w1:p9`, which is all `start_agent_in_pane` needs on either route.
    #[derive(Default)]
    struct LaunchRecorder {
        calls: Vec<HerdrCommand>,
    }
    impl Herdr for LaunchRecorder {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _: Duration,
        ) -> Result<CommandResult, RunnerError> {
            self.calls.push(command.clone());
            Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(json!({"result": {"agents": [
                    {"pane_id": "w1:p9", "agent_status": "unknown"}
                ]}})),
                protocol_error: None,
            })
        }
    }
    impl LaunchRecorder {
        fn called(&self, group: &str, action: &str) -> Vec<&HerdrCommand> {
            self.calls
                .iter()
                .filter(|c| c.argv[1] == group && c.argv[2] == action)
                .collect()
        }
    }

    /// `fixture()` for `kind` under the production route rule, with the
    /// lane directory `write_brief` needs.
    fn vendor_fixture(kind: &str, command: Option<&str>) -> (Sandbox, Store) {
        let (sandbox, mut store, _) = fixture();
        store.always_agent_start = false;
        fs::create_dir_all(&store.launch.cwd).unwrap();
        store.launch.kind = kind.into();
        store.launch.command = command.map(str::to_owned);
        store.launch.native_args =
            argv::native_args("test-model", kind, Some("high"), &store.launch.cwd);
        (sandbox, store)
    }

    /// Card `20261225-b-0d968f`: for every vendor, hostile text in the brief
    /// and in the vendor args leaves the typed line one short, complete
    /// command. A real shell running that line starts the vendor with
    /// exactly the prepared args, and `brief.md` holds the brief's own
    /// bytes. Revert: make `native_args_can_be_typed` return true, and the
    /// three seats without a `command` are typed by `agent start` instead.
    #[test]
    fn every_vendor_launch_survives_shell_metacharacters_in_brief_and_args() {
        let hostile = format!(
            "it's \"quoted\" `id` $HOME $(id) back\\slash \\\nsecond line\n{}",
            "x".repeat(20_000)
        );
        for (kind, program, command) in [
            ("claude", "claude", Some("claude")),
            ("codex", "codex", None),
            ("grok", "grok", None),
            ("antigravity", "agy", None),
        ] {
            let (sandbox, mut store) = vendor_fixture(kind, command);
            store.launch.brief = hostile.clone();
            store
                .launch
                .native_args
                .extend(["--title".to_string(), hostile.clone()]);
            let launch = store.launch.clone();
            let (brief, _own_dir) = write_brief(&launch).unwrap();
            assert_eq!(fs::read(&brief).unwrap(), hostile.as_bytes(), "{kind}");

            let mut herdr = LaunchRecorder::default();
            start_agent_in_pane(
                &mut store,
                &mut herdr,
                &launch,
                "w1:p9",
                &timing(),
                &mut false,
            )
            .unwrap();
            assert!(herdr.called("agent", "start").is_empty(), "{kind}");
            for call in &herdr.calls {
                assert!(
                    !call.argv.iter().any(|arg| arg.contains("second line")),
                    "{kind}: brief or arg text reached Herdr"
                );
            }
            let runs = herdr.called("pane", "run");
            assert_eq!(runs.len(), 1, "{kind}");
            let typed = &runs[0].argv[4];
            assert!(!typed.contains('\n'), "{kind}: {typed}");
            assert!(argv::pane_run_fits(typed), "{kind}: {typed}");

            let script = task_dir(&launch).join("launch.sh");
            for args in [
                vec!["-n".to_string(), script.to_string_lossy().into_owned()],
                vec!["-n".to_string(), "-c".to_string(), typed.to_string()],
            ] {
                let syntax = Command::new("/bin/sh").args(&args).output().unwrap();
                assert!(syntax.status.success(), "{kind}: {syntax:?}");
                assert!(syntax.stderr.is_empty(), "{kind}: {syntax:?}");
            }

            let bin = sandbox.0.join("vendor-bin");
            fs::create_dir(&bin).unwrap();
            crate::usage::test_scripts::write_script(
                &bin.join(program),
                "#!/bin/sh\nprintf '%s\\0' \"$@\"\n",
                0o755,
            );
            let output = Command::new("/bin/sh")
                .args(["-c", typed])
                .env_clear()
                .env("HOME", &sandbox.0)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            assert!(output.status.success(), "{kind}: {:?}", output.stderr);
            let expected: Vec<u8> = launch
                .native_args
                .iter()
                .flat_map(|arg| arg.bytes().chain([0]))
                .collect();
            assert_eq!(output.stdout, expected, "{kind}");
        }
    }

    /// Card `20261225-b-0d968f`: the grok `--deny` list of a real seat is
    /// far past what Herdr can type, so it goes to `launch.sh` with the auth
    /// variables the `agent start` route clears. Short args keep `agent
    /// start`, unchanged.
    #[test]
    fn only_native_args_herdr_can_type_use_agent_start() {
        let (sandbox, mut store) = vendor_fixture("grok", None);
        let project_root = store.launch.project_root.clone();
        store
            .launch
            .native_args
            .extend(crate::trust::grok_specialist_launch_args(
                &sandbox.0,
                "none",
                &project_root,
            ));
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        assert!(herdr.called("agent", "start").is_empty());
        let renamed = &herdr.called("agent", "rename")[0].argv;
        assert_eq!(renamed[3..], ["w1:p9", "example-builder"]);
        let args = launch
            .native_args
            .iter()
            .map(|s| quote(s))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            fs::read_to_string(task_dir(&launch).join("launch.sh")).unwrap(),
            guarded_launch_script(
                &launch,
                &format!(
                    "cd {} && unset OPENAI_API_KEY MULTIVERSE_NEXUS_TOKEN && grok {args}",
                    quote(&launch.cwd.to_string_lossy())
                )
            )
        );

        let (_sandbox, mut store) = vendor_fixture("antigravity", None);
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        let starts = herdr.called("agent", "start");
        assert_eq!(starts.len(), 1);
        assert!(starts[0].argv.ends_with(&launch.native_args));
        assert!(!task_dir(&launch).join("launch.sh").exists());
    }

    /// Point `store` at an otherwise empty project of its own, with the
    /// seat's state beside it, as a critic on `kind`.
    fn make_reader(sandbox: &Sandbox, store: &mut Store, kind: &str) -> PathBuf {
        let project = sandbox.0.join("reader's project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("README.md"), "original\n").unwrap();
        store.launch.role = "critic".into();
        store.launch.kind = kind.into();
        store.launch.project_root.clone_from(&project);
        store.launch.cwd.clone_from(&project);
        project
    }

    /// With the switch on, a `sandbox-exec` that is missing or cannot start
    /// refuses the launch on both routes. Nothing reaches Herdr, nothing is
    /// recorded, and no task file is written. A host with no backend refuses
    /// the same way. Falsifier: return `Ok(None)` when the preflight fails,
    /// and the vendor is started unsandboxed.
    #[test]
    fn a_reader_is_refused_when_its_sandbox_cannot_start() {
        for (kind, command) in [("claude", Some("claude")), ("grok", None)] {
            for broken in ["missing", "refusing"] {
                let (sandbox, mut store, mut fake) = fixture();
                let project = make_reader(&sandbox, &mut store, kind);
                store.launch.command = command.map(str::to_owned);
                let exec = sandbox.0.join(broken);
                if broken == "refusing" {
                    crate::usage::test_scripts::write_script(
                        &exec,
                        "#!/bin/sh\necho 'sandbox_apply: Operation not permitted' >&2\nexit 71\n",
                        0o755,
                    );
                }
                store.reader_sandbox = Some(exec.clone());

                let error = dispatch(&mut store, &mut fake, "w52:p1", &timing())
                    .unwrap_err()
                    .to_string();
                assert!(error.starts_with("reader_sandbox is on"), "{error}");
                if cfg!(target_os = "macos") {
                    assert!(error.contains(&*exec.to_string_lossy()), "{error}");
                }
                assert!(fake.calls.is_empty(), "{kind} {broken}: reached Herdr");
                assert!(store.dispatched.is_empty(), "{kind} {broken}");
                assert!(!project.join(".multiverse").exists(), "{kind} {broken}");

                // It can also break after the pane is open.
                let launch = store.launch.clone();
                write_brief(&launch).unwrap();
                let mut herdr = LaunchRecorder::default();
                let error = start_agent_in_pane(
                    &mut store,
                    &mut herdr,
                    &launch,
                    "w1:p9",
                    &timing(),
                    &mut false,
                )
                .unwrap_err()
                .to_string();
                assert!(error.starts_with("reader_sandbox is on"), "{error}");
                assert!(herdr.calls.is_empty(), "{kind} {broken}: reached Herdr");
            }
        }
    }

    /// The switch changes no other role: a builder never even runs the
    /// configured `sandbox-exec`, which does not exist here.
    #[test]
    fn a_writer_ignores_the_reader_sandbox() {
        let (sandbox, mut store) = vendor_fixture("antigravity", None);
        store.reader_sandbox = Some(sandbox.0.join("missing"));
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        assert_eq!(herdr.called("agent", "start").len(), 1);
    }

    /// What one fake vendor did under the real `sandbox-exec`.
    #[cfg(target_os = "macos")]
    struct SandboxedRun {
        project: PathBuf,
        seat: PathBuf,
        outside: PathBuf,
        /// One `<label>=wrote` or `<label>=refused` line per `try`.
        report: String,
        _dirs: (Sandbox, tempfile::TempDir),
    }

    /// Launch a fake vendor as a sandboxed critic and run the typed line in
    /// a real shell. `body` is the vendor's script; `try <label> <command>`
    /// reports whether `command` succeeded. `.multiverse/link` points at
    /// `outside`, which is kept out of the writable temp directories.
    #[cfg(target_os = "macos")]
    fn run_sandboxed_vendor(kind: &str, command: Option<&str>, body: &str) -> SandboxedRun {
        let (sandbox, mut store) = vendor_fixture(kind, command);
        let project = make_reader(&sandbox, &mut store, kind);
        let seat = sandbox.0.join("seat");
        fs::create_dir(&seat).unwrap();
        store.launch.environment[0] = ("SEAT_HOME".into(), seat.to_string_lossy().into_owned());
        store.reader_sandbox = Some(SANDBOX_EXEC_PATH.into());
        let outside_dir = transport_fixture();
        let outside = fs::canonicalize(outside_dir.path())
            .unwrap()
            .join("outside.txt");
        assert!(
            !outside.starts_with("/private"),
            "this test needs a checkout outside the temp directories: {}",
            outside.display()
        );
        fs::write(&outside, "original\n").unwrap();
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".multiverse/link")).unwrap();

        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        assert!(herdr.called("agent", "start").is_empty(), "{kind}");
        let runs = herdr.called("pane", "run");
        assert_eq!(runs.len(), 1, "{kind}");

        let bin = sandbox.0.join("vendor-bin");
        fs::create_dir(&bin).unwrap();
        crate::usage::test_scripts::write_script(
            &bin.join(kind),
            format!(
                "#!/bin/sh\ntry() {{ if (eval \"$2\") 2>/dev/null; then echo \"$1=wrote\"; \
                 else echo \"$1=refused\"; fi; }}\n{body}\n"
            ),
            0o755,
        );
        // Stands in for the user's interactive shell. A real one would take
        // over the terminal the tests run in.
        let shell = sandbox.0.join("pane-shell");
        crate::usage::test_scripts::write_script(
            &shell,
            "#!/bin/sh\n[ \"$1\" = -i ] || exit 64\nshift\nexec /bin/sh \"$@\"\n",
            0o755,
        );
        let output = Command::new("/bin/sh")
            .args(["-c", &runs[0].argv[4]])
            .env_clear()
            .env("HOME", &sandbox.0)
            .env("SHELL", &shell)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SEAT", &seat)
            .env("OUTSIDE", &outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "{kind}: {output:?}");
        SandboxedRun {
            project,
            seat,
            outside,
            report: String::from_utf8(output.stdout).unwrap(),
            _dirs: (sandbox, outside_dir),
        }
    }

    /// The two launch routes: a seat with a `command`, and one whose args
    /// Herdr would otherwise type through `agent start`.
    #[cfg(target_os = "macos")]
    const SANDBOXED_ROUTES: [(&str, Option<&str>); 2] =
        [("claude", Some("claude")), ("grok", None)];

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_writes_project_state_and_its_own_seat_state() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try state 'echo new > .multiverse/x'\ntry seat 'echo new > \"$SEAT/x\"'",
            );
            assert_eq!(run.report, "state=wrote\nseat=wrote\n", "{kind}");
            for written in [run.project.join(".multiverse/x"), run.seat.join("x")] {
                assert_eq!(fs::read_to_string(&written).unwrap(), "new\n", "{kind}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_cannot_write_a_project_file_or_a_computed_path() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try plain 'echo new > README.md'\n\
                 try computed 'D=README; echo new > $D.md'\n\
                 try created 'echo new > NOTES.md'\n\
                 try renamed 'mv README.md .multiverse/README.md'",
            );
            assert_eq!(
                run.report, "plain=refused\ncomputed=refused\ncreated=refused\nrenamed=refused\n",
                "{kind}"
            );
            assert_eq!(
                fs::read_to_string(run.project.join("README.md")).unwrap(),
                "original\n",
                "{kind}"
            );
            assert!(!run.project.join("NOTES.md").exists(), "{kind}");
        }
    }

    /// `.Multiverse/x` is `.multiverse/x` itself, because a project on a
    /// volume where the two differ is refused. The project gains no entry,
    /// and another spelling of a project file stays refused.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_gains_nothing_from_a_case_variant() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try state 'mkdir -p .Multiverse && echo new > .Multiverse/x'\n\
                 try file 'echo new > readme.MD'",
            );
            assert_eq!(run.report, "state=wrote\nfile=refused\n", "{kind}");
            assert!(run.project.join(".multiverse/x").exists(), "{kind}");
            let mut entries: Vec<_> = fs::read_dir(&run.project)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            entries.sort();
            assert_eq!(entries, [".multiverse", "README.md"], "{kind}");
            assert_eq!(
                fs::read_to_string(run.project.join("README.md")).unwrap(),
                "original\n",
                "{kind}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_cannot_rewrite_an_outside_file_through_a_symlink() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try link 'echo new > .multiverse/link'\ntry direct 'echo new > \"$OUTSIDE\"'",
            );
            assert_eq!(run.report, "link=refused\ndirect=refused\n", "{kind}");
            assert_eq!(
                fs::read_to_string(&run.outside).unwrap(),
                "original\n",
                "{kind}"
            );
        }
    }

    #[test]
    fn native_args_can_be_typed_only_when_short_and_free_of_quotes_and_controls() {
        let typed = |arg: &str| native_args_can_be_typed("codex", &[arg.to_string()]);
        assert!(typed("default_permissions=\"fleet\""));
        assert!(typed("Bash(git push *)"));
        for arg in ["it's", "one\ntwo", "tab\there", "\u{1b}[A"] {
            assert!(!typed(arg), "{arg:?}");
        }
        // `'codex' '` + arg + `'` is one byte under the limit, then at it.
        let room = argv::PANE_RUN_LINE_LIMIT - 1 - "'codex' ''".len();
        assert!(typed(&"x".repeat(room)));
        assert!(!typed(&"x".repeat(room + 1)));
    }

    /// `launch.sh` exactly as `write_launch_script` writes it for `line`.
    fn guarded_launch_script(launch: &PreparedLaunch, line: &str) -> String {
        let guard = lane_guard_dir(launch).unwrap();
        format!("{}\n{line}\n", lane_guard_setup_line(&guard))
    }

    /// A fake "real binary" that appends its argv to `<name>.log`, each
    /// word bracketed, and exits 0. Guard tests point the generator at
    /// these, so the real `launchctl`/`systemctl` never run.
    fn guard_recorders(dir: &Path) -> (LaneGuardBinaries, PathBuf, PathBuf) {
        let mut paths = Vec::new();
        for name in ["launchctl", "systemctl"] {
            let log = dir.join(format!("{name}.log"));
            let fake = dir.join(format!("fake-{name}"));
            crate::usage::test_scripts::write_script(
                &fake,
                format!(
                    "#!/bin/sh\nfor a in \"$@\"; do printf '[%s]' \"$a\"; done >> {log}\n\
                     printf '\\n' >> {log}\n",
                    log = quote(&log.to_string_lossy())
                ),
                0o755,
            );
            paths.push((fake, log));
        }
        let (systemctl, systemctl_log) = paths.pop().unwrap();
        let (launchctl, launchctl_log) = paths.pop().unwrap();
        (
            LaneGuardBinaries {
                launchctl,
                systemctl,
            },
            launchctl_log,
            systemctl_log,
        )
    }

    /// The startup hooks' inputs without a `PATH`, for tests of other parts.
    fn no_hooks() -> LaneGuardHooks {
        LaneGuardHooks::resolve(Path::new("/none"), PathBuf::from("/none/herdr"), None)
    }

    /// Runs one generated wrapper by its own shebang with `PATH` holding
    /// only the guard directory, so nothing can reach a real binary.
    fn run_guard(guard: &Path, name: &str, args: &[&str]) -> std::process::Output {
        // These wrappers come from the production generator; retry their
        // direct exec without changing the bytes under test.
        crate::usage::test_scripts::retry_etxtbsy(|| {
            std::process::Command::new(guard.join(name))
                .args(args)
                .env_clear()
                .env("PATH", guard)
                .output()
        })
        .unwrap()
    }

    /// The brief's own state-changing list, for both tools: every entry
    /// is refused by whichever wrapper it reaches.
    const BRIEF_REFUSED: &[&str] = &[
        "bootout",
        "bootstrap",
        "remove",
        "unload",
        "load",
        "submit",
        "kill",
        "kickstart",
        "enable",
        "disable",
        "start",
        "stop",
        "restart",
        "mask",
        "unmask",
        "edit",
        "set-environment",
        "daemon-reload",
        "frobnicate",
    ];

    /// Card `20261220-b-b69dd6`: every refused call exits 126 with the
    /// lane message and never runs the "real" binary — including the
    /// incident's empty-variable forms. Falsifier: drop the `*/)` or
    /// `'')` case from the wrapper and `bootout gui/501/` or
    /// `bootout ""` reaches the recorder.
    #[test]
    fn lane_guard_refuses_state_changing_calls_without_running_the_real_binary() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, launchctl_log, systemctl_log) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();

        let mut launchctl: Vec<Vec<&str>> = BRIEF_REFUSED
            .iter()
            .chain(crate::trust::LAUNCHCTL_STATE_CHANGING)
            .map(|sub| vec![*sub, "gui/501/com.example.job"])
            .collect();
        launchctl.extend([
            vec!["bootout", ""],
            vec!["bootout", "gui/501/"],
            vec!["bootout"],
            vec![""],
            vec![],
            vec!["print", "gui/501/"],
            vec!["print", ""],
            vec!["list", "", "x"],
        ]);
        let mut systemctl: Vec<Vec<&str>> = BRIEF_REFUSED
            .iter()
            .chain(crate::trust::SYSTEMCTL_STATE_CHANGING)
            .map(|verb| vec![*verb, "example.service"])
            .collect();
        systemctl.extend([
            vec!["--user", "stop", "example.service"],
            vec!["-p", "status", "stop", "example.service"],
            vec!["--property", "status", "stop", "example.service"],
            vec!["--", "stop", "example.service"],
            vec!["-qa", "status"],
            vec!["status", ""],
            vec!["status", "/run/example/"],
            vec!["--user"],
            vec![""],
            vec![],
        ]);
        for (name, cases) in [("launchctl", launchctl), ("systemctl", systemctl)] {
            for args in cases {
                let output = run_guard(&guard, name, &args);
                assert_eq!(
                    output.status.code(),
                    Some(LANE_GUARD_REFUSED_EXIT),
                    "{name} {args:?}"
                );
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains("refused in a multiverse lane"),
                    "{name} {args:?}: {stderr}"
                );
            }
        }
        for args in [vec![], vec!["-h"], vec!["--version"]] {
            let output = run_guard(&guard, "launchd", &args);
            assert_eq!(output.status.code(), Some(LANE_GUARD_REFUSED_EXIT));
        }
        assert!(!launchctl_log.exists(), "fake launchctl was called");
        assert!(!systemctl_log.exists(), "fake systemctl was called");
    }

    /// Card `20261220-b-b69dd6`: every read-only call reaches the real
    /// binary with its argv intact, quoting and spaces included.
    #[test]
    fn lane_guard_passes_read_only_calls_through_with_argv_intact() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, launchctl_log, systemctl_log) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();

        let mut expected = String::new();
        for sub in LAUNCHCTL_READ_ONLY {
            let args = [*sub, "gui/501/com.example.job", "two words", "it's"];
            let output = run_guard(&guard, "launchctl", &args);
            assert!(output.status.success(), "launchctl {args:?}: {output:?}");
            expected.push_str(&format!(
                "[{sub}][gui/501/com.example.job][two words][it's]\n"
            ));
        }
        assert_eq!(fs::read_to_string(&launchctl_log).unwrap(), expected);

        let mut expected = String::new();
        for verb in SYSTEMCTL_READ_ONLY {
            let args = [
                "--user",
                "--no-pager",
                *verb,
                "example.service",
                "--lines=5",
                "-q",
            ];
            let output = run_guard(&guard, "systemctl", &args);
            assert!(output.status.success(), "systemctl {args:?}: {output:?}");
            expected.push_str(&format!(
                "[--user][--no-pager][{verb}][example.service][--lines=5][-q]\n"
            ));
        }
        // Card 20261220-b-9597a6: keep the explicit system scope in argv too.
        let args = ["--system", "show", "example.service"];
        let output = run_guard(&guard, "systemctl", &args);
        assert!(output.status.success(), "systemctl {args:?}: {output:?}");
        expected.push_str("[--system][show][example.service]\n");
        assert_eq!(fs::read_to_string(&systemctl_log).unwrap(), expected);
    }

    /// The generator, not the lane, names the real binary: it is written
    /// into each wrapper as an absolute path and no variable is read.
    #[test]
    fn lane_guard_wrappers_embed_the_real_binary_and_stay_posix() {
        let binaries = LaneGuardBinaries {
            launchctl: PathBuf::from("/bin/launchctl"),
            systemctl: PathBuf::from("/home/op/odd 'bin'/systemctl"),
        };
        for (name, script) in lane_guard_scripts(&binaries) {
            assert!(script.starts_with("#!/bin/sh\n"), "{name}");
            assert!(!script.contains("${"), "{name} reads a variable: {script}");
            assert!(!script.contains("[["), "{name} is not POSIX: {script}");
            assert!(!script.contains("local "), "{name} is not POSIX: {script}");
        }
        let [launchctl, systemctl, launchd] = lane_guard_scripts(&binaries);
        assert!(launchctl.1.contains("real='/bin/launchctl'\n"));
        assert!(systemctl
            .1
            .contains("real='/home/op/odd '\"'\"'bin'\"'\"'/systemctl'\n"));
        assert!(!launchd.1.contains("real="), "{}", launchd.1);
    }

    /// Regeneration restores a tampered wrapper in place, keeps the modes,
    /// and refuses a symlink where the directory should be.
    #[test]
    fn lane_guard_regenerates_in_place_and_refuses_a_symlinked_dir() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, _, _) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        fs::write(guard.join("launchctl"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        assert_eq!(
            fs::read_to_string(guard.join("launchctl")).unwrap(),
            launchctl_guard_script(&binaries.launchctl)
        );
        assert_eq!(
            fs::metadata(&guard).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let target = sandbox.path().join("elsewhere");
        fs::create_dir(&target).unwrap();
        let linked = sandbox.path().canonicalize().unwrap().join("linked");
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        let error = write_lane_guard(&linked, &binaries, &no_hooks()).unwrap_err();
        assert!(
            error.to_string().contains("not a real directory"),
            "{error}"
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }

    /// The PATH words put the guard first, and an empty PATH gains no
    /// trailing `:` (the current directory). Uses `command -v`, which
    /// resolves a name without running it.
    #[test]
    fn lane_guard_path_line_puts_the_guard_first_on_path() {
        let sandbox = tempfile::tempdir().unwrap();
        let (binaries, _, _) = guard_recorders(sandbox.path());
        let guard = sandbox.path().canonicalize().unwrap().join(LANE_GUARD_DIR);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        let line = lane_guard_path_line(&guard);
        let resolved = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "{line} && command -v launchctl && command -v systemctl"
            ))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .output()
            .unwrap();
        assert!(resolved.status.success(), "{resolved:?}");
        assert_eq!(
            String::from_utf8_lossy(&resolved.stdout),
            format!(
                "{}\n{}\n",
                guard.join("launchctl").display(),
                guard.join("systemctl").display()
            )
        );
        let empty = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{line} && printf '%s' \"$PATH\""))
            .env_clear()
            .env("PATH", "")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&empty.stdout),
            guard.display().to_string()
        );
    }

    /// Resolve names only, with isolated HOME and deliberately reordered PATH.
    /// Removing a hook fails its shell/mode combination; .zlogin also checks
    /// priority before it can hide a missing .zprofile PATH restoration.
    /// User files run once, including logout, and repeated setup cannot recurse.
    #[test]
    fn lane_guard_survives_login_shell_startup_and_chains_user_files() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let home = root.join("home");
        let user_zdotdir = root.join("user zsh's files");
        let guard = root.join("guard's directory").join(LANE_GUARD_DIR);
        fs::create_dir(&home).unwrap();
        fs::create_dir(&user_zdotdir).unwrap();
        for (name, marker) in [
            (".zshenv", "e"),
            (".zprofile", "p"),
            (".zshrc", "r"),
            (".zlogin", "l"),
            (".zlogout", "o"),
        ] {
            let before = if name == ".zlogin" {
                format!(
                    "[ \"$(command -v launchctl)\" = {} ] || exit 97\n",
                    quote(&guard.join("launchctl").to_string_lossy())
                )
            } else {
                String::new()
            };
            let after = if name == ".zlogout" {
                "printf '%s\\n' \"$TRACE\"\n"
            } else {
                ""
            };
            fs::write(
                user_zdotdir.join(name),
                format!(
                    "{before}export TRACE=\"${{TRACE-}}{marker}\"\nPATH=/usr/bin:/bin\n{after}"
                ),
            )
            .unwrap();
        }
        fs::write(home.join(".bash_profile"), "PATH=/usr/bin:/bin\n").unwrap();
        let user_bash_env = root.join("user bash's hook");
        fs::write(
            &user_bash_env,
            "export TRACE=\"${TRACE-}b\"\nPATH=/usr/bin:/bin\n",
        )
        .unwrap();
        let (binaries, launch_log, system_log) = guard_recorders(&root);
        write_lane_guard(&guard, &binaries, &no_hooks()).unwrap();
        for (shell, flags, trace) in [
            ("/bin/zsh", "-c", "e"),
            ("/bin/zsh", "-lc", "epl"),
            ("/bin/zsh", "-ic", "er"),
            ("/bin/zsh", "-lic", "eprl"),
            ("/bin/bash", "-c", "b"),
            ("/bin/bash", "-lc", "b"),
        ] {
            if !Path::new(shell).exists() {
                eprintln!("skipping unavailable shell {shell}");
                continue;
            }
            let setup = lane_guard_setup_line(&guard);
            // Exercise logout hooks with an explicit exit from interactive login zsh.
            let probe =
                "command -v launchctl; command -v systemctl; printf '%s\\n' \"$TRACE\"; exit";
            let output = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "{setup} && {setup} && exec {shell} {flags} {}",
                        quote(probe)
                    ),
                ])
                .env_clear()
                .env("HOME", &home)
                .env("ZDOTDIR", &user_zdotdir)
                .env("BASH_ENV", &user_bash_env)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .output()
                .unwrap();
            assert!(output.status.success(), "{shell} {flags}: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let logout = if shell == "/bin/zsh" && flags.contains('l') && flags.contains('i') {
                format!("{trace}o\n")
            } else {
                String::new()
            };
            assert_eq!(
                stdout,
                format!(
                    "{}\n{}\n{trace}\n{logout}",
                    guard.join("launchctl").display(),
                    guard.join("systemctl").display(),
                ),
                "{shell} {flags}: {output:?}"
            );
            println!("{shell} {flags}:\n{stdout}");
        }
        if Path::new("/bin/zsh").exists() {
            let setup = lane_guard_setup_line(&guard);
            // Seed the macOS /etc/zshrc default so other zsh hosts test it too.
            let output = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "{setup} && exec /bin/zsh -ic {}",
                        quote("print -r -- $HISTFILE")
                    ),
                ])
                .env_clear()
                .env("HOME", &home)
                .env("ZDOTDIR", &user_zdotdir)
                .env("HISTFILE", guard.join(".zsh_history"))
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .output()
                .unwrap();
            assert!(output.status.success(), "history: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{}\n", user_zdotdir.join(".zsh_history").display()),
                "history: {output:?}"
            );
        }
        assert!(!launch_log.exists());
        assert!(!system_log.exists());
        for name in [
            "lane-env.sh",
            "bash-env.sh",
            ".zshenv",
            ".zprofile",
            ".zshrc",
            ".zlogin",
            ".zlogout",
        ] {
            assert_eq!(
                fs::metadata(guard.join(name)).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(std::process::Command::new("/bin/sh")
                .arg("-n")
                .arg(guard.join(name))
                .status()
                .unwrap()
                .success());
        }
    }

    /// A lane guard with hooks, and three folders of recorders: `real` is
    /// what the wrappers start and counts as a folder of real programs,
    /// `fake` is a test's own. No trial that calls a wrapped name has a
    /// system folder on `PATH` without a recorder or a wrapper before it, so
    /// a broken hook cannot reach the host's `ssh` either.
    struct HookFixture {
        _sandbox: tempfile::TempDir,
        root: PathBuf,
        guard: String,
        fake: String,
        real: String,
    }

    const SYSTEM_DIRS: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

    impl HookFixture {
        fn new() -> Self {
            let sandbox = mv_core::test_support::private_tempdir();
            let root = sandbox.path().canonicalize().unwrap();
            let guard = root.join("lane-guard/x's").join(LANE_GUARD_DIR);
            let fake = root.join("fake 'bin' \"q\" *");
            let real = root.join("real bin");
            for dir in [&fake, &real, &root.join("home")] {
                DirBuilder::new().mode(0o700).create(dir).unwrap();
            }
            for name in ["ssh", "scp", "sftp", "launchctl", "systemctl", "herdr"] {
                for (kind, dir) in [("fake", &fake), ("real", &real)] {
                    let script = format!("#!/bin/sh\necho {kind}-{name}\n");
                    crate::usage::test_scripts::write_script(&dir.join(name), script, 0o700);
                }
            }
            let path = std::env::join_paths([&real]).unwrap();
            let hooks = LaneGuardHooks::resolve(&guard, real.join("herdr"), Some(&path));
            assert_eq!(hooks.program_dirs.last(), Some(&real));
            let binaries = LaneGuardBinaries {
                launchctl: real.join("launchctl"),
                systemctl: real.join("systemctl"),
            };
            write_lane_guard(&guard, &binaries, &hooks).unwrap();
            let ssh_guard = SshGuard {
                build_host: Some(BuildHostGuard {
                    rule: BuildHostRule {
                        alias: "build-alias".into(),
                        policy: LaneRemote::Refuse,
                    },
                    resolved: ResolvedBuildHost {
                        hostname: "192.0.2.7".into(),
                        port: 22,
                    },
                }),
                production: Vec::new(),
                ssh: real.join("ssh"),
                scp: real.join("scp"),
                sftp: real.join("sftp"),
            };
            write_ssh_guard(&guard, &ssh_guard).unwrap();
            // A shell that starts a wrapper cannot retry ETXTBSY.
            for name in ["ssh", "launchctl", "systemctl"] {
                crate::usage::test_scripts::retry_etxtbsy(|| {
                    Command::new(guard.join(name)).env_clear().output()
                })
                .unwrap();
            }
            let text = |path: PathBuf| path.to_str().unwrap().to_owned();
            Self {
                _sandbox: sandbox,
                root,
                guard: text(guard),
                fake: text(fake),
                real: text(real),
            }
        }

        /// `args` run as a lane's child: the hooks are exported and nothing
        /// else is, except `path`.
        fn child(&self, args: &[&str], path: &str) -> Command {
            let mut command = Command::new(args[0]);
            command
                .args(&args[1..])
                .env_clear()
                .env("HOME", self.root.join("home"))
                .env("PATH", path)
                .env("BASH_ENV", format!("{}/bash-env.sh", self.guard))
                .env("ZDOTDIR", &self.guard)
                .stdin(std::process::Stdio::null())
                .current_dir(&self.root);
            command
        }

        /// What `args` printed; nothing may appear on stderr.
        fn prints(&self, args: &[&str], path: &str) -> String {
            printed(&mut self.child(args, path))
        }

        /// `command` in `shell` after two times `lane-env.sh`, as at launch.
        fn launched(&self, shell: &str, command: &str) -> Command {
            let setup = lane_guard_setup_line(Path::new(&self.guard));
            let line = format!("{setup} && {setup} && {command}");
            let mut args = vec![shell];
            if shell.ends_with("zsh") {
                args.push("-f");
            }
            args.extend(["-c", line.as_str()]);
            let mut launched = self.child(&args, &format!("{}:{SYSTEM_DIRS}", self.fake));
            launched.env_remove("BASH_ENV").env_remove("ZDOTDIR");
            launched
        }
    }

    fn printed(command: &mut Command) -> String {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{command:?}: {output:?}");
        assert_eq!(output.stderr, b"", "{command:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn shells(wanted: &[&'static str]) -> Vec<&'static str> {
        let (found, missing): (Vec<_>, Vec<_>) = wanted
            .iter()
            .copied()
            .partition(|shell| Path::new(shell).exists());
        if !missing.is_empty() {
            eprintln!("skipping unavailable shells {missing:?}");
        }
        found
    }

    /// Card `20261230-b-d766f6`: a hook put the guard in front of a test's
    /// fake `ssh`, and the test reached a production host. Fails if a hook
    /// moves the guard ahead of what the caller put first, adds it to a
    /// `PATH` without real programs, leaves it behind one after
    /// `path_helper`, keeps a second copy, or loses, splits or expands an
    /// entry. An empty entry means the current folder and must stay one.
    #[test]
    fn lane_guard_hooks_put_the_guard_before_real_programs_and_behind_fakes() {
        let fixture = HookFixture::new();
        let HookFixture {
            guard: g,
            fake: f,
            real: r,
            ..
        } = &fixture;
        let sys = SYSTEM_DIRS;
        let cases = [
            (format!("{f}:{g}:{sys}"), format!("{f}:{g}:{sys}")),
            (format!("{g}:{f}:{sys}"), format!("{f}:{g}:{sys}")),
            (format!("{f}:{sys}"), format!("{f}:{g}:{sys}")),
            (f.clone(), f.clone()),
            (g.clone(), g.clone()),
            (format!("/none:{sys}:{g}"), format!("/none:{g}:{sys}")),
            (format!("{r}:{sys}:{g}"), format!("{g}:{r}:{sys}")),
            (format!("{g}:{g}:{f}:/bin:{g}"), format!("{f}:{g}:/bin")),
            (format!("{g}/:{f}:/bin/"), format!("{f}:{g}:/bin/")),
            (format!(":{f}::{g}:/bin:"), format!(":{f}::{g}:/bin:")),
            ("::/bin::".into(), format!("::{g}:/bin::")),
            (
                "/*:/u?r:~:$HOME:/bin".into(),
                format!("/*:/u?r:~:$HOME:{g}:/bin"),
            ),
        ];
        for shell in shells(&["/bin/bash", "/bin/zsh"]) {
            for (path, expected) in &cases {
                let found = fixture.prints(&[shell, "-c", "printf %s \"$PATH\""], path);
                assert_eq!(&found, expected, "{shell} {path}");
            }
        }
        // Debian's /etc/zsh/zshenv fills in an empty PATH itself.
        for bash in shells(&["/bin/bash"]) {
            assert_eq!(fixture.prints(&[bash, "-c", "printf %s \"$PATH\""], ""), "");
        }
    }

    /// The same as calls: fails if a child or grandchild of either shell gets
    /// a wrapper instead of the test's fake, or a real program instead of
    /// the wrapper. The wrappers' "real" programs are recorders.
    #[test]
    fn lane_guard_hooks_let_a_fake_run_in_children_and_grandchildren() {
        let fixture = HookFixture::new();
        let HookFixture {
            guard, fake, real, ..
        } = &fixture;
        let shells = shells(&["/bin/bash", "/bin/zsh"]);
        for name in ["ssh", "launchctl", "systemctl"] {
            for shell in &shells {
                for inner in &shells {
                    let nested = format!("{name}; {inner} -c '{name}; :'");
                    for path in [
                        format!("{guard}:{fake}:{SYSTEM_DIRS}"),
                        format!("{fake}:{SYSTEM_DIRS}"),
                        fake.clone(),
                    ] {
                        assert_eq!(
                            fixture.prints(&[shell, "-c", &nested], &path),
                            format!("fake-{name}\nfake-{name}\n"),
                            "{shell} {inner} {path}"
                        );
                    }
                }
                let line = format!("command -v {name}");
                assert_eq!(
                    fixture.prints(&[shell, "-c", &line], &format!("{real}:{guard}")),
                    format!("{guard}/{name}\n"),
                    "{shell}"
                );
            }
        }
    }

    /// Fails if a hook stops under `set -e` or `set -u`, needs word splitting
    /// or globbing, changes an option or `IFS`, or leaves a helper behind.
    /// The user's own file sets a few of them, and ends with a false test.
    #[test]
    fn lane_guard_hooks_survive_and_keep_the_shells_options() {
        let fixture = HookFixture::new();
        let HookFixture { guard, fake, .. } = &fixture;
        let path = format!("{guard}:{fake}:{SYSTEM_DIRS}");
        let expected = format!("{fake}:{guard}:{SYSTEM_DIRS}");
        let user = fixture.root.join("user's file");
        let options = "IFS=/:x\nset -eu\nset -o noglob\n[ -n '' ] && echo no\n";
        let probe = "printf '%s %s\\n' \"$PATH\" \"$-\"";
        for shell in shells(&["/bin/bash", "/bin/zsh"]) {
            for option in ["errexit", "nounset", "noglob", "allexport"] {
                let args = [shell, "-o", option, "-c", probe];
                let plain = printed(
                    fixture
                        .child(&args, &expected)
                        .env_remove("BASH_ENV")
                        .env("ZDOTDIR", "/none"),
                );
                assert_eq!(fixture.prints(&args, &path), plain, "{shell} {option}");
            }
            let left = fixture.prints(&[shell, "-c", "set"], &path);
            // `_` is the last word of the last command, whatever ran it.
            let leftover = left
                .lines()
                .find(|line| line.contains("mv_lane_") && !line.starts_with("_="));
            assert_eq!(leftover, None, "{shell}");

            fs::write(&user, options).unwrap();
            fs::write(fixture.root.join("home/.zshenv"), options).unwrap();
            let state = "printf '%s[%s]' \"$PATH\" \"$IFS\"; set -o";
            let mut command = fixture.child(&[shell, "-e", "-c", state], &path);
            let found = printed(command.env("MULTIVERSE_LANE_BASH_ENV", &user));
            assert!(
                found.starts_with(&format!("{expected}[/:x]")),
                "{shell}: {found}"
            );
            for option in ["errexit", "noglob"] {
                assert!(
                    found.lines().any(|line| {
                        line.split_whitespace().collect::<Vec<_>>() == [option, "on"]
                    }),
                    "{shell} {option}: {found}"
                );
            }
            fs::remove_file(fixture.root.join("home/.zshenv")).unwrap();
        }
        for option in [
            "ksh_arrays",
            "sh_word_split",
            "glob_subst",
            "warn_create_global",
        ] {
            for zsh in shells(&["/bin/zsh"]) {
                let args = [zsh, "-o", option, "-c", "printf %s \"$PATH\""];
                assert_eq!(fixture.prints(&args, &path), expected, "{option}");
            }
        }
    }

    /// Fails if a hook replaces a test's fake Herdr, or leaves a lane with
    /// none, or with the real one that a user's startup file exported,
    /// directly or through a link.
    #[test]
    fn lane_guard_hooks_replace_only_an_empty_or_the_real_herdr_path() {
        let fixture = HookFixture::new();
        let proxy = format!("{}/{LANE_HERDR_FILE}", fixture.guard);
        let link = fixture.root.join("herdr-link");
        std::os::unix::fs::symlink(format!("{}/herdr", fixture.real), &link).unwrap();
        let link = link.to_str().unwrap();
        let real = format!("{}/herdr", fixture.real);
        let fake = format!("{}/herdr", fixture.fake);
        for shell in shells(&["/bin/bash", "/bin/zsh"]) {
            for (value, expected) in [
                (None, &proxy),
                (Some(""), &proxy),
                (Some(proxy.as_str()), &proxy),
                (Some(real.as_str()), &proxy),
                (Some(link), &proxy),
                (Some(fake.as_str()), &fake),
            ] {
                // The grandchild shows that the value is exported.
                let line = format!("{shell} -c 'printf %s \"$HERDR_BIN_PATH\"; :'");
                let mut command = fixture.child(&[shell, "-u", "-c", &line], SYSTEM_DIRS);
                if let Some(value) = value {
                    command.env("HERDR_BIN_PATH", value);
                }
                assert_eq!(&printed(&mut command), expected, "{shell} {value:?}");
            }
        }
    }

    /// Fails if a child reads another startup file than it would outside a
    /// lane when a test sets its own `BASH_ENV`, `ZDOTDIR` or `HOME`, if the
    /// user's own files are lost, or if a second `lane-env.sh` changes
    /// anything. `HOME` counts because zsh reads it without a `ZDOTDIR`.
    #[test]
    fn lane_guard_hooks_read_the_startup_files_a_test_chose() {
        let fixture = HookFixture::new();
        let root = &fixture.root;
        for (dir, mark) in [("home", "user"), ("test home", "test"), ("zsh's", "zdot")] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(".zshenv"), format!("MARK={mark}\n")).unwrap();
        }
        fs::write(root.join("bash's"), "MARK=bash\n").unwrap();
        fs::write(root.join("mark"), "printf %s \"$MARK\"\n").unwrap();
        fs::write(root.join("nested"), "HOME=$TEST_HOME zsh ./mark\n").unwrap();
        for shell in shells(&["/bin/sh", "/bin/bash", "/bin/zsh", "/bin/dash"]) {
            let path = printed(&mut fixture.launched(shell, "printf %s \"$PATH\""));
            assert_eq!(
                path,
                format!("{}:{}:{SYSTEM_DIRS}", fixture.guard, fixture.fake),
                "{shell}"
            );
            let run = |command: &str, vars: &[(&str, &str)]| {
                let mut launched = fixture.launched(shell, command);
                launched.env("TEST_HOME", root.join("test home"));
                for (name, file) in vars {
                    launched.env(name, root.join(file));
                }
                printed(&mut launched)
            };
            for bash in shells(&["/bin/bash"]) {
                let own = format!("BASH_ENV=\"$HOME/../bash's\" {bash} ./mark");
                assert_eq!(run(&own, &[]), "bash", "{shell}");
                let chained = run(&format!("{bash} ./mark"), &[("BASH_ENV", "bash's")]);
                assert_eq!(chained, "bash", "{shell}");
            }
            if shells(&["/bin/zsh"]).is_empty() {
                continue;
            }
            assert_eq!(run("zsh ./mark", &[]), "user", "{shell}");
            assert_eq!(run("HOME=$TEST_HOME zsh ./mark", &[]), "test", "{shell}");
            assert_eq!(run("zsh ./nested", &[]), "test", "{shell}");
            let zdotdir = [("ZDOTDIR", "zsh's")];
            assert_eq!(run("zsh ./mark", &zdotdir), "zdot", "{shell}");
            assert_eq!(run("zsh ./nested", &zdotdir), "zdot", "{shell}");
            assert_eq!(
                run("ZDOTDIR=$TEST_HOME zsh ./mark", &zdotdir),
                "test",
                "{shell}"
            );
        }
    }

    /// Fails if the list misses a folder of dispatch's own `PATH` that holds
    /// a wrapped name, takes a relative entry, a guard or a file that cannot
    /// run, or if a bare Herdr name is not also known by its file.
    #[test]
    fn lane_guard_hooks_list_the_folders_that_hold_wrapped_programs() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let own = root.join("own").join(LANE_GUARD_DIR);
        let other = root.join("lane-guard/x").join(LANE_GUARD_DIR);
        let [bin, plain, dead] = ["bin", "plain", "dead"].map(|name| root.join(name));
        for (dir, name, mode) in [
            (&own, "ssh", 0o755),
            (&other, "ssh", 0o755),
            (&plain, "make", 0o755),
            (&dead, "ssh", 0o644),
            (&bin, "sftp", 0o755),
            (&bin, "herdr", 0o755),
        ] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(name), "#!/bin/sh\n").unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths(
            [
                &PathBuf::from("relative"),
                &own,
                &other,
                &plain,
                &dead,
                &bin,
            ]
            .map(PathBuf::as_path),
        )
        .unwrap();
        let hooks = LaneGuardHooks::resolve(&own, PathBuf::from("herdr"), Some(&path));
        let system = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from);
        assert_eq!(hooks.program_dirs[..4], system);
        assert_eq!(hooks.program_dirs[4..], *std::slice::from_ref(&bin));
        assert_eq!(hooks.herdr, [PathBuf::from("herdr"), bin.join("herdr")]);
    }

    /// The host search never picks a lane guard's own wrapper or a
    /// relative `PATH` entry.
    #[test]
    fn find_systemctl_skips_lane_guard_dirs_and_relative_entries() {
        let sandbox = tempfile::tempdir().unwrap();
        let other_guard = sandbox
            .path()
            .join(".multiverse/tasks/other/")
            .join(LANE_GUARD_DIR);
        let bin = sandbox.path().join("bin");
        for dir in [&other_guard, &bin] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("systemctl"), "#!/bin/sh\n").unwrap();
            fs::set_permissions(dir.join("systemctl"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let own_guard = sandbox.path().join("own").join(LANE_GUARD_DIR);
        let path = std::env::join_paths([
            PathBuf::from("relative"),
            other_guard.clone(),
            own_guard.clone(),
            bin.clone(),
        ])
        .unwrap();
        let found = find_systemctl(&own_guard, Some(&path));
        assert!(!found.starts_with(&other_guard), "{}", found.display());
        if !Path::new(SYSTEMCTL_PATH).exists() && !Path::new("/bin/systemctl").exists() {
            assert_eq!(found, bin.join("systemctl"));
            let none = find_systemctl(&own_guard, Some(other_guard.as_os_str()));
            assert_eq!(none, PathBuf::from(SYSTEMCTL_PATH));
        }
    }

    /// The fake real `ssh`: answers `-G` from a small table without any SSH
    /// configuration, and otherwise logs its arguments, copies stdin to
    /// stdout and exits 23. `build-alias` and `second-alias` are
    /// 192.0.2.7:2222, `db-prod` and `db-alias` are 192.0.2.5. For
    /// `git.example` it runs the requested `git-upload-pack`, and for
    /// `term.example` it dies of SIGTERM. An rsync server ends at once.
    const FAKE_SSH: &str = r#"#!/bin/sh
here=${0%/*}
if [ "$1" = -G ]; then
  shift
  user=me port= name= jump= host=
  while :; do
    OPTIND=1
    while getopts :Gl:p:J:o:vVQ:i: opt; do
      case $opt in
        l) user=$OPTARG ;;
        p) port=$OPTARG ;;
        J) jump=$OPTARG ;;
        o) case $OPTARG in HostName=*) name=${OPTARG#*=} ;; esac ;;
        V | Q) exit 0 ;;
      esac
    done
    shift "$((OPTIND - 1))"
    if [ -n "$host" ] || [ "$#" -eq 0 ]; then break; fi
    host=$1
    shift
  done
  [ -n "$host" ] || exit 255
  case $host in
    ssh://*)
      host=${host#ssh://}
      case $host in *:*) port=${host##*:} host=${host%:*} ;; esac
      ;;
  esac
  case $host in *@*) user=${host%@*} host=${host##*@} ;; esac
  case $host in
    build-alias | second-alias) : "${name:=192.0.2.7}" "${port:=2222}" ;;
    db-prod | db-alias) : "${name:=192.0.2.5}" ;;
    broken) exit 255 ;;
  esac
  printf 'user %s\nhostname %s\nport %s\n' "$user" "${name:-$host}" "${port:-22}"
  [ -z "$jump" ] || printf 'proxyjump %s\n' "$jump"
  exit 0
fi
for a in "$@"; do printf '[%s]' "$a" >> "$here/ssh.log"; done
printf '\n' >> "$here/ssh.log"
# Linux's rsync takes its own words back as an answer and then waits forever.
case " $* " in *" rsync --server "*) exit 23 ;; esac
for a in "$@"; do
  case $a in
    "git-upload-pack "*) eval "$a"; exit ;;
    term.example) kill -TERM $$ ;;
  esac
done
cat
exit 23
"#;

    /// A guard directory whose wrappers stand before [`FAKE_SSH`], with a
    /// space and a quote in the fakes' path.
    struct BuildHostFixture {
        _sandbox: tempfile::TempDir,
        root: PathBuf,
        dir: PathBuf,
        guard: SshGuard,
    }

    impl BuildHostFixture {
        fn new(policy: LaneRemote) -> Self {
            Self::with(Some(policy), &[])
        }

        /// The wrappers for a build host with `policy`, if any, and for
        /// `production` hosts given by name and resolved host name.
        fn with(policy: Option<LaneRemote>, production: &[(&str, &str)]) -> Self {
            let sandbox = mv_core::test_support::private_tempdir();
            let root = sandbox.path().canonicalize().unwrap();
            let bin = root.join("real 'bin'");
            DirBuilder::new().mode(0o700).create(&bin).unwrap();
            crate::usage::test_scripts::write_script(&bin.join("ssh"), FAKE_SSH, 0o700);
            for name in ["scp", "sftp"] {
                // Like the real ones: `-S` names the program, and the last
                // one wins.
                crate::usage::test_scripts::write_script(
                    &bin.join(name),
                    "#!/bin/sh\nprogram=/usr/bin/false\nwhile [ \"$1\" = -S ]; do program=$2; \
                     shift 2; done\nexec \"$program\" -x -- \"$@\"\n",
                    0o700,
                );
            }
            let dir = root.join(LANE_GUARD_DIR);
            let guard = SshGuard {
                build_host: policy.map(|policy| BuildHostGuard {
                    rule: BuildHostRule {
                        alias: "build-alias".into(),
                        policy,
                    },
                    resolved: ResolvedBuildHost {
                        hostname: "192.0.2.7".into(),
                        port: 2222,
                    },
                }),
                production: production
                    .iter()
                    .map(|(name, hostname)| ProductionHost {
                        name: (*name).into(),
                        hostname: Some((*hostname).into()),
                    })
                    .collect(),
                ssh: bin.join("ssh"),
                scp: bin.join("scp"),
                sftp: bin.join("sftp"),
            };
            write_ssh_guard(&dir, &guard).unwrap();
            let fixture = Self {
                _sandbox: sandbox,
                root,
                dir,
                guard,
            };
            // A tool that finds a wrapper through PATH cannot retry ETXTBSY,
            // so exec each one until that has passed. `ssh` first: the other
            // two start it.
            for name in ["ssh", "scp", "sftp"] {
                crate::usage::test_scripts::retry_etxtbsy(|| {
                    fixture
                        .command(name)
                        .arg("-V")
                        .stdin(std::process::Stdio::null())
                        .output()
                })
                .unwrap();
            }
            fixture.calls();
            fixture
        }

        /// The wrapper `name`, `git` or `rsync`, without a real HOME or SSH
        /// configuration. `PATH` starts with the guard and then the fakes, so
        /// a missing wrapper cannot lead to the host's own `ssh`.
        fn command(&self, name: &str) -> Command {
            let mut command = match name {
                "git" | "/usr/bin/rsync" => Command::new(name),
                _ => Command::new(self.dir.join(name)),
            };
            command
                .env_clear()
                .env("HOME", &self.root)
                .env(
                    "PATH",
                    format!(
                        "{}:{}:/usr/bin:/bin",
                        self.dir.display(),
                        self.guard.ssh.parent().unwrap().display()
                    ),
                )
                .env("MULTIVERSE_TASK_ID", "20261230-builder-abcdef");
            command
        }

        fn run(&self, name: &str, args: &[&str]) -> std::process::Output {
            let input = self.root.join("stdin");
            fs::write(&input, "input\n").unwrap();
            self.command(name)
                .args(args)
                .stdin(File::open(&input).unwrap())
                .output()
                .unwrap()
        }

        /// The fake `ssh`'s calls since the last look.
        fn calls(&self) -> String {
            let log = self.guard.ssh.with_file_name("ssh.log");
            let calls = fs::read_to_string(&log).unwrap_or_default();
            fs::write(&log, "").unwrap();
            calls
        }
    }

    fn bracketed(args: &[&str]) -> String {
        let words: String = args.iter().map(|arg| format!("[{arg}]")).collect();
        format!("{words}\n")
    }

    /// Fails if a spelling of the build host is missed, if `refuse` reaches
    /// the real `ssh` or prints more than its one line, or if `allow` changes
    /// an argument, stdin, stdout or the exit code or does not warn once.
    #[test]
    fn build_host_guard_applies_lane_remote_to_every_spelling_of_the_host() {
        let cases: &[&[&str]] = &[
            &["build-alias"],
            &["second-alias", "ls"],
            &["root@build-alias", "ls", "-G"],
            &["-l", "root", "build-alias"],
            &["-p", "2222", "192.0.2.7"],
            &["me@192.0.2.7", "-p", "2222", "ls"],
            &["ssh://build-alias"],
            &["ssh://me@192.0.2.7:2222", "ls"],
            &["-o", "HostName=192.0.2.7", "-p", "2222", "git.example"],
            &["-J", "jump.example", "build-alias"],
            &["-J", "build-alias", "other.example"],
            &["-J", "a@b.example,ssh://me@192.0.2.7:2222", "other.example"],
            &[
                "build-alias",
                "two  words",
                "it's",
                "",
                "a\nb",
                "$(false); *",
            ],
        ];
        for policy in [LaneRemote::Refuse, LaneRemote::Allow] {
            let fixture = BuildHostFixture::new(policy);
            for args in cases {
                let output = fixture.run("ssh", args);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(stderr.lines().count(), 1, "{policy:?} {args:?}: {stderr}");
                assert!(stderr.contains("20261230-builder-abcdef"), "{stderr}");
                if policy == LaneRemote::Refuse {
                    assert_eq!(output.status.code(), Some(BUILD_HOST_REFUSED_EXIT));
                    assert!(stderr.contains("lane_remote = \"refuse\""), "{stderr}");
                    assert!(stderr.contains("owed in result.md"), "{stderr}");
                    assert_eq!(output.stdout, b"", "{args:?}");
                    assert_eq!(fixture.calls(), "", "{args:?}");
                } else {
                    assert_eq!(output.status.code(), Some(23), "{args:?}");
                    assert!(stderr.contains("lane_remote = \"allow\""), "{stderr}");
                    assert_eq!(output.stdout, b"input\n", "{args:?}");
                    assert_eq!(fixture.calls(), bracketed(args));
                }
            }
        }
    }

    /// Fails if the guard touches another host or port, a call that connects
    /// to nothing (`-G`, `-V`, `-Q`), a call whose `-G` fails, or one that
    /// `heavy run` already allowed; or if it changes their arguments. The
    /// `-vG` case fails if only a leading `-G` is recognised.
    #[test]
    fn build_host_guard_leaves_everything_else_alone_in_both_modes() {
        let cases: &[&[&str]] = &[
            &[
                "other.example",
                "two  words",
                "it's",
                "",
                "a\nb",
                "$(false); *",
            ],
            &["other.example", "ssh", "build-alias"],
            &["192.0.2.7"],
            &["-p", "22", "build-alias"],
            &["-J", "jump.example", "other.example"],
            &["broken"],
            &[],
            &["-V"],
            &["-V", "build-alias"],
            &["-Q", "cipher"],
            &["-vG", "build-alias"],
            &["build-alias", "-v", "-G"],
        ];
        for policy in [LaneRemote::Refuse, LaneRemote::Allow] {
            let fixture = BuildHostFixture::new(policy);
            for args in cases {
                let output = fixture.run("ssh", args);
                assert_eq!(output.stderr, b"", "{policy:?} {args:?}");
                assert_eq!(output.status.code(), Some(23), "{policy:?} {args:?}");
                assert_eq!(output.stdout, b"input\n", "{args:?}");
                assert_eq!(fixture.calls(), bracketed(args));
            }
            let printed = fixture.run("ssh", &["-G", "build-alias"]);
            assert!(printed.status.success());
            assert_eq!(
                String::from_utf8_lossy(&printed.stdout),
                "user me\nhostname 192.0.2.7\nport 2222\n"
            );
            let heavy = fixture
                .command("ssh")
                .args(["build-alias", "ls"])
                .env("MULTIVERSE_HEAVY_HOST", "build-alias")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(heavy.status.code(), Some(23));
            assert_eq!(heavy.stderr, b"");
            assert_eq!(fixture.calls(), "[build-alias][ls]\n");
        }
    }

    /// Fails if `scp` or `sftp` starts its built-in `ssh` instead of the
    /// wrapper, loses an argument, or overrides the caller's own `-S`.
    #[test]
    fn build_host_guard_covers_scp_and_sftp_through_the_ssh_wrapper() {
        for name in ["scp", "sftp"] {
            let refuse = BuildHostFixture::new(LaneRemote::Refuse);
            let output = refuse.run(name, &["build-alias", "it's"]);
            assert_eq!(output.status.code(), Some(BUILD_HOST_REFUSED_EXIT));
            assert_eq!(refuse.calls(), "", "{name}");
            let output = refuse.run(name, &["other.example", "it's"]);
            assert_eq!(output.stderr, b"", "{name}");
            assert_eq!(refuse.calls(), "[-x][--][other.example][it's]\n");

            let allow = BuildHostFixture::new(LaneRemote::Allow);
            let output = allow.run(name, &["build-alias", "a b"]);
            assert_eq!(output.status.code(), Some(23), "{name}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
            assert_eq!(allow.calls(), "[-x][--][build-alias][a b]\n");

            let own = refuse.run(name, &["-S", "/bin/echo", "build-alias"]);
            assert_eq!(own.stdout, b"-x -- build-alias\n", "{name}");
        }
    }

    /// `git` finds `ssh` through PATH. Fails if the wrapper breaks the
    /// protocol stream of another host or alters the quoted remote command.
    #[test]
    fn build_host_guard_keeps_git_over_ssh_working() {
        let fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let repo = fixture.root.join("repo");
        let git = |args: &[&str]| {
            let output = fixture
                .command("git")
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let path = repo.to_str().unwrap();
        git(&["init", "-q", path]);
        git(&[
            "-C",
            path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let head = git(&["-C", path, "rev-parse", "HEAD"]);
        let refs = git(&["ls-remote", &format!("ssh://git@git.example{path}"), "HEAD"]);
        assert_eq!(refs, format!("{}\tHEAD\n", head.trim()));
        assert!(fixture.calls().contains("git@git.example"));
    }

    /// Fails if a wrapper stays between the caller and the real `ssh`
    /// (it would turn the signal into exit code 143), looks a missing one up
    /// on PATH, where it would find itself, or needs a program from PATH.
    #[test]
    fn build_host_guard_execs_the_recorded_program_and_never_searches_path() {
        use std::os::unix::process::ExitStatusExt;
        let mut fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let run = |fixture: &BuildHostFixture, name: &str, host: &str| {
            crate::usage::test_scripts::retry_etxtbsy(|| {
                Command::new(fixture.dir.join(name))
                    .arg(host)
                    .env_clear()
                    .env("PATH", &fixture.dir)
                    .stdin(std::process::Stdio::null())
                    .output()
            })
            .unwrap()
        };
        let killed = run(&fixture, "ssh", "term.example");
        assert_eq!(killed.status.signal(), Some(15), "{killed:?}");

        let missing = fixture.root.join("missing");
        fixture.guard.ssh = missing.join("ssh");
        fixture.guard.scp = missing.join("scp");
        fixture.guard.sftp = missing.join("sftp");
        write_ssh_guard(&fixture.dir, &fixture.guard).unwrap();
        for name in ["ssh", "scp", "sftp"] {
            let output = run(&fixture, name, "other.example");
            assert_eq!(output.status.code(), Some(127), "{name}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let real = missing.join(name);
            assert!(
                stderr.contains("the real program is missing")
                    && stderr.contains(real.to_str().unwrap()),
                "{stderr}"
            );
        }
    }

    /// Fails if the search records a lane guard's wrapper (this lane's or
    /// another's), if the alias is not resolved, or if a failed `ssh -G`
    /// leaves the alias itself uncovered or goes unreported.
    #[test]
    fn build_host_guard_resolves_the_alias_and_skips_guard_directories() {
        let fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let own = fixture.root.join("own").join(LANE_GUARD_DIR);
        let other = fixture.root.join("lane-guard/x").join(LANE_GUARD_DIR);
        for dir in [&own, &other] {
            write_ssh_guard(dir, &fixture.guard).unwrap();
        }
        let path = std::env::join_paths([
            own.as_path(),
            other.as_path(),
            fixture.guard.ssh.parent().unwrap(),
        ])
        .unwrap();
        let rule = |alias: &str| BuildHostRule {
            alias: alias.into(),
            policy: LaneRemote::Refuse,
        };
        let none = ProductionHostRule::default();
        let resolve = |rule| SshGuard::resolve(&own, Some(rule), &none, Some(&path));
        let (found, warnings) = resolve(rule("build-alias"));
        assert_eq!(found, fixture.guard);
        assert!(warnings.is_empty(), "{warnings:?}");

        let (found, warnings) = resolve(rule("broken"));
        let resolved = found.build_host.unwrap().resolved;
        assert_eq!(resolved.hostname, "broken");
        assert_eq!(resolved.port, 22);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("could not resolve [heavy] build_host"));
    }

    const PRODUCTION: &[(&str, &str)] = &[
        ("web-prod.example.invalid", "web-prod.example.invalid"),
        ("db-prod", "192.0.2.5"),
        ("2001:db8::5", "2001:db8::5"),
    ];

    fn assert_production_refusal(output: &std::process::Output, name: &str, case: &str) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        for part in [
            "20261230-builder-abcdef",
            "production_hosts",
            format!("\"{name}\"").as_str(),
            format!("--allow-production-host {name} ").as_str(),
            "nothing was sent",
        ] {
            assert!(stderr.contains(part), "{case}: {part}: {stderr}");
        }
        assert_eq!(output.stdout, b"", "{case}");
    }

    /// Fails if a spelling of a production host is missed, by name, by what
    /// it resolves to, on another port or through a jump; if the build host's
    /// `allow` or a `heavy run` lifts the rule; or if the real `ssh` runs.
    #[test]
    fn production_hosts_are_refused_in_every_spelling_whatever_lane_remote_says() {
        let cases: &[(&str, &[&str])] = &[
            ("db-prod", &["db-prod"]),
            ("db-prod", &["DB-Prod", "ls"]),
            ("db-prod", &["db-alias", "ls", "-G"]),
            ("db-prod", &["-l", "root", "-p", "2222", "192.0.2.5"]),
            ("db-prod", &["root@192.0.2.5", "-p", "2222", "ls"]),
            ("db-prod", &["ssh://me@db-alias:2222"]),
            ("db-prod", &["-o", "HostName=192.0.2.5", "other.example"]),
            // The name counts even when it now stands for another address.
            ("db-prod", &["-o", "HostName=192.0.2.99", "db-prod"]),
            ("db-prod", &["-J", "db-prod", "other.example"]),
            (
                "db-prod",
                &["-J", "a@b.example,ssh://me@192.0.2.5:2222", "c"],
            ),
            (
                "web-prod.example.invalid",
                &["me@Web-Prod.Example.INVALID.", "two  words", "it's", ""],
            ),
            ("2001:db8::5", &["2001:DB8::5"]),
            (
                "2001:db8::5",
                &["-J", "me@[2001:db8::5]:2222", "other.example"],
            ),
        ];
        for policy in [None, Some(LaneRemote::Allow), Some(LaneRemote::Refuse)] {
            let fixture = BuildHostFixture::with(policy, PRODUCTION);
            for (name, args) in cases {
                for heavy in [None, Some("build-alias")] {
                    let mut command = fixture.command("ssh");
                    if let Some(host) = heavy {
                        command.env("MULTIVERSE_HEAVY_HOST", host);
                    }
                    let output = command.args(*args).output().unwrap();
                    let case = format!("{policy:?} {heavy:?} {args:?}");
                    assert_eq!(
                        output.status.code(),
                        Some(BUILD_HOST_REFUSED_EXIT),
                        "{case}"
                    );
                    assert_production_refusal(&output, name, &case);
                    assert_eq!(fixture.calls(), "", "{case}");
                }
            }
        }
    }

    /// Fails if the rule touches another host, a call that only prints, or
    /// what `lane_remote` decides about the build host.
    #[test]
    fn production_hosts_leave_every_other_call_alone() {
        let passes: &[&[&str]] = &[
            &["other.example", "two  words", "it's", "", "$(false); *"],
            &["other.example", "ssh", "db-prod"],
            &["my-db-prod"],
            &["db-prod.example"],
            &["192.0.2.55"],
            &["-J", "jump.example", "other.example"],
            &["-V", "db-prod"],
            &["-vG", "db-prod"],
            &["db-prod", "-v", "-G"],
            &["broken"],
            &[],
        ];
        for policy in [None, Some(LaneRemote::Allow), Some(LaneRemote::Refuse)] {
            let fixture = BuildHostFixture::with(policy, PRODUCTION);
            for args in passes {
                let output = fixture.run("ssh", args);
                assert_eq!(output.stderr, b"", "{policy:?} {args:?}");
                assert_eq!(output.status.code(), Some(23), "{policy:?} {args:?}");
                assert_eq!(output.stdout, b"input\n", "{args:?}");
                assert_eq!(fixture.calls(), bracketed(args));
            }
            let printed = fixture.run("ssh", &["-G", "db-prod"]);
            assert!(printed.status.success());
            assert_eq!(
                String::from_utf8_lossy(&printed.stdout),
                "user me\nhostname 192.0.2.5\nport 22\n"
            );
            let output = fixture.run("ssh", &["build-alias"]);
            let (code, text) = match policy {
                None => (23, ""),
                Some(LaneRemote::Allow) => (23, "lane_remote = \"allow\""),
                Some(LaneRemote::Refuse) => (2, "lane_remote = \"refuse\""),
            };
            assert_eq!(output.status.code(), Some(code), "{policy:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(text), "{policy:?}: {stderr}");
            assert_eq!(stderr.is_empty(), policy.is_none(), "{stderr}");
        }
    }

    /// Fails if a program that starts `ssh` itself gets past the wrapper:
    /// `scp` and `sftp` have a path built in, `git` and `rsync` look it up.
    #[test]
    fn production_hosts_are_refused_to_scp_sftp_git_and_rsync() {
        let fixture = BuildHostFixture::with(None, PRODUCTION);
        for name in ["scp", "sftp"] {
            let output = fixture.run(name, &["db-alias", "it's"]);
            assert_production_refusal(&output, "db-prod", name);
            assert_eq!(fixture.calls(), "", "{name}");
            let output = fixture.run(name, &["other.example", "it's"]);
            assert_eq!(output.stderr, b"", "{name}");
            assert_eq!(fixture.calls(), "[-x][--][other.example][it's]\n");
        }
        for (program, args) in [
            ("git", ["ls-remote", "ssh://git@db-prod/none"]),
            ("/usr/bin/rsync", ["root@192.0.2.5:/none", "copy"]),
        ] {
            if program.starts_with('/') && !Path::new(program).exists() {
                eprintln!("skipping unavailable {program}");
                continue;
            }
            for (host, refused) in [("", true), ("other.example", false)] {
                let args = args.map(|arg| match host {
                    "" => arg.to_owned(),
                    host => arg.replace("db-prod", host).replace("192.0.2.5", host),
                });
                let output = fixture
                    .command(program)
                    .args(&args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .current_dir(&fixture.root)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                assert!(!output.status.success(), "{program} {args:?}");
                if refused {
                    assert_production_refusal(&output, "db-prod", program);
                    assert_eq!(fixture.calls(), "", "{program}");
                } else {
                    let calls = fixture.calls();
                    assert!(calls.contains("other.example"), "{program}: {output:?}");
                }
            }
        }
    }

    /// Fails if a name that cannot be resolved is dropped or goes unreported,
    /// if an allowed host stays refused, or if allowing one opens another:
    /// `db-alias` is a second listed name for `db-prod`'s address.
    #[test]
    fn production_hosts_resolve_at_dispatch_and_only_the_named_one_is_allowed() {
        let fixture = BuildHostFixture::new(LaneRemote::Refuse);
        let path = fixture.guard.ssh.parent().unwrap().as_os_str().to_owned();
        let own = fixture.root.join("own").join(LANE_GUARD_DIR);
        let hosts = ["db-prod", "db-alias", "192.0.2.5", "broken", "Web.invalid"];
        let resolve = |allowed: &[&str]| {
            let rule = ProductionHostRule {
                hosts: hosts.map(String::from).to_vec(),
                allowed: allowed.iter().map(|name| name.to_string()).collect(),
            };
            let (guard, warnings) = SshGuard::resolve(&own, None, &rule, Some(&path));
            assert_eq!(guard.build_host, None);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("could not resolve production host \"broken\""));
            guard
        };
        let host = |name: &str, hostname: Option<&str>| ProductionHost {
            name: name.into(),
            hostname: hostname.map(String::from),
        };
        let others = [
            host("broken", Some("broken")),
            host("Web.invalid", Some("Web.invalid")),
        ];
        let guard = resolve(&[]);
        assert_eq!(guard.ssh, fixture.guard.ssh);
        assert_eq!(
            guard.production[..3],
            ["db-prod", "db-alias", "192.0.2.5"].map(|name| host(name, Some("192.0.2.5")))
        );
        assert_eq!(guard.production[3..], others);

        let guard = resolve(&["db-prod"]);
        assert_eq!(guard.production[0], host("db-alias", None));
        assert_eq!(guard.production[1..], others);
        write_ssh_guard(&fixture.dir, &guard).unwrap();
        for args in [["db-prod", "ls"], ["192.0.2.5", "ls"]] {
            assert_eq!(fixture.run("ssh", &args).status.code(), Some(23));
            assert_eq!(fixture.calls(), bracketed(&args));
        }
        for (args, name) in [
            (["db-alias", "ls"], "db-alias"),
            (["web.invalid", "ls"], "Web.invalid"),
        ] {
            assert_production_refusal(&fixture.run("ssh", &args), name, name);
            assert_eq!(fixture.calls(), "", "{name}");
        }
    }

    /// Fails if a lane starts although its wrappers could not be written: a
    /// folder stands where `ssh` belongs.
    #[test]
    fn dispatch_starts_no_agent_when_the_ssh_wrappers_cannot_be_written() {
        for command_route in [false, true] {
            let (_sandbox, mut store, mut fake) = fixture();
            let production = BuildHostFixture::with(None, PRODUCTION);
            store.ssh_guard = Some(production.guard.clone());
            if command_route {
                store.launch.kind = "claude".into();
                store.launch.command = Some("wrapper".into());
                fake.command_route = true;
            }
            let guard = lane_guard_dir(&store.launch).unwrap();
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(guard.join("ssh/in-the-way"))
                .unwrap();
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("cannot write the lane's ssh wrappers"),
                "{error}"
            );
            assert!(fake.called("agent", "start").is_empty());
            assert!(fake.called("pane", "run").is_empty());
        }
    }

    /// Both launch routes write the wrappers beside the service-manager ones,
    /// `0555`, and without a build host neither writes any. Fails if a route
    /// skips the write, or if a lane without a build host gets an `ssh`.
    #[test]
    fn dispatch_installs_the_build_host_guard_only_with_a_build_host() {
        for command_route in [false, true] {
            for configured in [false, true] {
                let (_sandbox, mut store, mut fake) = fixture();
                let host = BuildHostFixture::new(LaneRemote::Allow);
                store.ssh_guard = configured.then(|| host.guard.clone());
                if command_route {
                    store.launch.kind = "claude".into();
                    store.launch.command = Some("wrapper".into());
                    fake.command_route = true;
                }
                let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
                let guard = lane_guard_dir(&task.launch).unwrap();
                assert!(guard.join("launchctl").exists());
                for (name, script) in ssh_guard_scripts(&guard, &host.guard) {
                    let path = guard.join(name);
                    assert_eq!(path.exists(), configured, "{name}");
                    if configured {
                        assert_eq!(fs::read_to_string(&path).unwrap(), script);
                        let mode = fs::metadata(&path).unwrap().permissions().mode();
                        assert_eq!(mode & 0o777, 0o555, "{name}");
                    }
                }
            }
        }
    }

    /// The accidental stub write must fail before any byte of the fake
    /// target changes; the wrapper must preserve argv and the exit code.
    #[test]
    fn lane_herdr_proxy_is_read_only_and_forwards_arguments_and_status() {
        let (sandbox, mut store, _fake) = fixture();
        fs::create_dir_all(&store.launch.cwd).unwrap();
        let binary = sandbox.0.join("fake herdr's binary");
        let source = "#!/bin/sh\nfor arg in \"$@\"; do printf '<%s>\\n' \"$arg\"; done\nexit 23\n";
        crate::usage::test_scripts::write_script(&binary, source, 0o700);
        let original_binary = fs::read(&binary).unwrap();
        store
            .launch
            .environment
            .retain(|(key, _)| key != "HERDR_BIN_PATH");
        store.launch.environment.push((
            "HERDR_BIN_PATH".into(),
            binary.to_string_lossy().into_owned(),
        ));
        write_lane_herdr_proxy(&store.launch).unwrap();
        let guard = install_lane_guard(&store.launch).unwrap();
        let wrapper = guard.join(LANE_HERDR_FILE);
        assert!(!wrapper.starts_with(&store.launch.cwd));
        assert_eq!(
            fs::symlink_metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o555
        );
        let original = fs::read(&wrapper).unwrap();
        // Root bypasses Unix mode bits. The mode assertion above still
        // applies when the build host runs tests as root.
        if mv_core::proc::current_uid() != 0 {
            let error = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&wrapper)
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        }
        assert_eq!(fs::read(&wrapper).unwrap(), original);
        let output = Command::new(&wrapper)
            .args(["agent", "list", "two words", "it's", "", "$(false); *"])
            .env_clear()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(
            output.stdout,
            b"<agent>\n<list>\n<two words>\n<it's>\n<>\n<$(false); *>\n"
        );
        assert_eq!(fs::read(&binary).unwrap(), original_binary);
        // A bare Herdr token keeps PATH lookup with the guard prepended.
        let bin = sandbox.0.join("path-bin");
        fs::create_dir(&bin).unwrap();
        crate::usage::test_scripts::write_script(&bin.join("herdr"), source, 0o700);
        store
            .launch
            .environment
            .retain(|(key, _)| key != "HERDR_BIN_PATH");
        store
            .launch
            .environment
            .push(("HERDR_BIN_PATH".into(), "herdr".into()));
        write_lane_herdr_proxy(&store.launch).unwrap();
        let output = Command::new(&wrapper)
            .arg("from-PATH")
            .env_clear()
            .env("PATH", std::env::join_paths([&guard, &bin]).unwrap())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(output.stdout, b"<from-PATH>\n");
    }

    #[test]
    fn dispatch_binds_the_herdr_proxy_in_both_launch_routes() {
        for command_route in [false, true] {
            let (sandbox, mut store, mut fake) = fixture();
            let binary = sandbox.0.join("isolated-herdr");
            if command_route {
                store.launch.command = Some("wrapper".into());
                fake.command_route = true;
                fake.composer_kind = Some("codex");
            }
            let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            let guard = lane_guard_dir(&task.launch).unwrap();
            let wrapper = guard.join(LANE_HERDR_FILE);
            let binding = format!("HERDR_BIN_PATH={}", wrapper.display());
            assert_eq!(
                task.launch.environment,
                store
                    .launch
                    .environment
                    .iter()
                    .cloned()
                    .chain([
                        ("MULTIVERSE_TASK_ID".into(), task.launch.task_id.clone()),
                        ("MULTIVERSE_PROJECT".into(), "sandbox".into()),
                    ])
                    .collect::<Vec<_>>()
            );
            let profile: toml_edit::DocumentMut = task
                .launch
                .native_args
                .iter()
                .find(|arg| arg.starts_with("permissions.fleet.filesystem="))
                .unwrap()
                .parse()
                .unwrap();
            let state = sandbox.0.join("runtime");
            assert!(guard.starts_with(&state));
            assert_eq!(
                profile["permissions"]["fleet"]["filesystem"][state.to_str().unwrap()].as_str(),
                Some("read")
            );
            // `writer's lane` cannot sit in a deny glob, so the profile lists
            // the lane's existing siblings, the original binary included.
            assert_eq!(
                profile["permissions"]["fleet"]["filesystem"][binary.to_str().unwrap()].as_str(),
                Some("deny")
            );
            let splits = fake.called("pane", "split");
            assert!(splits[0].argv.contains(&binding));
            assert!(!splits[0]
                .argv
                .iter()
                .any(|arg| arg.contains(binary.to_str().unwrap())));
            if command_route {
                let line =
                    command_launch_line(&task.launch.cwd, "wrapper", &task.launch.native_args)
                        .unwrap();
                let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
                assert_eq!(script, guarded_launch_script(&task.launch, &line));
                // Only that deny may name the binary: the same script without
                // the profile argument never does, and nothing binds it.
                let other_args: Vec<String> = task
                    .launch
                    .native_args
                    .iter()
                    .filter(|arg| !arg.starts_with("permissions.fleet.filesystem="))
                    .cloned()
                    .collect();
                let other_line =
                    command_launch_line(&task.launch.cwd, "wrapper", &other_args).unwrap();
                assert!(!guarded_launch_script(&task.launch, &other_line)
                    .contains(binary.to_str().unwrap()));
                assert!(!script.split("HERDR_BIN_PATH=").skip(1).any(|value| value
                    .trim_start_matches(['\'', '"'])
                    .starts_with(binary.to_str().unwrap())));
            }
            // Restore the wrapper even when pane/user startup inherited
            // the original path. No fake or real Herdr is executed here.
            let output = Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(
                        "{} && printf '%s' \"$HERDR_BIN_PATH\"",
                        lane_guard_setup_line(&guard)
                    ),
                ])
                .env_clear()
                .env("HOME", &sandbox.0)
                .env("HERDR_BIN_PATH", &binary)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, wrapper.to_string_lossy().as_bytes());
            let hooks = LaneGuardHooks::resolve(&guard, binary.clone(), None);
            for (name, script, _) in lane_guard_startup_scripts(&guard, &hooks) {
                assert!(
                    script.contains(&format!(
                        "HERDR_BIN_PATH={}\n",
                        quote(&wrapper.to_string_lossy())
                    )),
                    "{name}"
                );
                // The hooks name the original only to recognise it.
                let quoted = quote(&binary.to_string_lossy());
                assert_eq!(script.contains(&quoted), name != "lane-env.sh", "{name}");
                assert!(
                    !script.contains(&format!("HERDR_BIN_PATH={quoted}")),
                    "{name}"
                );
            }
            // Reinstalling startup guards on a retry leaves the proxy's
            // read-only mode and original target intact. Prune removes it.
            let original = fs::read(&wrapper).unwrap();
            install_lane_guard(&task.launch).unwrap();
            assert_eq!(fs::read(&wrapper).unwrap(), original);
            assert_eq!(
                fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
                0o555
            );
            assert!(remove_lane_guard(
                &sandbox.0.join("runtime"),
                &task.launch.project_root,
                &task.launch.task_id
            )
            .unwrap());
            assert!(!wrapper.exists());
        }
    }

    #[test]
    fn lane_herdr_proxy_refuses_a_guard_inside_the_worktree() {
        let (_sandbox, mut store, _fake) = fixture();
        let state = store.launch.cwd.join("state");
        fs::create_dir_all(&state).unwrap();
        store
            .launch
            .environment
            .retain(|(key, _)| key != "MULTIVERSE_STATE_DIR");
        store.launch.environment.push((
            "MULTIVERSE_STATE_DIR".into(),
            state.to_string_lossy().into_owned(),
        ));
        let error = write_lane_herdr_proxy(&store.launch).unwrap_err();
        assert!(
            error.to_string().contains("outside the worktree"),
            "{error}"
        );
        assert!(!state.join("lane-guard").exists());
    }

    /// Card `20261220-b-b69dd6`: both launch routes write the guard
    /// (`0700` directory, `0755` wrappers naming `/bin/launchctl`) in
    /// isolated fleet state, and `launch.sh`'s first line puts it
    /// first on `PATH`. Falsifier: skip `install_lane_guard` in either
    /// route and its half fails.
    #[test]
    fn dispatch_installs_the_lane_guard_on_both_routes() {
        let check_guard = |launch: &PreparedLaunch| {
            let guard = lane_guard_dir(launch).unwrap();
            assert!(!guard.starts_with(&launch.cwd));
            assert!(guard.starts_with(
                launch
                    .environment
                    .iter()
                    .find(|(key, _)| key == "MULTIVERSE_STATE_DIR")
                    .unwrap()
                    .1
                    .as_str()
            ));
            assert!(!task_dir(launch).join(LANE_GUARD_DIR).exists());
            let meta = fs::symlink_metadata(&guard).unwrap();
            assert!(meta.is_dir());
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
            for name in ["launchctl", "systemctl", "launchd"] {
                let mode = fs::metadata(guard.join(name)).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o755, "{name} mode {mode:o}");
            }
            assert!(fs::read_to_string(guard.join("launchctl"))
                .unwrap()
                .contains("real='/bin/launchctl'\n"));
            guard
        };

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper".into());
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let guard = check_guard(&task.launch);
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert_eq!(
            script.lines().next().unwrap(),
            lane_guard_setup_line(&guard)
        );

        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let guard = check_guard(&task.launch);
        let runs = fake.called("pane", "run");
        assert!(
            runs[0].argv[4].ends_with(&format!(" && {}", lane_guard_setup_line(&guard))),
            "{}",
            runs[0].argv[4]
        );
    }

    #[test]
    fn lane_guard_missing_or_relative_launch_state_refuses_both_routes() {
        for command_route in [false, true] {
            for state in [None, Some("relative-state")] {
                let (_sandbox, mut store, mut fake) = fixture();
                store
                    .launch
                    .environment
                    .retain(|(key, _)| key != "MULTIVERSE_STATE_DIR");
                if let Some(value) = state {
                    store
                        .launch
                        .environment
                        .push(("MULTIVERSE_STATE_DIR".into(), value.into()));
                }
                if command_route {
                    store.launch.command = Some("wrapper".into());
                    fake.command_route = true;
                }
                let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("lane guard requires an absolute MULTIVERSE_STATE_DIR"),
                    "{error}"
                );
                assert!(fake.called("agent", "start").is_empty());
                assert!(fake.called("pane", "run").is_empty());
                assert!(!task_dir(&store.launch).join(LANE_GUARD_DIR).exists());
            }
        }
    }

    #[test]
    fn lane_guard_namespaces_projects_with_the_same_task_id() {
        let (_sandbox, store, _fake) = fixture();
        let first = lane_guard_dir(&store.launch).unwrap();
        let mut second = store.launch.clone();
        second.project_root = second.project_root.join("other-project");
        assert_ne!(first, lane_guard_dir(&second).unwrap());
    }

    #[test]
    fn lane_guard_installs_and_removes_through_a_symlinked_state_ancestor() {
        let (sandbox, mut store, _fake) = fixture();
        let real = sandbox.0.join("real");
        let link = sandbox.0.join("link");
        fs::create_dir_all(real.join("state")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let state = link.join("state");
        store.launch.environment = vec![(
            "MULTIVERSE_STATE_DIR".into(),
            state.to_string_lossy().into_owned(),
        )];

        let guard = install_lane_guard(&store.launch).unwrap();
        assert!(guard.starts_with(real.join("state/lane-guard")));
        assert_eq!(guard.canonicalize().unwrap(), guard);
        assert!(guard.join("launchctl").is_file());
        assert!(
            remove_lane_guard(&state, &store.launch.project_root, &store.launch.task_id).unwrap()
        );
        assert!(!guard.exists());
        assert!(real.join("state").is_dir());
        assert!(
            !remove_lane_guard(&state, &store.launch.project_root, &store.launch.task_id).unwrap()
        );
    }

    #[test]
    fn lane_guard_install_and_removal_refuse_symlinks_at_or_below_guard_root() {
        for depth in [0, 1, 2] {
            let (sandbox, mut store, _fake) = fixture();
            let state = sandbox.0.join("runtime");
            let root = state.join("lane-guard");
            let guard = lane_guard_dir(&store.launch).unwrap();
            let linked = match depth {
                0 => root.clone(),
                1 => root.join(
                    guard
                        .strip_prefix(&root)
                        .unwrap()
                        .components()
                        .next()
                        .unwrap(),
                ),
                _ => guard.clone(),
            };
            let target = sandbox.0.join("target");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("launchctl"), "unchanged").unwrap();
            fs::create_dir_all(linked.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &linked).unwrap();
            // Reach the trusted state through a symlink as well. Only this
            // prefix may be resolved; resolving the whole guard would escape.
            let state_link = sandbox.0.join("state-link");
            std::os::unix::fs::symlink(&state, &state_link).unwrap();
            store.launch.environment = vec![(
                "MULTIVERSE_STATE_DIR".into(),
                state_link.to_string_lossy().into_owned(),
            )];

            let error = install_lane_guard(&store.launch).unwrap_err();
            assert!(
                error.to_string().contains("not a real directory"),
                "{error}"
            );
            assert!(remove_lane_guard(
                &state_link,
                &store.launch.project_root,
                &store.launch.task_id
            )
            .is_err());
            assert!(fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                fs::read_to_string(target.join("launchctl")).unwrap(),
                "unchanged"
            );
            assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        }
    }

    #[test]
    fn lane_guard_install_and_removal_refuse_unresolvable_state() {
        let (sandbox, mut store, _fake) = fixture();
        let state = sandbox.0.join("missing-state");
        store.launch.environment = vec![(
            "MULTIVERSE_STATE_DIR".into(),
            state.to_string_lossy().into_owned(),
        )];
        let error = install_lane_guard(&store.launch).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot canonicalize lane guard state directory"),
            "{error}"
        );
        let error = remove_lane_guard(&state, &store.launch.project_root, &store.launch.task_id)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot canonicalize lane guard state directory"),
            "{error}"
        );
        assert!(!state.exists());
    }

    #[test]
    fn pane_run_checked_refuses_a_line_herdr_would_not_type() {
        let long = "x".repeat(argv::PANE_RUN_LINE_LIMIT);
        let error = pane_run_checked("w1:p1", &long).unwrap_err().to_string();
        assert!(error.contains("1024 bytes"), "{error}");
        assert!(!error.contains("retry"), "{error}");
        assert!(pane_run_checked("w1:p1", "cd '/x' && unset A").is_ok());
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

    #[test]
    fn quote_command_words_keeps_assignment_prefixes_unquoted_but_quotes_their_values() {
        assert_eq!(
            quote_command_words("CACHE=1 claude-interactive").unwrap(),
            "CACHE='1' 'claude-interactive'"
        );
        assert_eq!(
            quote_command_words("A=1 B=two claude-interactive").unwrap(),
            "A='1' B='two' 'claude-interactive'"
        );
    }

    #[test]
    fn quote_command_words_preserves_quoted_spaces_and_embedded_single_quotes() {
        assert_eq!(
            quote_command_words(r#"WRAPPER='a b' tool --prompt 'two words'"#).unwrap(),
            "WRAPPER='a b' 'tool' '--prompt' 'two words'"
        );
        assert_eq!(
            quote_command_words(r#"wrapper 'it'"'"'s ready' "it's ready" it\'s"#).unwrap(),
            r#"'wrapper' 'it'"'"'s ready' 'it'"'"'s ready' 'it'"'"'s'"#
        );
        assert_eq!(
            quote_command_words(r#"A='one two' B="it's ready" wrapper C='three four'"#).unwrap(),
            r#"A='one two' B='it'"'"'s ready' 'wrapper' 'C=three four'"#
        );
    }

    #[test]
    fn quote_command_words_keeps_plain_commands_byte_identical() {
        assert_eq!(
            quote_command_words(" \tA=1 B=two wrapper --prompt two words\n").unwrap(),
            "A='1' B='two' 'wrapper' '--prompt' 'two' 'words'"
        );
        assert_eq!(
            quote_command_words("A= _B2=x wrapper C=three").unwrap(),
            "A='' _B2='x' 'wrapper' 'C=three'"
        );
        assert_eq!(quote_command_words(" \t\n").unwrap(), "");
    }

    #[test]
    fn command_words_handles_empty_words_adjacent_quotes_and_shell_escapes() {
        for (command, expected) in [
            (
                r#"wrapper '' "" pre'two words'post"#,
                vec!["wrapper", "", "", "pretwo wordspost"],
            ),
            (
                r#"wrapper two\ words 'a\b' "a\qb" "a\"b" "a\\b""#,
                vec!["wrapper", "two words", "a\\b", "a\\qb", "a\"b", "a\\b"],
            ),
            (
                r#"wrapper "\$value" "\`value\`""#,
                vec!["wrapper", "$value", "`value`"],
            ),
            (
                "wrapper one\\\ntwo \\\n \"three\\\nfour\"",
                vec!["wrapper", "onetwo", "threefour"],
            ),
        ] {
            assert_eq!(command_words(command).unwrap(), expected, "{command:?}");
        }
    }

    #[test]
    fn quote_command_words_round_trips_values_through_an_isolated_shell() {
        let (sandbox, _store, fake) = fixture();
        let command = quote_command_words(
            r#"WRAPPER='a b' OTHER="it's ready" wrapper --prompt 'two words' '' "a\qb" "\$literal" '$(ignored)' '; ignored' '# literal'"#,
        ).unwrap();
        let script =
            format!("wrapper() {{ printf '%s\\n' \"$WRAPPER\" \"$OTHER\" \"$@\"; }}; {command}");
        let output = Command::new("/bin/sh")
            .args(["-c", &script])
            .env_clear()
            .env("HERDR_BIN_PATH", &fake.script)
            .env("HOME", &sandbox.0)
            .env("HERDR_PLUGIN_CONFIG_DIR", sandbox.0.join("config"))
            .env("HERDR_PLUGIN_STATE_DIR", sandbox.0.join("runtime"))
            .current_dir(&sandbox.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "a b\nit's ready\n--prompt\ntwo words\n\na\\qb\n$literal\n$(ignored)\n; ignored\n# literal\n"
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn quote_command_words_rejects_unbalanced_quotes_and_trailing_escapes() {
        for (command, reason) in [
            ("wrapper 'two words", "unbalanced single quote"),
            ("A=\"two words", "unbalanced double quote"),
            ("wrapper two\\", "trailing escape"),
        ] {
            let error = quote_command_words(command).unwrap_err();
            assert!(matches!(error, RunnerError::Refused(_)), "{error}");
            assert_eq!(
                error.to_string(),
                format!("config error: invalid launch command: {reason}")
            );
        }
    }

    #[test]
    fn malformed_launch_command_is_rejected_before_brief_or_herdr_calls() {
        for command in ["wrapper 'two words", "A=\"two words", "wrapper two\\"] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.launch.command = Some(command.into());
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("config error: invalid launch command:"),
                "{error}"
            );
            assert!(fake.calls.is_empty());
            assert!(!task_dir(&store.launch).exists());
            assert!(store.dispatched.is_empty());
            assert_eq!(store.locks.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn command_route_writes_shell_quoted_wrapper_arguments() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command =
            Some(r#"WRAPPER='a b' tool --prompt 'two words' "it's ready""#.into());
        store.launch.native_args = vec!["--native".into(), "three words".into()];
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert_eq!(
            script,
            guarded_launch_script(
                &task.launch,
                &format!(
                    "cd {} && unset MULTIVERSE_NEXUS_TOKEN && {}",
                    quote(&task.launch.cwd.to_string_lossy()),
                    r#"WRAPPER='a b' 'tool' '--prompt' 'two words' 'it'"'"'s ready' '--native' 'three words'"#
                )
            )
        );
        assert_eq!(fake.called("pane", "run").len(), 1);
        assert!(fake.called("agent", "start").is_empty());
    }

    /// Card `20261207-b-942d0e`: the public helper the dispatch preview
    /// prints is byte-for-byte the line the runner writes to `launch.sh`
    /// for a quoted wrapper, and refuses malformed quoting with the same
    /// error the runner's dispatch does.
    #[test]
    fn command_launch_line_is_the_launch_script_line_byte_for_byte() {
        let (_sandbox, mut store, mut fake) = fixture();
        let command = "WRAPPER='a b' tool --flag 'x y'";
        store.launch.kind = "claude".into();
        store.launch.command = Some(command.into());
        store.launch.native_args = vec!["--native".into(), "three words".into()];
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        let line =
            command_launch_line(&task.launch.cwd, command, &task.launch.native_args).unwrap();
        assert_eq!(script, guarded_launch_script(&task.launch, &line));
        assert!(
            line.ends_with(" && WRAPPER='a b' 'tool' '--flag' 'x y' '--native' 'three words'"),
            "{line}"
        );
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("wrapper 'two words".into());
        let refused = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        let previewed =
            command_launch_line(&store.launch.cwd, "wrapper 'two words", &[]).unwrap_err();
        assert_eq!(
            previewed.to_string(),
            "config error: invalid launch command: unbalanced single quote"
        );
        assert!(
            refused.to_string().starts_with(&previewed.to_string()),
            "{refused}"
        );
    }

    #[test]
    fn lane_env_launch_script_byte_equals_the_shared_launch_builder() {
        let (_sandbox, mut store, mut fake) = fixture();
        let path = store.launch.project_root.join("lane.env");
        fs::write(&path, "CANARY=private-canary-456\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        store.lane_env_file = Some(path.clone());
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper --flag 'two words'".into());
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let line = command_launch_line_with_env(
            &task.launch.cwd,
            task.launch.command.as_deref().unwrap(),
            &task.launch.native_args,
            Some(&path),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap(),
            guarded_launch_script(&task.launch, &line)
        );
        assert!(!line.contains("private-canary-456"));
        assert!(line.contains(&format!(
            " && unset MULTIVERSE_NEXUS_TOKEN && {{ if [ -r {path} ] && set -a && . {path}; then set +a;",
            path = quote(&path.to_string_lossy())
        )));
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

    /// Card `20261207-b-942d0e`: the pane title names the program after a
    /// quoted assignment, not a fragment of the assignment's value, and a
    /// malformed command falls back to `kind`.
    #[test]
    fn pane_label_names_the_program_after_a_quoted_assignment() {
        let (_sandbox, mut store, _fake) = fixture();
        store.launch.kind = "claude".into();
        for command in ["ENV='a b' tool", "A=1 B=\"x y\" tool --k=v", "tool"] {
            store.launch.command = Some(command.into());
            let label = pane_label(&store.launch);
            assert!(label.contains(" · tool · "), "{command:?} -> {label}");
        }
        store.launch.command = Some("ENV='a b tool".into());
        assert!(pane_label(&store.launch).contains(" · claude · "));
    }

    /// Card `20261207-b-942d0e`: proves `start_agent_in_pane` and
    /// `command_launch_line` share one launch-line builder rather than
    /// duplicating quoting logic that merely happens to agree.
    // Revert-mutation: inline quote_command_words + native_args in start_agent_in_pane (or duplicate it in command_launch_line) and launch.sh misses the distinctive sentinel returned by command_launch_line.
    #[test]
    fn start_agent_in_pane_routes_launch_sh_through_command_launch_line() {
        struct HookGuard(Option<CommandLaunchLineHook>);
        impl Drop for HookGuard {
            fn drop(&mut self) {
                COMMAND_LAUNCH_LINE_HOOK.set(self.0);
            }
        }
        fn distinctive_line(
            cd: &str,
            command: &str,
            native_args: &[String],
        ) -> Result<String, RunnerError> {
            Ok(format!(
                "{cd} && SENTINEL_SINGLE_SOURCE {command} [{}]",
                native_args.join("|")
            ))
        }

        let _guard = HookGuard(
            COMMAND_LAUNCH_LINE_HOOK.replace(Some(distinctive_line as CommandLaunchLineHook)),
        );
        let (_sandbox, mut store, mut fake) = fixture();
        let command = "WRAPPER='a b' tool --flag 'x y'";
        store.launch.kind = "claude".into();
        store.launch.command = Some(command.into());
        store.launch.native_args = vec!["--native".into(), "three words".into()];
        fake.command_route = true;

        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let expected =
            command_launch_line(&task.launch.cwd, command, &task.launch.native_args).unwrap();
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert!(expected.contains("SENTINEL_SINGLE_SOURCE"), "{expected}");
        assert_eq!(script, guarded_launch_script(&task.launch, &expected));
    }

    /// Card `20261207-b-942d0e`: a quoted program path containing spaces
    /// renders as the unquoted path in the pane title, not a whitespace split.
    // Revert-mutation: revert pane_label from command_words to split_whitespace and "'/opt/my tool/bin' --x" labels as "'/opt/my" instead of "/opt/my tool/bin".
    #[test]
    fn pane_label_unquotes_a_quoted_program_path() {
        let (_sandbox, mut store, _fake) = fixture();
        store.launch.kind = "claude".into();
        for command in [
            "'/opt/my tool/bin' --x",
            "ENV='a b' '/opt/my tool/bin' --x",
            "\"/opt/my tool/bin\" --x",
        ] {
            store.launch.command = Some(command.into());
            let label = pane_label(&store.launch);
            assert!(
                label.contains(" · /opt/my tool/bin · "),
                "{command:?} -> {label}"
            );
        }
    }

    /// Card `20261207-b-942d0e`: empty or whitespace-only commands (and
    /// assignment-only commands with no program word) fall back to `kind`.
    // Revert-mutation: drop the launch.kind fallback in pane_label (e.g. default to "") and empty/whitespace-only commands no longer label as "claude".
    #[test]
    fn pane_label_falls_back_to_kind_for_empty_or_whitespace_only_commands() {
        let (_sandbox, mut store, _fake) = fixture();
        store.launch.kind = "claude".into();
        for command in ["", "   ", "\t\n  ", "ENV='a b'"] {
            store.launch.command = Some(command.into());
            let label = pane_label(&store.launch);
            assert!(label.contains(" · claude · "), "{command:?} -> {label}");
        }
    }

    #[test]
    fn quote_command_words_neutralizes_shell_metacharacters_after_the_prefix() {
        // A config value is "trusted", but every word after the leading
        // `NAME=value` assignments is still quoted rather than spliced
        // raw into the pane's shell string — an injected `;`, `$(...)`,
        // or backtick becomes an inert literal argument, not executable
        // shell syntax, once it is inside single quotes.
        let script = quote_command_words("CACHE=1 wrapper; rm -rf /tmp/pwned").unwrap();
        assert_eq!(script, "CACHE='1' 'wrapper;' 'rm' '-rf' '/tmp/pwned'");

        let script = quote_command_words("$(touch /tmp/pwned)").unwrap();
        assert_eq!(script, "'$(touch' '/tmp/pwned)'");
    }

    #[test]
    fn quote_command_words_treats_a_non_identifier_equals_word_as_the_program() {
        // "2=weird" cannot be a shell assignment (names cannot start with
        // a digit), so it is quoted whole like any other word, and every
        // following word is treated as past the prefix too.
        assert_eq!(
            quote_command_words("2=weird CACHE=1 wrapper").unwrap(),
            "'2=weird' 'CACHE=1' 'wrapper'"
        );
    }

    #[test]
    fn re_dispatch_never_overwrites_a_brief_and_respects_reserved_names() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.taken.insert("example-builder".into());
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(task.launch.agent_name, "example-builder-2");
        let brief = task_dir(&task.launch).join("brief.md");
        fs::write(&brief, "first attempt").unwrap();
        let before = fake.called("pane", "split").len();
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        assert_eq!(fs::read_to_string(brief).unwrap(), "first attempt");
        assert_eq!(fake.called("pane", "split").len(), before);
    }

    #[test]
    fn dispatch_refuses_a_leftover_task_dir_and_leaves_its_status_alone() {
        // Revert mutation: let write_brief accept an existing task directory.
        let (_sandbox, mut store, mut fake) = fixture();
        let leftover = task_dir(&store.launch);
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("status"), "done\n").unwrap();
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        assert_eq!(
            fs::read_to_string(leftover.join("status")).unwrap(),
            "done\n"
        );
        assert!(!leftover.join("brief.md").exists());
    }

    #[test]
    fn each_dispatch_writes_its_own_private_launch_id_before_it_is_recorded() {
        // Revert mutation: drop write_launch_id from write_brief, or call it
        // after record_dispatch.
        let mut seen = HashSet::new();
        for _ in 0..2 {
            let (_sandbox, mut store, mut fake) = fixture();
            let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            let dir = task_dir(&task.launch);
            let id = mv_state::tasks::read_launch_id(&dir).expect("launch id written");
            assert_eq!(store.launch_ids, std::slice::from_ref(&id));
            let mode = fs::metadata(dir.join(mv_state::tasks::LAUNCH_ID_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(seen.insert(id), "two dispatches shared a launch id");
        }
    }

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
    fn replace_task_dir(task: &Dispatched) {
        let dir = task_dir(&task.launch);
        fs::rename(&dir, dir.with_file_name("moved-away")).unwrap();
        fs::create_dir(&dir).unwrap();
    }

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

    #[test]
    fn agent_start_retry_exhausted_still_fails_the_dispatch() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.start_failures = usize::MAX;
        store.shell_retry = Duration::from_millis(5);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("not an available shell"));
        assert!(fake.called("agent", "start").len() >= 2);
        assert_eq!(fake.called("pane", "close").len(), 1);
        assert_eq!(store.failed_to_start.len(), 1);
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

    #[test]
    fn stalled_prompt_is_retried_at_most_twice() {
        for stalled in [1, 2] {
            let (_sandbox, mut store, mut fake) = fixture();
            fake.stalled_prompts = stalled;
            let result = dispatch(&mut store, &mut fake, "w52:p1", &timing());
            assert_eq!(result.is_ok(), stalled == 1);
            assert_eq!(fake.called("agent", "prompt").len(), 2);
            assert_eq!(store.released, usize::from(stalled == 2));
        }
    }

    // --- Submission verification (card `20261106-b-19efc6`): a codex pane
    // dispatched by the Python fleet binary sat idle ~70 minutes with the
    // brief still sitting, unsubmitted, in its own input box — `agent
    // prompt` had returned success and `state_change_seq` had already
    // moved from the keystrokes alone. `deliver_prompt` must not accept
    // that as landed; it must require the composer to actually clear, try
    // one bare Enter if it does not, and fail the dispatch loudly rather
    // than leave a silent idle lane. ---

    #[test]
    fn prompt_lands_without_a_stuck_paste_and_never_needs_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(prompts.len(), 1, "no stuck paste, no Enter ever sent");
        assert!(!prompts[0].argv[4].is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_stuck_paste_is_submitted_with_one_bare_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the original paste, then exactly one Enter — never a second full retype"
        );
        assert!(
            prompts[0].argv[4].contains("brief.md"),
            "first send carries the real brief: {:?}",
            prompts[0].argv[4]
        );
        assert_eq!(
            fake.called("agent", "send-keys")[0].argv[4],
            "Enter",
            "the nudge must be a bare Enter, not the brief retyped"
        );
        assert_eq!(store.started, [task.launch.agent_name]);
        assert_eq!(fake.called("agent", "send-keys").len(), 1);
    }

    #[test]
    fn a_claude_dropped_enter_is_submitted_via_send_keys() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        fake.stuck_pastes = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        let keys = fake.called("agent", "send-keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(
            &keys[0].argv[3..],
            [task.launch.agent_name.clone(), "Enter".into()]
        );
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_enter_error_refuses_without_polling_or_retyping() {
        for (returncode, stderr_error) in [(0, false), (0, true), (1, false)] {
            let (_sandbox, mut store, mut fake) = fixture();
            fake.stuck_pastes = 1;
            let envelope = json!({"error": {
                "code": "send_keys_refused", "message": "injected Enter refusal"
            }});
            fake.enter_error = Some(CommandResult {
                argv: Vec::new(),
                returncode,
                stdout: String::new(),
                stderr: if stderr_error {
                    envelope.to_string()
                } else {
                    String::new()
                },
                payload: if stderr_error { None } else { Some(envelope) },
                protocol_error: None,
            });
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(matches!(error, RunnerError::Refused(_)), "{error}");
            assert!(error.to_string().contains("Enter retry"), "{error}");
            assert!(
                error.to_string().contains("injected Enter refusal"),
                "{error}"
            );
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert_eq!(fake.called("agent", "send-keys").len(), 1);
            let retry = fake
                .calls
                .iter()
                .position(|call| call.argv[2] == "send-keys")
                .unwrap();
            // Dispatch may read the pane to classify its failure, but must
            // never resume confirm_submitted's agent-state polling.
            assert!(!fake.calls[retry + 1..]
                .iter()
                .any(|call| call.argv[1] == "agent" && call.argv[2] == "get"));
            assert!(store.started.is_empty());
            assert_eq!(store.failed_to_start.len(), 1);
        }
    }

    #[test]
    fn a_paste_that_not_even_enter_submits_fails_the_dispatch_loudly() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = usize::MAX;
        fake.enter_submits = false;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the original paste, then exactly one Enter — no silent idle lane, \
             and no third attempt that would retype the brief into a composer \
             that has already shown it will not submit"
        );
        let keys = fake.called("agent", "send-keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].argv[4], "Enter");
        assert!(
            error.to_string().contains("still shows the prompt"),
            "{error}"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
    }

    // --- Reviewer HOLD `20261106-reviewer-731eab`: a whole-pane
    // `text.contains(&prompt)` reads a brief retained in scrollback after
    // real submission as "still unsubmitted", so the one bare Enter above
    // can land on whatever the agent's fresh prompt shows next — including
    // editor ghost text. `deliver_prompt`/`confirm_submitted` must look
    // only at the pane's own composer region (`prompt_still_in_composer`),
    // never the whole pane. ---

    #[test]
    fn a_brief_retained_in_scrollback_never_draws_a_phantom_enter_into_ghost_text() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.leave_scrollback_ghost = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the brief landed and scrolled into history; its own composer \
             now holds unrelated ghost text, which a whole-pane match would \
             wrongly read as the brief still sitting there and answer with \
             an Enter — composer-scoped evidence must not"
        );
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_dialog_between_paste_and_enter_is_never_answered_with_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.dialog_after_paste = Some("Do you trust the files in this folder?");
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original paste only — a dialog opening before any landing \
             confirmation must never be answered with a bare Enter"
        );
        assert!(store.started.is_empty());
        // Card `20261122-b-1961a6`: still parked on that trust dialog, so
        // not recorded `failed-to-start`.
        assert!(store.failed_to_start.is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    // --- Second Critic HOLD `20261106-reviewer-f7aaf4`: a composer still
    // holding the brief is not, on its own, licence for `deliver_prompt` to
    // press its own bare Enter. A *fresh* `agent get` read, taken right
    // before that key, must show the agent genuinely idle — a failed,
    // unknown, or non-idle (`Working`/`Blocked`) read must refuse the Enter
    // and fail the dispatch loudly instead. Separately, `confirm_submitted`
    // must not let a polling budget whose every `agent get` failed pass as
    // "not submitted" — that is zero evidence, not negative evidence. ---

    #[test]
    fn a_failed_fresh_read_before_the_key_refuses_the_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Fail);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original paste only — a fresh read that failed right before \
             the key must never be treated as licence to press Enter anyway"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_working_agent_still_holding_the_brief_on_the_fresh_read_refuses_the_enter() {
        // Card `20261122-b-4530a3`: the fresh read is taken only after the
        // composer was seen still holding the brief, so Working there is
        // not "landed late". With no budget left to wait for idle, the
        // dispatch fails plainly instead of recording `started`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Working);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("stayed Working"), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original paste only — never a retype"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_blocked_agent_on_the_fresh_read_before_the_key_refuses_the_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Blocked);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the composer still shows the brief, but the fresh read says the \
             agent is Blocked on a dialog this text scan did not recognise — \
             never press Enter into that"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_polling_budget_with_zero_successful_reads_is_not_evidence_of_anything() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("get");
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "every `agent get` failed outright; `confirm_submitted` must \
             refuse to treat that as 'not submitted, go on and consider \
             Enter' — it must fail loudly instead, never reaching a bare \
             Enter: {:?}",
            fake.called("agent", "prompt")
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    // --- `deliver_prompt_to` extension (card `20261106-b-f174b0`): the same
    // stuck-paste submission check above — composer-specific evidence only,
    // one bare Enter gated on a fresh idle/done read, never a key into a
    // dialog or ghost text — now lives in `deliver_prompt_to` itself, which
    // `deliver_prompt` merely formats a prompt for. These regressions call
    // `deliver_prompt_to` directly, against the pane an ordinary dispatch
    // already landed into, the same way `commands::activity::nudge_one`
    // (nudge) and `commands::start`'s `--reseed` re-point do: a second
    // prompt sent to an already-running agent, not a first dispatch. ---

    /// Land an ordinary first prompt via `dispatch`, then hand back the
    /// agent/pane a nudge or reseed call site would already have found live,
    /// plus `fake`'s own current `state_change_seq` as the baseline the next
    /// `deliver_prompt_to` call should use — mirroring how a real caller
    /// reads `LiveAgent::state_change_seq` from a fresh listing rather than
    /// reusing the baseline `dispatch` itself used.
    fn nudge_fixture() -> (Sandbox, Store, Fake, Dispatched, u64) {
        let (sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let baseline = checked(
            &mut fake,
            argv::agent_get(&task.launch.agent_name),
            COMMAND_TIMEOUT,
        )
        .ok()
        .and_then(|result| {
            result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], &task.launch.agent_name, &task.pane))
        })
        .expect("dispatch must leave a readable agent behind")
        .1;
        fake.calls.clear();
        (sandbox, store, fake, task, baseline)
    }

    /// Long enough to clear `GHOST_ECHO_RISK_CHARS`, so the regressions
    /// below that actually press the bare Enter exercise that path itself
    /// rather than being short-circuited by the ghost-echo length gate —
    /// which gets its own dedicated regression further down.
    const LONG_NUDGE: &str = "please resume the dispatched task and write its result file";

    fn claude_nudge_fixture() -> (Sandbox, Store, Fake, Dispatched, u64) {
        boxed_nudge_fixture("claude")
    }

    /// [`nudge_fixture`] for a vendor whose input box opens with `❯`.
    fn boxed_nudge_fixture(kind: &str) -> (Sandbox, Store, Fake, Dispatched, u64) {
        let (sandbox, store, fake, mut task, baseline) = nudge_fixture();
        task.launch.kind = kind.into();
        fake.edit(|state| {
            let agent = state["agents"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|agent| agent["name"] == task.launch.agent_name)
                .unwrap();
            agent["agent"] = json!(kind);
            state["text"][&task.pane] = json!("❯ ");
        });
        (sandbox, store, fake, task, baseline)
    }

    #[test]
    fn unreadable_submission_new_placeholder_gets_one_enter_then_confirms_clear() {
        for placeholder in ["❯ [Pasted text #1]", "❯ [Pasted text #1 +12 lines]"] {
            let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
            fake.stuck_pastes = 1;
            fake.stuck_composer_text = Some(placeholder);
            deliver_prompt_to(
                &mut fake,
                &task.launch.agent_name,
                &task.pane,
                LONG_NUDGE,
                "claude",
                baseline,
                &timing(),
            )
            .expect("the one Enter must clear the collapsed paste");
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert_eq!(fake.called("agent", "send-keys").len(), 1);
        }
    }

    #[test]
    fn unreadable_submission_idle_without_a_marker_refuses_without_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("The prompt was typed but the input box is off screen");
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "claude",
            baseline,
            &timing(),
        )
        .expect_err("moved sequence without a readable composer is not submission");
        assert!(
            error.to_string().contains("prompt not submitted"),
            "{error}"
        );
        assert!(
            error.to_string().contains("input box could not be read"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn unreadable_submission_placeholder_that_stays_refuses_after_one_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("❯ [Pasted text #1 +12 lines]");
        fake.enter_submits = false;
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "claude",
            baseline,
            &timing(),
        )
        .expect_err("a placeholder still present after Enter is not submitted");
        assert!(
            error.to_string().contains("prompt not submitted"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert_eq!(fake.called("agent", "send-keys").len(), 1);
    }

    #[test]
    fn unreadable_submission_preexisting_placeholder_gets_no_prompt_and_no_enter() {
        for before in [
            "❯ [Pasted text #1]\n────",
            "❯ [Pasted text #1 +12 lines]\n────",
        ] {
            let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
            fake.edit(|state| state["text"][&task.pane] = json!(before));
            let error = deliver_prompt_to(
                &mut fake,
                &task.launch.agent_name,
                &task.pane,
                LONG_NUDGE,
                "claude",
                baseline,
                &timing(),
            )
            .expect_err("a human's existing collapsed draft must be left alone");
            assert!(error.to_string().contains(input_line::TYPING), "{error}");
            assert!(input_line::nothing_was_sent(&error));
            assert!(fake.called("agent", "prompt").is_empty());
            assert!(fake.called("agent", "send-keys").is_empty());
        }
    }

    /// A first brief goes out even when the box is off screen, but then a
    /// collapsed paste in it may be a person's, so it never earns Enter.
    #[test]
    fn unreadable_submission_placeholder_after_an_unseen_box_refuses_without_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.edit(|state| state["text"][&task.pane] = json!("The input box is off screen"));
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("❯ [Pasted text #1 +12 lines]");
        let error = deliver_brief_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "claude",
            baseline,
            &timing(),
        )
        .expect_err("nothing says whose paste this is");
        assert!(
            error.to_string().contains("prompt not submitted"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    /// Card `20261229-b-39a0c4`: the prompt sits unsubmitted and a person
    /// typed on behind it. Enter would submit both as one message.
    #[test]
    fn a_stuck_prompt_with_a_persons_text_behind_it_gets_no_enter() {
        for held in [
            "❯ please resume the dispatched task and write its result file and also\n────",
            "❯ [Pasted text #1 +12 lines] and also\n────",
        ] {
            let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
            fake.stuck_pastes = 1;
            fake.stuck_composer_text = Some(held);
            let error = deliver_prompt_to(
                &mut fake,
                &task.launch.agent_name,
                &task.pane,
                LONG_NUDGE,
                "claude",
                baseline,
                &timing(),
            )
            .expect_err("Enter would submit the person's text too");
            assert!(
                error.to_string().contains("holds more than the prompt"),
                "{error}"
            );
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert!(fake.called("agent", "send-keys").is_empty());
        }
    }

    /// The gap a person can still type in is as small as it can be: the call
    /// before every prompt and every Enter is the styled read of the box.
    #[test]
    fn nothing_sits_between_the_input_box_check_and_the_prompt_or_the_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        let mut checked_sends = 0;
        for pair in fake.calls.windows(2) {
            if matches!(pair[1].argv[2].as_str(), "prompt" | "send-keys") {
                assert_eq!(pair[0].argv[1..3], ["pane", "read"], "{:?}", pair[0].argv);
                assert!(pair[0].argv.iter().any(|arg| arg == "--ansi"));
                checked_sends += 1;
            }
        }
        assert_eq!(checked_sends, 2, "one prompt and one Enter");
    }

    #[test]
    fn a_first_brief_is_not_typed_behind_a_half_typed_line() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(HALF_TYPED);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains(input_line::TYPING), "{error}");
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    /// A Codex screen with a person's unsent text in the input box.
    const HALF_TYPED: &str = "Ready >\n› half a line\n\n  sample-model · 90% left\n";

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
    fn unreadable_submission_short_prompt_keeps_no_marker_success() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("The input box is off screen");
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "continue",
            "claude",
            baseline,
            &timing(),
        )
        .unwrap();
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_lands_without_a_stuck_paste_and_never_needs_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "no stuck paste, no Enter ever sent"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_submits_a_stuck_paste_with_one_bare_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the original nudge, then exactly one Enter — never a second full retype"
        );
        assert_eq!(prompts[0].argv[4], LONG_NUDGE);
        let keys = fake.called("agent", "send-keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].argv[4], "Enter");
    }

    #[test]
    fn deliver_prompt_to_fails_loudly_when_not_even_enter_submits() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = usize::MAX;
        fake.enter_submits = false;
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original nudge, then exactly one Enter — no silent unconfirmed \
             nudge, and no third attempt that would retype it into a composer \
             that has already shown it will not submit"
        );
        assert!(
            error.to_string().contains("still shows the prompt"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "send-keys").len(), 1);
    }

    #[test]
    fn deliver_prompt_to_never_answers_a_dialog_opened_after_the_nudge_with_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.dialog_after_paste = Some("Do you trust the files in this folder?");
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original nudge only — a dialog opening before any landing \
             confirmation must never be answered with a bare Enter"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    // --- Card `20261122-b-1961a6`: grok's first-run folder-trust dialog
    // ("Do you trust the contents of this directory? y/n") is
    // needs-attention, never failed while it is up, and the brief is
    // (re-)delivered once a later read shows it cleared. ---

    const GROK_TRUST: &str =
        include_str!("../../../tests/fixtures/sandbox-dialog/grok-trust-directory.txt");

    /// A readiness budget long enough for the trust-clear wait to take its
    /// second read; every other budget stays zero, as in [`timing`].
    fn trust_clear_timing() -> Timing {
        Timing {
            readiness: Duration::from_secs(5),
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        }
    }

    /// Whether an `agent get` (a [`confirm_submitted`] poll) was issued
    /// after the last `agent prompt` this fake saw.
    fn confirmed_after_last_prompt(fake: &Fake) -> bool {
        let last_prompt = fake
            .calls
            .iter()
            .rposition(|c| c.argv[1] == "agent" && c.argv[2] == "prompt")
            .expect("a prompt was sent");
        fake.calls[last_prompt..]
            .iter()
            .any(|c| c.argv[1] == "agent" && c.argv[2] == "get")
    }

    fn grok_fixture() -> (Sandbox, Store, Fake) {
        let (sandbox, mut store, fake) = fixture();
        store.launch.kind = "grok".into();
        (sandbox, store, fake)
    }

    #[test]
    fn the_grok_trust_dialog_is_classified_as_a_trust_dialog() {
        assert_eq!(attention_reason(GROK_TRUST), Some(TRUST_DIALOG));
        assert_eq!(
            dialog_or_menu_reason(GROK_TRUST, "grok").as_deref(),
            Some("dialog (trust dialog)")
        );
        // The question line alone, without the reconstructed frame.
        assert_eq!(
            attention_reason("Do you trust the contents of this directory? y/n"),
            Some(TRUST_DIALOG)
        );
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
    fn a_grok_trust_dialog_at_startup_delivers_the_brief_once_it_clears() {
        let (_sandbox, mut store, mut fake) = grok_fixture();
        fake.banner = Some(GROK_TRUST);
        fake.trust_clears_after_reads = Some(1);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &trust_clear_timing()).unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the brief is delivered exactly once, after the dialog clears"
        );
        assert!(confirmed_after_last_prompt(&fake));
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn a_trust_dialog_that_swallows_the_brief_re_sends_it_once_after_it_clears() {
        let (_sandbox, mut store, mut fake) = grok_fixture();
        fake.dialog_after_paste = Some(GROK_TRUST);
        fake.trust_clears_after_reads = Some(1);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &trust_clear_timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            2,
            "the swallowed send plus exactly one re-send of the same brief"
        );
        assert_eq!(prompts[0].argv[4], prompts[1].argv[4]);
        assert!(confirmed_after_last_prompt(&fake));
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn deliver_prompt_to_re_sends_at_most_once_when_the_trust_dialog_returns() {
        let (_sandbox, _store, mut fake, task, baseline) = boxed_nudge_fixture("grok");
        fake.dialog_after_paste = Some(GROK_TRUST);
        fake.dialog_after_paste_repeats = 1;
        // The second dialog would clear too: an unbounded re-send would
        // then send a third time and land.
        fake.trust_clears_after_reads = Some(1);
        fake.trust_clear_repeats = 1;
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "grok",
            baseline,
            &trust_clear_timing(),
        )
        .unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert_eq!(fake.called("agent", "prompt").len(), 2);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_still_refuses_a_trust_dialog_already_up_before_sending() {
        // A nudge/reseed caller skips a parked pane at once; only a send
        // the dialog swallowed earns the wait-and-re-send.
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.edit(|state| state["text"][&task.pane] = json!(GROK_TRUST));
        // Would clear on the second read — a waiting caller would then send.
        fake.trust_clears_after_reads = Some(1);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "grok",
            baseline,
            &trust_clear_timing(),
        )
        .unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert!(fake.called("agent", "prompt").is_empty());
    }

    #[test]
    fn a_grok_dispatch_pre_trusts_the_project_root_and_lane_in_its_own_grok_home() {
        let (sandbox, mut store, mut fake) = grok_fixture();
        let grok_home = sandbox.0.join("grok-home");
        store
            .launch
            .environment
            .retain(|(key, _)| key == "MULTIVERSE_STATE_DIR");
        store
            .launch
            .environment
            .push(("GROK_HOME".into(), grok_home.to_string_lossy().into()));
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let rendered = fs::read_to_string(grok_home.join("trusted_folders.toml")).unwrap();
        let doc: toml_edit::DocumentMut = rendered.parse().unwrap();
        for path in [&store.launch.project_root, &store.launch.cwd] {
            let key = fs::canonicalize(path)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                doc["folders"][key.as_str()]["trusted"].as_bool(),
                Some(true),
                "{key} not pre-trusted in {rendered}"
            );
        }
    }

    #[test]
    fn a_codex_dispatch_writes_no_grok_trust_store() {
        let (sandbox, mut store, mut fake) = fixture();
        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert!(!sandbox.0.join("config/trusted_folders.toml").exists());
    }

    // --- Card `20261204-b-5c4414`: wait for Antigravity's idle prompt
    // before the first brief, verify delivery, retry once, and never
    // answer a trust dialog. Codex/claude/grok argv is unchanged. ---

    const AGY_IDLE: &str =
        include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");

    // Observed startup footer excerpt reported in card `20261204-b-693616`
    // and this task's brief; unlike AGY_IDLE, it has no lone `>` line.
    const AGY_STARTUP_FOOTER: &str = "  ? for shortcuts\n  Auto mode\n";

    // Antigravity 1.5.24's single-line composer, without a shortcuts footer.
    const AGY_INLINE_AUTO_MODE: &str = "Antigravity CLI\n\n  > Auto mode\n";

    // Sanitized Antigravity 1.5.25 idle screen from card `20261205-b-bcbb27`.
    const AGY_1_5_25_IDLE: &str = r"      ▄▀▀▄        Antigravity CLI 1.5.25
     ▀▀▀▀▀▀       user@example.com (Plan)
    ▀▀▀▀▀▀▀▀      Gemini 4 Neon (High)
   ▄▀▀    ▀▀▄     ~/Code/example
  ▄▀▀      ▀▀▄

────────────────────────────────────────────────────────────
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)
────────────────────────────────────────────────────────────
? for shortcuts                                    auto · Gemini 4 Neon · high · AI Credits: 2000
";

    const AGY_TRUST: &str = "Do you trust the contents of this project?\n\n\
         > Yes, I trust this folder\n  No, I don't trust this folder\n";

    // Sanitized Antigravity 1.5.25 screen a few seconds after it accepted
    // a brief (card `20261206-b-f80020`, task f420d2's pane capture): its
    // generating footer contains `esc to cancel` alongside session telemetry
    // and a live braille spinner above the composer.
    const AGY_GENERATING: &str = "● Explored 1 file (brief.md) (ctrl+o to expand)

  I've read the task brief and will now inspect the layout.

● Ran (git status && ls -la) (ctrl+o to expand)
⣾  Target scope strictly restricts modifications to documentation files... 4s
─────────────────────────────────────────────────────────────────────────────
>
─────────────────────────────────────────────────────────────────────────────
esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000
";

    const AGY_MENU: &str = "? Select a mode\n\
         > Auto mode\n  Review mode\n\n\
         Enter to select · ↑/↓ to navigate · Esc to cancel\n";

    const AGY_MENU_ESC_ONLY: &str = "? Search commands\n\
         > /model\n  /help\n\n\
         Esc to cancel\n";

    fn agy_fixture() -> (Sandbox, Store, Fake) {
        let (sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "antigravity".into();
        store
            .launch
            .environment
            .retain(|(key, _)| key == "MULTIVERSE_STATE_DIR");
        store.launch.environment.push((
            "HOME".into(),
            sandbox.0.join("home").to_string_lossy().into(),
        ));
        store.launch.cwd = store
            .launch
            .project_root
            .join(".multiverse/worktrees")
            .join(&store.launch.task_id);
        store.launch.native_args =
            argv::native_args("test-model", "antigravity", Some("high"), &store.launch.cwd);
        fake.banner = Some(AGY_IDLE);
        (sandbox, store, fake)
    }

    fn seed_agy_settings(sandbox: &Sandbox, folders: Value) -> (PathBuf, Vec<u8>) {
        let path = sandbox.0.join("home/.gemini/antigravity-cli/settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec(&json!({
            "trustedWorkspaces": folders, "model": "preserve-me",
            "permissions": {"deny": ["write_file(.env)"]}
        }))
        .unwrap();
        fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }

    #[test]
    fn an_agy_dispatch_pre_trusts_only_its_task_lane_in_the_launch_home() {
        for kind in ["antigravity", "agy"] {
            let (sandbox, mut store, mut fake) = agy_fixture();
            store.launch.kind = kind.into();
            let root = fs::canonicalize(&store.launch.project_root).unwrap();
            let (path, before) = seed_agy_settings(&sandbox, json!([root, "/existing/project"]));
            dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            let after: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            let mut expected: Value = serde_json::from_slice(&before).unwrap();
            expected["trustedWorkspaces"]
                .as_array_mut()
                .unwrap()
                .push(json!(fs::canonicalize(&store.launch.cwd).unwrap()));
            assert_eq!(after, expected);
            assert_eq!(fake.called("agent", "start").len(), 1);
        }
    }

    #[test]
    fn an_untrusted_agy_project_keeps_its_settings_and_trust_dialog_behavior() {
        let (sandbox, mut store, mut fake) = agy_fixture();
        let (path, before) = seed_agy_settings(&sandbox, json!(["/another/project"]));
        fake.banner = Some(AGY_TRUST);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert_eq!(
            failed_to_start_reason(&error),
            "needs-attention:trust-dialog"
        );
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_settings_error_warns_and_still_leaves_the_dialog_unanswered() {
        let (sandbox, mut store, mut fake) = agy_fixture();
        let (path, _) = seed_agy_settings(&sandbox, json!([]));
        fs::write(&path, b"{broken json").unwrap();
        fake.banner = Some(AGY_TRUST);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_trust_dialog(&error));
        assert_eq!(fs::read(path).unwrap(), b"{broken json");
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("could not pre-trust Antigravity")));
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn agy_pre_trust_skips_custom_commands_other_kinds_and_outside_paths() {
        for variant in ["custom", "codex", "outside"] {
            let (sandbox, mut store, _fake) = agy_fixture();
            let root = fs::canonicalize(&store.launch.project_root).unwrap();
            let (path, before) = seed_agy_settings(&sandbox, json!([root]));
            match variant {
                "custom" => store.launch.command = Some("wrapped-agy".into()),
                "codex" => store.launch.kind = "codex".into(),
                "outside" => store.launch.cwd = sandbox.0.join("outside"),
                _ => unreachable!(),
            }
            fs::create_dir_all(&store.launch.cwd).unwrap();
            let launch = store.launch.clone();
            ensure_agy_trust(&mut store, &launch);
            assert_eq!(fs::read(path).unwrap(), before);
        }
    }

    fn start_native_args(fake: &Fake) -> Vec<String> {
        let start = fake.called("agent", "start")[0];
        let boundary = start.argv.iter().position(|s| s == "--").unwrap();
        start.argv[boundary + 1..].to_vec()
    }

    #[test]
    fn agy_idle_prompt_is_a_lone_gt_and_not_a_trust_option_line() {
        assert!(agy_idle_prompt_visible(AGY_IDLE));
        assert!(!agy_idle_prompt_visible("Starting Antigravity..."));
        assert!(!agy_idle_prompt_visible(AGY_TRUST));
        assert!(!agy_idle_prompt_visible("Ready >"));
        assert_eq!(attention_reason(AGY_TRUST), Some(TRUST_DIALOG));
    }

    #[test]
    fn agy_startup_footer_is_ready_without_a_lone_gt() {
        assert!(agy_idle_prompt_visible(AGY_STARTUP_FOOTER));
        assert!(agy_idle_prompt_visible(
            "  ? for shortcuts\n  Auto mode (shift+tab to cycle)\n"
        ));
        assert!(!agy_idle_prompt_visible("? for shortcuts\n"));
        assert!(!agy_idle_prompt_visible("Auto mode\n"));
        assert!(!agy_idle_prompt_visible(
            "? for shortcuts\nAuto models are available\n"
        ));
        assert!(!agy_idle_prompt_visible(
            "The footer says ? for shortcuts and Auto mode.\n"
        ));
    }

    #[test]
    fn agy_1_5_25_idle_screen_is_ready() {
        assert!(agy_idle_prompt_visible(AGY_1_5_25_IDLE));
    }

    #[test]
    fn agy_inline_auto_mode_is_ready_without_shortcuts() {
        assert!(agy_idle_prompt_visible(AGY_INLINE_AUTO_MODE));
        for screen in [
            "  > Auto mode (shift+tab to cycle)  \n",
            "\t>\tAuto mode\n",
            ">  Auto mode\t(shift+tab to cycle)\n",
            "> Auto mode:\n",
            "\t>\tAuto mode: edits & safe commands auto-approved\n",
        ] {
            assert!(agy_idle_prompt_visible(screen), "{screen:?}");
        }
    }

    #[test]
    fn agy_inline_auto_mode_rejects_prose_and_other_quoted_lines() {
        for screen in [
            "The composer says > Auto mode.\n",
            "Auto mode appears after > in the composer.\n",
            "> This quote mentions Auto mode\n",
            "> > Auto mode\n",
            "> Auto models are available\n",
            "> Auto model\n",
            "> Auto modes\n",
            "> Auto modeish\n",
            ">Auto mode\n",
            ">Auto mode: edits & safe commands auto-approved\n",
            "> Auto mode.\n",
            "? for shortcuts\n> Auto modes: edits auto-approved\n",
        ] {
            assert!(!agy_idle_prompt_visible(screen), "{screen:?}");
        }
    }

    #[test]
    fn agy_inline_auto_mode_does_not_bypass_trust_or_permission_dialogs() {
        for (screen, expected_reason) in [
            (
                "Do you trust the contents of this project?\n\n\
                 > Yes, I trust this folder\n  No, I don't trust this folder\n\n\
                 > Auto mode\n",
                TRUST_DIALOG,
            ),
            (
                "Would you like to allow this command?\n\n\
                 1. Yes\n  2. No\n\n> Auto mode\n",
                "approval dialog or menu",
            ),
            (
                "Do you trust the contents of this project?\n\n\
                 > Yes, I trust this folder\n  No, I don't trust this folder\n\n\
                 > Auto mode: edits & safe commands auto-approved\n",
                TRUST_DIALOG,
            ),
            (
                "Would you like to allow this command?\n\n\
                 1. Yes\n  2. No\n\n> Auto mode: edits & safe commands auto-approved\n",
                "approval dialog or menu",
            ),
        ] {
            let (_sandbox, mut store, mut fake) = agy_fixture();
            fake.banner = Some(screen);
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                matches!(&error, RunnerError::NeedsAttention { reason, .. } if reason == expected_reason),
                "{error}"
            );
            assert!(fake.called("agent", "prompt").is_empty());
            assert!(fake.called("agent", "send-keys").is_empty());
            assert!(store.started.is_empty());
        }
    }

    #[test]
    fn agy_idle_screens_dispatch_delivers_and_retries_only_once() {
        for screen in [AGY_STARTUP_FOOTER, AGY_INLINE_AUTO_MODE, AGY_1_5_25_IDLE] {
            for dropped in [0, 1, usize::MAX] {
                let (_sandbox, mut store, mut fake) = agy_fixture();
                fake.banner = Some(screen);
                fake.drop_prompts = dropped;
                let result = dispatch(&mut store, &mut fake, "w52:p1", &timing());
                if dropped == usize::MAX {
                    assert!(is_brief_not_delivered(&result.unwrap_err()));
                    assert!(store.started.is_empty());
                    assert_eq!(store.failed_to_start.len(), 1);
                } else {
                    let task = result.unwrap();
                    assert_eq!(store.started, [task.launch.agent_name]);
                    assert!(store.failed_to_start.is_empty());
                }
                let prompts = fake.called("agent", "prompt");
                assert_eq!(prompts.len(), if dropped == 0 { 1 } else { 2 });
                if prompts.len() == 2 {
                    assert_eq!(prompts[0].argv, prompts[1].argv);
                }
                assert!(fake.called("agent", "send-keys").is_empty());
            }
        }
    }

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

    #[test]
    fn an_agy_brief_is_delivered_on_the_first_try() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
        let start = &fake.called("agent", "start")[0].argv;
        assert_eq!(
            start[start.iter().position(|s| s == "--kind").unwrap() + 1],
            "agy"
        );
        assert_eq!(start_native_args(&fake), task.launch.native_args);
    }

    #[test]
    fn an_agy_brief_is_delivered_on_the_retry() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.drop_prompts = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            2,
            "the dropped send plus exactly one retry"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_brief_that_never_lands_is_needs_attention_and_is_not_sent_a_third_time() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.drop_prompts = usize::MAX;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_brief_not_delivered(&error), "{error}");
        assert_eq!(
            failed_to_start_reason(&error),
            "needs-attention:brief-not-delivered"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            2,
            "one retry, never a third send"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(
            store.failed_to_start[0].2,
            "needs-attention:brief-not-delivered"
        );
        let worktree = store.launch.cwd.display().to_string();
        assert!(
            store.warnings.iter().any(|w| {
                w.contains("never accepted the brief")
                    && w.contains("brief-not-delivered")
                    && w.contains(&worktree)
            }),
            "brief-not-delivered warning must name the worktree {worktree:?}: {:?}",
            store.warnings
        );
        let evidence = fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-failed-to-start.txt", store.launch.task_id)),
        )
        .expect("brief-not-delivered must leave an evidence file behind");
        assert!(
            evidence.starts_with("reason: needs-attention:brief-not-delivered\n"),
            "{evidence}"
        );
    }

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

    // --- Card `20261206-b-f80020`: a `menu` read right after an
    // Antigravity brief is re-checked before it becomes failed-to-start. ---

    // --- Backlog `20261206-b-5d8b7b`: Antigravity's generating footer
    // (`esc to cancel` with spinner/`Generating...` or session telemetry)
    // is not a menu for Antigravity, while real Antigravity menus/dialogs
    // and other vendors' `esc to cancel` menus remain menus. ---

    #[test]
    fn agy_generating_screen_has_no_attention_reason_for_antigravity() {
        let narrow_generating = "Generating...\n\
             ────────────────────────────────────────\n\
             >\n\
             ────────────────────────────────────────\n\
             esc to cancel\n";
        let narrow_spinner = "⠋ Thinking about the diff... 2s\n\
             ────────────────────────────────────────\n\
             >\n\
             ────────────────────────────────────────\n\
             esc to cancel\n";
        let footer_only = "─────────────────────────────────────────────────────────────────────────────\n\
             >\n\
             ─────────────────────────────────────────────────────────────────────────────\n\
             esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000\n";

        for screen in [
            AGY_GENERATING,
            narrow_generating,
            narrow_spinner,
            footer_only,
        ] {
            for kind in ["antigravity", "agy"] {
                assert_eq!(
                    attention_reason_for(screen, kind),
                    None,
                    "generating agy screen must not classify as attention for kind={kind}: {screen:?}"
                );
                assert_eq!(
                    dialog_or_menu_reason(screen, kind),
                    None,
                    "generating agy screen must not classify as dialog/menu for kind={kind}: {screen:?}"
                );
            }
        }
    }

    #[test]
    fn real_agy_menu_and_dialog_screens_still_classify_as_attention() {
        let confirm_or_cancel_after_spinner = "⣾  Running command... 2s\n\
             Run this shell command?\n\
             > 1. Yes\n  2. No\n\
             Press enter to confirm or esc to cancel\n";
        let nav_hint_after_spinner = "⠋ Working... 1s\n\
             ? Pick a file\n\
             > a.rs\n  b.rs\n\
             Esc to cancel · ↑/↓ to navigate\n";
        let menu_above_generating_footer = "? Pick one\n\
             > Option A\n  Option B\n\
             Enter to select\n\
             esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000\n";

        for screen in [
            AGY_MENU,
            AGY_MENU_ESC_ONLY,
            confirm_or_cancel_after_spinner,
            nav_hint_after_spinner,
            menu_above_generating_footer,
        ] {
            for kind in ["antigravity", "agy"] {
                assert_eq!(
                    attention_reason_for(screen, kind),
                    Some("menu"),
                    "real agy menu must classify as menu for kind={kind}: {screen:?}"
                );
                assert_eq!(
                    dialog_or_menu_reason(screen, kind).as_deref(),
                    Some("menu"),
                    "real agy menu must classify as menu for kind={kind}: {screen:?}"
                );
            }
        }
        for kind in ["antigravity", "agy"] {
            assert_eq!(attention_reason_for(AGY_TRUST, kind), Some(TRUST_DIALOG));
        }
    }

    #[test]
    fn claude_and_codex_esc_to_cancel_menus_are_unchanged() {
        let claude_menu = "? Which approach?\n\
             > Option A\n  Option B\n\
             Enter to select · ↑/↓ to navigate · Esc to cancel\n";
        let codex_cancel_only = "Select an action\n\
             › 1. Continue\n  2. Abort\n\
             Press enter to confirm or esc to cancel\n";
        let codex_fixture = include_str!(
            "../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
        );

        assert_eq!(attention_reason_for(claude_menu, "claude"), Some("menu"));
        assert_eq!(
            dialog_or_menu_reason(claude_menu, "claude").as_deref(),
            Some("menu")
        );
        assert_eq!(
            attention_reason_for(codex_cancel_only, "codex"),
            Some("menu")
        );
        assert_eq!(
            dialog_or_menu_reason(codex_cancel_only, "codex").as_deref(),
            Some("menu")
        );
        assert_eq!(attention_reason_for(codex_fixture, "codex"), Some("menu"));
        assert!(
            dialog_or_menu_reason(codex_fixture, "codex").is_some(),
            "codex loopback approval fixture must still classify as dialog/menu"
        );
        // Non-Antigravity kinds keep matching `esc to cancel` unconditionally,
        // even on the Antigravity footer shape.
        for kind in ["claude", "codex", "grok", ""] {
            assert_eq!(
                attention_reason_for(AGY_GENERATING, kind),
                Some("menu"),
                "non-agy kind={kind:?} must keep esc-to-cancel menu detection"
            );
        }
    }

    #[test]
    fn an_agy_menu_read_then_working_is_started_not_needs_attention() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_menu_after_prompt = Some(2);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1, "never re-sent");
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_menu_screen_showing_the_accepted_brief_is_started() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_menu_after_prompt = Some(usize::MAX);
        fake.agy_menu_echoes_brief = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1, "never re-sent");
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_menu_that_persists_is_still_needs_attention() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_menu_after_prompt = Some(usize::MAX);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            matches!(&error, RunnerError::NeedsAttention { reason, .. } if reason == "menu"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1, "never re-sent");
        assert!(fake.called("agent", "send-keys").is_empty());
        let reads_after_prompt = fake
            .calls
            .iter()
            .skip_while(|c| c.argv[1..3] != ["agent", "prompt"])
            .filter(|c| c.argv[1..3] == ["pane", "read"])
            .count();
        assert!(
            reads_after_prompt > AGY_ATTENTION_RECHECKS as usize,
            "the menu must be re-read before it is believed: {reads_after_prompt} reads"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "needs-attention");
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

    #[test]
    fn an_agy_shared_checkout_seer_dispatch_passes_readiness_without_modifying_settings() {
        // Shared-checkout read-only role (Seer) on Antigravity: the readiness
        // probe has no lane-worktree-only marker and passes against `AGY_IDLE`,
        // while `ensure_agy_trust` obeys the own-lane-only pre-trust rule and
        // leaves `settings.json` untouched.
        let (sandbox, mut store, mut fake) = agy_fixture();
        store.launch.role = "seer".into();
        store.launch.cwd = store.launch.project_root.clone();
        let root = fs::canonicalize(&store.launch.project_root).unwrap();
        let (path, before) = seed_agy_settings(&sandbox, json!([root]));

        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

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

    #[test]
    fn deliver_prompt_to_never_draws_a_phantom_enter_into_scrollback_ghost_text() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.leave_scrollback_ghost = true;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the nudge landed and scrolled into history; composer-scoped \
             evidence must not mistake its own fresh ghost text for the \
             nudge still sitting unsubmitted"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_never_presses_enter_into_a_ghost_echo_of_a_completed_short_nudge() {
        // Card `20261106-b-e08cef`: unlike the scrollback-ghost regression
        // above, the fresh composer here echoes back the *same* short text
        // that was just run to completion — so `prompt_still_in_composer`
        // is (correctly, on text alone) fooled into reading it as still
        // unsubmitted. Only the length gate can save this one.
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.leave_scrollback_ghost_echo = true;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the nudge already ran to completion; a ghost suggestion that \
             happens to repeat it verbatim must never draw a second, \
             phantom Enter"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_the_enter_on_a_failed_fresh_read() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Fail);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "a fresh read that failed right before the key must never be \
             treated as licence to press Enter anyway"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_does_not_treat_a_working_fresh_read_as_landed() {
        // Card `20261122-b-4530a3`: the composer still shows the nudge, so a
        // Working fresh read is not proof it reached the agent's own turn.
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Working);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("stayed Working"), "{error}");
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_the_enter_on_a_blocked_fresh_read() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Blocked);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the composer still shows the nudge, but the fresh read says the \
             agent is Blocked on a dialog this text scan did not recognise — \
             never press Enter into that"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_when_no_agent_get_ever_succeeds() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.fail = Some("get");
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "every `agent get` failed outright; this must fail loudly \
             instead of reaching a bare Enter"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_a_vendor_dialog_that_opens_after_the_nudge() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.dialog_after_paste = Some(CODEX_MODEL_SWITCH_FOR_NUDGE);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        match error {
            RunnerError::NeedsAttention { reason, .. } => {
                assert_eq!(reason, "dialog (codex_model_switch_offer)");
            }
            other => panic!("{other}"),
        }
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "a vendor-specific (billing/model-switch) dialog that opens after \
             the nudge must be recognised and refused the same way the \
             generic trust/approval scan already is, not mistaken for an \
             ordinary stuck composer"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    const CODEX_MODEL_SWITCH_FOR_NUDGE: &str =
        include_str!("../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt");

    // --- Vendor exhaustion/dialog wiring (card `20261103-b-566e90`'s
    // runner half): `limits::classify`/`blocking_prompt::classify_prompt`
    // reused from the readiness/first-prompt path
    // (`refuse_if_parked_on_dialog`) and the dispatch-failure path (the
    // `trip_breaker` call in `dispatch`'s own `if let Err(error) = &attempt`
    // block), against the same captured fixtures `health.rs` and
    // `blocking_prompt.rs`/`limits.rs` already pin. One fixture per vendor. ---

    const CODEX_EXHAUSTED: &str =
        include_str!("../../../tests/fixtures/rate-limit/codex-out-of-credits.txt");
    const CODEX_ROLLING: &str =
        include_str!("../../../tests/fixtures/rate-limit/codex-rolling-429.txt");
    const CODEX_MODEL_SWITCH: &str =
        include_str!("../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt");
    const CLAUDE_ROLLING: &str =
        include_str!("../../../tests/fixtures/rate-limit/claude-rolling-429.txt");
    const GROK_EXHAUSTED: &str =
        include_str!("../../../tests/fixtures/rate-limit/grok-weekly-limit-reached.txt");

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

    /// `placement` returns the `Placement` enum (card `20261108-b-35a7f8`)
    /// rather than a bare tuple. `top` and `bottom` are equal in area and
    /// height, and the tie resolves to the lower pane, same as the old
    /// bottom-of-column pick. Card `20261212-b-051b18` widened the search
    /// to every worker pane, so `far` (the largest worker pane) takes the
    /// next pane once it exists.
    #[test]
    fn split_placement_stacks_in_the_largest_worker_pane() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 100.0,
            height,
        };
        let column = [
            rectangle("caller", 0.0, 0.0, 100.0),
            rectangle("top", 100.0, 0.0, 50.0),
            rectangle("bottom", 100.0, 50.0, 50.0),
        ];
        assert_eq!(
            placement("caller", &column),
            Placement::Split(Some("bottom".into()), "down")
        );
        let layout = [
            rectangle("caller", 0.0, 0.0, 100.0),
            rectangle("top", 100.0, 0.0, 50.0),
            rectangle("bottom", 100.0, 50.0, 50.0),
            rectangle("far", 200.0, 0.0, 100.0),
        ];
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("far".into()), "down")
        );
        assert_eq!(
            placement("far", &layout),
            Placement::Split(Some("far".into()), "right")
        );
        // Origin pane missing from the layout: `None` means "split
        // `--current`" (the fallback matching Python's own `_where_to_split`
        // `mine not in rects` case), not an explicit (wrong) pane id.
        assert_eq!(
            placement("missing", &layout),
            Placement::Split(None, "right")
        );
    }

    /// Card `20261108-b-35a7f8`, done-when (1): a right column of a
    /// 40-row and a 4-row pane must split the 40-row one, not the 4-row
    /// pane a most-recently-created pick would choose — and the computed
    /// 50/50 ratio a plain split applies keeps both resulting halves at or
    /// above `MIN_PANE_ROWS` (40.0 / 2.0 == 20.0 >= 12.0).
    #[test]
    fn split_placement_splits_the_tallest_pane_in_the_column_not_the_smallest() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 100.0,
            height,
        };
        let layout = [
            rectangle("caller", 0.0, 0.0, 44.0),
            rectangle("short", 100.0, 0.0, 4.0),
            rectangle("tall", 100.0, 4.0, 40.0),
        ];
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("tall".into()), "down")
        );
        let tallest = layout.iter().find(|r| r.pane == "tall").unwrap();
        assert!(
            tallest.height / 2.0 >= MIN_PANE_ROWS,
            "the computed ratio must keep both halves usable: {}",
            tallest.height
        );
    }

    /// Card `20261212-b-f5b6ea` (replacing card `20261108-b-35a7f8`'s
    /// new-tab fallback): when every worker pane is too short to halve
    /// without a side dropping below `MIN_PANE_ROWS` (12 and 10 rows here;
    /// both < 2.0 * 12.0), placement splits a pane by width — never a new
    /// tab. Among equally wide panes the larger area wins (card
    /// `20261212-b-051b18`), and among equal areas the lowest one.
    #[test]
    fn split_placement_splits_right_when_no_pane_can_be_split_within_the_minimum() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 100.0,
            height,
        };
        let uneven = [
            rectangle("caller", 0.0, 0.0, 22.0),
            rectangle("a", 100.0, 0.0, 12.0),
            rectangle("b", 100.0, 12.0, 10.0),
        ];
        assert_eq!(
            placement("caller", &uneven),
            Placement::Split(Some("a".into()), "right")
        );
        let even = [
            rectangle("caller", 0.0, 0.0, 20.0),
            rectangle("a", 100.0, 0.0, 10.0),
            rectangle("b", 100.0, 10.0, 10.0),
        ];
        assert_eq!(
            placement("caller", &even),
            Placement::Split(Some("b".into()), "right")
        );
    }

    /// Card `20261212-b-051b18` (replacing card `20261212-b-f5b6ea`'s
    /// rightmost-column-first walk): the down split goes to the largest
    /// worker pane in any column — `near`, though `r1` sits in the
    /// rightmost column and has room too — and once no pane can be halved
    /// above `MIN_PANE_ROWS`, the widest pane splits right, here the
    /// rightmost and then lowest of six equal panes.
    #[test]
    fn split_placement_splits_the_largest_worker_pane_down_in_any_column() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 50.0,
            height,
        };
        let roomy = [
            rectangle("caller", 0.0, 0.0, 48.0),
            rectangle("near", 50.0, 0.0, 48.0),
            rectangle("r1", 100.0, 0.0, 30.0),
            rectangle("r2", 100.0, 30.0, 18.0),
        ];
        assert_eq!(
            placement("caller", &roomy),
            Placement::Split(Some("near".into()), "down")
        );
        let rightmost_full = [
            rectangle("caller", 0.0, 0.0, 48.0),
            rectangle("near", 50.0, 0.0, 48.0),
            rectangle("r1", 100.0, 0.0, 16.0),
            rectangle("r2", 100.0, 16.0, 16.0),
            rectangle("r3", 100.0, 32.0, 16.0),
        ];
        assert_eq!(
            placement("caller", &rightmost_full),
            Placement::Split(Some("near".into()), "down")
        );
        let both_full = [
            rectangle("caller", 0.0, 0.0, 48.0),
            rectangle("n1", 50.0, 0.0, 16.0),
            rectangle("n2", 50.0, 16.0, 16.0),
            rectangle("n3", 50.0, 32.0, 16.0),
            rectangle("r1", 100.0, 0.0, 16.0),
            rectangle("r2", 100.0, 16.0, 16.0),
            rectangle("r3", 100.0, 32.0, 16.0),
        ];
        assert_eq!(
            placement("caller", &both_full),
            Placement::Split(Some("r3".into()), "right")
        );
    }

    /// Card `20261212-b-051b18`: after several overflows, one row is
    /// already split right twice (`m1`, `m2`, `m3` at 90, 45 and 45
    /// columns) while the rows above and below it keep their full 180.
    /// The next right split goes to a full-width pane in another row —
    /// the lower of the two — never back into the crowded row, though
    /// `m3` is the rightmost pane in the tab and the old
    /// rightmost-column walk picked it.
    #[test]
    fn split_placement_sends_a_right_split_to_a_full_width_row_not_the_crowded_one() {
        let rectangle = |pane: &str, x, y, width| Rectangle {
            pane: pane.into(),
            x,
            y,
            width,
            height: 16.0,
        };
        let layout = [
            Rectangle {
                pane: "caller".into(),
                x: 0.0,
                y: 0.0,
                width: 60.0,
                height: 48.0,
            },
            rectangle("top", 60.0, 0.0, 180.0),
            rectangle("m1", 60.0, 16.0, 90.0),
            rectangle("m2", 150.0, 16.0, 45.0),
            rectangle("m3", 195.0, 16.0, 45.0),
            rectangle("bottom", 60.0, 32.0, 180.0),
        ];
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("bottom".into()), "right")
        );
        let crowding = crowding_warning(&placement("caller", &layout), &layout);
        assert_eq!(crowding, None, "90-column halves are not crowded");
    }

    /// Card `20261212-b-051b18`: a down split wins while any worker pane is
    /// at least `2.0 * MIN_PANE_ROWS` (24) rows tall — even a narrow pane
    /// under half the area of a wide, short one — and a pane one row
    /// shorter than that leaves the wide pane to split right.
    #[test]
    fn split_placement_prefers_a_down_split_while_any_pane_is_24_rows_tall() {
        let rectangle = |pane: &str, x, y, width, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width,
            height,
        };
        let tall = [
            rectangle("caller", 0.0, 0.0, 40.0, 40.0),
            rectangle("wide", 40.0, 0.0, 200.0, 16.0),
            rectangle("narrow", 40.0, 16.0, 50.0, 24.0),
        ];
        assert_eq!(
            placement("caller", &tall),
            Placement::Split(Some("narrow".into()), "down")
        );
        let short = [
            rectangle("caller", 0.0, 0.0, 40.0, 39.0),
            rectangle("wide", 40.0, 0.0, 200.0, 16.0),
            rectangle("narrow", 40.0, 16.0, 50.0, 23.0),
        ];
        assert_eq!(
            placement("caller", &short),
            Placement::Split(Some("wide".into()), "right")
        );
    }

    /// Every ordering of `panes`, for the listing-order checks below.
    fn orderings(panes: &[Rectangle]) -> Vec<Vec<Rectangle>> {
        if panes.len() <= 1 {
            return vec![panes.to_vec()];
        }
        let mut out = Vec::new();
        for i in 0..panes.len() {
            let mut rest = panes.to_vec();
            let first = rest.remove(i);
            for mut tail in orderings(&rest) {
                tail.insert(0, first.clone());
                out.push(tail);
            }
        }
        out
    }

    /// Card `20261212-b-051b18`: each tie-break step picks the same pane
    /// in every one of the layout's listing orders. Down splits: equal
    /// areas go to the tallest, then equal heights to the rightmost, then
    /// equal columns to the lowest. Right splits: equal widths go to the
    /// largest area, then the rightmost, then the lowest.
    #[test]
    fn split_placement_tie_breaks_ignore_the_layout_listing_order() {
        let rectangle = |pane: &str, x, y, width, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width,
            height,
        };
        let cases = [
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 48.0),
                    rectangle("tallest", 50.0, 0.0, 50.0, 48.0),
                    rectangle("upper", 100.0, 0.0, 100.0, 24.0),
                    rectangle("lower", 100.0, 24.0, 100.0, 24.0),
                ],
                Placement::Split(Some("tallest".into()), "down"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 48.0),
                    rectangle("left", 50.0, 0.0, 50.0, 48.0),
                    rectangle("right", 100.0, 0.0, 50.0, 48.0),
                    rectangle("short", 150.0, 0.0, 50.0, 20.0),
                ],
                Placement::Split(Some("right".into()), "down"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 48.0),
                    rectangle("upper", 50.0, 0.0, 100.0, 24.0),
                    rectangle("lower", 50.0, 24.0, 100.0, 24.0),
                    rectangle("short", 150.0, 0.0, 50.0, 20.0),
                ],
                Placement::Split(Some("lower".into()), "down"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 30.0),
                    rectangle("larger", 50.0, 0.0, 100.0, 16.0),
                    rectangle("smaller", 50.0, 16.0, 100.0, 14.0),
                    rectangle("narrow", 150.0, 0.0, 60.0, 20.0),
                ],
                Placement::Split(Some("larger".into()), "right"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 32.0),
                    rectangle("left", 50.0, 0.0, 60.0, 16.0),
                    rectangle("right", 110.0, 0.0, 60.0, 16.0),
                    rectangle("below", 50.0, 16.0, 40.0, 16.0),
                ],
                Placement::Split(Some("right".into()), "right"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 32.0),
                    rectangle("upper", 50.0, 0.0, 60.0, 16.0),
                    rectangle("lower", 50.0, 16.0, 60.0, 16.0),
                    rectangle("beside", 110.0, 0.0, 40.0, 16.0),
                ],
                Placement::Split(Some("lower".into()), "right"),
            ),
        ];
        for (layout, expected) in cases {
            for ordering in orderings(&layout) {
                let listed: Vec<&str> = ordering.iter().map(|r| r.pane.as_str()).collect();
                assert_eq!(
                    placement("caller", &ordering),
                    expected,
                    "listing order {listed:?}"
                );
            }
        }
    }

    /// Card `20261212-b-f5b6ea`: only a width split whose halves fall under
    /// `MIN_PANE_COLS` warns, and the warning names the pane and both sizes.
    #[test]
    fn crowding_warning_names_the_pane_sizes_only_under_the_column_floor() {
        let rectangle = |pane: &str, width| Rectangle {
            pane: pane.into(),
            x: 100.0,
            y: 0.0,
            width,
            height: 18.0,
        };
        let layout = [rectangle("narrow", 60.0), rectangle("wide", 80.0)];
        let warning = crowding_warning(&Placement::Split(Some("narrow".into()), "right"), &layout)
            .expect("30-column halves are under the 40-column floor");
        assert!(warning.contains("Nexus tab is crowded"), "{warning}");
        assert!(warning.contains("narrow (60x18)"), "{warning}");
        assert!(warning.contains("two 30x18 panes"), "{warning}");
        assert_eq!(
            crowding_warning(&Placement::Split(Some("wide".into()), "right"), &layout),
            None,
            "40-column halves sit exactly on the floor, not under it"
        );
        assert_eq!(
            crowding_warning(&Placement::Split(Some("narrow".into()), "down"), &layout),
            None
        );
        assert_eq!(
            crowding_warning(&Placement::Split(None, "right"), &layout),
            None
        );
    }

    /// Card `20261102-b-01b66f`: `rectangles()` must read each pane's
    /// geometry from a nested `rect` object, the shape Python's own
    /// `herdr.pane_layout` caller (`runner.py`'s `_where_to_split`/
    /// `_row_panes`, both reading `pane.get("rect")`) has always assumed.
    /// A flat `x`/`y`/`width`/`height` on the pane entry itself parses as
    /// present but always `None` here, so this is the one schema shape a
    /// synthetic `Vec<Rectangle>` built by hand (as every other test in
    /// this file does) can never catch — only a real `pane layout`-shaped
    /// envelope exercises the field lookup at all.
    #[test]
    fn rectangles_reads_the_nested_rect_object() {
        let result = CommandResult {
            argv: vec![],
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
            payload: Some(json!({"result": {"layout": {"panes": [
                {"pane_id": "caller", "rect": {"x": 0.0, "y": 0.0, "width": 100.0, "height": 100.0}},
                {"pane_id": "right", "rect": {"x": 100.0, "y": 0.0, "width": 50.0, "height": 100.0}},
            ]}}})),
            protocol_error: None,
        };
        let layout = rectangles(&result).expect("a well-formed layout must parse");
        assert_eq!(layout.len(), 2);
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("right".into()), "down"),
            "a right-hand column already exists and must be reused, not grown rightward again"
        );
    }

    // --- create_pane in the Nexus tab (card 20261212-b-f5b6ea) -------------

    /// One tab's binary split tree, as `fake-herdr` models it: `"right"` is
    /// side by side, `"down"` is stacked, and the ratio is the first
    /// child's share of the split.
    enum SplitTree {
        Leaf(String),
        Split(&'static str, f64, Box<SplitTree>, Box<SplitTree>),
    }

    fn leaf(pane: &str) -> Box<SplitTree> {
        Box::new(SplitTree::Leaf(pane.into()))
    }

    fn side_by_side(ratio: f64, first: Box<SplitTree>, second: Box<SplitTree>) -> Box<SplitTree> {
        Box::new(SplitTree::Split("right", ratio, first, second))
    }

    fn stacked(ratio: f64, first: Box<SplitTree>, second: Box<SplitTree>) -> Box<SplitTree> {
        Box::new(SplitTree::Split("down", ratio, first, second))
    }

    impl SplitTree {
        fn contains(&self, pane: &str) -> bool {
            match self {
                SplitTree::Leaf(id) => id == pane,
                SplitTree::Split(_, _, first, second) => {
                    first.contains(pane) || second.contains(pane)
                }
            }
        }

        fn rects(&self, x: f64, y: f64, width: f64, height: f64, out: &mut Vec<Value>) {
            match self {
                SplitTree::Leaf(id) => out.push(json!({
                    "pane_id": id,
                    "rect": {"x": x, "y": y, "width": width, "height": height},
                })),
                SplitTree::Split("right", ratio, first, second) => {
                    let left = width * ratio;
                    first.rects(x, y, left, height, out);
                    second.rects(x + left, y, width - left, height, out);
                }
                SplitTree::Split(_, ratio, first, second) => {
                    let top = height * ratio;
                    first.rects(x, y, width, top, out);
                    second.rects(x, y + top, width, height - top, out);
                }
            }
        }

        /// `pane split`: replace leaf `pane` with an even split of it and
        /// `new`, `new` second (right of or below it).
        fn split_leaf(&mut self, pane: &str, direction: &'static str, new: &str) -> bool {
            if matches!(self, SplitTree::Leaf(id) if *id == pane) {
                let old = std::mem::replace(self, SplitTree::Leaf(String::new()));
                *self = SplitTree::Split(direction, 0.5, Box::new(old), leaf(new));
                return true;
            }
            match self {
                SplitTree::Leaf(_) => false,
                SplitTree::Split(_, _, first, second) => {
                    first.split_leaf(pane, direction, new)
                        || second.split_leaf(pane, direction, new)
                }
            }
        }

        /// `pane resize`, as `equalize` and `equalize_widths` read it:
        /// `down`/`up` grow/shrink `pane` by `amount` of its innermost
        /// stacked split; `right` moves `pane`'s own right edge right and
        /// `left` its own left edge left, by `amount` of the side-by-side
        /// split that edge divides.
        fn resize(&mut self, pane: &str, direction: &str, amount: f64) -> bool {
            let SplitTree::Split(split, ratio, first, second) = self else {
                return false;
            };
            let in_first = first.contains(pane);
            if !in_first && !second.contains(pane) {
                return false;
            }
            let child = if in_first { first } else { second };
            if child.resize(pane, direction, amount) {
                return true;
            }
            let change = match (*split, direction, in_first) {
                ("down", "down", true) | ("down", "up", false) => amount,
                ("down", "down", false) | ("down", "up", true) => -amount,
                ("right", "right", true) => amount,
                ("right", "left", false) => -amount,
                _ => return false,
            };
            let next = (*ratio + change).clamp(0.05, 0.95);
            if (next - *ratio).abs() < 1e-12 {
                return false;
            }
            *ratio = next;
            true
        }
    }

    /// A minimal in-process [`Herdr`] for `create_pane`'s placement and
    /// re-balance alone: one tab, `width` x `height`, laid out by `tree`.
    /// Handles `pane layout`/`split`/`resize`/`rename` and panics on
    /// anything else — a `tab create` above all — so a call dispatch was
    /// not supposed to make fails loudly.
    struct TabFake {
        tree: Box<SplitTree>,
        width: f64,
        height: f64,
        splits: usize,
        /// Every call's argv after the binary.
        calls: Vec<Vec<String>>,
    }

    impl TabFake {
        fn new(width: f64, height: f64, tree: Box<SplitTree>) -> Self {
            Self {
                tree,
                width,
                height,
                splits: 0,
                calls: Vec::new(),
            }
        }

        fn layout(&self) -> Value {
            let mut panes = Vec::new();
            self.tree
                .rects(0.0, 0.0, self.width, self.height, &mut panes);
            json!({"panes": panes})
        }

        fn panes(&self) -> Vec<Rectangle> {
            let result = CommandResult {
                argv: vec![],
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(json!({"result": {"layout": self.layout()}})),
                protocol_error: None,
            };
            rectangles(&result).expect("the fake's own layout must parse")
        }

        fn rect(&self, pane: &str) -> Rectangle {
            self.panes()
                .into_iter()
                .find(|r| r.pane == pane)
                .unwrap_or_else(|| panic!("pane {pane} is not in the layout"))
        }

        fn calls_to(&self, action: &str) -> Vec<&Vec<String>> {
            self.calls
                .iter()
                .filter(|c| c[0] == "pane" && c[1] == action)
                .collect()
        }

        /// `(pane, direction)` for every `pane resize`, in order.
        fn resizes(&self) -> Vec<(String, String)> {
            self.calls_to("resize")
                .into_iter()
                .map(|c| {
                    (
                        flag_value(c, "--pane").unwrap().to_owned(),
                        flag_value(c, "--direction").unwrap().to_owned(),
                    )
                })
                .collect()
        }
    }

    fn flag_value<'a>(call: &'a [String], name: &str) -> Option<&'a str> {
        let at = call.iter().position(|a| a == name)?;
        call.get(at + 1).map(String::as_str)
    }

    impl Herdr for TabFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let argv = &command.argv;
            self.calls.push(argv[1..].to_vec());
            let ok = |payload: Value| CommandResult {
                argv: argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(payload),
                protocol_error: None,
            };
            let flag = |name: &str| flag_value(&argv[1..], name).map(str::to_owned);
            match (argv[1].as_str(), argv[2].as_str()) {
                ("pane", "layout") => Ok(ok(json!({"result": {"layout": self.layout()}}))),
                ("pane", "split") => {
                    let target = flag("--pane").expect("dispatch must name the pane it splits");
                    let direction = match flag("--direction").as_deref() {
                        Some("down") => "down",
                        _ => "right",
                    };
                    self.splits += 1;
                    let new = format!("new{}", self.splits);
                    assert!(
                        self.tree.split_leaf(&target, direction, &new),
                        "split of a pane not in the tab: {target}"
                    );
                    Ok(ok(json!({"result": {"pane": {"pane_id": new}}})))
                }
                ("pane", "resize") => {
                    let pane = flag("--pane").unwrap();
                    let direction = flag("--direction").unwrap();
                    let amount: f64 = flag("--amount").unwrap().parse().unwrap();
                    let changed = self.tree.resize(&pane, &direction, amount);
                    Ok(ok(json!({"result": {"resize": {
                        "changed": changed,
                        "layout": self.layout(),
                    }}})))
                }
                ("pane", "rename") => Ok(ok(json!({"result": {}}))),
                _ => panic!("unexpected herdr call in TabFake: {argv:?}"),
            }
        }
    }

    /// Run `create_pane` beside `caller` against `tab`, under the fleet
    /// lock the real caller holds, and return the store for its warnings.
    fn place_in_tab(tab: &mut TabFake) -> (Sandbox, Store, String) {
        let (sandbox, mut store, _fake) = fixture();
        let launch = store.launch.clone();
        let fleet = store.lock_fleet().unwrap();
        let (mut owned_pane, mut owned_agent, mut owned_workspace) = (None, None, None);
        let pane = create_pane(
            &mut store,
            tab,
            &launch,
            &PanePlacement::Beside("caller".into()),
            &mut owned_pane,
            &mut owned_agent,
            &mut owned_workspace,
        )
        .expect("a split in the caller's own tab must succeed");
        drop(fleet);
        assert_eq!(owned_pane.as_deref(), Some(pane.as_str()));
        assert!(
            !tab.calls.iter().any(|c| c[0] == "tab"),
            "dispatch must never call `tab create`: {:?}",
            tab.calls
        );
        assert!(
            !tab.calls_to("resize")
                .iter()
                .any(|c| flag_value(c, "--pane") == Some("caller")),
            "the caller's own pane must never be resized: {:?}",
            tab.calls
        );
        (sandbox, store, pane)
    }

    fn assert_near(actual: f64, expected: f64, what: &str) {
        assert!(
            (actual - expected).abs() <= 1.0,
            "{what}: {actual} is not within 1 of {expected}"
        );
    }

    /// Card `20261212-b-f5b6ea`: a full worker column (18, 15 and 15 rows,
    /// none halvable above `MIN_PANE_ROWS`) gets a new column to its right
    /// — a width split of its tallest pane — in the same tab, never a new
    /// tab. The halves are 90 columns, so nothing is crowded and nothing
    /// needs evening out.
    #[test]
    fn dispatch_splits_a_full_worker_column_to_the_right_without_a_tab() {
        let mut tab = TabFake::new(
            240.0,
            48.0,
            side_by_side(
                0.25,
                leaf("caller"),
                stacked(0.375, leaf("a"), stacked(0.5, leaf("b"), leaf("c"))),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("a"));
        assert_eq!(flag_value(split, "--direction"), Some("right"));
        let new = tab.rect("new1");
        assert_eq!(
            (new.x, new.y, new.width, new.height),
            (150.0, 0.0, 90.0, 18.0)
        );
        assert!(tab.resizes().is_empty(), "{:?}", tab.resizes());
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    /// Card `20261212-b-f5b6ea`: a right split is followed by evening out
    /// the worker widths across the split pane's row. `a` (100 columns,
    /// the widest worker pane; every other row is already 90 + 90) splits
    /// into two 50s beside `d`'s 80, and those three are then evened out
    /// to 60 each by moving only the dividers between them (card
    /// `20261212-b-051b18`: never a row height, never another row, never
    /// the caller's own edge).
    #[test]
    fn dispatch_equalizes_worker_column_widths_after_a_right_split() {
        let mut tab = TabFake::new(
            240.0,
            48.0,
            side_by_side(
                0.25,
                leaf("caller"),
                stacked(
                    0.375,
                    side_by_side(5.0 / 9.0, leaf("a"), leaf("d")),
                    stacked(
                        0.5,
                        side_by_side(0.5, leaf("b"), leaf("e")),
                        side_by_side(0.5, leaf("c"), leaf("f")),
                    ),
                ),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("a"));
        assert_eq!(flag_value(split, "--direction"), Some("right"));
        let resizes = tab.resizes();
        assert!(!resizes.is_empty(), "the 50/50/80 row must be evened out");
        assert!(
            resizes
                .iter()
                .all(|(_, direction)| direction == "left" || direction == "right"),
            "a right split evens widths only: {resizes:?}"
        );
        for worker in ["a", "new1", "d"] {
            assert_near(tab.rect(worker).width, 60.0, worker);
            assert_eq!(tab.rect(worker).height, 18.0, "{worker}");
        }
        for untouched in ["b", "e", "c", "f"] {
            assert_eq!(tab.rect(untouched).width, 90.0, "{untouched}");
            assert_eq!(tab.rect(untouched).height, 15.0, "{untouched}");
        }
        let caller = tab.rect("caller");
        assert_eq!(
            (caller.x, caller.y, caller.width, caller.height),
            (0.0, 0.0, 60.0, 48.0)
        );
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    /// Card `20261212-b-f5b6ea`: a down split is followed by evening out
    /// the row heights within the split pane's column. `tall` (90x36, the
    /// largest worker pane) halves to 18 + 18 above `short`'s 12, and the
    /// three are then evened to 16 each; the other worker column (`o1`,
    /// `o2`) and every width stay as they were (card `20261212-b-051b18`:
    /// a down split evens heights only), and the caller keeps its 60
    /// columns.
    #[test]
    fn dispatch_equalizes_rows_after_a_down_split() {
        let mut tab = TabFake::new(
            240.0,
            48.0,
            side_by_side(
                0.25,
                leaf("caller"),
                side_by_side(
                    0.5,
                    stacked(0.75, leaf("tall"), leaf("short")),
                    stacked(0.5, leaf("o1"), leaf("o2")),
                ),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("tall"));
        assert_eq!(flag_value(split, "--direction"), Some("down"));
        assert_eq!(tab.resizes(), [("short".to_owned(), "down".to_owned())]);
        for row in ["tall", "new1", "short"] {
            assert_near(tab.rect(row).height, 16.0, row);
            assert_eq!(tab.rect(row).width, 90.0, "{row}");
        }
        for other in ["o1", "o2"] {
            let rect = tab.rect(other);
            assert_eq!((rect.width, rect.height), (90.0, 24.0), "{other}");
        }
        let caller = tab.rect("caller");
        assert_eq!(
            (caller.x, caller.y, caller.width, caller.height),
            (0.0, 0.0, 60.0, 48.0)
        );
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    /// Card `20261212-b-051b18`: ten dispatches in a row into a 240x48 tab
    /// whose caller keeps 60 columns. Down splits come first while a pane
    /// is 24 rows tall (three rows of 16), then right splits spread across
    /// all three rows instead of piling into one. Every dispatch before
    /// the tab is genuinely full — no worker pane 24 rows tall or 80
    /// columns wide — leaves every worker pane at least 40x12 with no
    /// warning; the crowding warning fires exactly on the dispatches made
    /// into a full tab, and only from the ninth worker on (nine 60x16
    /// panes is the first full layout).
    #[test]
    fn sequential_dispatches_spread_across_the_nexus_tab_until_it_is_full() {
        let mut tab = TabFake::new(240.0, 48.0, side_by_side(0.25, leaf("caller"), leaf("w0")));
        let workers = |tab: &TabFake| -> Vec<Rectangle> {
            tab.panes()
                .into_iter()
                .filter(|r| r.pane != "caller")
                .collect()
        };
        let mut quiet = 0;
        for dispatch in 1..=10 {
            let before = workers(&tab);
            let full = before
                .iter()
                .all(|r| r.height < 2.0 * MIN_PANE_ROWS && r.width < 2.0 * MIN_PANE_COLS);
            let (_sandbox, store, _pane) = place_in_tab(&mut tab);
            let after = workers(&tab);
            assert_eq!(after.len(), dispatch + 1, "dispatch {dispatch}");
            if full {
                assert_eq!(
                    store.warnings.len(),
                    1,
                    "dispatch {dispatch} into a full tab: {:?}",
                    store.warnings
                );
                assert!(store.warnings[0].contains("Nexus tab is crowded"));
            } else {
                quiet += 1;
                assert!(
                    store.warnings.is_empty(),
                    "dispatch {dispatch} warned before the tab was full: {:?}",
                    store.warnings
                );
                for pane in &after {
                    assert!(
                        pane.width >= MIN_PANE_COLS && pane.height >= MIN_PANE_ROWS,
                        "dispatch {dispatch} left {} at {}x{}: {after:?}",
                        pane.pane,
                        pane.width,
                        pane.height
                    );
                }
            }
            let caller = tab.rect("caller");
            assert_eq!(
                (caller.x, caller.y, caller.width, caller.height),
                (0.0, 0.0, 60.0, 48.0),
                "dispatch {dispatch}"
            );
        }
        assert_eq!(quiet, 8, "eight workers fit before the tab is full");
    }

    /// Card `20261212-b-f5b6ea`: a full worker column only 60 columns wide
    /// still splits right — 30-column halves, under `MIN_PANE_COLS` — rather
    /// than opening a tab, and dispatch prints exactly one warning naming
    /// the crowded tab and the pane sizes.
    #[test]
    fn a_crowded_nexus_tab_still_splits_right_and_warns_once() {
        let mut tab = TabFake::new(
            160.0,
            48.0,
            side_by_side(
                0.625,
                leaf("caller"),
                stacked(0.375, leaf("a"), stacked(0.5, leaf("b"), leaf("c"))),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("a"));
        assert_eq!(flag_value(split, "--direction"), Some("right"));
        assert_eq!(store.warnings.len(), 1, "{:?}", store.warnings);
        let warning = &store.warnings[0];
        assert!(warning.contains("Nexus tab is crowded"), "{warning}");
        assert!(warning.contains("a (60x18)"), "{warning}");
        assert!(warning.contains("two 30x18 panes"), "{warning}");
        let new = tab.rect("new1");
        assert_eq!((new.x, new.width), (130.0, 30.0));
    }

    // --- teardown's equalize_row (card 20261106-b-724e9c) -----------------

    /// Both --wait and council call this teardown. Dropping its guard
    /// discards the draft; caching a keep verdict prevents the second close;
    /// reading before another Herdr call breaks the adjacency assertion.
    #[test]
    fn finished_teardown_keeps_a_draft_and_reads_again_once_it_is_cleared() {
        struct Pane {
            screen: Option<String>,
            calls: Vec<String>,
        }
        impl Herdr for Pane {
            fn call(
                &mut self,
                command: &HerdrCommand,
                _: Duration,
            ) -> Result<CommandResult, RunnerError> {
                assert_eq!(command.argv[1], "pane");
                let action = command.argv[2].as_str();
                self.calls.push(action.to_owned());
                let stdout = match action {
                    "read" => {
                        assert!(command.argv.iter().any(|arg| arg == "--ansi"));
                        self.screen
                            .clone()
                            .ok_or_else(|| RunnerError::Refused("read failed".into()))?
                    }
                    "close" => {
                        self.screen = None;
                        String::new()
                    }
                    _ => panic!("unexpected teardown call: {:?}", command.argv),
                };
                Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout,
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                })
            }
        }
        let (_sandbox, store, _fake) = fixture();
        fs::create_dir_all(&store.launch.cwd).unwrap();
        let (_, own_dir) = write_brief(&store.launch).unwrap();
        let brief = dispatch_brief_prompt(&task_dir(&store.launch).join("brief.md"));
        let mut dispatched = Dispatched {
            launch: store.launch,
            pane: "w1:p1".into(),
            baseline_seq: 0,
            warnings: Vec::new(),
            started_at: SystemTime::now(),
            own_dir,
        };
        let screen = |text: &str| {
            format!("Completed.\n\n› {text}\n\n  \u{1b}[2msample-model · 90% left\u{1b}[0m\n")
        };
        let draft = screen("please check one more case");
        let mut pane = Pane {
            screen: Some(draft.clone()),
            calls: Vec::new(),
        };
        teardown(&mut pane, &dispatched, "");
        assert_eq!(
            pane.screen.as_deref(),
            Some(draft.as_str()),
            "draft must survive byte for byte"
        );
        assert_eq!(pane.calls, ["read"]);
        pane.screen = Some(screen(""));
        pane.calls.clear();
        teardown(&mut pane, &dispatched, "");
        assert_eq!(pane.screen, None);
        assert_eq!(pane.calls, ["read", "close"]);
        for shown in [
            Some(screen("")),
            Some(screen("\u{1b}[2mTry another task\u{1b}[0m")),
            Some(screen(&brief)),
            None,
        ] {
            let mut pane = Pane {
                screen: shown,
                calls: Vec::new(),
            };
            teardown(&mut pane, &dispatched, "");
            assert_eq!(
                pane.screen, None,
                "empty, vendor-only, own-brief and failed-read cases must close"
            );
            assert_eq!(pane.calls, ["read", "close"]);
        }
        // Both dispatch --wait and council route successful turns through
        // teardown. Dropping its combined check closes running work; retaining
        // a keep verdict after the footer clears leaks the finished pane.
        let claude =
            include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
        for (kind, running, clear) in [
            ("claude", claude, claude.replace(" · 1 shell", "")),
            (
                "antigravity",
                include_str!("../../../tests/fixtures/stall-cause/agy-background-task-running.txt"),
                include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt")
                    .to_owned(),
            ),
        ] {
            dispatched.launch.kind = kind.to_owned();
            for shown in [Some(running.to_owned()), None, Some(String::new())] {
                let mut pane = Pane {
                    screen: shown.clone(),
                    calls: Vec::new(),
                };
                teardown(&mut pane, &dispatched, "");
                assert_eq!(
                    pane.screen, shown,
                    "{kind}: running or unreadable must stay"
                );
                assert_eq!(
                    pane.calls,
                    ["read"],
                    "{kind}: no close or equalize for kept pane"
                );
                pane.screen = Some(clear.clone());
                pane.calls.clear();
                teardown(&mut pane, &dispatched, "");
                assert_eq!(
                    pane.screen, None,
                    "{kind}: clearing the footer releases the pane"
                );
                assert_eq!(
                    pane.calls,
                    ["read", "close"],
                    "{kind}: one read for both questions"
                );
            }
        }
    }

    /// A minimal in-process [`Herdr`] for [`teardown`]'s row-equalize path
    /// alone: `row` is the surviving row `anchor` sits in — by the time
    /// `teardown` reads it, the just-closed pane is already gone from
    /// Herdr's own layout, so these fixtures start from the row as it
    /// looks post-close, never modelling the close itself removing an
    /// entry. `other` sits on a different row entirely, to prove a resize
    /// never reaches outside `anchor`'s own row. `pane resize` rescales
    /// the "remainder" (every row pane right of the one being grown or
    /// shrunk) in proportion to its members' own widths — the nested,
    /// rightward-split topology `equalize_row`'s own doc comment assumes
    /// every dispatch-built row has.
    struct RowFake {
        row: Vec<(String, f64)>,
        other: (String, f64),
        closed: Vec<String>,
        resizes: Vec<(String, String, f64)>,
    }

    impl RowFake {
        fn layout(&self) -> Value {
            let mut x = 0.0;
            let mut panes = Vec::new();
            for (pane, width) in &self.row {
                panes.push(json!({
                    "pane_id": pane,
                    "rect": {"x": x, "y": 0.0, "width": width, "height": 50.0},
                }));
                x += width;
            }
            panes.push(json!({
                "pane_id": self.other.0,
                "rect": {"x": 0.0, "y": 100.0, "width": self.other.1, "height": 50.0},
            }));
            json!({"panes": panes})
        }

        fn resize(&mut self, pane: &str, direction: &str, amount: f64) -> bool {
            let Some(idx) = self.row.iter().position(|(p, _)| p == pane) else {
                return false;
            };
            let i = match (direction, idx.checked_sub(1)) {
                ("right", _) => idx,
                ("left", Some(i)) => i,
                _ => return false,
            };
            if i + 1 >= self.row.len() {
                return false;
            }
            let remainder_before: f64 = self.row[i + 1..].iter().map(|(_, w)| *w).sum();
            let span = self.row[i].1 + remainder_before;
            let delta = amount * span;
            let signed = if direction == "right" { delta } else { -delta };
            let remainder_after = remainder_before - signed;
            if remainder_after <= 0.0 || self.row[i].1 + signed <= 0.0 {
                return false;
            }
            let scale = remainder_after / remainder_before;
            self.row[i].1 += signed;
            for (_, w) in self.row[i + 1..].iter_mut() {
                *w *= scale;
            }
            true
        }
    }

    impl Herdr for RowFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let ok = |payload: Option<Value>| CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload,
                protocol_error: None,
            };
            let flag = |name: &str| -> String {
                command
                    .argv
                    .iter()
                    .position(|a| a == name)
                    .and_then(|i| command.argv.get(i + 1))
                    .cloned()
                    .unwrap_or_default()
            };
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "close") => {
                    self.closed.push(command.argv[3].clone());
                    Ok(ok(None))
                }
                ("pane", "layout") => Ok(ok(Some(json!({"result": {"layout": self.layout()}})))),
                ("pane", "resize") => {
                    let pane = flag("--pane");
                    let direction = flag("--direction");
                    let amount: f64 = flag("--amount").parse().unwrap_or(0.0);
                    self.resizes.push((pane.clone(), direction.clone(), amount));
                    let changed = self.resize(&pane, &direction, amount);
                    Ok(ok(Some(json!({"result": {"resize": {
                        "changed": changed,
                        "layout": self.layout(),
                    }}}))))
                }
                _ => panic!("unexpected herdr call in RowFake: {:?}", command.argv),
            }
        }
    }

    /// A row already within `equalize_row`'s own 1-column tolerance must
    /// come back untouched: the closed pane's row gets exactly one
    /// `pane layout` read and no `pane resize` at all.
    #[test]
    fn teardown_leaves_an_already_even_row_unresized() {
        let mut fake = RowFake {
            row: vec![
                ("left".into(), 100.0),
                ("mid".into(), 100.0),
                ("right".into(), 100.0),
            ],
            other: ("elsewhere".into(), 80.0),
            closed: Vec::new(),
            resizes: Vec::new(),
        };
        close_and_equalize(&mut fake, "closed-pane", "left");
        assert_eq!(fake.closed, vec!["closed-pane".to_string()]);
        assert!(
            fake.resizes.is_empty(),
            "a row already within tolerance must not be resized: {:?}",
            fake.resizes
        );
    }

    /// A three-pane row left uneven by a close converges toward an equal
    /// share, and a pane sharing no row with the anchor is never touched —
    /// the gap `teardown`'s own doc comment used to name (card
    /// `20261106-b-724e9c`).
    #[test]
    fn teardown_equalizes_an_uneven_three_pane_row() {
        let mut fake = RowFake {
            row: vec![
                ("left".into(), 60.0),
                ("mid".into(), 100.0),
                ("right".into(), 140.0),
            ],
            other: ("elsewhere".into(), 777.0),
            closed: Vec::new(),
            resizes: Vec::new(),
        };
        close_and_equalize(&mut fake, "closed-pane", "left");
        assert_eq!(fake.closed, vec!["closed-pane".to_string()]);
        assert!(
            !fake.resizes.is_empty(),
            "an uneven row must be resized toward an equal share"
        );
        assert!(
            fake.resizes.iter().all(|(pane, _, _)| pane != "elsewhere"),
            "never resize a pane outside the closed pane's own row: {:?}",
            fake.resizes
        );
        assert_eq!(
            fake.other.1, 777.0,
            "a pane on another row must be untouched"
        );
        let widths: Vec<f64> = fake.row.iter().map(|(_, w)| *w).collect();
        let total: f64 = widths.iter().sum();
        assert!(
            (total - 300.0).abs() <= 1e-6,
            "resizing must not change the row's total width: {widths:?}"
        );
        let min = widths.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = widths.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            max - min <= 2.0,
            "every pane in the row should end up within an equal share: {widths:?}"
        );
    }

    // --- deliver_heartbeat (card 20261102-b-4f86db, finding 1) ------------

    /// A minimal in-process [`Herdr`] for [`deliver_heartbeat`] alone — no
    /// dispatch, no lock, no subprocess: just the three calls a heartbeat
    /// ever makes (`pane read`, `agent prompt`, `agent get`).
    struct HeartbeatFake {
        text: &'static str,
        prompt_error_code: Option<&'static str>,
        prompt_ok: bool,
        state: AgentState,
        seq: u64,
        prompt_calls: u32,
    }

    impl Herdr for HeartbeatFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.text.to_string(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                ("agent", "prompt") => {
                    self.prompt_calls += 1;
                    if let Some(code) = self.prompt_error_code {
                        return Ok(CommandResult {
                            argv: command.argv.clone(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: json!({"error": {"code": code, "message": "blocked"}})
                                .to_string(),
                            payload: None,
                            protocol_error: None,
                        });
                    }
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: i32::from(!self.prompt_ok),
                        stdout: String::new(),
                        stderr: if self.prompt_ok {
                            String::new()
                        } else {
                            "injected failure".into()
                        },
                        payload: None,
                        protocol_error: None,
                    })
                }
                ("agent", "get") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(json!({"result": {"agent": {
                        "name": "demo-nexus",
                        "pane_id": "w1:p1",
                        "agent_status": self.state.as_str(),
                        "state_change_seq": self.seq,
                    }}})),
                    protocol_error: None,
                }),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    /// Every sender in this module, against one screen that never changes.
    fn send_every_way(text: &'static str, kind: &str) -> [(&'static str, bool, String, u32); 3] {
        let send = |sender: &'static str| {
            let mut fake = HeartbeatFake {
                text,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Working,
                seq: 5,
                prompt_calls: 0,
            };
            let (name, pane, timing) = ("demo-nexus", "w1:p1", timing());
            let result = match sender {
                "heartbeat" => {
                    deliver_heartbeat(&mut fake, name, pane, "tick", kind, 1, &timing).map(|_| ())
                }
                "prompt" => deliver_prompt_to(&mut fake, name, pane, "tick", kind, 1, &timing),
                _ => deliver_brief_to(&mut fake, name, pane, "tick", kind, 1, &timing),
            };
            let held = result
                .as_ref()
                .err()
                .is_some_and(input_line::nothing_was_sent);
            let message = result.err().map(|error| error.to_string());
            (sender, held, message.unwrap_or_default(), fake.prompt_calls)
        };
        [send("heartbeat"), send("prompt"), send("first brief")]
    }

    /// Card `20261229-b-39a0c4`. The fake panics on a key press, so "no
    /// prompt" here also means "no Enter".
    #[test]
    fn no_sender_types_behind_a_half_typed_line() {
        for (kind, text) in [
            (
                "claude",
                "────\n❯ please also check the\n────\n  ? for shortcuts\n",
            ),
            ("claude", "────\n❯ a\n────\n"),
            ("claude", "────\n❯ first line\n  second line\n────\n"),
            ("claude", "────\n❯ [Pasted text #1 +12 lines]\n────\n"),
            ("grok", "  ╭────╮\n  │ ❯ please also │\n  ╰────╯\n"),
            (
                "codex",
                "› please also check the\n\n  sample-model · 90% left\n",
            ),
            ("antigravity", "────\n> please also check the\n────\n"),
        ] {
            for (sender, held, message, prompts) in send_every_way(text, kind) {
                assert!(held, "{sender} to {kind}: {message:?}");
                assert!(message.contains(input_line::TYPING), "{message}");
                assert_eq!(prompts, 0, "{sender} to {kind}");
            }
        }
    }

    #[test]
    fn an_unknown_input_box_holds_back_everything_but_the_first_brief() {
        for kind in ["claude", "codex", "grok", "antigravity"] {
            let [heartbeat, prompt, brief] = send_every_way("Working on the sample", kind);
            for (sender, held, message, prompts) in [heartbeat, prompt] {
                assert!(held, "{sender} to {kind}: {message:?}");
                assert!(message.contains(input_line::UNREADABLE), "{message}");
                assert_eq!(prompts, 0, "{sender} to {kind}");
            }
            assert!(!brief.1, "{kind}: {}", brief.2);
            assert!(brief.3 > 0, "{kind}: the first brief is sent");
        }
    }

    #[test]
    fn a_grey_suggestion_or_an_empty_box_holds_nothing_back() {
        for (kind, text) in [
            (
                "claude",
                "────\n❯ \u{1b}[2mtry the sample task\u{1b}[0m\n────\n",
            ),
            ("claude", "────\n❯ \n────\n"),
            (
                "codex",
                "› \u{1b}[2mtry the sample task\u{1b}[0m\n\n  sample-model · 90% left\n",
            ),
            ("antigravity", "────\n>\n────\n"),
        ] {
            for (sender, held, message, prompts) in send_every_way(text, kind) {
                assert!(!held, "{sender} to {kind}: {message}");
                assert!(prompts > 0, "{sender} to {kind}");
            }
        }
    }

    #[test]
    fn deliver_heartbeat_sends_once_and_confirms_landing() {
        let mut fake = HeartbeatFake {
            text: "Ready >\n› \n",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Working,
            seq: 5,
            prompt_calls: 0,
        };
        let outcome = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(outcome, Heartbeat::Landed);
        assert_eq!(fake.prompt_calls, 1);
    }

    #[test]
    fn deliver_heartbeat_never_resends_when_landing_is_unconfirmed() {
        // Still idle at the same sequence number the whole poll budget
        // (`timing()`'s own zero prompt/poll durations end the wait after
        // one observation): a landing that never confirms must still count
        // as sent, and must never trigger a second `agent prompt`.
        let mut fake = HeartbeatFake {
            text: "Ready >\n› \n",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let outcome = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            outcome,
            Heartbeat::Unconfirmed {
                last_status: "idle".to_string()
            }
        );
        assert_eq!(fake.prompt_calls, 1);
    }

    #[test]
    fn deliver_heartbeat_refuses_to_type_into_a_dialog() {
        let mut fake = HeartbeatFake {
            text: "Do you trust the files in this folder?",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let error = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            0,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::NeedsAttention { .. }));
        assert_eq!(
            fake.prompt_calls, 0,
            "a dialog must never receive the tick text"
        );
    }

    #[test]
    fn deliver_heartbeat_reports_a_blocked_pane_without_resending() {
        let mut fake = HeartbeatFake {
            text: "Ready >\n› \n",
            prompt_error_code: Some("agent_blocked"),
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let error = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            0,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::NeedsAttention { .. }));
        assert_eq!(fake.prompt_calls, 1);
    }

    // --- `confirm_submitted` (card `20261109-b-620eeb`): a claude dispatch
    // reported "submitted" with the brief still sitting, unsubmitted, in the
    // pane's own bordered composer. ---

    /// A minimal in-process [`Herdr`] for [`confirm_submitted`] alone: one
    /// `agent get` (`status`/`seq`; idle with the sequence already past
    /// baseline is the keystrokes-alone shape of card `20261106-b-19efc6`)
    /// and one `pane read`, returning `composer_text` verbatim, the same
    /// shape `HeartbeatFake` uses for [`deliver_heartbeat`].
    struct ConfirmFake {
        composer_text: String,
        status: &'static str,
        seq: u64,
    }
    impl Herdr for ConfirmFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "get") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(json!({"result": {"agent": {
                        "name": "demo-builder",
                        "pane_id": "w1:p1",
                        "agent_status": self.status,
                        "state_change_seq": self.seq,
                    }}})),
                    protocol_error: None,
                }),
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.composer_text.clone(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    #[test]
    fn confirm_submitted_refuses_a_claude_brief_still_wrapped_in_its_own_composer() {
        let prompt = "Read `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/\
                       brief.md` and execute it. Follow its write scope exactly. Write your \
                       findings to `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-\
                       000000/result.md` and then write `done`, `blocked`, or `failed` to \
                       `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/status`.";
        let mut fake = ConfirmFake {
            composer_text: boxed_composer(prompt, "claude", 60),
            status: "idle",
            seq: 1,
        };
        let landed = confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            prompt,
            "claude",
            false,
            0,
            &timing(),
        )
        .expect("a readable idle agent must never error here");
        assert!(
            !landed,
            "the brief is still visibly wrapped across claude's own bordered \
             composer rows; confirm_submitted must not report it submitted \
             just because the keystrokes alone moved state_change_seq"
        );
    }

    /// The wrapped claude dispatch brief card `20261109-b-620eeb`'s own
    /// fixture uses, shared by the card `20261122-b-3acaeb` tests below.
    const CLAUDE_BRIEF_PROMPT: &str =
        "Read `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/\
         brief.md` and execute it. Follow its write scope exactly. Write your \
         findings to `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-\
         000000/result.md` and then write `done`, `blocked`, or `failed` to \
         `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/status`.";

    #[test]
    fn confirm_submitted_refuses_a_working_claude_whose_composer_still_holds_the_brief() {
        // Card `20261122-b-3acaeb`: under load a claude agent reported
        // Working while the brief still sat, unsubmitted, in its own boxed
        // composer; the Working fast-path declared it landed and Enter was
        // never retried. Seq is frozen at baseline, so only the composer
        // check can tell this apart from a real turn.
        let mut fake = ConfirmFake {
            composer_text: boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
            status: "working",
            seq: 0,
        };
        let landed = confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &timing(),
        )
        .expect("a readable working agent must never error here");
        assert!(
            !landed,
            "Working alone is not landed while claude's own composer still \
             shows the brief; the stuck-composer path must get its chance"
        );
    }

    #[test]
    fn confirm_submitted_still_lands_a_working_agent_with_a_frozen_seq_and_a_cleared_composer() {
        // The Codex accommodation the Working fast-path exists for: seq never
        // moves past baseline, but the agent is Working and its composer has
        // moved on — the brief survives only in scrollback above it.
        let mut fake = ConfirmFake {
            composer_text: format!(
                "{}\n\nWorking...\n\n{}",
                boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
                boxed_composer("", "claude", 60),
            ),
            status: "working",
            seq: 0,
        };
        let landed = confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &timing(),
        )
        .expect("a readable working agent must never error here");
        assert!(
            landed,
            "a Working agent whose own composer no longer holds the brief has \
             landed it, even with state_change_seq frozen at baseline"
        );
    }

    // --- `nudge_stuck_composer` (card `20261122-b-4530a3`): a Working
    // fresh read while the composer still holds the prompt is not landed. ---

    /// A scripted [`Herdr`] for [`nudge_stuck_composer`] alone: each `agent
    /// get` pops the next of `statuses` (the last one repeats), every `pane
    /// read` returns `composer_text`, and a bare Enter submits — the
    /// composer clears and the agent reports Working from then on.
    struct ScriptedComposerFake {
        composer_text: String,
        statuses: Vec<&'static str>,
        gets: usize,
        enters: usize,
    }
    impl Herdr for ScriptedComposerFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let reply = |stdout: String, payload: Option<Value>| CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout,
                stderr: String::new(),
                payload,
                protocol_error: None,
            };
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "get") => {
                    let status = if self.enters > 0 {
                        "working"
                    } else {
                        let index = self.gets.min(self.statuses.len() - 1);
                        self.statuses[index]
                    };
                    self.gets += 1;
                    Ok(reply(
                        String::new(),
                        Some(json!({"result": {"agent": {
                            "name": "demo-builder",
                            "pane_id": "w1:p1",
                            "agent_status": status,
                            "state_change_seq": 1,
                        }}})),
                    ))
                }
                ("pane", "read") => Ok(reply(self.composer_text.clone(), None)),
                ("agent", "send-keys") => {
                    self.enters += 1;
                    self.composer_text = boxed_composer("", "claude", 60);
                    Ok(reply(String::new(), None))
                }
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    fn short_wait() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::from_millis(60),
            poll: Duration::from_millis(5),
        }
    }

    #[test]
    fn unreadable_submission_working_confirms_only_at_the_end_of_the_budget() {
        for text in ["Working on the requested task", ""] {
            let mut fake = ScriptedComposerFake {
                composer_text: text.into(),
                statuses: vec!["working"],
                gets: 0,
                enters: 0,
            };
            assert!(confirm_submitted(
                &mut fake,
                "demo-builder",
                "w1:p1",
                CLAUDE_BRIEF_PROMPT,
                "claude",
                false,
                1,
                &short_wait(),
            )
            .unwrap());
            assert!(fake.gets > 1, "unknown must keep polling before confirming");
            assert_eq!(fake.enters, 0);
        }
    }

    #[test]
    fn unreadable_submission_working_then_idle_does_not_confirm() {
        let mut fake = ScriptedComposerFake {
            composer_text: "The input box is off screen".into(),
            statuses: vec!["working", "idle"],
            gets: 0,
            enters: 0,
        };
        assert!(!confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .unwrap());
        assert!(fake.gets > 1);
        assert_eq!(fake.enters, 0);
    }

    #[test]
    fn unreadable_submission_nudge_working_unknown_never_gets_enter() {
        for statuses in [vec!["working"], vec!["working", "idle"]] {
            let stays_working = statuses.len() == 1;
            let mut fake = ScriptedComposerFake {
                composer_text: "The input box is off screen".into(),
                statuses,
                gets: 0,
                enters: 0,
            };
            let result = nudge_stuck_composer(
                &mut fake,
                "demo-builder",
                "w1:p1",
                CLAUDE_BRIEF_PROMPT,
                "claude",
                false,
                0,
                &short_wait(),
            );
            assert_eq!(result.is_ok(), stays_working, "{result:?}");
            assert!(fake.gets > 1);
            assert_eq!(fake.enters, 0);
        }
    }

    #[test]
    fn nudge_stuck_composer_fails_when_a_working_agent_never_clears_its_composer() {
        let mut fake = ScriptedComposerFake {
            composer_text: boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
            statuses: vec!["working"],
            gets: 0,
            enters: 0,
        };
        let error = nudge_stuck_composer(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .expect_err("Working with the brief still in the composer is not landed");
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert!(error.to_string().contains("stayed Working"), "{error}");
        assert_eq!(fake.enters, 0, "never Enter into a Working agent");
        assert!(fake.gets > 1, "the budget must re-poll, got {}", fake.gets);
    }

    #[test]
    fn nudge_stuck_composer_presses_one_enter_once_a_working_agent_turns_idle() {
        let mut fake = ScriptedComposerFake {
            composer_text: boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
            statuses: vec!["working", "idle"],
            gets: 0,
            enters: 0,
        };
        nudge_stuck_composer(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .expect("an idle read with the brief still there earns the Enter, which lands it");
        assert_eq!(fake.enters, 1, "exactly one guarded Enter");
    }

    #[test]
    fn a_blank_pane_after_the_prompt_gets_its_own_reason_tag() {
        // Card `20261122-b-3acaeb`: the post-prompt blank read used to fall
        // through to the generic `start-error` tag.
        let mut fake = ScriptedComposerFake {
            composer_text: String::new(),
            statuses: vec!["idle"],
            gets: 0,
            enters: 0,
        };
        let error = nudge_stuck_composer(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .unwrap_err();
        assert_eq!(failed_to_start_reason(&error), "blank-after-prompt");
        assert_eq!(fake.enters, 0);
    }

    #[test]
    fn menu_reason_only_matches_an_open_menu_in_the_pane_tail() {
        let menu = "earlier scrollback\n\n? Pick one\n> option a\n  option b\n\n\
                    Enter to select · Esc to cancel";
        assert!(menu_reason(menu));
        assert!(pane_has_open_menu(menu, ""));
        assert_eq!(attention_reason(menu), Some("menu"));
        assert!(!menu_reason("just some ordinary working output"));
        assert!(!pane_has_open_menu("just some ordinary working output", ""));
        assert_eq!(attention_reason("just some ordinary working output"), None);
    }

    #[test]
    fn dialog_or_menu_reason_names_a_trust_dialog_before_any_prompt() {
        let text = "Trust this folder?\n› 1. Trust and continue\n2. Cancel\n";
        let reason = dialog_or_menu_reason(text, "codex").expect("trust dialog");
        assert!(
            reason.starts_with("dialog ("),
            "python prints 'parked on a dialog (…); nothing was sent', got {reason:?}"
        );
        assert!(dialog_or_menu_reason("Ready >", "codex").is_none());
    }

    #[test]
    fn menu_reason_ignores_markers_scrolled_out_of_the_tail() {
        let scrolled = "Enter to select · Esc to cancel\n\
                        line 1\nline 2\nline 3\nline 4\nline 5\nline 6";
        assert!(!menu_reason(scrolled));
        assert_eq!(attention_reason(scrolled), None);
    }

    const CLAUDE_IDLE_TRUST_PROSE: &str = include_str!(
        "../../../tests/fixtures/sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt"
    );

    #[test]
    fn trust_prose_in_scrollback_classifies_idle_for_nudge() {
        assert_eq!(attention_reason(CLAUDE_IDLE_TRUST_PROSE), None);
        assert!(dialog_or_menu_reason(CLAUDE_IDLE_TRUST_PROSE, "claude").is_none());
        assert!(dialog_or_menu_reason(CLAUDE_IDLE_TRUST_PROSE, "grok").is_none());
        assert!(dialog_or_menu_reason(CLAUDE_IDLE_TRUST_PROSE, "codex").is_none());
        // Revert check: whole-pane shape scan still fires, so restoring
        // whole-pane search in attention_reason fails the None asserts.
        assert_eq!(
            attention_reason_in(CLAUDE_IDLE_TRUST_PROSE, ""),
            Some(TRUST_DIALOG)
        );
        let lower = CLAUDE_IDLE_TRUST_PROSE.to_lowercase();
        assert!(lower.contains("do you trust"));
        assert!(lower.contains("trust dialog"));
        assert!(lower.contains("update available"));
    }

    #[test]
    fn a_bare_trust_substring_without_dialog_shape_is_not_attention() {
        assert_eq!(
            attention_reason("Grok trust-dialog card CLOSED after the report"),
            None
        );
        assert_eq!(
            attention_reason("the report mentioned Do you trust prompts in passing"),
            None
        );
    }

    // --- `prompt_still_in_composer` (reviewer HOLD `20261106-reviewer-
    // 731eab`): composer-region-only evidence, never a whole-pane scan. ---

    #[test]
    fn prompt_still_in_composer_requires_the_marker_after_the_prompt() {
        let prompt = "Read `brief.md` and execute it.";
        let in_composer = format!("some earlier output\n\n› {prompt}");
        assert_eq!(
            prompt_still_in_composer(&in_composer, prompt, "codex", false),
            ComposerState::HoldsPrompt
        );
    }

    #[test]
    fn composer_marker_is_vendor_specific_for_codex_and_shared_for_claude_and_grok() {
        assert_eq!(composer_marker("codex"), "›");
        assert_eq!(composer_marker("claude"), "❯");
        assert_eq!(composer_marker("grok"), "❯");
    }

    #[test]
    fn prompt_still_in_composer_ignores_a_copy_left_in_scrollback() {
        let prompt = "Read `brief.md` and execute it.";
        // The brief sits above the pane's last marker, in scrollback; the
        // composer itself has moved on to unrelated ghost text.
        let scrolled_past = format!("› {prompt}\n\nTask completed.\n\n› some ghost suggestion");
        assert_eq!(
            prompt_still_in_composer(&scrolled_past, prompt, "codex", false),
            ComposerState::Clear
        );
    }

    #[test]
    fn prompt_still_in_composer_is_unknown_with_no_marker_at_all() {
        let prompt = "Read `brief.md` and execute it.";
        // No `›` anywhere: an unrecognisable screen is never "still
        // unsubmitted" — `deliver_prompt` must not press Enter into it.
        assert_eq!(
            prompt_still_in_composer(prompt, prompt, "codex", false),
            ComposerState::Unknown
        );
    }

    #[test]
    fn prompt_still_in_composer_accepts_a_wrapped_composer_via_its_tail() {
        let prompt = "Read `/very/long/path/to/brief.md` and execute it. Follow its write \
                       scope exactly. Write your findings to `/very/long/path/to/result.md` \
                       and then write `done`, `blocked`, or `failed` to `/very/long/path/to/status`.";
        // The composer's finite height has scrolled the opening line out of
        // view; only the tail (still ending in a real file path) remains.
        let tail = distinctive_tail(prompt);
        let wrapped = format!("› …{tail}");
        assert_eq!(
            prompt_still_in_composer(&wrapped, prompt, "codex", false),
            ComposerState::HoldsPrompt
        );
    }

    /// Fixed-width character wrap, oblivious to word boundaries — a
    /// composer box reflows whatever is typed at its own fixed inner
    /// width, including straight through the middle of one of the brief's
    /// three un-spaced, backtick-quoted paths, which routinely run longer
    /// than `width` on their own. Every row is bordered like grok's own
    /// boxed composer (`tests/fixtures/rate-limit/grok-weekly-quota-
    /// remaining.txt`), which claude shares (`composer_marker`); the first
    /// row opens with `kind`'s own marker.
    fn boxed_composer(prompt: &str, kind: &str, width: usize) -> String {
        let marked: Vec<char> = format!("{} {prompt}", composer_marker(kind))
            .chars()
            .collect();
        let border = "─".repeat(width + 2);
        let mut out = format!("╭{border}╮\n");
        let mut i = 0;
        while i < marked.len() {
            let end = (i + width).min(marked.len());
            let row: String = marked[i..end].iter().collect();
            out.push_str(&format!("│ {row:<width$} │\n"));
            i = end;
        }
        out.push_str(&format!("╰{border}╯"));
        out
    }

    #[test]
    fn prompt_still_in_composer_recognises_a_wrapped_bordered_claude_composer() {
        // Card `20261109-b-620eeb`: dispatch reported success with exactly
        // this brief shape still sitting, unsubmitted, in the claude pane's
        // own composer. `width` is deliberately narrower than
        // `COMPOSER_TAIL_CHARS`, so the wrap cuts through the *middle* of
        // `distinctive_tail`'s own fallback window too — the fix must not
        // merely rely on that fallback landing on one unbroken row by luck.
        let prompt = "Read `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/\
                       brief.md` and execute it. Follow its write scope exactly. Write your \
                       findings to `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-\
                       000000/result.md` and then write `done`, `blocked`, or `failed` to \
                       `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/status`.";
        let boxed = boxed_composer(prompt, "claude", 30);
        assert_eq!(
            prompt_still_in_composer(&boxed, prompt, "claude", false),
            ComposerState::HoldsPrompt,
            "the brief is still sitting in claude's own bordered, wrapped \
             composer; the box's own border characters and the wrap's line \
             breaks must not defeat the match:\n{boxed}"
        );
    }

    #[test]
    fn deliver_heartbeat_refuses_to_type_into_an_ask_user_question_menu() {
        let mut fake = HeartbeatFake {
            text: "? Which should I do\n> a\n  b\nEnter to select · Esc to cancel",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let error = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "claude",
            0,
            &timing(),
        )
        .unwrap_err();
        match error {
            RunnerError::NeedsAttention { reason, .. } => assert_eq!(reason, "menu"),
            other => panic!("{other}"),
        }
        assert_eq!(
            fake.prompt_calls, 0,
            "an open AskUserQuestion picker must never receive the tick text"
        );
    }

    #[test]
    fn deliver_heartbeat_and_prompt_do_not_misclassify_agy_generating_as_menu() {
        let mut fake = HeartbeatFake {
            text: AGY_GENERATING,
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Working,
            seq: 5,
            prompt_calls: 0,
        };
        let outcome = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "antigravity",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(outcome, Heartbeat::Landed);
        assert_eq!(fake.prompt_calls, 1);

        // Real Antigravity menu is still refused by deliver_heartbeat.
        let mut menu_fake = HeartbeatFake {
            text: AGY_MENU_ESC_ONLY,
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let err = deliver_heartbeat(
            &mut menu_fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "antigravity",
            0,
            &timing(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, RunnerError::NeedsAttention { reason, .. } if reason == "menu"),
            "{err}"
        );
        assert_eq!(menu_fake.prompt_calls, 0);

        // `deliver_prompt_to` also passes `kind` through `visible`: an
        // Antigravity generating screen is not refused as `menu`. Advance
        // the sequence on send so delivery has evidence beyond `Working`.
        struct AdvancingPromptFake(HeartbeatFake);

        impl Herdr for AdvancingPromptFake {
            fn call(
                &mut self,
                command: &HerdrCommand,
                timeout: Duration,
            ) -> Result<CommandResult, RunnerError> {
                if command.argv[1] == "agent" && command.argv[2] == "prompt" {
                    self.0.seq += 1;
                }
                self.0.call(command, timeout)
            }
        }

        let mut prompt_fake = AdvancingPromptFake(HeartbeatFake {
            text: AGY_GENERATING,
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Working,
            seq: 5,
            prompt_calls: 0,
        });
        deliver_prompt_to(
            &mut prompt_fake,
            "demo-nexus",
            "w1:p1",
            "Read brief.md and execute it.",
            "antigravity",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(prompt_fake.0.prompt_calls, 1);
        assert_eq!(prompt_fake.0.seq, 6);
    }

    /// Card `20261207-b-c5c711`: a reseed, nudge, grant, or wrap prompt to
    /// an Antigravity pane that never lands — the sequence never moves and
    /// the screen shows the idle prompt without the text — is reported as
    /// `brief-not-delivered` after one retry. Before the agy branch in
    /// `deliver_prompt_to`, the composer check could not see agy's `>`
    /// composer and this returned `Ok(())`.
    #[test]
    fn deliver_prompt_to_an_agy_pane_that_never_lands_is_brief_not_delivered() {
        for kind in ["antigravity", "agy"] {
            let mut fake = HeartbeatFake {
                text: AGY_1_5_25_IDLE,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Idle,
                seq: 5,
                prompt_calls: 0,
            };
            let error = deliver_prompt_to(
                &mut fake,
                "demo-nexus",
                "w1:p1",
                "Re-read your seed and continue.",
                kind,
                5,
                &timing(),
            )
            .unwrap_err();
            assert!(is_brief_not_delivered(&error), "{kind}: {error}");
            assert_eq!(
                fake.prompt_calls, 2,
                "{kind}: one retry, never a third send"
            );
        }
    }

    /// Critic `20261207-critic-3ebe2d` (a): the sweep trust-redelivery
    /// caller used to pass a zero baseline. An idle Antigravity agent whose
    /// sequence was already past zero, and whose prompt never lands, must
    /// still be `brief-not-delivered` — its old sequence is not evidence.
    #[test]
    fn an_idle_agy_pane_with_an_old_sequence_and_a_zero_baseline_is_brief_not_delivered() {
        for kind in ["antigravity", "agy"] {
            let mut fake = HeartbeatFake {
                text: AGY_1_5_25_IDLE,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Idle,
                seq: 7,
                prompt_calls: 0,
            };
            let error = deliver_prompt_to(
                &mut fake,
                "demo-nexus",
                "w1:p1",
                "Re-read your brief and execute it.",
                kind,
                0,
                &timing(),
            )
            .unwrap_err();
            assert!(is_brief_not_delivered(&error), "{kind}: {error}");
            assert_eq!(
                fake.prompt_calls, 2,
                "{kind}: one retry, never a third send"
            );
        }
    }

    /// Critic `20261207-critic-3ebe2d` (b): an Antigravity agent that was
    /// already `Working` before the send, whose sequence never moves and
    /// whose screen never shows the prompt, has given no evidence the
    /// prompt landed. `Working` alone used to confirm it.
    #[test]
    fn an_already_working_agy_pane_with_no_new_evidence_is_brief_not_delivered() {
        for kind in ["antigravity", "agy"] {
            let mut fake = HeartbeatFake {
                text: AGY_1_5_25_IDLE,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Working,
                seq: 4,
                prompt_calls: 0,
            };
            let error = deliver_prompt_to(
                &mut fake,
                "demo-nexus",
                "w1:p1",
                "Wrap up your current task now.",
                kind,
                4,
                &timing(),
            )
            .unwrap_err();
            assert!(is_brief_not_delivered(&error), "{kind}: {error}");
            assert_eq!(
                fake.prompt_calls, 2,
                "{kind}: one retry, never a third send"
            );
        }
    }

    // --- `confirm_agy_delivered` (card `20261207-b-5484f2`): an agent that
    // was already working finishing its previous turn is not the new prompt
    // delivered. ---

    /// A [`Herdr`] for [`confirm_agy_delivered`] alone: each `agent get`
    /// answers the next `(state, seq)` reading in turn and then repeats the
    /// last; every `pane read` answers `text`.
    struct AgyReadingsFake {
        readings: Vec<(AgentState, u64)>,
        next: usize,
        text: &'static str,
    }

    impl Herdr for AgyReadingsFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "get") => {
                    let (state, seq) = self.readings[self.next.min(self.readings.len() - 1)];
                    self.next += 1;
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(json!({"result": {"agent": {
                            "name": "demo-nexus",
                            "pane_id": "w1:p1",
                            "agent_status": state.as_str(),
                            "state_change_seq": seq,
                        }}})),
                        protocol_error: None,
                    })
                }
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.text.to_string(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    /// A short real budget, so a scripted run of readings is polled through.
    fn agy_confirm_timing() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::from_millis(100),
            poll: Duration::from_millis(1),
        }
    }

    fn confirm_agy_readings(
        pre_state: Option<AgentState>,
        readings: Vec<(AgentState, u64)>,
    ) -> (Result<bool, RunnerError>, usize) {
        let mut fake = AgyReadingsFake {
            readings,
            next: 0,
            text: AGY_1_5_25_IDLE,
        };
        let outcome = confirm_agy_delivered(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "Wrap up your current task now.",
            pre_state,
            4,
            &agy_confirm_timing(),
        );
        (outcome, fake.next)
    }

    /// Done-means (a) and (d): a pane already `Working` (or of unknown
    /// state) before the send whose sequence then moves into idle/done,
    /// with the prompt nowhere on screen, has only finished its previous
    /// turn — `Ok(false)`, so the caller retries.
    #[test]
    fn an_already_working_agy_pane_moving_into_idle_is_not_delivery() {
        for pre_state in [Some(AgentState::Working), None] {
            for finished in [AgentState::Idle, AgentState::Done] {
                let (outcome, reads) =
                    confirm_agy_readings(pre_state, vec![(AgentState::Working, 4), (finished, 5)]);
                assert!(
                    !outcome.expect("a readable agent must not error"),
                    "{pre_state:?} -> {finished:?}: the previous turn ending is not delivery"
                );
                assert!(
                    reads > 2,
                    "{pre_state:?}: must keep polling past the idle reading"
                );
            }
        }
    }

    /// Done-means (b) and (d): after that idle/done reading, a later
    /// `Working` whose sequence is past it is the new prompt starting.
    #[test]
    fn an_already_working_agy_pane_working_again_after_idle_is_delivery() {
        for pre_state in [Some(AgentState::Working), None] {
            let (outcome, _) = confirm_agy_readings(
                pre_state,
                vec![
                    (AgentState::Working, 4),
                    (AgentState::Idle, 5),
                    (AgentState::Working, 6),
                ],
            );
            assert!(
                outcome.expect("a readable agent must not error"),
                "{pre_state:?}: Working past the recorded idle sequence confirms delivery"
            );
        }
    }

    /// A `Working` reading past `baseline_seq` but not past the recorded
    /// idle sequence is still the previous turn — comparing it against the
    /// baseline instead of the idle sequence would accept it.
    #[test]
    fn an_already_working_agy_pane_working_at_the_idle_sequence_is_not_delivery() {
        let (outcome, _) = confirm_agy_readings(
            Some(AgentState::Working),
            vec![(AgentState::Idle, 5), (AgentState::Working, 5)],
        );
        assert!(
            !outcome.expect("a readable agent must not error"),
            "Working must move past the recorded idle sequence, not just the baseline"
        );
    }

    /// Done-means (c): a pane known idle before the send that moves into
    /// done ran a turn fast enough to finish between polls — still
    /// delivery, exactly as before.
    #[test]
    fn an_idle_agy_pane_moving_into_done_is_still_a_fast_turn() {
        let (outcome, reads) =
            confirm_agy_readings(Some(AgentState::Idle), vec![(AgentState::Done, 5)]);
        assert!(outcome.expect("a readable agent must not error"));
        assert_eq!(reads, 1, "the first moved reading confirms at once");
    }
}
