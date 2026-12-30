//! The fleet dispatch queue's enqueue rules (card `20261208-b-b9ced6`,
//! slice 2; `docs/proposals/dispatch-queue.md` §2.5, §2.7, §2.10).
//!
//! With `[queue] enabled = true`, a real `dispatch --yes` refused at fleet,
//! project, or own-queue cap, or because its seats are at their open-agent
//! caps or quota ceilings ([`seats_to_wait_for`]), parks a ticket in
//! [`mv_state::queue_store`] instead: the task id is minted as for a live
//! dispatch, the brief is rendered by the same builder, and both are frozen
//! beside a [`FrozenRequest`]. Nothing else is written. There is no
//! `event=dispatch` routing-log line, no task directory, and no pane, so
//! sweep never reads a queued task as abandoned. [`drain`] (slice 3)
//! starts queued work from those frozen bytes; `[queue] enabled` defaults
//! to true now that it does.
//!
//! What never enqueues, so its behaviour is unchanged: `--dry-run`,
//! `--wait-for-seat`/`--wait-for-seat-seconds` (the in-process wait and its
//! timeout stay), `--no-queue`, a council (`multiverse council` refuses at
//! cap, operator decision 2), and a seat chain exhausted for any other reason
//! (disabled, fenced, or excluded seats, a Critic's quota floor alone).
//! `on_exhausted = "queue"` keeps its meaning. A ticket gets no quota bypass
//! (decision 3): it starts only once a seat passes every check.
//!
//! [`drain`] (slice 3, §2.2-§2.4, §2.6) is the only thing that starts a
//! queued ticket. It runs from `multiverse sweep` (bare and `--tick`,
//! under `sweep.lock`) and `multiverse tasks --reconcile` — never from a
//! read-only command. It lists agents and probes every ticket with no lock
//! held, then holds the fleet `dispatch.lock`, then `queue.lock`, while it
//! re-checks, picks, and reserves one ticket's seat, and repeats that until
//! no ticket fits. It lists and probes again under those locks only when the
//! ticket it picked is gone by then. A ticket that needs a lane of its own
//! gets it before the locks, one drain at a time ([`prepare_lock_path`]).
//! The agents start after both are released, all at once. The rules it
//! applies live here; the start itself, which needs the dispatch command's
//! own store, is a [`DrainHost`].
//!
//! [`list_view`] (slice 4, §2.10-§2.11) is the lock-free roll-up
//! `multiverse queue` prints: wait, skip reason, ETA, and
//! `wait_seconds_by_project`. The clap command only formats that view.
//! [`status_view`] (slice 5) is that same wait roll-up shaped for
//! `status --json` `fleet.dispatch_queue`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use mv_core::lock::{LockError, LockGuard};
use mv_state::queue_store::{
    QueueSnapshot, QueueStore, StoreError, TelemetryEvent, TelemetryKind, Ticket,
};

use crate::dispatch::{DispatchError, FleetCapacityInputs, OccupiedList, SeatPin};
use crate::selector::{Cause, ChainExhaustedError, FallbackPolicy};

/// Current schema of a frozen request (`dispatch-queue/requests/<task>.json`).
pub const REQUEST_SCHEMA_VERSION: u32 = 1;

/// Whether `error` is a capacity refusal the queue may park: the fleet's
/// `max_concurrent` (with or without grant reservations), the project's
/// slot ceiling, another project's unmet floor, or an own queue's
/// `max_lanes`. Every other refusal, including a `--wait-for-seat`
/// timeout, is not; [`seats_to_wait_for`] judges seat-chain exhaustion.
pub fn is_capacity_refusal(error: &DispatchError) -> bool {
    matches!(
        error,
        DispatchError::FleetCapExceeded { .. }
            | DispatchError::FleetCapExceededWithGrants { .. }
            | DispatchError::ProjectCeilingExceeded { .. }
            | DispatchError::ProjectFloorBorrowRefused { .. }
            | DispatchError::OwnQueueFull { .. }
    )
}

/// The seats a chain-exhausted dispatch may wait in the queue for: each one
/// at its open-agent cap ([`Cause::AtCapacity`]) or out of quota
/// ([`Cause::Draining`]: the hard ceiling, a rate limit, or the fleet floor).
/// Both clear without a config change. Empty means the refusal stands: no
/// such seat, a `warn` policy stop (which rules out capacity waits), or
/// admission state that could not be read.
pub fn seats_to_wait_for(error: &ChainExhaustedError) -> Vec<String> {
    if error.policy == Some(FallbackPolicy::Warn)
        || error
            .skipped
            .iter()
            .any(|skip| skip.cause == Cause::AdmissionState)
    {
        return Vec::new();
    }
    error
        .skipped
        .iter()
        .filter(|skip| matches!(skip.cause, Cause::AtCapacity | Cause::Draining))
        .map(|skip| skip.seat.clone())
        .collect()
}

/// The inputs that decide whether a dispatch refused at cap may enqueue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnqueueGate {
    /// `[queue] enabled`.
    pub enabled: bool,
    pub dry_run: bool,
    /// `--wait-for-seat` or `--wait-for-seat-seconds`.
    pub wait_for_seat: bool,
    /// `--no-queue`.
    pub no_queue: bool,
}

impl EnqueueGate {
    /// True only when the queue is enabled and the caller asked neither
    /// for a preview, an in-process wait, nor today's refusal.
    pub fn allows(&self) -> bool {
        self.enabled && !self.dry_run && !self.wait_for_seat && !self.no_queue
    }
}

/// Capacity inputs that never refuse, for re-planning a dispatch already
/// refused at cap: the selection that follows names the seat its frozen
/// brief is rendered for. Seat-level checks (caps, breakers, quota floors,
/// vendor exclusions, pins) are not these inputs' to lift.
pub fn unbounded_capacity_inputs() -> FleetCapacityInputs {
    FleetCapacityInputs {
        max_concurrent: u32::MAX,
        fleet_open: 0,
        project_open: 0,
        project_min_slots: 0,
        project_max_slots: None,
        other_floor_gaps: Vec::new(),
        batch_count: 1,
        occupied: OccupiedList::default(),
    }
}

/// A ticket's frozen `pin`: `unpinned`, `pinned:<seat>`, or
/// `borrowed_critic:<seat>` (the project's own pinned seat).
pub fn pin_label(pin: &SeatPin) -> String {
    match pin {
        SeatPin::Unpinned => "unpinned".to_string(),
        SeatPin::Pinned { seat, .. } => format!("pinned:{seat}"),
        SeatPin::BorrowedCritic { seat } => format!("borrowed_critic:{seat}"),
    }
}

/// A ticket's `pool`: `own:<project>` for an own-queue dispatch on its
/// project's pin (it competes only with that project's `max_lanes`),
/// otherwise `fleet` — including an own-queue project's off-pin seat, such
/// as a borrowed Critic, which is a fleet resource.
pub fn pool_label(project: &str, own_queue: bool, off_pin: bool) -> String {
    if own_queue && !off_pin {
        format!("own:{project}")
    } else {
        "fleet".to_string()
    }
}

/// The one stdout line an enqueued dispatch prints. Stable and parseable:
/// `queued <task_id> position <N>`.
pub fn queued_line(task_id: &str, position: usize) -> String {
    format!("queued {task_id} position {position}")
}

/// A structured copy of the dispatch request, frozen beside the ticket so
/// a drain never re-reads the operator's argv. Paths are absolute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenRequest {
    pub schema_version: u32,
    /// The resolved project root.
    pub project_path: String,
    /// The `config.toml` this dispatch was planned from.
    pub config_path: String,
    /// The goal the frozen brief carries: the positional task, or the
    /// `--from-revise` source's goal already expanded.
    pub task: String,
    /// A current role config key.
    pub role: String,
    /// The lane the brief was rendered for: `--into`, or a `--from-revise`
    /// writer's existing lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    /// Provenance only; `task` already holds the expanded goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_revise: Option<String>,
    /// `--input` files, resolved against the enqueuing directory.
    pub inputs: Vec<String>,
    pub scope: Vec<String>,
    pub exclude_vendor: Vec<String>,
    pub prefer: Vec<String>,
    pub reviewing: Vec<String>,
    pub commits: Vec<String>,
    pub full: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub timeout_seconds: f64,
    pub force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub wait: bool,
    pub no_reconcile: bool,
    /// `--covers-card`: a merge closes linked cards. Default false so an
    /// older frozen ticket still deserializes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub covers_card: bool,
    /// `--allow-production-host`: planning checks each name again against the
    /// project's `production_hosts` when the ticket starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_production_host: Vec<String>,
}

/// What [`enqueue`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enqueued {
    /// 1-based queue position.
    pub position: usize,
    /// Set when the ticket was queued but its `telemetry.jsonl` line could
    /// not be appended. Never a reason to fail the enqueue.
    pub telemetry_warning: Option<String>,
}

/// Queue `ticket` with its frozen brief and request, then append one
/// `enqueue` telemetry line (best effort). The caller holds the fleet
/// `dispatch.lock`; the store takes `queue.lock` inside it.
pub fn enqueue(
    store: &QueueStore,
    ticket: &Ticket,
    brief_md: &str,
    request: &FrozenRequest,
) -> Result<Enqueued, StoreError> {
    let request_json = serde_json::to_value(request)?;
    let position = store.enqueue(ticket, brief_md, &request_json)?;
    let telemetry_warning = store
        .append_telemetry(&TelemetryEvent {
            at: ticket.enqueued_at.clone(),
            task_id: ticket.task_id.clone(),
            project: ticket.project.clone(),
            event: TelemetryKind::Enqueue,
            wait_seconds: 0,
            reason: None,
        })
        .err()
        .map(|error| error.to_string());
    Ok(Enqueued {
        position,
        telemetry_warning,
    })
}

/// Record why a just-queued `ticket` waits as its first `skip` line, so
/// `multiverse queue` names the cause before any drain has looked at it.
/// Best effort, like [`enqueue`]'s own line: `Some` is a warning to print.
/// The caller still holds the fleet `dispatch.lock`, so no drain can have
/// recorded a newer reason first.
pub fn record_wait(store: &QueueStore, ticket: &Ticket, reason: &str) -> Option<String> {
    store
        .append_telemetry(&TelemetryEvent {
            at: ticket.enqueued_at.clone(),
            task_id: ticket.task_id.clone(),
            project: ticket.project.clone(),
            event: TelemetryKind::Skip,
            wait_seconds: 0,
            reason: Some(first_line(reason).to_string()),
        })
        .err()
        .map(|error| error.to_string())
}

/// A queued ticket's frozen brief and request, exactly as [`enqueue`]
/// wrote them, for a drain to start from.
pub fn read_frozen(state_dir: &Path, task_id: &str) -> Result<(String, FrozenRequest), StoreError> {
    let brief = std::fs::read_to_string(mv_state::queue_store::brief_path(state_dir, task_id))?;
    let request: FrozenRequest = serde_json::from_slice(&std::fs::read(
        mv_state::queue_store::request_path(state_dir, task_id),
    )?)?;
    if request.schema_version != REQUEST_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(request.schema_version));
    }
    Ok((brief, request))
}

/// The skip reason a Critic gets when every non-author seat left in its
/// chain is below `[review_policy].min_quota_percent` (operator decision
/// 3): it waits, and work behind it may start.
pub const CRITIC_QUOTA_FLOOR: &str = "critic-quota-floor";

/// The skip reason a fleet ticket gets while it yields to another
/// project's (`[queue] max_per_project` or `round_robin`).
pub const FAIRNESS: &str = "fairness";

/// The skip reason a fleet ticket gets when the fleet is already at
/// `max_concurrent`, including workers started earlier in this drain.
pub const WORKERS_FULL: &str = "workers full";

/// The skip reason a ticket gets when Herdr could not list the agents or
/// panes its placement is chosen from: it stays queued rather than opening a second
/// workspace beside a Nexus nobody could see.
pub const PLACEMENT_UNKNOWN: &str = "placement-unknown";

/// The drop reason a ticket gets when the routing log already names its id
/// as dispatched or started: an earlier drain started it but could not
/// remove its ticket.
pub const ALREADY_STARTED: &str = "already-started";

/// [`DrainReport::blocked`] when another drain or dispatch holds
/// `dispatch.lock`: this drain tried it once and left the rest of the queue
/// to the next one.
pub const LOCK_BUSY: &str = "dispatch.lock is held; the next reconcile continues";

/// [`DrainReport::blocked`] when another drain holds [`prepare_lock_path`]:
/// the ticket this one would start next is, or is behind, that drain's.
pub const PREPARE_BUSY: &str =
    "another drain is preparing a ticket's lane; the next reconcile continues";

/// [`DrainReport::blocked`] when the ticket to start changed under this
/// drain twice in a row while it prepared a lane.
pub const QUEUE_CHANGED: &str =
    "the queue changed while a lane was being prepared; the next reconcile continues";

/// Held by a drain from before it prepares a ticket's lane until that lane
/// is recorded as dispatched or removed again. A ticket's lane has the
/// ticket's own id, so two drains preparing one at once would share it. Only
/// tried, never waited for, and taken before `dispatch.lock`.
pub fn prepare_lock_path(state_dir: &Path) -> PathBuf {
    mv_state::queue_store::queue_dir(state_dir).join("prepare.lock")
}

/// `[queue]`'s drain settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainSettings {
    /// Running fleet workers one project may hold before its later fleet
    /// tickets yield to another project's. `0` disables that skip.
    pub max_per_project: u32,
    /// After starting one project's ticket, prefer another project's.
    pub round_robin: bool,
}

/// What [`DrainHost::probe`] says about one ticket, starting nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// It would start now.
    Ready,
    /// Leave it queued, without blocking later tickets: no seat in its
    /// frozen chain or pin has room, its pool is full, or its project is
    /// not configured.
    Skip(String),
    /// Remove it without starting: its card is closed.
    Drop(String),
}

/// What [`DrainHost::start`] did with one ticket.
#[derive(Debug)]
pub enum StartOutcome<S> {
    /// The seat is reserved and countable (`event=dispatch` and its pane
    /// recorded); its agent is left to start, for [`DrainHost::launch`].
    Reserved(S),
    /// Nothing was recorded; leave it queued.
    Skip(String),
    /// The ticket can never start (or its id is already recorded); remove it.
    Drop(String),
}

/// The fleet the drain starts work on: the dispatch command's own start
/// path, its live counts, and its config. [`drain`] calls
/// [`DrainHost::start`], and [`DrainHost::already_started`] once more for
/// the ticket it is about to start, while holding `dispatch.lock` then
/// `queue.lock`. Every other call is normally made with neither held, so its
/// answer can be stale by the time a ticket is picked: `start` must admit
/// again. After a stale pick, [`DrainHost::begin_round`] and the probes and
/// counts are repeated once with both held. `launch` and `finish` run on one
/// thread per reserved ticket, so they share the host.
pub trait DrainHost: Sync {
    /// A ticket whose seat is reserved, waiting for its agent to start.
    type Reserved: Send;
    /// A started ticket waiting for its prompt.
    type Started;
    /// Why nothing may start at all right now (a fleet halt, Herdr
    /// unreachable), checked once before any lock is taken.
    fn blocked(&mut self) -> Option<String>;
    /// Start of one round, before any lock, and again under both when the
    /// round's pick was stale; the round's reservations still stand then.
    /// `Some` ends that round without probing (a live listing that failed
    /// after [`Self::blocked`]), as blocked if it reserved nothing. The
    /// default does nothing.
    fn begin_round(&mut self) -> Option<String> {
        None
    }
    /// Whether the routing log already names `ticket`'s id as dispatched
    /// or started. [`drain`] drops such a ticket ([`ALREADY_STARTED`])
    /// before probing it, never starting it a second time. An unreadable
    /// history returns `Err` with the visible reason to keep it queued.
    fn already_started(&mut self, ticket: &Ticket) -> Result<bool, String>;
    /// Whether `ticket` could start now, from its frozen request. Runs
    /// beside other drains' starts, so it must claim nothing.
    fn probe(&mut self, ticket: &Ticket) -> Probe;
    /// Running fleet workers attributed to `project`, counted as admission
    /// counts them (an own queue's on-pin lanes are not fleet workers) and
    /// including tickets this drain already reserved.
    fn fleet_workers(&mut self, project: &str) -> u32;
    /// Whether the fleet has no free worker slot, counted as admission
    /// counts them and including tickets this drain already reserved.
    fn at_fleet_capacity(&mut self) -> bool;
    /// Whether [`Self::prepare`] must have run for `ticket`, with no lock
    /// held, before [`Self::start`] may be asked about it. The default needs
    /// no preparation.
    fn needs_prepare(&self, ticket: &Ticket) -> bool {
        let _ = ticket;
        false
    }
    /// Do the slow part of `ticket`'s start: `git worktree add` can take
    /// minutes. Called with neither drain lock held, for the one ticket this
    /// drain is about to start, while no other drain is preparing any. It
    /// must record nothing. Whatever stops it is [`Self::start`]'s to answer.
    fn prepare(&mut self, ticket: &Ticket) {
        let _ = ticket;
    }
    /// After both locks are released: remove what the last
    /// [`Self::prepare`] made, unless [`Self::start`] reserved a seat for
    /// it. Called after every `prepare`, whatever became of the ticket.
    fn discard_prepared(&mut self) {}
    /// Admit `ticket` from its frozen brief and request and reserve its
    /// seat, under the caller's fleet lock (`FleetLock::AlreadyHeld`). It
    /// must not wait for the agent: that can take minutes, and every other
    /// dispatch gives up on these locks after 30 seconds. From here on every
    /// count includes the ticket, until [`Self::release`]. A
    /// [`StartOutcome::Skip`] while the round already holds reservations
    /// ends that round's picks; the ticket is asked about again next round.
    fn start(&mut self, ticket: &Ticket) -> StartOutcome<Self::Reserved>;
    /// After both locks are released: start the reserved ticket's agent.
    /// `Err` is why it never started (the dispatch is already recorded
    /// failed-to-start, which releases the seat).
    fn launch(&self, ticket: &Ticket, reserved: Self::Reserved) -> Result<Self::Started, String>;
    /// After [`Self::launch`]: deliver the started ticket's prompt.
    /// `Ok` is a one-line summary of where it runs; `Err` why the prompt
    /// failed (the dispatch is already recorded failed-to-start).
    fn finish(&self, started: Self::Started) -> Result<String, String>;
    /// `ticket`'s [`Self::launch`] failed: stop counting its reservation.
    /// Called before the next round, once every launch of this one is done.
    fn release(&mut self, ticket: &Ticket);
    /// End of one round: every ticket it reserved has started or been
    /// released. The default does nothing.
    fn end_round(&mut self) {}
}

/// One ticket [`drain`] started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainedStart {
    pub task_id: String,
    pub project: String,
    /// [`DrainHost::finish`]'s answer.
    pub outcome: Result<String, String>,
}

/// One ticket [`drain`] dropped or left queued, with the project it
/// belongs to: the drain walks the whole fleet's queue, so a reason such
/// as a project's own ceiling is only honest next to its project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainedTicket {
    pub task_id: String,
    pub project: String,
    pub reason: String,
}

impl DrainedTicket {
    fn new(ticket: &Ticket, reason: String) -> Self {
        Self {
            task_id: ticket.task_id.clone(),
            project: ticket.project.clone(),
            reason,
        }
    }
}

/// What one [`drain`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Set when a round starts nothing: read-only mode, a fleet halt,
    /// Herdr unreachable (including a listing that failed after the
    /// pre-lock [`DrainHost::blocked`] check), [`LOCK_BUSY`],
    /// [`PREPARE_BUSY`], or [`QUEUE_CHANGED`].
    pub blocked: Option<String>,
    /// In the order the tickets were picked, not the order they came up.
    pub started: Vec<DrainedStart>,
    /// Removed without starting, or because the agent never started.
    pub dropped: Vec<DrainedTicket>,
    /// Left queued.
    pub skipped: Vec<DrainedTicket>,
    /// Telemetry that could not be read or appended, a ticket that could
    /// not be removed, or the error that ended a drain which had already
    /// started or dropped tickets. Never a reason to fail.
    pub warnings: Vec<String>,
}

/// Start queued tickets while there is room (§2.3, §2.4).
///
/// Takes no lock and touches nothing when the queue is empty. Otherwise
/// does nothing under `MULTIVERSE_READ_ONLY=1` or while
/// [`DrainHost::blocked`]. Each round reserves tickets one at a time until
/// none fits. For each it walks the queue in `seq` order with no lock held
/// (card `20261225-b-6f856c`: the listing and the probes can outlast every
/// other dispatch's 30-second acquire), counting the round's earlier
/// reservations, then takes `dispatch.lock` and `queue.lock` to act on what
/// it found, after checking that the ticket it picked is still queued. It
/// tries `dispatch.lock` once: while another drain or dispatch holds it, a
/// round with no reservation ends this drain as [`LOCK_BUSY`], and any other
/// round goes on to launch what it reserved. It:
///
/// - drops a ticket whose id the routing log already names as dispatched
///   or started ([`DrainHost::already_started`], [`ALREADY_STARTED`]);
/// - drops a ticket the host says can never start ([`Probe::Drop`]);
/// - skips, without blocking later tickets, one with no room in its own
///   chain, pin, or pool ([`Probe::Skip`]), recording the reason;
/// - among the rest, starts the oldest that need not yield: a `fleet`
///   ticket yields while another project has a ready fleet ticket and its
///   own project already holds `max_per_project` running fleet workers,
///   or (with `round_robin`) was the last project picked. When every
///   ready ticket would yield, the oldest starts anyway. `own:<project>`
///   tickets never yield; their own `max_lanes` is the host's to check.
/// - skips remaining fleet tickets when [`DrainHost::at_fleet_capacity`]
///   (tickets reserved earlier in this drain count), without blocking
///   `own:` tickets.
///
/// A picked ticket that needs a lane ([`DrainHost::needs_prepare`]) gets it
/// between the walk and the locks (card `20261225-b-fcf91a`), only that
/// ticket and only while no other drain is preparing one ([`PREPARE_BUSY`]).
/// Unless the ticket is then reserved, the lane is removed again after the
/// locks are released.
///
/// When another drain started or removed a ticket since the walk, this one
/// records nothing for it. If that was the picked ticket, this one walks the
/// queue again before releasing the locks, so a changing queue costs a round
/// at most one extra walk per pick (card `20261225-b-51b546`). If that walk
/// picks a ticket whose lane is not prepared, the locks are released and the
/// pick is made once more from the start, or left to the next drain when that
/// one is lost too ([`QUEUE_CHANGED`]). The picked
/// ticket's seat is reserved and the ticket removed before the locks are
/// released. When the host refuses the picked ticket, the locks are released
/// before the next walk.
///
/// The round's agents are then started and prompted with neither lock held,
/// each on its own thread. Every reservation holds a slot that was free, so
/// there are never more of those threads than free slots. An agent that
/// never starts is reported as a dropped ticket and frees its slot for the
/// next round; the others are unaffected. A failed removal is retried once,
/// and a ticket still left behind is dropped as [`ALREADY_STARTED`] by the
/// next drain rather than started twice.
///
/// Rounds repeat until one reserves nothing: nothing is ready, the fleet is
/// at cap, `dispatch.lock` is held, or [`DrainHost::begin_round`] blocks. A
/// ticket that has no room once its round holds a reservation is left for
/// the next round to decide and record, because that reservation's launch
/// can still fail. Any other ticket skipped or dropped is not retried in the
/// same drain, so the walk is bounded by the queue's length.
///
/// An error once a ticket has been started or dropped ends the drain with
/// that report, the error among its warnings: what this drain already did
/// is never discarded.
pub fn drain<H: DrainHost>(
    store: &QueueStore,
    settings: DrainSettings,
    host: &mut H,
) -> Result<DrainReport, StoreError> {
    let mut report = DrainReport::default();
    if store.snapshot()?.waiting.is_empty() {
        return Ok(report);
    }
    if std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1") {
        report.blocked = Some("MULTIVERSE_READ_ONLY=1".to_string());
        return Ok(report);
    }
    if let Some(reason) = host.blocked() {
        report.blocked = Some(reason);
        return Ok(report);
    }
    let mut settled: HashSet<String> = HashSet::new();
    let mut last_started: Option<String> = None;
    loop {
        let mut reserved = Vec::new();
        let ended = round(
            store,
            settings,
            host,
            &mut settled,
            last_started.as_deref(),
            &mut report,
            &mut reserved,
        );
        let done = reserved.is_empty();
        // Launched even when the round then failed: these seats are taken.
        for launched in launch_all(store, host, reserved) {
            let Launched {
                ticket,
                outcome,
                warnings,
            } = launched;
            report.warnings.extend(warnings);
            match outcome {
                Ok(outcome) => {
                    last_started = Some(ticket.project.clone());
                    report.started.push(DrainedStart {
                        task_id: ticket.task_id,
                        project: ticket.project,
                        outcome,
                    });
                }
                Err(reason) => {
                    host.release(&ticket);
                    report.dropped.push(DrainedTicket::new(&ticket, reason));
                }
            }
        }
        host.end_round();
        match ended {
            Ok(()) if done => return Ok(report),
            Ok(()) => {}
            Err(error) if report.started.is_empty() && report.dropped.is_empty() => {
                return Err(error)
            }
            Err(error) => {
                report.warnings.push(format!("dispatch queue: {error}"));
                return Ok(report);
            }
        }
    }
}

/// What became of one reserved ticket.
struct Launched {
    ticket: Ticket,
    /// [`DrainHost::finish`]'s answer, or why the agent never started.
    outcome: Result<Result<String, String>, String>,
    /// Telemetry that could not be appended.
    warnings: Vec<String>,
}

/// Launch and finish every reserved ticket at once, one thread each, and
/// wait for them all. The answers keep `reserved`'s order.
fn launch_all<H: DrainHost>(
    store: &QueueStore,
    host: &H,
    reserved: Vec<(Ticket, H::Reserved)>,
) -> Vec<Launched> {
    std::thread::scope(|scope| {
        let launches: Vec<_> = reserved
            .into_iter()
            .map(|(ticket, reserved)| {
                scope.spawn(move || launch_one(store, host, ticket, reserved))
            })
            .collect();
        launches
            .into_iter()
            .map(|launch| {
                launch
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// Start one reserved ticket's agent, record that it started or why not,
/// and deliver its prompt.
fn launch_one<H: DrainHost>(
    store: &QueueStore,
    host: &H,
    ticket: Ticket,
    reserved: H::Reserved,
) -> Launched {
    let mut warnings = Vec::new();
    let outcome = match host.launch(&ticket, reserved) {
        Ok(started) => {
            record(store, &mut warnings, &ticket, TelemetryKind::Start, None);
            Ok(host.finish(started))
        }
        Err(reason) => {
            record(
                store,
                &mut warnings,
                &ticket,
                TelemetryKind::Drop,
                Some(&reason),
            );
            Err(reason)
        }
    };
    Launched {
        ticket,
        outcome,
        warnings,
    }
}

/// What a walk of the queue found. Made with no lock held, any of it can be
/// stale once the locks are taken: [`round`] re-checks the queue, and
/// [`start_next`] the ticket it starts.
struct Survey {
    /// Every unsettled ticket, in `seq` order.
    tickets: Vec<(Ticket, Probe)>,
    /// [`DrainHost::at_fleet_capacity`].
    at_capacity: bool,
    /// [`DrainHost::fleet_workers`] per project with a ready fleet ticket,
    /// filled only when more than one project has one ([`choose`] needs it
    /// for nothing else).
    workers: HashMap<String, u32>,
}

impl Survey {
    /// The ticket [`start_next`] would start from this survey as it stands.
    fn pick(&self, settings: DrainSettings, last_started: Option<&str>) -> Option<Ticket> {
        let mut ready: Vec<Ticket> = self
            .tickets
            .iter()
            .filter(|(ticket, answer)| {
                *answer == Probe::Ready && !(self.at_capacity && ticket.pool == "fleet")
            })
            .map(|(ticket, _)| ticket.clone())
            .collect();
        choose(&ready, settings, &self.workers, last_started).map(|index| ready.remove(index))
    }
}

/// Whether `ticket` is in `now`, unchanged.
fn still_queued(ticket: &Ticket, now: &QueueSnapshot) -> bool {
    now.waiting.iter().any(|entry| entry.ticket == *ticket)
}

/// One drain round: [`DrainHost::begin_round`], then [`survey`] with no lock
/// held and [`start_next`] with `dispatch.lock`, then `queue.lock`, until
/// nothing more fits. Each reservation is added to `reserved` as it is made,
/// so an error later in the round does not lose it. None is added when
/// nothing is ready, the round is blocked, or `dispatch.lock` is held
/// elsewhere ([`LOCK_BUSY`]). Each lock hold covers at most one
/// [`DrainHost::start`]. The picked ticket's lane, if it needs one, is
/// prepared after the survey and before the locks ([`take_turn`]).
///
/// A surveyed ticket that is gone or rewritten once the locks are held means
/// another drain (or a cancel) got there first: it is passed over, recording
/// nothing. When it is the very ticket this round picked, the survey's
/// counts are stale too, so the round lists and surveys once more under the
/// locks, where the queue can no longer change, and decides on that.
///
/// Every pass of the loop settles a ticket, returns, or is the one repeat
/// that [`Pass::Unprepared`] allows, so other drains changing the queue
/// cannot keep a round going (card `20261225-b-51b546`).
fn round<H: DrainHost>(
    store: &QueueStore,
    settings: DrainSettings,
    host: &mut H,
    settled: &mut HashSet<String>,
    last_started: Option<&str>,
    report: &mut DrainReport,
    reserved: &mut Vec<(Ticket, H::Reserved)>,
) -> Result<(), StoreError> {
    // Not once per survey: only this round's own reservations change
    // occupancy, the host counts those itself, and admission makes its own
    // fresh listing.
    if let Some(reason) = host.begin_round() {
        report.blocked = Some(reason);
        return Ok(());
    }
    let mut warn = true;
    let mut unprepared = false;
    loop {
        let last_started = reserved
            .last()
            .map(|(ticket, _)| ticket.project.clone())
            .or_else(|| last_started.map(str::to_owned));
        let found = survey(store, host, settled)?;
        let prepared = found
            .pick(settings, last_started.as_deref())
            .filter(|ticket| host.needs_prepare(ticket));
        // Held until the lane is recorded or removed.
        let _turn = match &prepared {
            None => None,
            Some(ticket) => match take_turn(store, host, ticket)? {
                Turn::Taken(guard) => Some(guard),
                Turn::Busy(reason) => {
                    // As for a held `dispatch.lock` in `locked_pass`.
                    if reserved.is_empty() {
                        report.blocked = Some(reason.to_string());
                    }
                    return Ok(());
                }
            },
        };
        let pass = locked_pass(
            store,
            settings,
            host,
            settled,
            last_started.as_deref(),
            report,
            found,
            prepared.as_ref(),
            warn,
            reserved,
        );
        if prepared.is_some() {
            host.discard_prepared();
        }
        match pass? {
            Pass::Ended => return Ok(()),
            Pass::Settled => unprepared = false,
            Pass::Unprepared if unprepared => {
                if reserved.is_empty() {
                    report.blocked = Some(QUEUE_CHANGED.to_string());
                }
                return Ok(());
            }
            Pass::Unprepared => unprepared = true,
        }
        warn = false;
    }
}

/// [`take_turn`]'s answer.
enum Turn {
    /// This drain alone prepares lanes until the guard drops.
    Taken(LockGuard),
    /// Why this round picks nothing more.
    Busy(&'static str),
}

/// Take this drain's turn to prepare a lane and prepare `ticket`'s.
fn take_turn<H: DrainHost>(
    store: &QueueStore,
    host: &mut H,
    ticket: &Ticket,
) -> Result<Turn, StoreError> {
    let turn_lock = prepare_lock_path(store.state_dir());
    let turn = match mv_core::lock::acquire(&turn_lock, "queue prepare", Duration::ZERO) {
        Ok(guard) => guard,
        Err(LockError::Timeout(_)) => return Ok(Turn::Busy(PREPARE_BUSY)),
        Err(error) => return Err(error.into()),
    };
    // Not worth a lane when this round would only find the lock held.
    let fleet_lock = mv_state::grant_store::lock_path(store.state_dir());
    match mv_core::lock::acquire(&fleet_lock, "fleet", Duration::ZERO) {
        Ok(guard) => drop(guard),
        Err(LockError::Timeout(_)) => return Ok(Turn::Busy(LOCK_BUSY)),
        Err(error) => return Err(error.into()),
    }
    // The drain that had the turn last may have started this very ticket.
    if still_queued(ticket, &store.snapshot()?) {
        host.prepare(ticket);
    }
    Ok(Turn::Taken(turn))
}

/// How one [`locked_pass`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// The picked ticket was reserved, skipped or dropped, so the rest need
    /// another survey.
    Settled,
    /// The ticket to start still needs [`DrainHost::prepare`], which is
    /// never run under the locks. Nothing is recorded for it.
    Unprepared,
    /// Nothing more fits, or the locks or the host ended the round.
    Ended,
}

/// The part of a [`round`] under `dispatch.lock`, then `queue.lock`: check
/// `found` against the queue as it is now, and [`start_next`].
#[allow(clippy::too_many_arguments)]
fn locked_pass<H: DrainHost>(
    store: &QueueStore,
    settings: DrainSettings,
    host: &mut H,
    settled: &mut HashSet<String>,
    last_started: Option<&str>,
    report: &mut DrainReport,
    mut found: Survey,
    prepared: Option<&Ticket>,
    warn: bool,
    reserved: &mut Vec<(Ticket, H::Reserved)>,
) -> Result<Pass, StoreError> {
    // One try: whoever holds the lock is changing what was just surveyed,
    // and waiting for it only piles up drains.
    let fleet_lock = mv_state::grant_store::lock_path(store.state_dir());
    let _fleet = match mv_core::lock::acquire(&fleet_lock, "fleet", Duration::ZERO) {
        Ok(guard) => mv_core::lock::time_hold(guard, &fleet_lock, "drain"),
        Err(LockError::Timeout(_)) => {
            // Reserved tickets are launched first; the next round tries the
            // lock again.
            if reserved.is_empty() {
                report.blocked = Some(LOCK_BUSY.to_string());
            }
            return Ok(Pass::Ended);
        }
        Err(error) => return Err(error.into()),
    };
    store.with_lock(|| -> Result<Pass, StoreError> {
        let now = store.snapshot()?;
        let stale = found
            .pick(settings, last_started)
            .is_some_and(|picked| !still_queued(&picked, &now));
        if stale {
            if let Some(reason) = host.begin_round() {
                // As for the lock above.
                if reserved.is_empty() {
                    report.blocked = Some(reason);
                }
                return Ok(Pass::Ended);
            }
            found = survey(store, host, settled)?;
        } else {
            found
                .tickets
                .retain(|(ticket, _)| still_queued(ticket, &now));
        }
        let mut previous = read_previous(store, report, warn)?;
        start_next(
            store,
            settings,
            host,
            settled,
            last_started,
            report,
            &mut previous,
            found,
            prepared,
            reserved,
        )
    })
}

/// Probe every unsettled ticket, starting and recording nothing. Takes no
/// lock: this is the slow part of a round, so [`round`] calls it with none
/// held except after a stale pick.
fn survey<H: DrainHost>(
    store: &QueueStore,
    host: &mut H,
    settled: &HashSet<String>,
) -> Result<Survey, StoreError> {
    let mut tickets = Vec::new();
    for entry in store.snapshot()?.waiting {
        let ticket = entry.ticket;
        if settled.contains(&ticket.task_id) {
            continue;
        }
        let answer = match host.already_started(&ticket) {
            Ok(true) => Probe::Drop(ALREADY_STARTED.to_string()),
            Err(reason) => Probe::Skip(reason),
            Ok(false) => host.probe(&ticket),
        };
        tickets.push((ticket, answer));
    }
    let at_capacity = host.at_fleet_capacity();
    let projects: HashSet<String> = tickets
        .iter()
        .filter(|(ticket, answer)| *answer == Probe::Ready && ticket.pool == "fleet")
        .map(|(ticket, _)| ticket.project.clone())
        .collect();
    let mut workers = HashMap::new();
    if projects.len() > 1 {
        for project in projects {
            let running = host.fleet_workers(&project);
            workers.insert(project, running);
        }
    }
    Ok(Survey {
        tickets,
        at_capacity,
        workers,
    })
}

/// The telemetry a skip is compared against, read under both locks so
/// repeat skips compare against committed events. `warn` reports what could
/// not be read; only a round's first read does.
fn read_previous(
    store: &QueueStore,
    report: &mut DrainReport,
    warn: bool,
) -> Result<Vec<TelemetryEvent>, StoreError> {
    let mut warnings = Vec::new();
    let mut previous = match store.read_telemetry_checked() {
        Ok(read) => {
            if let Some(warning) = read.warning() {
                warnings.push(
                    warning
                        .strip_prefix("warning: ")
                        .unwrap_or(&warning)
                        .to_string(),
                );
            }
            read.events
        }
        Err(error) => {
            warnings.push(format!("dispatch queue telemetry: {error}"));
            Vec::new()
        }
    };
    match store.read_waiting_skips_checked(&store.snapshot()?, &previous) {
        Ok(read) => {
            if let Some(warning) = read.warning() {
                warnings.push(
                    warning
                        .strip_prefix("warning: ")
                        .unwrap_or(&warning)
                        .to_string(),
                );
            }
            previous.extend(read.events);
        }
        Err(error) => warnings.push(format!("dispatch queue telemetry: {error}")),
    }
    if warn {
        report.warnings.extend(warnings);
    }
    Ok(previous)
}

/// The short part of a round, under both locks: record what `survey` found
/// about its tickets, all still queued, pick one by [`choose`], reserve its
/// seat, and remove it from the queue. `prepared` is the ticket
/// [`DrainHost::prepare`] was asked about: any other that needs it is left
/// alone ([`Pass::Unprepared`]).
#[allow(clippy::too_many_arguments)]
fn start_next<H: DrainHost>(
    store: &QueueStore,
    settings: DrainSettings,
    host: &mut H,
    settled: &mut HashSet<String>,
    last_started: Option<&str>,
    report: &mut DrainReport,
    previous: &mut Vec<TelemetryEvent>,
    survey: Survey,
    prepared: Option<&Ticket>,
    reserved: &mut Vec<(Ticket, H::Reserved)>,
) -> Result<Pass, StoreError> {
    let mut ready: Vec<Ticket> = Vec::new();
    for (ticket, answer) in survey.tickets {
        match answer {
            Probe::Ready => ready.push(ticket),
            // It may only lack the room this round just reserved, and that
            // launch can still fail: the next round decides.
            Probe::Skip(_) if !reserved.is_empty() => {}
            Probe::Skip(reason) => skip(store, previous, settled, report, &ticket, reason),
            Probe::Drop(reason) => remove(store, previous, settled, report, &ticket, reason),
        }
    }
    if survey.at_capacity {
        let (fleet, rest): (Vec<_>, Vec<_>) =
            ready.into_iter().partition(|ticket| ticket.pool == "fleet");
        // As for `Probe::Skip` above.
        if reserved.is_empty() {
            for ticket in fleet {
                skip(
                    store,
                    previous,
                    settled,
                    report,
                    &ticket,
                    WORKERS_FULL.to_string(),
                );
            }
        }
        ready = rest;
    }
    let Some(index) = choose(&ready, settings, &survey.workers, last_started) else {
        return Ok(Pass::Ended);
    };
    if prepared != Some(&ready[index]) && host.needs_prepare(&ready[index]) {
        return Ok(Pass::Unprepared);
    }
    for ticket in &ready[..index] {
        // Older tickets that yielded this time: recorded, still queued,
        // and probed afresh next time.
        report
            .skipped
            .push(DrainedTicket::new(ticket, FAIRNESS.to_string()));
        telemetry(
            store,
            previous,
            report,
            ticket,
            TelemetryKind::Skip,
            Some(FAIRNESS),
        );
    }
    let ticket = ready.remove(index);
    // Another drain can have started this ticket since the survey and
    // failed to remove it; the log, read again here, says so.
    match host.already_started(&ticket) {
        Ok(false) => {}
        Ok(true) => {
            let reason = ALREADY_STARTED.to_string();
            remove(store, previous, settled, report, &ticket, reason);
            return Ok(Pass::Settled);
        }
        Err(reason) => {
            skip(store, previous, settled, report, &ticket, reason);
            return Ok(Pass::Settled);
        }
    }
    match host.start(&ticket) {
        StartOutcome::Reserved(seat) => {
            settled.insert(ticket.task_id.clone());
            // The seat is taken whatever happens here, so its agent is
            // still started: never return early and strand it.
            if let Err(error) = store
                .cancel(&ticket.task_id)
                .or_else(|_| store.cancel(&ticket.task_id))
            {
                report.warnings.push(format!(
                    "dispatch queue: started {} but could not remove its ticket ({error}); \
                     the next drain drops it as {ALREADY_STARTED}",
                    ticket.task_id
                ));
            }
            reserved.push((ticket, seat));
            Ok(Pass::Settled)
        }
        // As for `Probe::Skip` above, but this one's turn had come: picking
        // a later ticket instead would jump the queue.
        StartOutcome::Skip(_) if !reserved.is_empty() => Ok(Pass::Ended),
        StartOutcome::Skip(reason) => {
            skip(store, previous, settled, report, &ticket, reason);
            Ok(Pass::Settled)
        }
        StartOutcome::Drop(reason) => {
            remove(store, previous, settled, report, &ticket, reason);
            Ok(Pass::Settled)
        }
    }
}

/// The index in `ready` (seq order) of the ticket to start, per the
/// fairness rules on [`drain`]; `None` only when `ready` is empty.
fn choose(
    ready: &[Ticket],
    settings: DrainSettings,
    workers: &HashMap<String, u32>,
    last_started: Option<&str>,
) -> Option<usize> {
    let is_fleet = |ticket: &Ticket| ticket.pool == "fleet";
    for (index, ticket) in ready.iter().enumerate() {
        let others_ready = ready
            .iter()
            .any(|other| is_fleet(other) && other.project != ticket.project);
        if !is_fleet(ticket) || !others_ready {
            return Some(index);
        }
        let running = workers.get(&ticket.project).copied().unwrap_or(0);
        let at_limit = settings.max_per_project > 0 && running >= settings.max_per_project;
        let just_started = settings.round_robin && last_started == Some(ticket.project.as_str());
        if !at_limit && !just_started {
            return Some(index);
        }
    }
    (!ready.is_empty()).then_some(0)
}

fn skip(
    store: &QueueStore,
    previous: &mut Vec<TelemetryEvent>,
    settled: &mut HashSet<String>,
    report: &mut DrainReport,
    ticket: &Ticket,
    reason: String,
) {
    settled.insert(ticket.task_id.clone());
    telemetry(
        store,
        previous,
        report,
        ticket,
        TelemetryKind::Skip,
        Some(&reason),
    );
    report.skipped.push(DrainedTicket::new(ticket, reason));
}

/// Drop `ticket` from the queue. One that cannot be removed is a warning,
/// not an error: the round goes on to the other tickets, and the next drain
/// tries this one again.
fn remove(
    store: &QueueStore,
    previous: &mut Vec<TelemetryEvent>,
    settled: &mut HashSet<String>,
    report: &mut DrainReport,
    ticket: &Ticket,
    reason: String,
) {
    settled.insert(ticket.task_id.clone());
    if let Err(error) = store.cancel(&ticket.task_id) {
        report.warnings.push(format!(
            "dispatch queue: could not remove {} ({reason}): {error}",
            ticket.task_id
        ));
        return;
    }
    telemetry(
        store,
        previous,
        report,
        ticket,
        TelemetryKind::Drop,
        Some(&reason),
    );
    report.dropped.push(DrainedTicket::new(ticket, reason));
}

/// Append one telemetry line for `ticket`, best effort. A skip records
/// a change of reason, rather than every drain that observes the same wait.
fn telemetry(
    store: &QueueStore,
    previous: &mut Vec<TelemetryEvent>,
    report: &mut DrainReport,
    ticket: &Ticket,
    event: TelemetryKind,
    reason: Option<&str>,
) {
    let reason = reason.map(first_line);
    if event == TelemetryKind::Skip
        && last_skip_reason(previous, &ticket.task_id).as_deref() == reason
    {
        return;
    }
    if let Some(event) = record(store, &mut report.warnings, ticket, event, reason) {
        previous.push(event);
    }
}

/// Append one telemetry line for `ticket` and return it, or add to
/// `warnings`. Needs no lock held: the append takes `queue.lock` itself.
fn record(
    store: &QueueStore,
    warnings: &mut Vec<String>,
    ticket: &Ticket,
    event: TelemetryKind,
    reason: Option<&str>,
) -> Option<TelemetryEvent> {
    let now = mv_core::time::now_utc();
    let wait_seconds = mv_core::time::parse_flexible(&ticket.enqueued_at)
        .map(|at| (now - at).whole_seconds().max(0) as u64)
        .unwrap_or(0);
    let event = TelemetryEvent {
        at: mv_core::time::now_stamp(),
        task_id: ticket.task_id.clone(),
        project: ticket.project.clone(),
        event,
        wait_seconds,
        reason: reason.map(|reason| first_line(reason).to_string()),
    };
    match store.append_telemetry(&event) {
        Ok(()) => Some(event),
        Err(error) => {
            warnings.push(format!("dispatch queue telemetry: {error}"));
            None
        }
    }
}

/// A refusal's first non-empty line: telemetry and skip reasons stay one
/// line long.
pub fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Current schema of `multiverse queue --json`.
pub const LIST_SCHEMA_VERSION: u32 = 1;

/// One waiting ticket in [`QueueList`]. Null JSON fields stay present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueListEntry {
    pub position: usize,
    pub task_id: String,
    pub project: String,
    pub role: String,
    pub enqueued_at: String,
    pub wait_seconds: u64,
    pub eta_seconds: Option<u64>,
    pub skip_reason: Option<String>,
    pub own_queue: Option<String>,
}

/// Per-project wait roll-up in [`QueueList`]: start-event waits plus
/// currently waiting tickets. `p50` is the nearest-rank median
/// (`sorted[(n - 1) / 2]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectWaitStats {
    pub p50: u64,
    pub max: u64,
    pub count: u64,
}

/// The `queue --json` object: live tickets plus telemetry, never brief text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueList {
    pub schema_version: u32,
    pub waiting: Vec<QueueListEntry>,
    pub wait_seconds_by_project: BTreeMap<String, ProjectWaitStats>,
}

/// Inputs [`list_view`] needs. `free_slots` is `None` when occupancy is
/// unknown (Herdr unreachable, or the caller skipped the live count
/// because fewer than three start events make ETA `"?"` anyway).
pub struct ListInputs<'a> {
    pub snapshot: &'a QueueSnapshot,
    pub telemetry: &'a [TelemetryEvent],
    pub now: time::OffsetDateTime,
    pub free_slots: Option<u32>,
}

/// Lock-free list roll-up: wait, last skip reason, ETA, and per-project
/// wait stats. Creates nothing.
pub fn list_view(inputs: ListInputs<'_>) -> QueueList {
    let start_waits: Vec<u64> = inputs
        .telemetry
        .iter()
        .filter(|event| event.event == TelemetryKind::Start)
        .map(|event| event.wait_seconds)
        .collect();
    let mut waiting = Vec::with_capacity(inputs.snapshot.waiting.len());
    for entry in &inputs.snapshot.waiting {
        let wait_seconds = wait_seconds_since(&entry.ticket.enqueued_at, inputs.now);
        waiting.push(QueueListEntry {
            position: entry.position,
            task_id: entry.ticket.task_id.clone(),
            project: entry.ticket.project.clone(),
            role: entry.ticket.role.clone(),
            enqueued_at: entry.ticket.enqueued_at.clone(),
            wait_seconds,
            eta_seconds: eta_seconds(entry.position, inputs.free_slots, &start_waits),
            skip_reason: last_skip_reason(inputs.telemetry, &entry.ticket.task_id),
            own_queue: own_queue_project(&entry.ticket.pool).map(str::to_string),
        });
    }
    QueueList {
        schema_version: LIST_SCHEMA_VERSION,
        wait_seconds_by_project: wait_seconds_by_project(inputs.telemetry, &waiting),
        waiting,
    }
}

/// Seconds from `enqueued_at` until `now`, floored at zero. An unparseable
/// stamp (already refused on write) counts as zero so a display cannot fail.
pub fn wait_seconds_since(enqueued_at: &str, now: time::OffsetDateTime) -> u64 {
    mv_core::time::parse_flexible(enqueued_at)
        .map(|at| (now - at).whole_seconds().max(0) as u64)
        .unwrap_or(0)
}

/// The last telemetry `skip` reason for `task_id`, if any.
pub fn last_skip_reason(telemetry: &[TelemetryEvent], task_id: &str) -> Option<String> {
    telemetry
        .iter()
        .rev()
        .find(|event| event.event == TelemetryKind::Skip && event.task_id == task_id)
        .and_then(|event| event.reason.clone())
}

/// `own:<project>` → `Some(project)`; anything else (including `fleet`) is
/// `None`.
pub fn own_queue_project(pool: &str) -> Option<&str> {
    pool.strip_prefix("own:")
        .filter(|project| !project.is_empty())
}

/// ETA in seconds: `median(start waits) * ceil(position / free_slots)`.
///
/// `None` (the text `"?"`) when there are fewer than three start events,
/// or when `free_slots` is unknown. A known zero slot count uses `1` for
/// the ceil so the result is at least the median, never zero-from-division.
pub fn eta_seconds(position: usize, free_slots: Option<u32>, start_waits: &[u64]) -> Option<u64> {
    if start_waits.len() < 3 {
        return None;
    }
    let slots = usize::try_from(free_slots?).unwrap_or(usize::MAX).max(1);
    let median = median_u64(start_waits)?;
    let rounds = position.div_ceil(slots).max(1);
    Some(median.saturating_mul(rounds as u64))
}

/// Nearest-rank median: `sorted[(n - 1) / 2]`. `None` on an empty slice.
pub fn median_u64(values: &[u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    Some(sorted[(sorted.len() - 1) / 2])
}

/// Per-project `{p50, max, count}` from start-event waits plus live tickets.
pub fn wait_seconds_by_project(
    telemetry: &[TelemetryEvent],
    waiting: &[QueueListEntry],
) -> BTreeMap<String, ProjectWaitStats> {
    let mut samples: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for event in telemetry {
        if event.event == TelemetryKind::Start {
            samples
                .entry(event.project.clone())
                .or_default()
                .push(event.wait_seconds);
        }
    }
    for entry in waiting {
        samples
            .entry(entry.project.clone())
            .or_default()
            .push(entry.wait_seconds);
    }
    samples
        .into_iter()
        .filter_map(|(project, waits)| {
            let p50 = median_u64(&waits)?;
            let max = waits.iter().copied().max()?;
            Some((
                project,
                ProjectWaitStats {
                    p50,
                    max,
                    count: waits.len() as u64,
                },
            ))
        })
        .collect()
}

/// One project row in [`QueueStatusView`]: live ticket count plus the
/// slice 4 wait roll-up (live waits plus telemetry start events).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueStatusProject {
    pub project: String,
    pub waiting: u64,
    pub wait_seconds_p50: u64,
    pub wait_seconds_max: u64,
}

/// Slice 5 `status --json` `fleet.dispatch_queue` roll-up. Empty live
/// queue is `waiting: 0` and `by_project: []`, even when telemetry has
/// start events. Projects are sorted by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueStatusView {
    pub waiting: u64,
    pub by_project: Vec<QueueStatusProject>,
}

/// Lock-free status-feed roll-up from a queue snapshot and telemetry.
/// Reuses [`list_view`]'s wait p50/max; does not compute ETA.
pub fn status_view(
    snapshot: &QueueSnapshot,
    telemetry: &[TelemetryEvent],
    now: time::OffsetDateTime,
) -> QueueStatusView {
    if snapshot.waiting.is_empty() {
        return QueueStatusView {
            waiting: 0,
            by_project: Vec::new(),
        };
    }
    let list = list_view(ListInputs {
        snapshot,
        telemetry,
        now,
        free_slots: None,
    });
    let mut live: BTreeMap<String, u64> = BTreeMap::new();
    for entry in &list.waiting {
        *live.entry(entry.project.clone()).or_default() += 1;
    }
    let by_project = live
        .into_iter()
        .map(|(project, waiting)| {
            let stats = list.wait_seconds_by_project.get(&project);
            QueueStatusProject {
                project,
                waiting,
                wait_seconds_p50: stats.map(|row| row.p50).unwrap_or(0),
                wait_seconds_max: stats.map(|row| row.max).unwrap_or(0),
            }
        })
        .collect();
    QueueStatusView {
        waiting: list.waiting.len() as u64,
        by_project,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{mpsc, Arc, Condvar, Mutex};

    use super::*;

    fn ticket(task_id: &str) -> Ticket {
        Ticket {
            schema_version: mv_state::queue_store::SCHEMA_VERSION,
            task_id: task_id.to_string(),
            project: "alpha".to_string(),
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
            title: Some("Build it".to_string()),
            column: None,
            full: false,
            from_revise: None,
        }
    }

    fn request() -> FrozenRequest {
        FrozenRequest {
            schema_version: REQUEST_SCHEMA_VERSION,
            project_path: "/repo".to_string(),
            config_path: "/config/config.toml".to_string(),
            task: "Build it".to_string(),
            role: "builder".to_string(),
            into: None,
            from_revise: None,
            inputs: Vec::new(),
            scope: vec!["src".to_string()],
            exclude_vendor: Vec::new(),
            prefer: Vec::new(),
            reviewing: Vec::new(),
            commits: Vec::new(),
            full: false,
            column: None,
            timeout_seconds: 900.0,
            force: false,
            title: None,
            wait: false,
            no_reconcile: false,
            covers_card: false,
            allow_production_host: Vec::new(),
        }
    }

    /// Revert: skip the field altogether and a queued lane loses its
    /// exception; drop the default and a ticket without it stops loading.
    #[test]
    fn a_ticket_keeps_the_production_host_exception_and_loads_without_one() {
        let plain = serde_json::to_string(&request()).unwrap();
        assert!(!plain.contains("allow_production_host"), "{plain}");
        assert_eq!(
            serde_json::from_str::<FrozenRequest>(&plain).unwrap(),
            request()
        );
        let mut allowed = request();
        allowed.allow_production_host = vec!["db.invalid".to_string()];
        let json = serde_json::to_string(&allowed).unwrap();
        assert_eq!(
            serde_json::from_str::<FrozenRequest>(&json).unwrap(),
            allowed
        );
    }

    /// Revert: drop `OwnQueueFull` from the match and an own queue at its
    /// `max_lanes` refuses instead of queuing.
    #[test]
    fn only_capacity_refusals_are_parked() {
        let parked = [
            DispatchError::FleetCapExceeded {
                running: 3,
                cap: 3,
                occupied: OccupiedList::default(),
            },
            DispatchError::FleetCapExceededWithGrants {
                running: 2,
                reserved: 1,
                cap: 3,
                occupied: OccupiedList::default(),
            },
            DispatchError::ProjectCeilingExceeded {
                open: 1,
                ceiling: 1,
            },
            DispatchError::ProjectFloorBorrowRefused {
                free_after: 0,
                max_concurrent: 3,
                needed_elsewhere: 1,
                limiting: vec![("beta".to_string(), 1)],
            },
            DispatchError::OwnQueueFull {
                project: "alpha".to_string(),
                open: 2,
                max_lanes: 2,
            },
        ];
        for error in &parked {
            assert!(is_capacity_refusal(error), "{error}");
        }
        let refused = [
            DispatchError::ReviewerVendorUnknown,
            DispatchError::CapacityWaitTimedOut {
                refusal: Box::new(parked[0].clone()),
                waited_secs: 1.0,
            },
            DispatchError::SeatPinUnavailable {
                project: "alpha".to_string(),
                seat: "seat-a".to_string(),
                limit: "no seat cap".to_string(),
                reason: "breaker open".to_string(),
            },
        ];
        for error in &refused {
            assert!(!is_capacity_refusal(error), "{error}");
        }
    }

    /// Revert: ignore `no_queue` (or `wait_for_seat`) and `allows` opens
    /// for a caller who asked for today's refusal (or wait).
    #[test]
    fn the_gate_opens_only_for_an_enabled_plain_dispatch() {
        let open = EnqueueGate {
            enabled: true,
            dry_run: false,
            wait_for_seat: false,
            no_queue: false,
        };
        assert!(open.allows());
        for closed in [
            EnqueueGate {
                enabled: false,
                ..open
            },
            EnqueueGate {
                dry_run: true,
                ..open
            },
            EnqueueGate {
                wait_for_seat: true,
                ..open
            },
            EnqueueGate {
                no_queue: true,
                ..open
            },
        ] {
            assert!(!closed.allows(), "{closed:?}");
        }
    }

    #[test]
    fn unbounded_inputs_never_refuse() {
        assert!(crate::dispatch::check_fleet_capacity(&unbounded_capacity_inputs()).is_ok());
    }

    #[test]
    fn pins_and_pools_use_the_ticket_vocabulary() {
        assert_eq!(pin_label(&SeatPin::Unpinned), "unpinned");
        assert_eq!(
            pin_label(&SeatPin::Pinned {
                seat: "seat-a".to_string(),
                single_vendor_review: true,
            }),
            "pinned:seat-a"
        );
        assert_eq!(
            pin_label(&SeatPin::BorrowedCritic {
                seat: "seat-a".to_string(),
            }),
            "borrowed_critic:seat-a"
        );
        assert_eq!(pool_label("alpha", true, false), "own:alpha");
        assert_eq!(pool_label("alpha", true, true), "fleet");
        assert_eq!(pool_label("alpha", false, false), "fleet");
        assert_eq!(
            queued_line("20261208-builder-abcdef", 2),
            "queued 20261208-builder-abcdef position 2"
        );
    }

    /// Revert: write the request without the ticket's telemetry line, or
    /// freeze the request in a shape `FrozenRequest` cannot read back, and
    /// the assertions on disk fail.
    #[test]
    fn enqueue_freezes_the_brief_request_and_a_telemetry_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        let first = enqueue(
            &store,
            &ticket("20261208-builder-aaaaaa"),
            "# brief\n",
            &request(),
        )
        .unwrap();
        assert_eq!(first.position, 1);
        assert_eq!(first.telemetry_warning, None);
        let second = enqueue(
            &store,
            &ticket("20261208-builder-bbbbbb"),
            "# brief\n",
            &request(),
        )
        .unwrap();
        assert_eq!(second.position, 2);

        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.waiting.len(), 2);
        assert_eq!(
            std::fs::read_to_string(mv_state::queue_store::brief_path(
                dir.path(),
                "20261208-builder-aaaaaa"
            ))
            .unwrap(),
            "# brief\n"
        );
        let frozen: FrozenRequest = serde_json::from_slice(
            &std::fs::read(mv_state::queue_store::request_path(
                dir.path(),
                "20261208-builder-aaaaaa",
            ))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(frozen, request());
        let telemetry =
            std::fs::read_to_string(mv_state::queue_store::telemetry_path(dir.path())).unwrap();
        assert_eq!(telemetry.lines().count(), 2);
        assert!(telemetry.contains("\"event\":\"enqueue\""), "{telemetry}");
        assert!(!telemetry.contains("# brief"), "{telemetry}");
    }

    fn exhausted(causes: &[(&str, Cause)], policy: Option<FallbackPolicy>) -> ChainExhaustedError {
        ChainExhaustedError {
            role: "builder".to_string(),
            skipped: causes
                .iter()
                .map(|(seat, cause)| crate::selector::Skip {
                    seat: seat.to_string(),
                    cause: *cause,
                    reason: "r".to_string(),
                    returns_soon: false,
                    transient: false,
                })
                .collect(),
            exclude_vendors: Vec::new(),
            policy,
            message: String::new(),
        }
    }

    /// Revert: drop `Draining` (or the `Warn`/`AdmissionState` guard) from
    /// `seats_to_wait_for` and one of these cases fails.
    #[test]
    fn a_dispatch_waits_only_for_seats_at_a_cap_or_a_quota_ceiling() {
        let mixed = [
            ("grok", Cause::AtCapacity),
            ("codex", Cause::Draining),
            ("claude", Cause::VendorExcluded),
        ];
        assert_eq!(
            seats_to_wait_for(&exhausted(&mixed, None)),
            ["grok", "codex"]
        );
        for policy in [FallbackPolicy::Queue, FallbackPolicy::DegradeOnce] {
            assert_eq!(
                seats_to_wait_for(&exhausted(&[("grok", Cause::AtCapacity)], Some(policy))),
                ["grok"]
            );
        }
        assert!(seats_to_wait_for(&exhausted(&mixed, Some(FallbackPolicy::Warn))).is_empty());
        for cause in [
            Cause::VendorExcluded,
            Cause::Unavailable,
            Cause::NoCommand,
            Cause::LowQuota,
        ] {
            assert!(
                seats_to_wait_for(&exhausted(&[("grok", cause)], None)).is_empty(),
                "{cause:?}"
            );
        }
        let unreadable = [
            ("grok", Cause::AtCapacity),
            ("codex", Cause::AdmissionState),
        ];
        assert!(seats_to_wait_for(&exhausted(&unreadable, None)).is_empty());
    }

    /// Revert: record the wait as anything but a `skip` line and the listing
    /// has no reason until a drain runs.
    #[test]
    fn a_recorded_wait_is_the_tickets_last_skip_reason() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let waiting = ticket("20261225-builder-aaaaaa");
        enqueue(&store, &waiting, "# brief\n", &request()).unwrap();
        assert_eq!(record_wait(&store, &waiting, "grok at its cap 6/6"), None);
        let events = store.read_telemetry_checked().unwrap().events;
        assert_eq!(
            last_skip_reason(&events, &waiting.task_id).as_deref(),
            Some("grok at its cap 6/6")
        );
    }

    #[test]
    fn enqueue_keeps_the_ticket_and_warns_when_telemetry_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        // Inject an open failure without depending on permissions or
        // contacting Herdr. Telemetry errors remain best effort.
        let path = mv_state::queue_store::telemetry_path(dir.path());
        std::fs::create_dir_all(&path).unwrap();
        let queued = enqueue(
            &store,
            &ticket("20261208-builder-aaaaaa"),
            "# brief\n",
            &request(),
        )
        .unwrap();
        assert_eq!(queued.position, 1);
        assert!(queued.telemetry_warning.is_some());
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.waiting.len(), 1);
        assert_eq!(
            snapshot.waiting[0].ticket.task_id,
            "20261208-builder-aaaaaa"
        );
        assert!(path.is_dir());
    }

    /// A scripted fleet: `ready` probes say start, `skip`/`drop` name a
    /// reason, `room` caps how many starts succeed, `workers` is each
    /// project's running fleet count, and `cap` is the drain-level fleet
    /// ceiling [`DrainHost::at_fleet_capacity`] consults (`workers` rises
    /// after a fleet start and falls again once its failed launch is
    /// released).
    #[derive(Default)]
    struct FakeHost {
        skip: HashMap<String, String>,
        drop: HashMap<String, String>,
        workers: HashMap<String, u32>,
        room: usize,
        /// `Some(n)`: the fleet is full once [`workers`] sums to `n`.
        cap: Option<u32>,
        blocked: Option<String>,
        /// [`DrainHost::begin_round`]: `Some` ends the round as blocked.
        begin_round: Option<String>,
        started: Vec<String>,
        /// Ids the routing log already names as dispatched or started.
        recorded: HashSet<String>,
        /// Per-ticket failures of the checked start-history read.
        history_errors: HashMap<String, String>,
        /// A refusal at final admission after a ready probe.
        start_skips: HashMap<String, String>,
        /// Per-ticket failures of the agent start after a reservation.
        launch_failures: HashMap<String, String>,
        /// State directory whose locks each [`DrainHost::launch`] and
        /// [`DrainHost::finish`] probes into `locks_free`.
        probe_locks: Option<std::path::PathBuf>,
        locks_free: Mutex<Vec<bool>>,
        /// Written as an unparsable ticket once an agent has launched.
        corrupt_ticket: Option<std::path::PathBuf>,
        /// A slow listing: [`DrainHost::begin_round`] sends on the first
        /// channel, then waits for the second.
        slow_listing: Option<Mutex<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        /// State directory whose locks each [`DrainHost::probe`],
        /// [`DrainHost::at_fleet_capacity`] and
        /// [`DrainHost::fleet_workers`] probes into `survey_locks_free`.
        probe_survey_locks: Option<std::path::PathBuf>,
        survey_locks_free: Vec<bool>,
        /// Calls to [`DrainHost::begin_round`].
        listings: usize,
        /// Calls to [`DrainHost::end_round`].
        rounds_ended: usize,
        /// Tickets another command removes, one at the end of each survey
        /// ([`DrainHost::at_fleet_capacity`] is its last question).
        cancel_after_survey: Option<(QueueStore, VecDeque<String>)>,
        /// Written as an unparsable ticket once a seat is reserved.
        corrupt_after_start: Option<std::path::PathBuf>,
        /// Each [`DrainHost::launch`] waits (at most [`LAUNCH_WAIT`]) until
        /// this many have run at the same time.
        overlap: usize,
        /// A ticket whose [`DrainHost::finish`] waits (at most
        /// [`LAUNCH_WAIT`]) for another ticket's to be done.
        finishes_after: HashMap<String, String>,
        /// [`DrainHost::needs_prepare`] for every ticket.
        needs_prepare: bool,
        /// Tickets given a lane, and whether the drain locks were free then.
        prepared: Vec<(String, bool)>,
        /// The ticket whose lane exists and is not started yet.
        lane: Option<String>,
        /// Tickets whose lane was removed, and whether the locks were free.
        discarded: Vec<(String, bool)>,
        /// Tickets another command removes, one during each
        /// [`DrainHost::prepare`].
        cancel_in_prepare: Option<(QueueStore, VecDeque<String>)>,
        /// The state directory whose locks `prepared` and `discarded` probe.
        lane_locks: Option<PathBuf>,
        progress: Mutex<Progress>,
        moved: Condvar,
    }

    /// Whether another process could take both drain locks right now.
    /// Probed from a second thread: the lock is reentrant within one.
    fn locks_are_free(state_dir: &Path) -> bool {
        let paths = [
            mv_state::grant_store::lock_path(state_dir),
            mv_state::queue_store::lock_path(state_dir),
        ];
        std::thread::spawn(move || {
            paths.iter().all(|path| {
                mv_core::lock::acquire(path, "probe", std::time::Duration::ZERO).is_ok()
            })
        })
        .join()
        .unwrap()
    }

    /// Long enough for a loaded host to start a few threads; reached only
    /// when launches do not overlap, which then fails an assertion.
    const LAUNCH_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// What the launch threads of a [`FakeHost`] have done.
    #[derive(Default)]
    struct Progress {
        launching: usize,
        /// The most launches that ever ran at the same time.
        peak: usize,
        finished: Vec<String>,
    }

    impl FakeHost {
        fn probe_locks(&self) {
            if let Some(state_dir) = &self.probe_locks {
                let free = locks_are_free(state_dir);
                self.locks_free.lock().unwrap().push(free);
            }
        }

        fn probe_survey_locks(&mut self) {
            if let Some(state_dir) = &self.probe_survey_locks {
                self.survey_locks_free.push(locks_are_free(state_dir));
            }
        }
    }

    impl DrainHost for FakeHost {
        type Reserved = String;
        type Started = String;
        fn blocked(&mut self) -> Option<String> {
            self.blocked.clone()
        }
        fn begin_round(&mut self) -> Option<String> {
            self.listings += 1;
            if let Some(channels) = &self.slow_listing {
                let channels = channels.lock().unwrap();
                let (listing, release) = &*channels;
                listing.send(()).unwrap();
                release
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .unwrap();
            }
            self.begin_round.clone()
        }
        fn already_started(&mut self, ticket: &Ticket) -> Result<bool, String> {
            if let Some(reason) = self.history_errors.get(&ticket.task_id) {
                return Err(reason.clone());
            }
            Ok(self.recorded.contains(&ticket.task_id))
        }
        fn probe(&mut self, ticket: &Ticket) -> Probe {
            self.probe_survey_locks();
            if let Some(reason) = self.drop.get(&ticket.task_id) {
                return Probe::Drop(reason.clone());
            }
            if let Some(reason) = self.skip.get(&ticket.task_id) {
                return Probe::Skip(reason.clone());
            }
            if self.started.len() >= self.room && ticket.pool == "fleet" {
                return Probe::Skip("workers full".to_string());
            }
            Probe::Ready
        }
        fn fleet_workers(&mut self, project: &str) -> u32 {
            self.probe_survey_locks();
            self.workers.get(project).copied().unwrap_or(0)
        }
        fn at_fleet_capacity(&mut self) -> bool {
            self.probe_survey_locks();
            if let Some((store, tasks)) = &mut self.cancel_after_survey {
                if let Some(task) = tasks.pop_front() {
                    store.cancel(&task).unwrap();
                }
            }
            self.cap
                .is_some_and(|cap| self.workers.values().copied().sum::<u32>() >= cap)
        }
        fn start(&mut self, ticket: &Ticket) -> StartOutcome<String> {
            if let Some(reason) = self.start_skips.get(&ticket.task_id) {
                return StartOutcome::Skip(reason.clone());
            }
            if self.needs_prepare {
                assert_eq!(
                    self.lane.take().as_deref(),
                    Some(ticket.task_id.as_str()),
                    "started without its own lane"
                );
            }
            self.started.push(ticket.task_id.clone());
            if ticket.pool == "fleet" {
                *self.workers.entry(ticket.project.clone()).or_default() += 1;
            }
            if let Some(path) = &self.corrupt_after_start {
                std::fs::write(path, "not a ticket").unwrap();
            }
            StartOutcome::Reserved(ticket.task_id.clone())
        }
        fn launch(&self, ticket: &Ticket, reserved: String) -> Result<String, String> {
            self.probe_locks();
            if let Some(path) = &self.corrupt_ticket {
                std::fs::write(path, "not a ticket").unwrap();
            }
            let mut progress = self.progress.lock().unwrap();
            progress.launching += 1;
            progress.peak = progress.peak.max(progress.launching);
            self.moved.notify_all();
            let (mut progress, _) = self
                .moved
                .wait_timeout_while(progress, LAUNCH_WAIT, |progress| {
                    progress.peak < self.overlap
                })
                .unwrap();
            progress.launching -= 1;
            drop(progress);
            // A failure is recorded failed-to-start, which releases the seat.
            match self.launch_failures.get(&ticket.task_id) {
                Some(reason) => Err(reason.clone()),
                None => Ok(reserved),
            }
        }
        fn finish(&self, started: String) -> Result<String, String> {
            self.probe_locks();
            let mut progress = self.progress.lock().unwrap();
            if let Some(other) = self.finishes_after.get(&started) {
                (progress, _) = self
                    .moved
                    .wait_timeout_while(progress, LAUNCH_WAIT, |progress| {
                        !progress.finished.contains(other)
                    })
                    .unwrap();
            }
            progress.finished.push(started.clone());
            self.moved.notify_all();
            Ok(format!("prompted {started}"))
        }
        fn release(&mut self, ticket: &Ticket) {
            if ticket.pool == "fleet" {
                *self.workers.get_mut(&ticket.project).unwrap() -= 1;
            }
        }
        fn end_round(&mut self) {
            self.rounds_ended += 1;
        }
        fn needs_prepare(&self, _: &Ticket) -> bool {
            self.needs_prepare
        }
        fn prepare(&mut self, ticket: &Ticket) {
            assert_eq!(self.lane, None, "one lane at a time");
            let free = self.lane_locks.as_deref().is_some_and(locks_are_free);
            self.prepared.push((ticket.task_id.clone(), free));
            self.lane = Some(ticket.task_id.clone());
            if let Some((store, tasks)) = &mut self.cancel_in_prepare {
                if let Some(task) = tasks.pop_front() {
                    store.cancel(&task).unwrap();
                }
            }
        }
        fn discard_prepared(&mut self) {
            if let Some(task) = self.lane.take() {
                let free = self.lane_locks.as_deref().is_some_and(locks_are_free);
                self.discarded.push((task, free));
            }
        }
    }

    fn queued(store: &QueueStore, task_id: &str, project: &str, pool: &str) {
        let mut ticket = ticket(task_id);
        ticket.project = project.to_string();
        ticket.pool = pool.to_string();
        enqueue(store, &ticket, "# brief\n", &request()).unwrap();
    }

    fn settings() -> DrainSettings {
        DrainSettings {
            max_per_project: 1,
            round_robin: true,
        }
    }

    fn waiting(store: &QueueStore) -> Vec<String> {
        store
            .snapshot()
            .unwrap()
            .waiting
            .into_iter()
            .map(|entry| entry.ticket.task_id)
            .collect()
    }

    /// Revert: take any lock (or create the queue directory) before the
    /// empty check and the state directory gains files.
    #[test]
    fn an_empty_queue_drains_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        let mut host = FakeHost {
            room: 3,
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report, DrainReport::default());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Revert: ignore workers started earlier in this drain (probe stays
    /// Ready because `room` is still open, and skip the
    /// [`DrainHost::at_fleet_capacity`] filter) and both tickets start.
    #[test]
    fn a_host_whose_fleet_count_rises_after_a_start_starts_exactly_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "alpha", "fleet");
        let mut host = FakeHost {
            room: 2,
            cap: Some(1),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-aaaaaa"]);
        assert_eq!(waiting(&store), vec!["20261209-builder-bbbbbb"]);
        assert!(
            report.skipped.iter().any(|skipped| {
                skipped.task_id == "20261209-builder-bbbbbb" && skipped.reason == WORKERS_FULL
            }),
            "{report:?}"
        );
    }

    /// Revert: ignore [`DrainHost::begin_round`] (or treat it as a per-ticket
    /// skip) and the tickets start or are recorded skipped.
    #[test]
    fn begin_round_blocked_starts_nothing_and_keeps_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "alpha", "fleet");
        queued(&store, "20261209-builder-cccccc", "alpha", "fleet");
        let mut host = FakeHost {
            room: 3,
            begin_round: Some("herdr unreachable: non-zero exit".to_string()),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(
            report.blocked.as_deref(),
            Some("herdr unreachable: non-zero exit")
        );
        assert!(host.started.is_empty(), "{:?}", host.started);
        assert!(report.started.is_empty(), "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        assert_eq!(
            waiting(&store),
            vec![
                "20261209-builder-aaaaaa",
                "20261209-builder-bbbbbb",
                "20261209-builder-cccccc",
            ]
        );
    }

    /// Revert: start every ready ticket regardless of room, or start the
    /// newest first, and the started list changes.
    #[test]
    fn one_slot_starts_only_the_oldest_ticket_and_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "alpha", "fleet");
        let mut host = FakeHost {
            room: 1,
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-aaaaaa"]);
        assert_eq!(report.started.len(), 1);
        assert_eq!(
            report.started[0].outcome,
            Ok("prompted 20261209-builder-aaaaaa".to_string())
        );
        assert_eq!(waiting(&store), vec!["20261209-builder-bbbbbb"]);
        assert!(!mv_state::queue_store::brief_path(dir.path(), "20261209-builder-aaaaaa").exists());
        let telemetry =
            std::fs::read_to_string(mv_state::queue_store::telemetry_path(dir.path())).unwrap();
        assert!(telemetry.contains("\"event\":\"start\""), "{telemetry}");
        assert!(telemetry.contains("\"event\":\"skip\""), "{telemetry}");
    }

    /// Finding B22. Revert: return the removal's error from the round and
    /// the later ticket never starts, nor is anything reported.
    #[test]
    fn a_ticket_that_cannot_be_removed_is_a_warning_and_the_rest_still_start() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "beta", "fleet");
        // A directory where the frozen brief was: removing it as a file fails.
        let brief = mv_state::queue_store::brief_path(dir.path(), "20261209-builder-aaaaaa");
        std::fs::remove_file(&brief).unwrap();
        std::fs::create_dir(&brief).unwrap();
        let mut host = FakeHost {
            room: 1,
            drop: HashMap::from([(
                "20261209-builder-aaaaaa".to_string(),
                "card closed".to_string(),
            )]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-bbbbbb"]);
        assert_eq!(report.started.len(), 1);
        assert!(report.dropped.is_empty(), "{report:?}");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("could not remove 20261209-builder-aaaaaa")),
            "{report:?}"
        );
    }

    /// Finding B22. Revert: propagate every round's error and the started
    /// ticket is missing from what the caller prints.
    #[test]
    fn an_error_after_a_start_still_reports_the_start() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        let corrupt = mv_state::queue_store::tickets_dir(dir.path())
            .join("000000000099-20261209-builder-cccccc.json");
        let mut host = FakeHost {
            room: 2,
            corrupt_ticket: Some(corrupt),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.started.len(), 1);
        assert_eq!(report.started[0].task_id, "20261209-builder-aaaaaa");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("20261209-builder-cccccc")),
            "{report:?}"
        );

        // With nothing done yet the same error still fails the drain.
        assert!(drain(&store, settings(), &mut host).is_err());
    }

    /// Revert: stop the walk at the first skipped ticket and the tail never
    /// starts; drop a skipped ticket and the head disappears.
    #[test]
    fn a_skipped_head_does_not_block_the_tail_and_a_dropped_ticket_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-critic-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "alpha", "fleet");
        queued(&store, "20261209-builder-cccccc", "beta", "fleet");
        let mut host = FakeHost {
            room: 1,
            skip: HashMap::from([(
                "20261209-critic-aaaaaa".to_string(),
                CRITIC_QUOTA_FLOOR.to_string(),
            )]),
            drop: HashMap::from([(
                "20261209-builder-cccccc".to_string(),
                "card closed".to_string(),
            )]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-bbbbbb"]);
        assert_eq!(waiting(&store), vec!["20261209-critic-aaaaaa"]);
        assert!(report.skipped.contains(&DrainedTicket {
            task_id: "20261209-critic-aaaaaa".to_string(),
            project: "alpha".to_string(),
            reason: CRITIC_QUOTA_FLOOR.to_string(),
        }));
        // Each dropped or skipped ticket keeps its own project: beta's
        // drop is never reported under alpha.
        assert_eq!(
            report.dropped,
            vec![DrainedTicket {
                task_id: "20261209-builder-cccccc".to_string(),
                project: "beta".to_string(),
                reason: "card closed".to_string(),
            }]
        );
    }

    /// Revert the skip comparison and unchanged waits append every drain;
    /// compare raw reasons and a changed second line also appends.
    #[test]
    fn drain_records_only_changes_to_normalized_skip_reasons() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = QueueStore::new(&root);
        let task = "20261222-builder-aaaaaa";
        queued(&store, task, "alpha", "fleet");
        for (reason, count) in [
            ("\n workers full \nold details", 1),
            ("workers full\nnew details", 1),
            (CRITIC_QUOTA_FLOOR, 2),
            ("workers full", 3),
        ] {
            let mut host = FakeHost {
                room: 1,
                skip: HashMap::from([(task.to_string(), reason.to_string())]),
                ..FakeHost::default()
            };
            let report = drain(&store, settings(), &mut host).unwrap();
            assert!(report.started.is_empty(), "{report:?}");
            assert!(report.dropped.is_empty(), "{report:?}");
            assert!(report.warnings.is_empty(), "{report:?}");
            assert_eq!(report.skipped.len(), 1);
            assert_eq!(waiting(&store), vec![task]);
            let events = store.read_telemetry().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.event == TelemetryKind::Skip)
                    .count(),
                count
            );
            assert_eq!(
                last_skip_reason(&events, task).as_deref(),
                Some(first_line(reason))
            );
        }
    }

    #[test]
    fn drain_preserves_archived_skip_deduplication_after_tail_quarantine() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let task = "20261222-builder-aaaaaa";
        queued(&store, task, "alpha", "fleet");
        let mut host = FakeHost {
            room: 1,
            skip: HashMap::from([(task.to_string(), "workers full".to_string())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert!(report.warnings.is_empty(), "{report:?}");
        let path = mv_state::queue_store::telemetry_path(dir.path());
        let previous = mv_state::queue_store::telemetry_previous_path(dir.path());
        let mut archived = std::fs::read(&path).unwrap();
        // A blank padded line takes current over the production rotation
        // limit without adding any events for the waiting ticket.
        archived.resize(archived.len() + 4 * 1024 * 1024, b' ');
        archived.push(b'\n');
        let fragment = b"{\"at\":\"torn";
        let mut torn = archived.clone();
        torn.extend_from_slice(fragment);
        std::fs::write(&path, &torn).unwrap();
        let other = TelemetryEvent {
            at: "2026-12-22T00:00:00Z".into(),
            task_id: "20261222-builder-bbbbbb".into(),
            project: "alpha".into(),
            event: TelemetryKind::Enqueue,
            wait_seconds: 0,
            reason: None,
        };
        store.append_telemetry(&other).unwrap();
        assert_eq!(std::fs::read(&previous).unwrap(), archived);
        let sidecars: Vec<_> = std::fs::read_dir(mv_state::queue_store::queue_dir(dir.path()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("telemetry.jsonl.torn-")
            })
            .collect();
        assert_eq!(sidecars.len(), 1);
        assert_eq!(std::fs::read(&sidecars[0]).unwrap(), fragment);
        std::fs::remove_file(&path).unwrap();
        // A missing current file must not cause the unchanged skip to append.
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.skipped.len(), 1);
        assert!(report.started.is_empty());
        assert!(report.warnings.is_empty(), "{report:?}");
        assert!(!path.exists());
        // Current events for another ticket must still allow the fallback.
        store.append_telemetry(&other).unwrap();
        let before = std::fs::read(&path).unwrap();
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.skipped.len(), 1);
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read(&previous).unwrap(), archived);
        assert_eq!(waiting(&store), [task]);
        // A changed reason still appends normally after rotation.
        host.skip.insert(task.to_string(), "seat full".into());
        drain(&store, settings(), &mut host).unwrap();
        let current = store.read_telemetry().unwrap();
        assert_eq!(current.len(), 2);
        assert_eq!(
            last_skip_reason(&current, task).as_deref(),
            Some("seat full")
        );
    }

    /// Fairness skips bypass `skip` and may repeat inside a retry round.
    #[test]
    fn fairness_and_final_admission_skips_record_each_unchanged_reason_once() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = QueueStore::new(&root);
        let alpha = "20261222-builder-aaaaaa";
        let beta = ["20261222-builder-bbbbbb", "20261222-builder-cccccc"];
        queued(&store, alpha, "alpha", "fleet");
        for task in beta {
            queued(&store, task, "beta", "fleet");
        }
        for round in 0..3 {
            let mut host = FakeHost {
                room: 3,
                workers: HashMap::from([("alpha".to_string(), 1)]),
                start_skips: beta
                    .into_iter()
                    .map(|task| (task.to_string(), "seat full".to_string()))
                    .collect(),
                ..FakeHost::default()
            };
            let report = drain(&store, settings(), &mut host).unwrap();
            assert!(report.warnings.is_empty(), "{report:?}");
            assert_eq!(report.blocked, None, "{report:?}");
            assert!(report.dropped.is_empty(), "{report:?}");
            assert_eq!(report.started.len(), usize::from(round == 0));
            if round == 0 {
                assert_eq!(host.started, vec![alpha]);
                assert_eq!(
                    report
                        .skipped
                        .iter()
                        .filter(|ticket| { ticket.task_id == alpha && ticket.reason == FAIRNESS })
                        .count(),
                    2
                );
            }
            let events = store.read_telemetry().unwrap();
            let skips: Vec<_> = events
                .iter()
                .filter(|event| event.event == TelemetryKind::Skip)
                .collect();
            assert_eq!(skips.len(), 3);
            assert_eq!(last_skip_reason(&events, alpha).as_deref(), Some(FAIRNESS));
            for task in beta {
                assert_eq!(
                    last_skip_reason(&events, task).as_deref(),
                    Some("seat full")
                );
            }
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.event == TelemetryKind::Start)
                    .count(),
                1
            );
            assert_eq!(waiting(&store), beta.to_vec());
        }
    }

    /// Revert: ignore `max_per_project` in `choose` and alpha's second
    /// ticket starts ahead of beta's.
    #[test]
    fn a_project_at_its_limit_yields_to_another_and_the_skip_lifts_when_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "beta", "fleet");
        let mut host = FakeHost {
            room: 1,
            workers: HashMap::from([("alpha".to_string(), 1)]),
            ..FakeHost::default()
        };
        drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-bbbbbb"]);
        assert_eq!(waiting(&store), vec!["20261209-builder-aaaaaa"]);

        // Alone in the queue, alpha's ticket uses the leftover slot.
        let mut host = FakeHost {
            room: 1,
            workers: HashMap::from([("alpha".to_string(), 1)]),
            ..FakeHost::default()
        };
        drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-aaaaaa"]);
        assert!(waiting(&store).is_empty());
    }

    /// Card 20261225-b-7005f3. Revert: count a ticket skipped at its own
    /// project's ceiling as ready and beta yields to it, so alpha is picked.
    #[test]
    fn a_head_at_its_project_ceiling_does_not_make_another_project_yield() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let alpha = "20261225-builder-aaaaaa";
        let beta = "20261225-builder-bbbbbb";
        queued(&store, alpha, "alpha", "fleet");
        queued(&store, beta, "beta", "fleet");
        let ceiling = DispatchError::ProjectCeilingExceeded {
            open: 2,
            ceiling: 2,
        }
        .to_string();
        // One fleet slot is free. Beta already holds `max_per_project`
        // workers, so it would yield to any other ready project.
        let mut host = FakeHost {
            room: 1,
            cap: Some(4),
            workers: HashMap::from([("alpha".to_string(), 2), ("beta".to_string(), 1)]),
            skip: HashMap::from([(alpha.to_string(), ceiling.clone())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec![beta]);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].task_id, alpha);
        assert_eq!(report.skipped[0].reason, ceiling);
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.waiting.len(), 1);
        assert_eq!(snapshot.waiting[0].position, 1);
        assert_eq!(snapshot.waiting[0].ticket.task_id, alpha);
    }

    /// Revert: let an own-queue ticket yield (or count against fleet room)
    /// and it is not started while the fleet is full.
    #[test]
    fn own_queue_tickets_ignore_fleet_room_and_fairness() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "beta", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "alpha", "own:alpha");
        let mut host = FakeHost {
            room: 0,
            ..FakeHost::default()
        };
        drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-bbbbbb"]);
        assert_eq!(waiting(&store), vec!["20261209-builder-aaaaaa"]);
    }

    /// Revert: drop the `already_started` checks (`survey`, `start_next`) and the
    /// recorded ticket is started a second time (and stays queued).
    #[test]
    fn a_ticket_already_recorded_as_started_is_dropped_not_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261209-builder-bbbbbb", "alpha", "fleet");
        let mut host = FakeHost {
            room: 3,
            recorded: HashSet::from(["20261209-builder-aaaaaa".to_string()]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec!["20261209-builder-bbbbbb"]);
        assert!(waiting(&store).is_empty());
        assert_eq!(
            report.dropped,
            vec![DrainedTicket {
                task_id: "20261209-builder-aaaaaa".to_string(),
                project: "alpha".to_string(),
                reason: ALREADY_STARTED.to_string(),
            }]
        );
        let telemetry =
            std::fs::read_to_string(mv_state::queue_store::telemetry_path(dir.path())).unwrap();
        assert!(
            telemetry
                .lines()
                .any(|line| line.contains("\"event\":\"drop\"")
                    && line.contains("20261209-builder-aaaaaa")
                    && line.contains(ALREADY_STARTED)),
            "{telemetry}"
        );
    }

    #[test]
    fn unreadable_start_history_keeps_ticket_and_allows_other_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = QueueStore::new(&root);
        let unreadable = "20261222-builder-aaaaaa";
        let ready = "20261222-builder-bbbbbb";
        queued(&store, unreadable, "alpha", "fleet");
        queued(&store, ready, "beta", "fleet");
        let reason = "routing history unreadable: is a directory";
        let mut host = FakeHost {
            room: 3,
            history_errors: HashMap::from([(unreadable.into(), reason.into())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, vec![ready]);
        assert_eq!(waiting(&store), vec![unreadable]);
        assert!(report.dropped.is_empty(), "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].task_id, unreadable);
        assert_eq!(report.skipped[0].reason, reason);
        let telemetry =
            std::fs::read_to_string(mv_state::queue_store::telemetry_path(&root)).unwrap();
        assert!(
            telemetry.lines().any(|line| {
                line.contains("\"event\":\"skip\"")
                    && line.contains(unreadable)
                    && line.contains(reason)
            }),
            "{telemetry}"
        );
    }

    /// Card `20261225-b-6f856c`: `tasks --reconcile`'s drain waits on a slow
    /// Herdr listing with neither lock held, so a dispatch gets
    /// `dispatch.lock` meanwhile. Revert: take the locks before
    /// [`DrainHost::begin_round`] and the acquire times out.
    #[test]
    fn a_slow_round_listing_does_not_hold_the_drain_locks() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261225-builder-aaaaaa", "alpha", "fleet");
        let (listing, listing_began) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let mut host = FakeHost {
            room: 1,
            skip: HashMap::from([(
                "20261225-builder-aaaaaa".to_string(),
                "workers full".to_string(),
            )]),
            slow_listing: Some(Mutex::new((listing, released))),
            ..FakeHost::default()
        };
        let draining = {
            let store = store.clone();
            std::thread::spawn(move || drain(&store, settings(), &mut host).unwrap())
        };
        listing_began
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();
        let free = locks_are_free(dir.path());
        release.send(()).unwrap();
        let report = draining.join().unwrap();
        assert!(free, "the drain held its locks across the listing");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(waiting(&store), ["20261225-builder-aaaaaa"]);
    }

    /// Card `20261225-b-6f856c`. Revert: probe the tickets, or count the
    /// fleet, inside the locked part of a round and a lock is found held.
    #[test]
    fn tickets_are_probed_and_the_fleet_counted_with_neither_lock_held() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261225-builder-aaaaaa", "alpha", "fleet");
        queued(&store, "20261225-builder-bbbbbb", "beta", "fleet");
        let mut host = FakeHost {
            room: 1,
            probe_survey_locks: Some(dir.path().to_path_buf()),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.started.len(), 1, "{report:?}");
        // Two probes, one capacity count and two worker counts for the first
        // pick; one probe and one capacity count for the pick after it, and
        // again in the second round.
        assert_eq!(host.survey_locks_free, [true; 9]);
    }

    /// One of two drains over a shared fleet with room for every ticket.
    /// `surveyed` holds each drain's first survey open until both have one.
    struct RacingHost {
        surveyed: Arc<Mutex<usize>>,
        met: bool,
        fleet: Arc<Mutex<Vec<String>>>,
    }

    impl DrainHost for RacingHost {
        type Reserved = ();
        type Started = ();
        fn blocked(&mut self) -> Option<String> {
            None
        }
        fn already_started(&mut self, ticket: &Ticket) -> Result<bool, String> {
            Ok(self.fleet.lock().unwrap().contains(&ticket.task_id))
        }
        fn probe(&mut self, _: &Ticket) -> Probe {
            Probe::Ready
        }
        fn fleet_workers(&mut self, _: &str) -> u32 {
            0
        }
        /// The last question of a survey. Bounded, so a drain that surveys
        /// under its locks fails the test instead of hanging it.
        fn at_fleet_capacity(&mut self) -> bool {
            if !self.met {
                self.met = true;
                *self.surveyed.lock().unwrap() += 1;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while *self.surveyed.lock().unwrap() < 2 && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            false
        }
        fn start(&mut self, ticket: &Ticket) -> StartOutcome<()> {
            self.fleet.lock().unwrap().push(ticket.task_id.clone());
            StartOutcome::Reserved(())
        }
        fn launch(&self, _: &Ticket, (): ()) -> Result<(), String> {
            Ok(())
        }
        fn finish(&self, (): ()) -> Result<String, String> {
            Ok("prompted".to_string())
        }
        fn release(&mut self, _: &Ticket) {}
    }

    /// Card `20261225-b-6f856c`: two reconciles both find the same tickets
    /// ready before either takes the locks. Each ticket is started and
    /// recorded once, and neither drain reports the other's. Revert: skip
    /// [`still_queued`] in [`round`] and the second drain records a drop for
    /// a ticket the first one started.
    #[test]
    fn two_concurrent_drains_record_each_ticket_once() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let tasks = ["20261225-builder-aaaaaa", "20261225-builder-bbbbbb"];
        for task in tasks {
            queued(&store, task, "alpha", "fleet");
        }
        let surveyed = Arc::new(Mutex::new(0));
        let fleet = Arc::new(Mutex::new(Vec::new()));
        let drains: Vec<_> = (0..2)
            .map(|_| {
                let store = store.clone();
                let mut host = RacingHost {
                    surveyed: Arc::clone(&surveyed),
                    met: false,
                    fleet: Arc::clone(&fleet),
                };
                std::thread::spawn(move || drain(&store, settings(), &mut host).unwrap())
            })
            .collect();
        let reports: Vec<_> = drains
            .into_iter()
            .map(|drain| drain.join().unwrap())
            .collect();

        assert_eq!(*surveyed.lock().unwrap(), 2, "both surveyed");
        let mut started = fleet.lock().unwrap().clone();
        started.sort();
        assert_eq!(started, tasks);
        let mut reported: Vec<_> = reports
            .iter()
            .flat_map(|report| &report.started)
            .map(|start| start.task_id.as_str())
            .collect();
        reported.sort_unstable();
        assert_eq!(reported, tasks);
        for report in &reports {
            assert!(report.dropped.is_empty(), "{report:?}");
            assert!(report.skipped.is_empty(), "{report:?}");
            assert!(report.warnings.is_empty(), "{report:?}");
        }
        assert!(waiting(&store).is_empty());
        let mut recorded: Vec<_> = store
            .read_telemetry()
            .unwrap()
            .into_iter()
            .filter(|event| event.event != TelemetryKind::Enqueue)
            .map(|event| (event.task_id, event.event))
            .collect();
        recorded.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            recorded,
            tasks.map(|task| (task.to_string(), TelemetryKind::Start))
        );
    }

    /// Runs drains over one queue in a fixed interleaving. Only the drain
    /// with the turn runs, and it hands the turn on between each survey and
    /// the locks, once the ticket the next drain is about to start is gone.
    struct Relay {
        store: QueueStore,
        /// Tickets started, oldest first.
        fleet: Mutex<Vec<String>>,
        cap: usize,
        turns: Mutex<Turns>,
        passed: Condvar,
    }

    struct Turns {
        /// The drains still running. The front one has the turn.
        order: VecDeque<usize>,
        /// What each waiting drain's survey picked.
        picks: Vec<Option<String>>,
    }

    impl Relay {
        /// Wait for drain `id`'s turn. Bounded, so a drain that panics
        /// during its own turn fails the others instead of hanging them.
        fn wait(&self, id: usize) {
            let (_turns, waited) = self
                .passed
                .wait_timeout_while(
                    self.turns.lock().unwrap(),
                    std::time::Duration::from_secs(60),
                    |turns| turns.order.front() != Some(&id),
                )
                .unwrap();
            assert!(!waited.timed_out(), "drain {id} never got its turn");
        }

        /// Drain `id` has surveyed and picked `pick`: let every other drain
        /// take a turn before it goes on to the locks.
        fn pass(&self, id: usize, pick: Option<String>) {
            {
                let mut turns = self.turns.lock().unwrap();
                turns.order.rotate_left(1);
                turns.picks[id] = pick;
                self.overtake(&mut turns);
            }
            self.wait(id);
        }

        /// The drain with the turn has ended.
        fn leave(&self) {
            let mut turns = self.turns.lock().unwrap();
            turns.order.pop_front();
            self.overtake(&mut turns);
        }

        /// Give the turn to the front drain with its pick gone: started by
        /// a drain that ran since its survey, or else removed here.
        fn overtake(&self, turns: &mut Turns) {
            if let Some(&next) = turns.order.front() {
                if let Some(pick) = turns.picks[next].take() {
                    self.store.cancel(&pick).unwrap();
                }
            }
            self.passed.notify_all();
        }
    }

    /// The most listings between two starts: a round's own, and one more
    /// after a stale pick.
    const ROUND_LISTINGS: usize = 2;

    /// Drain `id` of a [`Relay`].
    struct RelayHost {
        id: usize,
        relay: Arc<Relay>,
        /// The first ready ticket of the survey under way.
        pick: Option<String>,
        /// Calls to [`DrainHost::begin_round`] before each start, and after
        /// the last.
        listings: Vec<usize>,
        /// Surveys whose pick was gone before this drain took the locks.
        overtaken: usize,
        /// Whether the drain locks were free at each [`DrainHost::start`].
        start_locks_free: Vec<bool>,
    }

    impl DrainHost for RelayHost {
        type Reserved = ();
        type Started = ();
        fn blocked(&mut self) -> Option<String> {
            None
        }
        /// Blocks a round that lists too often, so a drain that would go on
        /// listing fails the test instead of hanging it.
        fn begin_round(&mut self) -> Option<String> {
            let listings = self.listings.last_mut().unwrap();
            *listings += 1;
            (*listings > ROUND_LISTINGS).then(|| format!("listing {listings} without a start"))
        }
        fn already_started(&mut self, ticket: &Ticket) -> Result<bool, String> {
            Ok(self.relay.fleet.lock().unwrap().contains(&ticket.task_id))
        }
        fn probe(&mut self, ticket: &Ticket) -> Probe {
            // One project, so the oldest ready ticket is the one picked.
            self.pick.get_or_insert_with(|| ticket.task_id.clone());
            Probe::Ready
        }
        fn fleet_workers(&mut self, _: &str) -> u32 {
            0
        }
        /// The last question of a survey.
        fn at_fleet_capacity(&mut self) -> bool {
            let full = self.relay.fleet.lock().unwrap().len() >= self.relay.cap;
            let pick = self.pick.take().filter(|_| !full);
            // No other drain is running, so locks that are held are this
            // drain's own, and nothing can overtake this survey.
            if locks_are_free(self.relay.store.state_dir()) {
                self.overtaken += usize::from(pick.is_some());
                self.relay.pass(self.id, pick);
            }
            full
        }
        /// Refuses nothing, so a start made on a stale count shows.
        fn start(&mut self, ticket: &Ticket) -> StartOutcome<()> {
            self.start_locks_free
                .push(locks_are_free(self.relay.store.state_dir()));
            self.relay
                .fleet
                .lock()
                .unwrap()
                .push(ticket.task_id.clone());
            self.listings.push(0);
            StartOutcome::Reserved(())
        }
        fn launch(&self, _: &Ticket, (): ()) -> Result<(), String> {
            Ok(())
        }
        fn finish(&self, (): ()) -> Result<String, String> {
            Ok("prompted".to_string())
        }
        fn release(&mut self, _: &Ticket) {}
    }

    /// Card `20261225-b-51b546`: in every round of every drain, the ticket
    /// it picked is gone before it takes the locks. Each drain still ends,
    /// within [`ROUND_LISTINGS`] per start, and together they start exactly
    /// what the fleet has room for, oldest first. Revert: list again, with
    /// no lock held, whenever the queue changed, and every drain is still in
    /// its first round at its third listing; start the next ticket on the
    /// stale survey's counts and the fleet goes over its cap.
    #[test]
    fn many_concurrent_drains_end_in_bounded_rounds_without_over_admission() {
        const DRAINS: usize = 4;
        const CAP: usize = 8;
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let tasks: Vec<String> = (0..16)
            .map(|n| format!("20261225-builder-{n:06x}"))
            .collect();
        for task in &tasks {
            queued(&store, task, "alpha", "fleet");
        }
        let relay = Arc::new(Relay {
            store: store.clone(),
            fleet: Mutex::new(Vec::new()),
            cap: CAP,
            turns: Mutex::new(Turns {
                order: (0..DRAINS).collect(),
                picks: vec![None; DRAINS],
            }),
            passed: Condvar::new(),
        });
        let drains: Vec<_> = (0..DRAINS)
            .map(|id| {
                let store = store.clone();
                let relay = Arc::clone(&relay);
                std::thread::spawn(move || {
                    let mut host = RelayHost {
                        id,
                        relay: Arc::clone(&relay),
                        pick: None,
                        listings: vec![0],
                        overtaken: 0,
                        start_locks_free: Vec::new(),
                    };
                    relay.wait(id);
                    let report = drain(&store, settings(), &mut host);
                    relay.leave();
                    (report.unwrap(), host)
                })
            })
            .collect();
        let drains: Vec<_> = drains
            .into_iter()
            .map(|drain| drain.join().unwrap())
            .collect();

        for (report, host) in &drains {
            let listings = &host.listings;
            assert!(
                listings.iter().all(|count| *count <= ROUND_LISTINGS),
                "{listings:?} listings: {report:?}"
            );
            assert_eq!(report.blocked, None, "{report:?}");
            // The turns are even, and every start followed a lost pick.
            assert_eq!(report.started.len(), CAP / DRAINS, "{report:?}");
            assert!(host.overtaken >= report.started.len(), "{report:?}");
            assert_eq!(host.start_locks_free, [false; CAP / DRAINS]);
            assert!(report.dropped.is_empty(), "{report:?}");
            assert!(report.warnings.is_empty(), "{report:?}");
        }
        // The first ticket was removed under the first drain's first pick.
        // Every later pick was lost to another drain's start.
        assert_eq!(*relay.fleet.lock().unwrap(), tasks[1..=CAP]);
        let mut reported: Vec<_> = drains
            .iter()
            .flat_map(|(report, _)| &report.started)
            .map(|start| start.task_id.clone())
            .collect();
        reported.sort();
        assert_eq!(reported, tasks[1..=CAP]);
        assert_eq!(waiting(&store), tasks[CAP + 1..]);
    }

    /// Card `20261225-b-51b546`: the queue changes after every survey, but
    /// never under the ticket this drain picked, so each round lists once.
    /// Revert: require every surveyed ticket to be still queued and the
    /// first round lists again for each removal.
    #[test]
    fn a_queue_that_keeps_changing_does_not_repeat_a_round() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let oldest = "20261225-builder-aaaaaa";
        queued(&store, oldest, "alpha", "fleet");
        let removed: Vec<String> = (0..20)
            .map(|n| format!("20261225-builder-{n:06x}"))
            .collect();
        for task in &removed {
            queued(&store, task, "alpha", "fleet");
        }
        let mut host = FakeHost {
            room: 1,
            cancel_after_survey: Some((store.clone(), removed.iter().cloned().collect())),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, [oldest]);
        assert_eq!(host.listings, 2, "one per round: {report:?}");
        // Three surveys: the start's, the one after it, and the second
        // round's, which finds the fleet full and leaves the rest queued.
        assert_eq!(waiting(&store), removed[3..]);
        assert_eq!(report.skipped.len(), removed.len() - 3, "{report:?}");
        assert!(report.dropped.is_empty(), "{report:?}");
    }

    /// Card `20261225-b-51b546`: a ticket removed between the survey and the
    /// locks is passed over, unrecorded, whether or not it was the one
    /// picked. Only a removed pick costs a second listing. Revert: start the
    /// surveyed pick unchecked and the removed ticket starts.
    #[test]
    fn a_ticket_removed_before_the_locks_is_skipped_not_retried() {
        let first = "20261225-builder-aaaaaa";
        let second = "20261225-builder-bbbbbb";
        // Two rounds: one starts the ticket left, one finds nothing.
        for (removed, left, listings) in [(first, second, 3), (second, first, 2)] {
            let dir = mv_core::test_support::private_tempdir();
            let store = QueueStore::new(dir.path());
            queued(&store, first, "alpha", "fleet");
            queued(&store, second, "alpha", "fleet");
            let mut host = FakeHost {
                room: 2,
                cancel_after_survey: Some((store.clone(), VecDeque::from([removed.to_string()]))),
                ..FakeHost::default()
            };
            let report = drain(&store, settings(), &mut host).unwrap();
            assert_eq!(host.started, [left], "{removed} removed");
            assert_eq!(host.listings, listings, "{removed} removed");
            assert!(report.blocked.is_none(), "{report:?}");
            assert!(report.skipped.is_empty(), "{report:?}");
            assert!(report.dropped.is_empty(), "{report:?}");
            assert!(waiting(&store).is_empty());
            assert!(
                !store
                    .read_telemetry()
                    .unwrap()
                    .iter()
                    .any(|event| event.task_id == removed && event.event != TelemetryKind::Enqueue),
                "{removed} was recorded"
            );
        }
    }

    /// Card `20261225-b-51b546`: while something else holds `dispatch.lock`,
    /// a drain tries it once and ends, keeping every ticket. Revert: wait
    /// for the lock and the drain times out as an error 30 seconds later.
    #[test]
    fn a_drain_that_finds_the_fleet_lock_held_gives_up_its_round() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let task = "20261225-builder-aaaaaa";
        queued(&store, task, "alpha", "fleet");
        let held =
            mv_core::lock::acquire_default(&mv_state::grant_store::lock_path(dir.path()), "fleet")
                .unwrap();
        // On a second thread: the lock is reentrant within one.
        let draining = {
            let store = store.clone();
            std::thread::spawn(move || {
                let mut host = FakeHost {
                    room: 1,
                    ..FakeHost::default()
                };
                let report = drain(&store, settings(), &mut host);
                (report, host.listings)
            })
        };
        let (report, listings) = draining.join().unwrap();
        drop(held);
        let report = report.unwrap();
        assert_eq!(report.blocked.as_deref(), Some(LOCK_BUSY));
        assert_eq!(listings, 1);
        assert!(report.started.is_empty(), "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        assert_eq!(waiting(&store), [task]);
    }

    /// Card `20261225-b-fcf91a`: a drain gives lanes only to the tickets it
    /// starts, each before the locks, and takes back the one it is refused.
    /// Revert: call [`DrainHost::prepare`] in `start_next` and its locks are
    /// held; prepare every ready ticket and the third one gets a lane.
    #[test]
    fn only_the_ticket_about_to_start_is_prepared_and_with_neither_lock_held() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let refused = "20261229-builder-aaaaaa";
        let started = "20261229-builder-bbbbbb";
        let last = "20261229-builder-cccccc";
        for id in [refused, started, last] {
            queued(&store, id, "alpha", "fleet");
        }
        let mut host = FakeHost {
            room: 3,
            cap: Some(1),
            start_skips: HashMap::from([(refused.into(), "seat full".into())]),
            needs_prepare: true,
            lane_locks: Some(dir.path().to_path_buf()),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, [started]);
        assert_eq!(
            host.prepared,
            [(refused.to_string(), true), (started.to_string(), true)]
        );
        assert_eq!(host.discarded, [(refused.to_string(), true)]);
        assert_eq!(waiting(&store), [refused, last]);
        let reasons: Vec<_> = report
            .skipped
            .iter()
            .map(|skip| (skip.task_id.as_str(), skip.reason.as_str()))
            .collect();
        assert_eq!(reasons, [(refused, "seat full"), (last, WORKERS_FULL)]);
    }

    /// Card `20261225-b-fcf91a`: a ticket cancelled while its lane was
    /// prepared loses the lane, and the next one is prepared in turn, not
    /// started without. The second loss in a row ends the drain. Revert:
    /// start the re-surveyed pick at once and it has no lane; drop the
    /// `unprepared` bound and the last ticket is prepared too.
    #[test]
    fn a_ticket_cancelled_while_it_is_prepared_loses_its_lane() {
        let ids = [
            "20261229-builder-aaaaaa",
            "20261229-builder-bbbbbb",
            "20261229-builder-cccccc",
        ];
        for (cancelled, started) in [(1, 2), (2, 0)] {
            let dir = mv_core::test_support::private_tempdir();
            let store = QueueStore::new(dir.path());
            for id in ids {
                queued(&store, id, "alpha", "fleet");
            }
            let lost: VecDeque<String> = ids[..cancelled].iter().map(|id| id.to_string()).collect();
            let mut host = FakeHost {
                room: 3,
                needs_prepare: true,
                lane_locks: Some(dir.path().to_path_buf()),
                cancel_in_prepare: Some((store.clone(), lost)),
                ..FakeHost::default()
            };
            let report = drain(&store, settings(), &mut host).unwrap();
            let discarded: Vec<_> = ids[..cancelled]
                .iter()
                .map(|id| (id.to_string(), true))
                .collect();
            assert_eq!(host.discarded, discarded);
            assert_eq!(host.started, ids[cancelled..cancelled + started]);
            assert_eq!(host.prepared.len(), cancelled + started);
            assert_eq!(
                report.blocked.as_deref(),
                (started == 0).then_some(QUEUE_CHANGED)
            );
            assert_eq!(waiting(&store), ids[cancelled + started..]);
            assert!(report.skipped.is_empty(), "{report:?}");
        }
    }

    /// Card `20261225-b-fcf91a`: while another drain is preparing a lane, or
    /// `dispatch.lock` is held, a drain prepares none and ends. Revert: skip
    /// `take_turn`'s locks and a second lane is made under the same id.
    #[test]
    fn a_drain_prepares_no_lane_while_another_does_or_the_fleet_lock_is_held() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let task = "20261229-builder-aaaaaa";
        queued(&store, task, "alpha", "fleet");
        for (lock, reason) in [
            (prepare_lock_path(dir.path()), PREPARE_BUSY),
            (mv_state::grant_store::lock_path(dir.path()), LOCK_BUSY),
        ] {
            let held = mv_core::lock::acquire_default(&lock, "test").unwrap();
            // On a second thread: the locks are reentrant within one.
            let draining = {
                let store = store.clone();
                std::thread::spawn(move || {
                    let mut host = FakeHost {
                        room: 1,
                        needs_prepare: true,
                        ..FakeHost::default()
                    };
                    let report = drain(&store, settings(), &mut host);
                    (report, host.prepared)
                })
            };
            let (report, prepared) = draining.join().unwrap();
            drop(held);
            assert_eq!(report.unwrap().blocked.as_deref(), Some(reason));
            assert!(prepared.is_empty(), "{prepared:?}");
            assert_eq!(waiting(&store), [task]);
        }
    }

    /// Revert: start the agent inside the locked round and the launch
    /// probe finds `dispatch.lock` and `queue.lock` held.
    #[test]
    fn a_drained_ticket_starts_its_agent_with_neither_lock_held() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let store = QueueStore::new(&root);
        queued(&store, "20261224-builder-aaaaaa", "alpha", "fleet");
        let mut host = FakeHost {
            room: 1,
            probe_locks: Some(root.clone()),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.started.len(), 1, "{report:?}");
        assert_eq!(
            *host.locks_free.lock().unwrap(),
            [true, true],
            "launch, then finish"
        );
    }

    /// Revert: record the start at reservation, or end the drain on a
    /// failed launch, and the telemetry or the second ticket is wrong. Keep
    /// the failed launch's worker counted and the one-worker fleet stays
    /// full, so the second ticket never starts.
    #[test]
    fn a_failed_launch_is_dropped_and_later_tickets_still_start() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let store = QueueStore::new(&root);
        let failing = "20261224-builder-aaaaaa";
        let healthy = "20261224-builder-bbbbbb";
        queued(&store, failing, "alpha", "fleet");
        queued(&store, healthy, "beta", "fleet");
        let reason = "failed to start: never detected";
        let mut host = FakeHost {
            room: 3,
            cap: Some(1),
            launch_failures: HashMap::from([(failing.into(), reason.into())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, [failing, healthy], "each reserved once");
        assert!(waiting(&store).is_empty());
        assert_eq!(
            report.dropped,
            [DrainedTicket {
                task_id: failing.to_string(),
                project: "alpha".to_string(),
                reason: reason.to_string(),
            }]
        );
        assert_eq!(report.started.len(), 1, "{report:?}");
        assert_eq!(report.started[0].task_id, healthy);
        let events: Vec<_> = store
            .read_telemetry_checked()
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.event != TelemetryKind::Enqueue)
            .map(|event| (event.task_id, event.event, event.reason))
            .collect();
        assert_eq!(
            events,
            [
                (
                    failing.to_string(),
                    TelemetryKind::Drop,
                    Some(reason.to_string())
                ),
                (healthy.to_string(), TelemetryKind::Start, None),
            ]
        );
    }

    /// Card 20261225-b-244a2f. Revert: launch each ticket before reserving
    /// the next and no two launches ever overlap (`peak` stays 1). Reserve
    /// past the free slots and `peak`, or the started list, exceeds two.
    /// Report in completion order and the second ticket comes first.
    #[test]
    fn two_free_slots_launch_two_tickets_at_once_and_report_them_in_pick_order() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let ids = [
            "20261225-builder-aaaaaa",
            "20261225-builder-bbbbbb",
            "20261225-builder-cccccc",
            "20261225-builder-dddddd",
        ];
        for id in ids {
            queued(&store, id, "alpha", "fleet");
        }
        let mut host = FakeHost {
            room: 4,
            cap: Some(2),
            overlap: 2,
            finishes_after: HashMap::from([(ids[0].to_string(), ids[1].to_string())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        {
            let progress = host.progress.lock().unwrap();
            assert_eq!(progress.peak, 2, "one launch per free slot, at once");
            assert_eq!(progress.finished, [ids[1], ids[0]]);
        }
        assert_eq!(host.started, ids[..2]);
        let started: Vec<&str> = report
            .started
            .iter()
            .map(|start| start.task_id.as_str())
            .collect();
        assert_eq!(started, ids[..2], "{report:?}");
        assert!(report.dropped.is_empty(), "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(waiting(&store), ids[2..]);
        let events = store.read_telemetry().unwrap();
        for id in &ids[2..] {
            assert_eq!(last_skip_reason(&events, id).as_deref(), Some(WORKERS_FULL));
        }
    }

    /// Revert: pick a round's later tickets against the counts it began
    /// with (or leave `last_started` alone between picks) and alpha's second
    /// ticket takes the slot that is beta's.
    #[test]
    fn caps_and_fairness_count_the_reservations_of_the_same_round() {
        let first = "20261225-builder-aaaaaa";
        let second = "20261225-builder-bbbbbb";
        let beta = "20261225-builder-cccccc";
        for settings in [
            DrainSettings {
                max_per_project: 1,
                round_robin: false,
            },
            DrainSettings {
                max_per_project: 0,
                round_robin: true,
            },
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let store = QueueStore::new(dir.path());
            queued(&store, first, "alpha", "fleet");
            queued(&store, second, "alpha", "fleet");
            queued(&store, beta, "beta", "fleet");
            let mut host = FakeHost {
                room: 3,
                cap: Some(2),
                overlap: 2,
                ..FakeHost::default()
            };
            let report = drain(&store, settings, &mut host).unwrap();
            assert_eq!(host.started, [first, beta], "{settings:?}");
            assert_eq!(waiting(&store), [second]);
            let reasons: Vec<&str> = report
                .skipped
                .iter()
                .map(|skipped| skipped.reason.as_str())
                .collect();
            assert_eq!(reasons, [FAIRNESS, WORKERS_FULL], "{report:?}");
        }
    }

    /// Revert: let one launch's failure end the batch, or keep its slot
    /// counted, and the healthy ticket or the one behind it does not start.
    #[test]
    fn a_failed_launch_leaves_the_others_running_and_frees_its_slot() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let failing = "20261225-builder-aaaaaa";
        let healthy = "20261225-builder-bbbbbb";
        let behind = "20261225-builder-cccccc";
        for id in [failing, healthy, behind] {
            queued(&store, id, "alpha", "fleet");
        }
        let reason = "failed to start: never detected";
        let mut host = FakeHost {
            room: 3,
            cap: Some(2),
            overlap: 2,
            launch_failures: HashMap::from([(failing.into(), reason.into())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.progress.lock().unwrap().peak, 2);
        assert_eq!(host.started, [failing, healthy, behind]);
        assert_eq!(report.dropped.len(), 1, "{report:?}");
        assert_eq!(report.dropped[0].task_id, failing);
        assert_eq!(report.dropped[0].reason, reason);
        let started: Vec<_> = report
            .started
            .iter()
            .map(|start| (start.task_id.as_str(), start.outcome.is_ok()))
            .collect();
        assert_eq!(started, [(healthy, true), (behind, true)], "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        assert!(waiting(&store).is_empty());
        let events = store.read_telemetry().unwrap();
        let of = |id: &str| -> Vec<TelemetryKind> {
            events
                .iter()
                .filter(|event| event.task_id == id && event.event != TelemetryKind::Enqueue)
                .map(|event| event.event)
                .collect()
        };
        assert_eq!(of(failing), [TelemetryKind::Drop]);
        assert_eq!(of(healthy), [TelemetryKind::Start]);
        assert_eq!(of(behind), [TelemetryKind::Start]);
    }

    /// Cards `20261225-b-244a2f` and `20261225-b-51b546` together: a pick
    /// lost behind a reservation lists again inside the same round, which
    /// still fills the next slot before anything launches. Revert: end the
    /// round at the stale pick and the launches never overlap; end it for the
    /// host at that second listing and `rounds_ended` is three.
    #[test]
    fn a_pick_lost_behind_a_reservation_is_replaced_in_the_same_round() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let first = "20261225-builder-aaaaaa";
        let lost = "20261225-builder-bbbbbb";
        let last = "20261225-builder-cccccc";
        for id in [first, lost, last] {
            queued(&store, id, "alpha", "fleet");
        }
        // The first survey loses nothing that is queued, the second its pick.
        let removals = ["20261225-builder-ffffff", lost].map(str::to_string);
        let mut host = FakeHost {
            room: 3,
            overlap: 2,
            cancel_after_survey: Some((store.clone(), VecDeque::from(removals))),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, [first, last]);
        assert_eq!(host.progress.lock().unwrap().peak, 2, "one round");
        assert_eq!(host.listings, 3, "two rounds and one stale pick");
        assert_eq!(host.rounds_ended, 2);
        assert_eq!(report.started.len(), 2, "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        assert!(waiting(&store).is_empty());
    }

    /// Revert: pass over a ticket refused behind a reservation and the
    /// later one is picked in the first round, ahead of its turn; settle it
    /// there and its skip is recorded while that launch can still fail.
    #[test]
    fn a_start_refused_behind_a_reservation_is_decided_next_round() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let first = "20261225-builder-aaaaaa";
        let refused = "20261225-builder-bbbbbb";
        let last = "20261225-builder-cccccc";
        for id in [first, refused, last] {
            queued(&store, id, "alpha", "fleet");
        }
        let mut host = FakeHost {
            room: 3,
            start_skips: HashMap::from([(refused.into(), "seat full".into())]),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(host.started, [first, last]);
        assert_eq!(host.progress.lock().unwrap().peak, 1, "separate rounds");
        assert_eq!(waiting(&store), [refused]);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].task_id, refused);
        assert_eq!(report.skipped[0].reason, "seat full");
    }

    /// Revert: return a round's error before launching what it reserved and
    /// the reserved ticket is left without an agent or a report line.
    #[test]
    fn an_error_later_in_the_round_still_launches_what_it_reserved() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let task = "20261225-builder-aaaaaa";
        queued(&store, task, "alpha", "fleet");
        let corrupt = mv_state::queue_store::tickets_dir(dir.path())
            .join("000000000099-20261225-builder-cccccc.json");
        let mut host = FakeHost {
            room: 2,
            corrupt_after_start: Some(corrupt),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.started.len(), 1, "{report:?}");
        assert_eq!(report.started[0].task_id, task);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("20261225-builder-cccccc")),
            "{report:?}"
        );
    }

    /// Revert: drop the `blocked` check and a halted fleet starts work.
    #[test]
    fn a_blocked_fleet_starts_nothing_and_keeps_every_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let store = QueueStore::new(dir.path());
        queued(&store, "20261209-builder-aaaaaa", "alpha", "fleet");
        let mut host = FakeHost {
            room: 3,
            blocked: Some("fleet halted".to_string()),
            ..FakeHost::default()
        };
        let report = drain(&store, settings(), &mut host).unwrap();
        assert_eq!(report.blocked.as_deref(), Some("fleet halted"));
        assert!(host.started.is_empty());
        assert_eq!(waiting(&store), vec!["20261209-builder-aaaaaa"]);
    }

    fn start_event(project: &str, wait: u64) -> TelemetryEvent {
        TelemetryEvent {
            at: "2026-12-09T10:00:00+00:00".into(),
            task_id: "20261209-builder-zzzzzz".into(),
            project: project.into(),
            event: TelemetryKind::Start,
            wait_seconds: wait,
            reason: None,
        }
    }

    fn queued_entry(
        position: usize,
        task_id: &str,
        project: &str,
        pool: &str,
    ) -> mv_state::queue_store::QueuedTicket {
        let mut ticket = ticket(task_id);
        ticket.project = project.into();
        ticket.pool = pool.into();
        mv_state::queue_store::QueuedTicket {
            position,
            seq: position as u64,
            ticket,
        }
    }

    /// Revert: average the two middle values, or pick `sorted[n / 2]`, and
    /// even-length p50 changes.
    #[test]
    fn median_is_the_nearest_rank_value() {
        assert_eq!(median_u64(&[]), None);
        assert_eq!(median_u64(&[7]), Some(7));
        assert_eq!(median_u64(&[10, 30, 20]), Some(20));
        assert_eq!(median_u64(&[10, 20, 30, 40]), Some(20));
    }

    /// Revert: drop the `< 3` gate, divide by zero slots, or skip the
    /// `max(1)` on a zero occupancy, and ETA becomes a number too early,
    /// panics, or 0 ("now").
    #[test]
    fn eta_is_none_until_three_starts_and_never_now_at_zero_slots() {
        assert_eq!(eta_seconds(1, Some(2), &[10, 20]), None);
        assert_eq!(eta_seconds(1, None, &[10, 20, 30]), None);
        assert_eq!(eta_seconds(1, Some(2), &[10, 20, 30]), Some(20));
        assert_eq!(eta_seconds(3, Some(2), &[10, 20, 30]), Some(40));
        assert_eq!(eta_seconds(1, Some(0), &[10, 20, 30]), Some(20));
        assert_eq!(eta_seconds(2, Some(0), &[10, 20, 30]), Some(40));
    }

    /// Revert: roll p50 from live tickets only (or starts only) and a
    /// project that has both changes its count and p50.
    #[test]
    fn wait_seconds_by_project_rolls_starts_plus_live_tickets() {
        let snapshot = QueueSnapshot {
            waiting: vec![
                queued_entry(1, "20261209-builder-aaaaaa", "alpha", "fleet"),
                queued_entry(2, "20261209-builder-bbbbbb", "beta", "own:beta"),
            ],
        };
        let telemetry = [
            start_event("alpha", 10),
            start_event("alpha", 50),
            start_event("alpha", 30),
            TelemetryEvent {
                event: TelemetryKind::Skip,
                task_id: "20261209-builder-aaaaaa".into(),
                project: "alpha".into(),
                reason: Some("fairness".into()),
                ..start_event("alpha", 0)
            },
        ];
        let now = time::OffsetDateTime::parse(
            "2026-12-08T00:02:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let view = list_view(ListInputs {
            snapshot: &snapshot,
            telemetry: &telemetry,
            now,
            free_slots: Some(1),
        });
        assert_eq!(view.schema_version, 1);
        assert_eq!(view.waiting.len(), 2);
        assert_eq!(view.waiting[0].position, 1);
        assert_eq!(view.waiting[0].task_id, "20261209-builder-aaaaaa");
        assert_eq!(view.waiting[0].wait_seconds, 120);
        assert_eq!(view.waiting[0].eta_seconds, Some(30));
        assert_eq!(view.waiting[0].skip_reason.as_deref(), Some("fairness"));
        assert_eq!(view.waiting[0].own_queue, None);
        assert_eq!(view.waiting[1].own_queue.as_deref(), Some("beta"));
        assert_eq!(view.waiting[1].eta_seconds, Some(60));
        let alpha = &view.wait_seconds_by_project["alpha"];
        assert_eq!(alpha.count, 4);
        assert_eq!(alpha.max, 120);
        assert_eq!(alpha.p50, 30);
        let beta = &view.wait_seconds_by_project["beta"];
        assert_eq!(beta.count, 1);
        assert_eq!(beta.p50, 120);
        let json = serde_json::to_string(&view).unwrap();
        assert!(
            json.contains("\"eta_seconds\":null") || json.contains("\"skip_reason\":\"fairness\"")
        );
        assert!(!json.contains("Build it"), "{json}");
    }

    /// Revert: emit by_project from start events when nothing is waiting,
    /// or drop live waits from p50/max, and the status feed disagrees
    /// with `queue --json`.
    #[test]
    fn status_view_is_empty_without_live_tickets_and_reuses_slice4_p50() {
        let now = time::OffsetDateTime::parse(
            "2026-12-08T00:02:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let telemetry = [
            start_event("alpha", 10),
            start_event("alpha", 50),
            start_event("alpha", 30),
        ];
        let empty = status_view(&QueueSnapshot::default(), &telemetry, now);
        assert_eq!(empty.waiting, 0);
        assert!(empty.by_project.is_empty());

        let snapshot = QueueSnapshot {
            waiting: vec![
                queued_entry(1, "20261209-builder-aaaaaa", "alpha", "fleet"),
                queued_entry(2, "20261209-builder-bbbbbb", "beta", "own:beta"),
            ],
        };
        let view = status_view(&snapshot, &telemetry, now);
        assert_eq!(view.waiting, 2);
        assert_eq!(view.by_project.len(), 2);
        assert_eq!(view.by_project[0].project, "alpha");
        assert_eq!(view.by_project[0].waiting, 1);
        assert_eq!(view.by_project[0].wait_seconds_p50, 30);
        assert_eq!(view.by_project[0].wait_seconds_max, 120);
        assert_eq!(view.by_project[1].project, "beta");
        assert_eq!(view.by_project[1].waiting, 1);
        assert_eq!(view.by_project[1].wait_seconds_p50, 120);
        assert_eq!(view.by_project[1].wait_seconds_max, 120);
    }
}
