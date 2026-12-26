//! `multiverse dispatch`: scope and run a task on a worker seat.
//!
//! The real planner/selector live in `mv-engine::{dispatch, selector}`;
//! [`RealEngine`] is the glue that reads `mv-config`'s `config.toml`,
//! builds the chain `mv-engine::selector::Seat`s it names, walks it
//! through `mv_engine::dispatch::plan_dispatch`, and renders the result
//! into the exact card/refusal text the conformance scenarios pin.
//! [`RealEngine::dispatch`] (task `20261102-fixer-393efb`) is the live
//! `--yes` path: it re-resolves the same plan through
//! [`RealEngine::resolve_with`] and hands it to a [`RealDispatchStore`] —
//! the production `mv_engine::runner::DispatchStore` over `mv-state`
//! (worktrees, routing log, task dirs) and `mv_engine::brief` — which
//! `mv_engine::runner::dispatch` then drives against the real
//! `mv_engine::runner::ProcessHerdr`. See `RealDispatchStore`'s own doc
//! comment and this task's `result.md` for what is, and is not, ported to
//! full Python parity. Agent names use the shared 32-character naming
//! budget; task-id collision rebind, including the predecessor supersede
//! a collision retry runs (card `20261105-b-28cb36`), is ported short of
//! Python's own race-narrowing second dirty check immediately before the
//! predecessor's pane close (`runner.py:330-369`) — see this task's
//! `result.md`.
//!
//! Review IDs are resolved against this project's routing log and forwarded
//! to the planner's author-vendor exclusion rule. The dry-run includes the
//! prompt, brief, environment, predicted paths and launch commands; `--full`
//! includes role/stage prompt bodies. Preview and launch share brief
//! construction and title derivation. New agent names use the current role
//! codes and the shared naming budget, including collision instances.
//!
//! One deliberate scope choice remains, made because this lane's
//! conformance group (`dispatch-*`) replays scenarios recorded from
//! Python, which never had the role rename:
//!
//! - **Config reading accepts the retired role keys.** `mv_config::load`
//!   already refuses a `config.toml` with `[roles.fixer]`/`fixer = […]`
//!   outright ("run the config migrator"), and nothing in this checkout
//!   calls `mv_config::migrate::migrate_role_keys` yet. [`load_config`]
//!   calls it itself, in memory only (never writing the rewritten
//!   document back to disk) — a reader's job, not a writer's, consistent
//!   with this project's "history readers still accept old on-disk names"
//!   rule. Every scenario's `config.toml` uses the retired keys
//!   (`explorer`, `fixer`), so this is required for any of them to load
//!   at all.
//!
//! **The `--dry-run` card/refusal text and a real dispatch now render the
//! same, current name** (`role        Scout`, "every account in the
//! Builder chain…", `Role::display_name()`/`Role::config_key()`) — release
//! policy (operator decision, task `20261103-fixer-fa9c70`): no aliases,
//! and old names are read from on-disk history and translated, never
//! written or shown in new output, dry-run included. [`RealEngine::resolve_with`]
//! no longer branches on whether it is resolving for a preview or a real
//! launch; the task id it mints, the predicted and real agent name
//! ([`role_short`]), the routing log's `role=` field
//! ([`RealDispatchStore::record_dispatch`]), the dispatch reason, and
//! every rendered card/refusal string all use the role's current name on
//! both paths. This used to differ — the dry-run card rendered Python's
//! retired, capitalized name byte-for-byte via a `legacy_display_name`
//! helper this task removed — because the `dispatch-*` conformance
//! scenarios were recorded against that literal old-name text; the fix
//! moves that bridge to replay time instead:
//! `conformance/role_translate.translate_expect_text` now rewrites the
//! handful of fixed positions Rust's own card/refusal renderer produces a
//! role word from (never a history read) old->new before a scenario's
//! recorded `expect` text is compared against Rust's output — see that
//! module's doc comment and `conformance/README.md`'s "Role rename"
//! section. History readers (`mv_state`, `commands::tasks`) already accept
//! both spellings and are unaffected either way.
//!
//! See this task's `result.md` for why the remaining config-reading choice
//! stays scoped to this file, not fixed at the source (`mv-config::load`/
//! `roles`). `commands::accounts`'s
//! `limit`/`lend` write paths (`mv_engine::seatstate::set_cap`/`set_lend`)
//! now cover `dispatch-breaker-open`, `dispatch-capacity-cap`, and
//! `dispatch-lent-off-fallback` — the trip/limit/lend state they each set
//! up now actually lands in `seat_from_account`'s reads. The remaining
//! `dispatch-*` scenario this group does not reach needs `--role fixer`,
//! refused by `commands::mod`'s `WORKER_ROLES` check before this file sees
//! the request.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clap::ArgMatches;
use rustix::io::Errno;
use rustix::process::{kill_process_group, test_kill_process_group, Signal};
use sha2::{Digest, Sha256};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

use mv_config::load::{
    self, Account, Config, FallbackPolicy as ConfigFallbackPolicy, Project, RoleSettings,
};
use mv_config::roles::Role;
use mv_core::proc::{self, Limits};
use mv_core::redact::redact_text;
use mv_engine::breaker;
use mv_engine::dispatch as engine_dispatch;
use mv_engine::limits;
use mv_engine::mv_herdr::{
    argv,
    envelope::{AgentState, CommandResult},
    run::AgentListError,
};
use mv_engine::runner::{self, DispatchStore, Herdr as _, PreparedLaunch, RunnerError};
use mv_engine::selector::{self, LocalLivenessProbe as _, Seat};

use super::board_data::{bounded_git, parse_herdr_listing, HerdrListing, HerdrRecord, NeedsCwd};
use super::doctor::state_dir_from_config;
use crate::exit::{Failure, UNKNOWN};

/// Python's `AUTH_VARS_TO_CLEAR` (`config.py:297-300`): auth tokens the
/// orchestrator may have inherited that would otherwise shadow a worker's
/// own subscription login. Only relevant for a non-command-wrapper launch
/// (Claude always goes through [`PreparedLaunch::command`] instead); kept
/// local to this file rather than added to `mv-config`, which is out of
/// this task's write scope.
const AUTH_VARS_TO_CLEAR: &[&str] = &[
    "CLAUDE_CODE_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];

/// Where `RealDispatchStore::lock_fleet` keeps the fleet-wide dispatch
/// lock, beside the global config/state dir — Python's
/// `FLEET_LOCK_FILENAME` (`runner.py:1223`).
const FLEET_LOCK_FILENAME: &str = "dispatch.lock";

/// Bound on how long `[projects.<name>].lane_setup` may run before
/// `setup_lane` kills it and fails the dispatch — critic finding 8: this
/// used to have no bound at all, so a hung `npm ci` blocked a dispatch
/// forever with a live pane. Python has its own `LANE_SETUP_TIMEOUT_SECONDS`
/// constant (not available to read against for this task; AGENTS.md
/// restricts the frozen Python reference to tasks that explicitly permit
/// it); this value is this port's own choice, not a ported byte-parity
/// constant.
const LANE_SETUP_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a timed-out or interrupted `lane_setup`'s process group has
/// between the first signal and KILL to clean up after itself.
const LANE_SETUP_KILL_GRACE: Duration = Duration::from_secs(2);

/// How long to wait for `lane_setup`'s output pipes to close once its shell
/// is gone. Whatever the shell itself wrote is already in the pipe by then,
/// so only a process it left running can hold a pipe open past this.
const LANE_SETUP_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Poll step for the two graces above.
const LANE_SETUP_GRACE_POLL: Duration = Duration::from_millis(10);

/// Everything this command needs from the dispatch planner/runner, kept
/// narrow and local rather than reaching into `mv-engine`'s stub modules.
pub trait Engine {
    fn plan(&self, request: &Request) -> Result<Plan, EngineError>;
    fn dispatch(&self, request: &Request, plan: Plan) -> Result<Plan, EngineError>;
    /// Park `request` in the fleet dispatch queue after `plan` or
    /// `dispatch` refused it with [`EngineError::AtCapacity`] or
    /// [`EngineError::SeatsFull`]. `Ok(None)` leaves that refusal standing.
    fn enqueue(&self, _request: &Request) -> Result<Option<Queued>, EngineError> {
        Ok(None)
    }
}

/// A dispatch parked in the fleet dispatch queue (card
/// `20261208-b-b9ced6`): its minted task id and 1-based queue position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub task_id: String,
    pub position: usize,
}

/// The caller-facing request, built from the flags this lane owns:
/// `--role`, `--into`, `--from-revise`, `--input`, `--scope`, `--exclude-vendor`, `--force`,
/// `--title`, `--reviewing`, `--full`, `--column`, `--timeout`,
/// `--wait-for-seat`, `--wait-for-seat-seconds`, `--dry-run`, `--commits`,
/// `--no-queue`.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub project_path: String,
    pub task: String,
    pub role: Option<String>,
    pub into: Option<String>,
    pub from_revise: Option<String>,
    pub inputs: Vec<String>,
    pub scope: Vec<String>,
    pub exclude_vendor: Vec<String>,
    /// Repeatable, ordered `--prefer <seat>` values; overrides fleet preference.
    pub prefer: Vec<String>,
    pub reviewing: Vec<String>,
    /// Repeatable `--commits SHA`, oldest first. Only applied with exactly
    /// one `--reviewing` id; otherwise ignored after a warning.
    pub commits: Vec<String>,
    pub full: bool,
    pub column: Option<String>,
    pub timeout_seconds: f64,
    pub force: bool,
    pub title: Option<String>,
    pub wait_for_seat: bool,
    pub wait_for_seat_seconds: Option<f64>,
    /// `--wait`: block for the dispatched agent to settle with a usable
    /// result before returning, instead of reporting where to look and
    /// returning immediately — Python `cli.py:3791-3864`. Distinct from
    /// `wait_for_seat`, which blocks *before* a pane exists for a free
    /// seat; this blocks *after* dispatch, for the agent's own turn.
    pub wait: bool,
    pub dry_run: bool,
    /// `--no-reconcile`: skip the pre-admission fleet-wide convergence pass
    /// (reconcile the dispatching project's own settled-but-unrecorded
    /// tasks, reclaim every configured project's stale idle/done panes) —
    /// Python `cli.py:3539,3452-3543`.
    pub no_reconcile: bool,
    /// The global `--config PATH` override, threaded through so
    /// [`load_config`] resolves the same path every other subcommand does
    /// (`commands::mod::config_override`) instead of only ever honoring
    /// `$MULTIVERSE_CONFIG`/the default (smoke finding 2).
    pub config_override: Option<String>,
    /// `--no-queue`: refuse at fleet, project, own-queue, or seat cap as before
    /// the dispatch queue existed, even with `[queue] enabled = true`.
    pub no_queue: bool,
}

/// A planned dispatch, rendered by `--dry-run` and, once started, returned
/// again as the outcome of a real dispatch.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub role: String,
    pub seat: String,
    pub task_id: String,
    /// The full `--dry-run` report, pre-rendered by [`RealEngine::plan`]
    /// (or a fake, in tests) — `run` prints it verbatim rather than
    /// re-deriving a summary from `role`/`seat`/`task_id`.
    pub dry_run_report: String,
    /// Set when `render_card` surfaced a runner refusal on the `--dry-run`
    /// preview (such as malformed `accounts.<name>.command` quoting), so
    /// [`run`] returns the same [`EngineError::Refused`] -> [`Failure::Operation`]
    /// failure after printing the preview instead of exiting 0 (card
    /// `20261207-b-942d0e`). `None` for READY and UNRESOLVED previews.
    pub dry_run_refusal: Option<String>,
    /// "reconciled"/"reclaimed"/"superseded"/"lease-expired" lines from the
    /// pre-admission fleet convergence pass, pre-formatted (each already
    /// starts with its own two-space indent) and printed before the
    /// `Dispatched …` announcement — Python `cli.py:3547-3692`. Always
    /// empty under `--no-reconcile` or for a council seat.
    pub pre_dispatch_notes: Vec<String>,
    /// A writer's worktree path, set only by a real (non-dry-run)
    /// [`RealEngine::dispatch`] — `None` for the `--dry-run` preview and
    /// for a read-only role, which has no lane. Python `cli.py:3776-3780`
    /// prints this and `branch` unconditionally, not only under `--wait`.
    pub worktree: Option<String>,
    pub branch: Option<String>,
    /// Backlog ids the goal named and this dispatch linked/failed to link —
    /// Python's `_record_dispatch_backlog_links` (`cli.py:14118-14144`),
    /// called only at a real dispatch. Always empty on the `--dry-run`
    /// preview, which creates nothing to link.
    pub linked_backlog: Vec<String>,
    pub backlog_link_failures: Vec<(String, String)>,
    /// The selected account's vendor and model, for the `Dispatched … (harness/model)`
    /// announcement — Python `cli.py:3759-3764`. Unused (empty) on the
    /// `--dry-run` preview, which prints `dry_run_report` instead.
    pub harness: String,
    pub model: String,
    /// The pane's working directory: a writer's own lane, or the shared
    /// checkout for a read-only role — Python's `card.cwd`, printed as
    /// `Dispatched … in {cwd}`.
    pub cwd: String,
    /// The started agent's name and the pane it runs in — Python's
    /// `live.card.agent`/`live.pane_id` (`cli.py:3764`).
    pub agent: String,
    pub pane: String,
    /// Where the task's `status` file lives, printed only when `--wait`
    /// was not given — Python's `paths_in(card, ...).status`
    /// (`cli.py:3780-3781`).
    pub status_path: String,
    /// Set only when `--wait` was given and a real dispatch started: the
    /// settled turn's own terminal status, or the reason there is none when
    /// the agent never left a usable `status`/`result.md` pair — Python's
    /// `live.status is None` branch (`cli.py:3793-3806`). `result_path` is
    /// always the path `result.md` would be at, named in the "no status"
    /// message either way.
    pub wait_outcome: Option<WaitOutcome>,
    /// True once this dispatch invocation has already warned on stderr that
    /// `grant-state.json` is unreadable, so [`RealEngine::dispatch`] and
    /// [`RealDispatchStore::recheck_admission`] do not print a duplicate
    /// warning after [`RealEngine::plan`].
    pub grant_state_warned: bool,
    /// Seconds [`RealEngine::plan`] slept under `--wait-for-seat`, so
    /// [`RealEngine::dispatch`] waits only for what is left of the budget
    /// (card `20261225-b-fa2b4b`).
    pub waited: f64,
    /// Whether `plan` already ran the write-path usage-provider refresh for
    /// this invocation so `dispatch` avoids repeating it when `min_interval_s`
    /// is 0.
    pub refreshed_usage_providers: bool,
}

/// What a `--wait`-settled dispatch learned about the agent's turn: its
/// terminal status (or lack of one), any scope violations or requested
/// revisions, and — for a writer — its lane's handback state. Carried on
/// [`Plan::wait_outcome`], set only when `--wait` was given and a real
/// dispatch started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitOutcome {
    /// The agent's own status, or why the wait has none to report.
    pub status: Result<mv_state::tasks::TaskStatus, runner::NoStatusReason>,
    /// Raw Herdr `agent_status` at settle — Python's `live.settled.state`
    /// (`cli.py:3792`). `None` when `wait_for_result` timed out before a
    /// settled snapshot. Both fields, because they answer different
    /// questions and can disagree: `settled_state` is what Herdr saw,
    /// `status` is what the agent wrote.
    pub settled_state: Option<AgentState>,
    pub result_path: String,
    pub status_path: String,
    /// Q15: what a read-only role changed in the shared checkout during its
    /// turn, that it should not have — always empty for a writer, which has
    /// its own worktree instead. Python `runner.py:1104-1131`.
    pub scope_violations: Vec<String>,
    /// Q21: artifacts this task's own `revise` file asks someone to
    /// change — Python's `read_revisions` (`runner.py:1136-1153`). Always
    /// empty when the task wrote nothing there, which is the normal case.
    pub revisions: Vec<String>,
    /// A writer's own lane: its porcelain status (`Some("")` clean, `Some`
    /// non-empty dirty, `None` unreadable) and the handback instructions —
    /// Python's `worktrees.uncommitted_changes`/`handback`
    /// (`worktrees.py:2022-2109`). `None` for a read-only role, which has
    /// no lane of its own.
    pub lane_handback: Option<LaneHandback>,
}

/// A writer's own lane, reported only once `--wait` has settled —
/// `dirty` is the lane's own porcelain status (`None` when git could not
/// be read, never read as clean), `handback` is Python's own `handback`
/// instruction lines (`worktrees.py:2022-2070`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneHandback {
    pub dirty: Option<String>,
    pub handback: Vec<String>,
}

// `Unimplemented` only ever returns `Refused`; the rest of this surface is
// real but unreachable until a real `Engine` lands, same as `exit::Failure`.
/// Every way planning or dispatch can refuse, already classified by which
/// exit code [`to_failure`] maps it to — see each variant's own doc.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// The fleet halt is active and `--force` was not given. Carries the
    /// full refusal line (`DispatchError::FleetHaltActive`'s `Display`) so
    /// `run` can recognize this specific refusal and skip the warnings
    /// Python never reaches once it has already exited on the halt check
    /// (`cli.py:3277-3283`, before `planner.plan` or either warning print).
    FleetHalted(String),
    /// This project has a lifecycle halt; never bypassed by `--force`.
    ProjectHalted(String),
    /// The project is quota-parked (`quota-pending`/`quota-wrapped`) and
    /// `--force` was not given. Same short-circuit as [`Self::FleetHalted`]:
    /// skip the commits/critic warnings and exit 1 with the named reason.
    QuotaParked(String),
    /// Project/config could not be resolved — `EXIT_NEEDS_CONFIG`, prefixed
    /// with "config error:" (a malformed/missing `config.toml`, not a
    /// refusal whose wording already stands on its own).
    ProjectResolution(String),
    /// `EXIT_NEEDS_CONFIG`, with no prefix added: project-path resolution,
    /// an unconfigured chain, or a `ChainExhaustedError` whose message is
    /// already complete on its own.
    NeedsConfig(String),
    /// Everything else planning or the runner can refuse — `EXIT_ERROR`:
    /// unresolved placeholders, invalid role/selection, exhausted chains,
    /// a missing Claude wrapper, an unsafe `--into`, an invalid reviewer
    /// target, or a runner-side dispatch failure.
    Refused(String),
    /// `role` exists but phase 1 never dispatches it as a task — only
    /// `council` today. Python's `RoleNotImplementedError`
    /// (`roles.py:275-306`), mapped the same way: `EXIT_ERROR`, not
    /// `EXIT_NEEDS_CONFIG` — the role is spelled correctly, it is simply
    /// not a thing `dispatch` can start.
    RoleNotImplemented(String),
    /// A fleet, project, or own-queue cap refusal of a dispatch the fleet
    /// dispatch queue may park instead (`[queue] enabled`, a real
    /// dispatch, no `--wait-for-seat` and no `--no-queue` —
    /// [`mv_engine::queue::EnqueueGate`]). Wraps the refusal, unchanged,
    /// that stands when the dispatch is not parked; never raised for any
    /// other dispatch, so today's refusals keep their variant and exit.
    AtCapacity(Box<EngineError>),
    /// The seat-level form of [`Self::AtCapacity`], raised under the same
    /// conditions: the chain is exhausted, and `seats` are the ones at their
    /// open-agent cap or quota ceiling
    /// ([`mv_engine::queue::seats_to_wait_for`]). `causes` names every
    /// skipped seat's cause on one line, the ticket's first LAST SKIP.
    SeatsFull {
        refusal: Box<EngineError>,
        seats: Vec<String>,
        causes: String,
    },
    /// An explicit preference names a configured seat outside this role's chain.
    InvalidPreference(String),
}

/// The refusal text any [`EngineError`] carries.
fn engine_error_text(error: EngineError) -> String {
    match error {
        EngineError::FleetHalted(text)
        | EngineError::ProjectHalted(text)
        | EngineError::QuotaParked(text)
        | EngineError::ProjectResolution(text)
        | EngineError::NeedsConfig(text)
        | EngineError::Refused(text)
        | EngineError::RoleNotImplemented(text)
        | EngineError::InvalidPreference(text) => text,
        EngineError::AtCapacity(refusal) | EngineError::SeatsFull { refusal, .. } => {
            engine_error_text(*refusal)
        }
    }
}

fn to_failure(error: EngineError) -> Failure {
    match error {
        EngineError::FleetHalted(message) | EngineError::QuotaParked(message) => {
            Failure::Operation(message)
        }
        EngineError::ProjectResolution(message) => Failure::Config(message),
        EngineError::NeedsConfig(message) | EngineError::ProjectHalted(message) => {
            Failure::AccountSelection(message)
        }
        EngineError::InvalidPreference(message) => {
            eprintln!("{message}");
            Failure::Reported(2)
        }
        EngineError::Refused(message) => Failure::Operation(message),
        EngineError::RoleNotImplemented(message) => Failure::RoleNotImplemented(message),
        EngineError::AtCapacity(refusal) | EngineError::SeatsFull { refusal, .. } => {
            to_failure(*refusal)
        }
    }
}

fn commits_warning(commits: &[String], reviewing: &[String]) -> Option<String> {
    if commits.is_empty() || reviewing.len() == 1 {
        None
    } else {
        Some(format!(
            "warning: --commits only applies with exactly one --reviewing id ({} given) — ignored.",
            reviewing.len()
        ))
    }
}

/// Python `cli.py:3361-3368`: Critic without `--reviewing`/`--exclude-vendor`
/// still plans (and then refuses), but the missing author-vendor is made
/// visible first. Found via `conformance/diff_fuzz.py` seed 9000.
fn critic_vendor_warning(
    role: Option<&str>,
    reviewing: &[String],
    exclude_vendor: &[String],
) -> Option<String> {
    let role = role?;
    if role != "critic" && role != "reviewer" {
        return None;
    }
    if !reviewing.is_empty() || !exclude_vendor.is_empty() {
        return None;
    }
    Some(
        "warning: dispatching Critic without --reviewing or --exclude-vendor — no author vendor was supplied, so vendor exclusion is not applied and review may land on the author's own vendor.".to_owned(),
    )
}

/// Basenames cited as `` `.multiverse/input/<name>` `` in `text` — Python's
/// `_cited_inputs`/`_CITED_INPUT_RE` (`cli.py:310-325`). Only a path inside a
/// single Markdown code span counts, same as Python: a bare mention
/// explaining the mechanism (this file's own doc comments, or a brief
/// describing the trap) must not trip the refusal. `name` may not contain a
/// further `/` or whitespace, mirroring the flat, basename-keyed
/// `.multiverse/input/` layout `--input` actually copies into.
fn cited_inputs(text: &str) -> Vec<String> {
    const PREFIX: &str = "`.multiverse/input/";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(PREFIX) {
        let after_prefix = &rest[start + PREFIX.len()..];
        let Some(end) = after_prefix.find('`') else {
            break;
        };
        let name = &after_prefix[..end];
        if !name.is_empty() && !name.contains(['/', ' ', '\t', '\n', '\r']) {
            out.push(name.to_string());
        }
        rest = &after_prefix[end + 1..];
    }
    out
}

/// Refuses a brief that cites `` `.multiverse/input/<name>` `` with nothing
/// that will actually land there — Python's `CitedInputMissingError`/
/// `_check_cited_inputs` (`cli.py:295-381`, backlog card `20260914-b-811e56`:
/// three real dispatches cited such a path with nothing behind it). Called
/// before anything is created, same as Python's placement ahead of
/// `DispatchPlanner.plan`.
///
/// A writing role gets its own worktree, and only the basenames actually
/// passed to `--input` land inside it — `inputs` here are those raw
/// `--input` values, not yet validated to exist (that happens separately,
/// in [`render_card`]/[`RealDispatchStore::prepare`]); a cited name not
/// among their basenames is "cited but not staged" regardless. A read-only
/// role has no worktree and runs in the shared checkout at `project_root`
/// directly; a cited name is only good there if a file with that basename
/// already exists on disk under `project_root/.multiverse/input/`.
fn check_cited_inputs(
    task: &str,
    role_display: &str,
    project_root: &Path,
    write_scope: &str,
    inputs: &[String],
) -> Result<(), EngineError> {
    let cited = cited_inputs(task);
    if cited.is_empty() {
        return Ok(());
    }
    if write_scope != "none" {
        let staged: BTreeSet<&str> = inputs
            .iter()
            .filter_map(|raw| Path::new(raw).file_name().and_then(|n| n.to_str()))
            .collect();
        for name in &cited {
            if !staged.contains(name.as_str()) {
                let staged_list = if staged.is_empty() {
                    "none".to_string()
                } else {
                    staged.iter().copied().collect::<Vec<_>>().join(", ")
                };
                return Err(EngineError::Refused(format!(
                    "the brief cites `.multiverse/input/{name}`, but no --input landed at that basename (staged: {staged_list}). --input copies under the source file's own basename — pass --input <a path ending in {name}>, or drop the citation."
                )));
            }
        }
    } else {
        let shared_dir = project_root.join(".multiverse").join("input");
        for name in &cited {
            let candidate = shared_dir.join(name);
            if !candidate.is_file() {
                return Err(EngineError::Refused(format!(
                    "the brief cites `.multiverse/input/{name}`, but {role_display} is read-only and runs in the shared checkout at {} — {} does not exist there. A file staged into a writing role's own worktree is invisible to a read-only role; put the file at that path in the shared checkout instead, or drop the citation.",
                    project_root.display(),
                    candidate.display()
                )));
            }
        }
    }
    Ok(())
}

/// `--input` is accepted for readers as read-in-place pointers in the brief.
/// `--scope` is rendered only in a writer's brief (`Brief.render`'s `## Write
/// scope` section), so warn that the paths named never reach a reader.
/// Returns the warning text
/// rather than printing it, so the caller ([`RealEngine::plan`]) can print
/// it exactly once even though [`RealEngine::resolve_with`] itself runs twice on
/// a real (non-dry-run) dispatch.
fn check_read_only_flags(
    request: &Request,
    role_display: &str,
    write_scope: &str,
) -> Result<Option<String>, EngineError> {
    if write_scope != "none" {
        return Ok(None);
    }
    if request.scope.is_empty() {
        return Ok(None);
    }
    let noun = if request.scope.len() == 1 {
        "this path"
    } else {
        "these paths"
    };
    Ok(Some(format!(
        "warning: --scope is for a writing role; {role_display} is read-only, so its brief never renders a Write scope section and {noun} will not reach the agent. Drop --scope, or dispatch a writing role."
    )))
}

/// Card `20261219-b-888291`: a lane sees only its own worktree, so a brief
/// citing another task's id ("see scout task `<id>`'s findings") used to
/// leave the worker unable to read that task's `result.md`. Dispatch now
/// snapshots each cited result into the new task's own directory. These
/// caps bound what one brief can pull in.
const CITED_RESULT_MAX_BYTES: u64 = 256 * 1024;
const CITED_RESULT_MAX_FILES: usize = 8;
const CITED_RESULTS_HEADING: &str = "## Cited task results (read-only copies)";

/// Length of the task id at the start of `bytes`, if one is there:
/// `YYYYMMDD-<role>-<6hex>` with an optional `-N` suffix, where `<role>` is
/// lowercase ASCII letters so a history-era role name still matches. The
/// id must end at a non-word byte; a `-` followed by a non-digit ends it
/// too, so "`<id>-findings`" still cites `<id>`.
fn task_id_at(bytes: &[u8]) -> Option<usize> {
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if bytes.len() < 8 || !bytes[..8].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut i = 8;
    if bytes.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    let role_start = i;
    while bytes.get(i).is_some_and(u8::is_ascii_lowercase) {
        i += 1;
    }
    if i == role_start || bytes.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    let digest = bytes.get(i..i + 6)?;
    if !digest
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return None;
    }
    i += 6;
    if bytes.get(i) == Some(&b'-') {
        let mut end = i + 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end > i + 1 && !bytes.get(end).copied().is_some_and(is_word) {
            return Some(end);
        }
    }
    (!bytes.get(i).copied().is_some_and(is_word)).then_some(i)
}

/// Task ids `text` cites, first mention first, each once. A backlog item id
/// (`YYYYMMDD-b-<6hex>`, the same shape with role `b`) is a card, not a
/// task, and `own` (the new task's own ids) is never its own citation.
fn cited_task_ids(text: &str, own: &[&str]) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let starts_word = i == 0 || {
            let before = bytes[i - 1];
            !(before.is_ascii_alphanumeric() || before == b'_' || before == b'-')
        };
        if starts_word {
            if let Some(len) = task_id_at(&bytes[i..]) {
                // Every matched byte is ASCII, so both ends are char boundaries.
                let id = &text[i..i + len];
                if id.split('-').nth(1) != Some("b")
                    && mv_state::paths::is_valid_task_id(id)
                    && !own.contains(&id)
                    && !out.iter().any(|seen| seen == id)
                {
                    out.push(id.to_string());
                }
                i += len;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// What dispatch did with one cited task id.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CitedOutcome {
    /// `bytes` is the snapshot to write — the first
    /// [`CITED_RESULT_MAX_BYTES`] of a `size`-byte original, plus a trailing
    /// note when truncated. `origin` names where it was found.
    Copied {
        origin: String,
        bytes: Vec<u8>,
        size: u64,
    },
    NotFound,
    Refused(&'static str),
    /// Found, but [`CITED_RESULT_MAX_FILES`] copies were already taken.
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CitedResult {
    id: String,
    outcome: CitedOutcome,
}

impl CitedResult {
    fn copy_name(&self) -> String {
        format!("{}.result.md", self.id)
    }
}

/// `<cwd>`-relative directory a task's cited copies land in: inside its own
/// gitignored task directory, never committed.
fn cited_dir_relative(task_id: &str) -> PathBuf {
    Path::new(".multiverse/tasks").join(task_id).join("cited")
}

/// Where `id`'s `result.md` would be: the main checkout's
/// `.multiverse/tasks/<id>/` first, then every lane worktree's own
/// `.multiverse/tasks/<id>/`, lanes in name order. The first candidate
/// that exists at all (even as a symlink) decides, so a refused copy never
/// silently falls through to a different file.
fn locate_cited_result(
    project_root: &Path,
    lanes: &[String],
    id: &str,
) -> Option<(String, PathBuf)> {
    let main = project_root
        .join(".multiverse/tasks")
        .join(id)
        .join("result.md");
    std::iter::once(("the main checkout".to_string(), main))
        .chain(lanes.iter().map(|lane| {
            (
                format!("lane `{lane}`"),
                project_root
                    .join(".multiverse/worktrees")
                    .join(lane)
                    .join(".multiverse/tasks")
                    .join(id)
                    .join("result.md"),
            )
        }))
        .find(|(_, path)| std::fs::symlink_metadata(path).is_ok())
}

/// Read at most [`CITED_RESULT_MAX_BYTES`] of `path`, refusing anything
/// that resolves outside `root` (the canonical project root) or to a file
/// not itself named `result.md`. The resolved path is opened without
/// following a final symlink or blocking on a FIFO, and checked as a
/// regular file through that same descriptor.
fn read_cited_result(root: &Path, path: &Path) -> Result<(Vec<u8>, u64), &'static str> {
    use rustix::fs::{open, Mode, OFlags};
    let canonical = path
        .canonicalize()
        .map_err(|_| "its result.md is a link that does not resolve")?;
    if !canonical.starts_with(root) {
        return Err("its result.md resolves outside this project");
    }
    if canonical.file_name() != Some(std::ffi::OsStr::new("result.md")) {
        return Err("its result.md links to a file that is not a result.md");
    }
    let fd = open(
        &canonical,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| "its result.md could not be opened")?;
    let file = std::fs::File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|_| "its result.md could not be read")?;
    if !metadata.is_file() {
        return Err("its result.md is not a regular file");
    }
    let mut bytes = Vec::new();
    file.take(CITED_RESULT_MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| "its result.md could not be read")?;
    let size = metadata.len().max(bytes.len() as u64);
    Ok((bytes, size))
}

/// Resolve and snapshot every cited id. Reads only: nothing is written, so
/// `--dry-run` shares this with a real launch.
fn resolve_cited_results(project_root: &Path, ids: &[String]) -> Vec<CitedResult> {
    if ids.is_empty() {
        return Vec::new();
    }
    let root = project_root.canonicalize().ok();
    let mut lanes: Vec<String> = std::fs::read_dir(project_root.join(".multiverse/worktrees"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| mv_core::id::is_valid_identifier(name))
                .collect()
        })
        .unwrap_or_default();
    lanes.sort();
    let mut copied = 0;
    ids.iter()
        .map(|id| {
            let outcome = match (root.as_deref(), locate_cited_result(project_root, &lanes, id)) {
                (Some(root), Some((origin, path))) => {
                    if copied >= CITED_RESULT_MAX_FILES {
                        CitedOutcome::Skipped
                    } else {
                        match read_cited_result(root, &path) {
                            Ok((mut bytes, size)) => {
                                copied += 1;
                                if size > CITED_RESULT_MAX_BYTES {
                                    bytes.extend_from_slice(
                                        format!(
                                            "\n\n[multiverse dispatch: truncated — this copy holds the first {CITED_RESULT_MAX_BYTES} of {size} bytes of {id}'s result.md]\n"
                                        )
                                        .as_bytes(),
                                    );
                                }
                                CitedOutcome::Copied {
                                    origin,
                                    bytes,
                                    size,
                                }
                            }
                            Err(reason) => CitedOutcome::Refused(reason),
                        }
                    }
                }
                _ => CitedOutcome::NotFound,
            };
            CitedResult {
                id: id.clone(),
                outcome,
            }
        })
        .collect()
}

/// The brief's "Cited task results" section, or `None` when the goal cites
/// no task id. Paths are relative to the lane root, like `--input` copies.
fn cited_results_section(task_id: &str, cited: &[CitedResult]) -> Option<String> {
    if cited.is_empty() {
        return None;
    }
    let dir = cited_dir_relative(task_id);
    let mut lines = vec![
        CITED_RESULTS_HEADING.to_string(),
        "This brief cites the task ids below. Each one's result.md found in this project was \
         copied, as it stood at launch, into this task's own directory, because the originals \
         live outside this lane. The copies are read-only and gitignored: read them, and never \
         edit or commit them."
            .to_string(),
    ];
    for entry in cited {
        lines.push(match &entry.outcome {
            CitedOutcome::Copied { origin, size, .. } => {
                let mut line = format!(
                    "- `{}` — {}'s result.md, from {origin}",
                    dir.join(entry.copy_name()).display(),
                    entry.id
                );
                if *size > CITED_RESULT_MAX_BYTES {
                    line.push_str(&format!(
                        "; truncated to its first {CITED_RESULT_MAX_BYTES} of {size} bytes"
                    ));
                }
                line
            }
            CitedOutcome::NotFound => format!(
                "- {} — not found: no result.md under this project's main checkout or lane worktrees",
                entry.id
            ),
            CitedOutcome::Refused(reason) => format!("- {} — not copied: {reason}", entry.id),
            CitedOutcome::Skipped => format!(
                "- {} — skipped: only the first {CITED_RESULT_MAX_FILES} cited results are copied",
                entry.id
            ),
        });
    }
    Some(lines.join("\n"))
}

/// `brief` with `section` placed after its "Context already established"
/// block, ahead of `## Write scope`. Searching from the context heading
/// keeps an earlier, unescaped review-scope section out of the match; the
/// goal and context items are escaped by the brief renderer, so neither can
/// forge the heading.
fn splice_cited_results(brief: &str, section: &str) -> String {
    const ANCHOR: &str = "\n\n## Write scope\n";
    let from = brief
        .find("\n## Context already established\n")
        .unwrap_or(0);
    match brief[from..].find(ANCHOR) {
        Some(at) => {
            let at = from + at;
            format!("{}\n\n{section}{}", &brief[..at], &brief[at..])
        }
        None => format!("{}\n\n{section}\n", brief.trim_end()),
    }
}

/// Write each copied snapshot into `task_dir/cited/`, mode 0400: the task
/// directory is already owner-only (0700), so group/other read bits would
/// add nothing, and dropping the owner's write bit is what marks the copy
/// read-only. Runs once `runner::write_brief` has created `task_dir`, which
/// it requires to be fresh.
fn write_cited_copies(task_dir: &Path, cited: &[CitedResult]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if !cited
        .iter()
        .any(|c| matches!(c.outcome, CitedOutcome::Copied { .. }))
    {
        return Ok(());
    }
    let dir = task_dir.join("cited");
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    for entry in cited {
        let CitedOutcome::Copied { bytes, .. } = &entry.outcome else {
            continue;
        };
        let path = dir.join(entry.copy_name());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .mode(0o400)
            .open(&path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))?;
    }
    std::fs::File::open(&dir)?.sync_all()
}

/// The one shape a minted backlog item id ever has (`backlog._mint_item_id`
/// / `cli.py:14047-14055`'s own `_ITEM_ID_SHAPE_RE`): an 8-digit date,
/// `-b-`, six lowercase hex digits.
fn is_backlog_item_id_shape(s: &str) -> bool {
    // Indexed as bytes throughout, never sliced as `str`, so an input with
    // multi-byte characters can never land this on a non-char-boundary split.
    let bytes = s.as_bytes();
    bytes.len() == 17
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && &bytes[8..11] == b"-b-"
        && bytes[11..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// Backlog ids `goal` names — Python's `_ITEM_ID_SHAPE_RE.findall(goal)`
/// (`cli.py:14123`). That regex is compiled **without** `re.MULTILINE`, so
/// `^`/`$` anchor to the start/end of the whole string (allowing at most one
/// trailing newline), not to any embedded line — against free-form goal
/// prose, `findall` therefore only ever matches when the *entire* goal is a
/// single backlog id, never when one is merely mentioned inside it.
/// Confirmed directly against the frozen reference rather than assumed, and
/// ported as this exact quirk rather than the more generally useful "find
/// any id anywhere in the text": this task's charter is behavioral parity,
/// not improving on it.
fn item_id_candidates(goal: &str) -> Vec<String> {
    let trimmed = goal.strip_suffix('\n').unwrap_or(goal);
    if is_backlog_item_id_shape(trimmed) {
        vec![trimmed.to_string()]
    } else {
        Vec::new()
    }
}

/// Links every known backlog id named in a dispatch brief's goal — Python's
/// `_record_dispatch_backlog_links` (`cli.py:14118-14144`). Called only at a
/// real (non-dry-run) dispatch, after the agent has actually started
/// (mirroring `record_reviewed`'s own "only once a slot is granted" rule —
/// a dry-run preview creates nothing to link).
fn record_dispatch_backlog_links(
    project_root: &Path,
    goal: &str,
    task_id: &str,
) -> (Vec<String>, Vec<(String, String)>) {
    let candidates = item_id_candidates(goal);
    if candidates.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let items = match mv_state::backlog::read_items_checked(project_root, false) {
        Ok(items) => items,
        Err(error) => {
            return (
                Vec::new(),
                candidates
                    .into_iter()
                    .map(|id| (id, error.to_string()))
                    .collect(),
            )
        }
    };
    let known: HashSet<&str> = items.iter().map(|item| item.item.as_str()).collect();
    let mut linked = Vec::new();
    let mut failures = Vec::new();
    for item_id in candidates {
        if !known.contains(item_id.as_str()) {
            continue;
        }
        match mv_state::backlog::link_task(project_root, &item_id, task_id, None) {
            Ok(true) => linked.push(item_id),
            Ok(false) => {}
            Err(error) => failures.push((item_id, error.to_string())),
        }
    }
    (linked, failures)
}

/// The one wording for a backlog link that failed, shared by a live dispatch
/// and a queue drain.
fn backlog_link_failure(item_id: &str, failure: &str) -> String {
    format!("backlog {item_id} link failed ({failure}); follow-up remains")
}

/// [`record_dispatch_backlog_links`] for a drained ticket. A drain has no
/// [`Plan`] to carry failures in, so each goes to `warn`.
fn record_drained_backlog_links(
    project_root: &Path,
    goal: &str,
    task_id: &str,
    mut warn: impl FnMut(&str),
) {
    let (_, failures) = record_dispatch_backlog_links(project_root, goal, task_id);
    for (item_id, failure) in &failures {
        warn(&format!(
            "warning: dispatch queue: {task_id}: {}",
            backlog_link_failure(item_id, failure)
        ));
    }
}

/// What `git status --porcelain` says about `root`, as a set of lines — port
/// of Python's `worktrees.tree_state` (`worktrees.py:2658-2675`). `None`
/// when git cannot answer (not a repository, or unreadable), which the
/// caller must treat as "could not tell", never as "nothing changed" —
/// reading it as clean would report every read-only dispatch into an
/// unreadable tree as well-behaved. A small, self-contained duplicate of
/// Python's plumbing (a single `git status --porcelain` call, nothing
/// lane-specific) rather than a new `mv-state::worktrees` export, the same
/// choice `mv_engine::lane_diff` already made for its own minimal git
/// reads — see that module's doc comment. A git still running at the quick
/// deadline is one that cannot answer.
fn tree_state(root: &Path) -> Option<HashSet<String>> {
    let mut command = proc::git_command();
    command.arg("-C").arg(root).args(["status", "--porcelain"]);
    let limits = Limits::git(mv_state::worktrees::quick_git_timeout());
    let output = proc::run_bounded(&mut command, None, limits)
        .ok()?
        .finished()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// What a read-only role changed that it should not have (Q15) — Python's
/// `runner.scope_violations` (`runner.py:1104-1131`). Reported, not
/// prevented: a before/after `tree_state` diff works identically across
/// every vendor and cannot wrongly block real work, at the cost of only
/// catching the violation after the fact. `None` on either side (an
/// unreadable tree) yields nothing rather than a false all-clear.
fn scope_violations(
    write_scope: &str,
    before: Option<&HashSet<String>>,
    after: Option<&HashSet<String>>,
) -> Vec<String> {
    if write_scope != "none" {
        return Vec::new();
    }
    let (Some(before), Some(after)) = (before, after) else {
        return Vec::new();
    };
    let mut violations: Vec<String> = after.difference(before).cloned().collect();
    violations.sort();
    violations
}

/// Q21: artifacts `task_dir`'s own `revise` file asks someone to change —
/// Python's `read_revisions` (`runner.py:1136-1153`). Absence is the
/// normal case (empty, not an error); blank lines are dropped and the
/// agent's own order is kept. Nothing here validates that a named path
/// exists — the agent names what it read, possibly in a lane this
/// dispatch cannot see, and inventing a check that rejected those would
/// silently drop exactly the findings worth keeping.
/// Scout-gaps #27: whether a just-started dispatch should advance the
/// diff-scope "last reviewed" marker — Python's own gate
/// (`runner.py:2706-2712`): a Critic, dispatched `--reviewing` at least one
/// lane, under `[review_policy] scope = "diff"`. A `full`-scope policy (or
/// any other role) has nothing to mark — the next round would always see
/// the whole history anyway.
fn should_record_reviewed(role: Role, reviewing: &[String], review_scope: &str) -> bool {
    role == Role::Critic && !reviewing.is_empty() && review_scope == "diff"
}

fn read_revisions(task_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(task_dir.join("revise")) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn many(args: &ArgMatches, name: &str) -> Vec<String> {
    args.get_many::<String>(name)
        .map(|values| values.map(String::from).collect())
        .unwrap_or_default()
}

fn one(args: &ArgMatches, name: &str) -> Option<String> {
    args.get_one::<String>(name).cloned()
}

fn request_from(args: &ArgMatches) -> Request {
    Request {
        project_path: one(args, "path").unwrap_or_default(),
        task: one(args, "task").unwrap_or_default(),
        role: one(args, "role"),
        into: one(args, "into"),
        from_revise: one(args, "from-revise"),
        inputs: many(args, "input"),
        scope: many(args, "scope"),
        exclude_vendor: many(args, "exclude-vendor"),
        prefer: many(args, "prefer"),
        reviewing: many(args, "reviewing"),
        commits: many(args, "commits"),
        full: args.get_flag("full"),
        column: one(args, "column"),
        timeout_seconds: one(args, "timeout")
            .and_then(|s| s.parse().ok())
            .unwrap_or(900.0),
        force: args.get_flag("force"),
        title: one(args, "title"),
        wait_for_seat: args.get_flag("wait-for-seat"),
        wait_for_seat_seconds: one(args, "wait-for-seat-seconds")
            .and_then(|raw| raw.parse::<f64>().ok()),
        wait: args.get_flag("wait"),
        dry_run: args.get_flag("dry-run"),
        no_reconcile: args.get_flag("no-reconcile"),
        config_override: one(args, "config"),
        no_queue: args.get_flag("no-queue"),
    }
}

/// Usage-error text when the positional brief is empty or whitespace-only.
/// Printed to stderr; the process then exits 2 with no dispatch artifacts.
const EMPTY_BRIEF: &str = "dispatch: the brief is empty; nothing was dispatched";

/// Refuse a missing or whitespace-only positional brief before planning,
/// claiming a seat, enqueueing, or creating a worktree. `--from-revise`
/// supplies the goal from the source task's `brief.md`, so its absent
/// positional is expected.
fn refuse_empty_brief(request: &Request) -> Result<(), Failure> {
    if request.from_revise.is_some() {
        return Ok(());
    }
    if request.task.trim().is_empty() {
        eprintln!("{EMPTY_BRIEF}");
        return Err(Failure::Reported(UNKNOWN));
    }
    Ok(())
}

/// Run `dispatch` against any [`Engine`]. `commands::run`'s `dispatch` match
/// arm calls [`run_default`], which binds [`RealEngine`].
pub fn run(args: &ArgMatches, engine: &dyn Engine, out: &mut dyn Write) -> Result<(), Failure> {
    let request = request_from(args);
    refuse_empty_brief(&request)?;
    let dry_run = request.dry_run;
    let planned = engine.plan(&request);
    // Python checks the fleet halt first and exits immediately
    // (`cli.py:3277-3283`), before either warning below is ever printed —
    // reaching them at all already means this dispatch was not halted.
    // `commands::dispatch::EngineError::FleetHalted` carries that same
    // refusal, so a halted fleet short-circuits here too, with neither
    // warning printed first (conformance seeds 50017/50021/50022/60026
    // caught the warning leaking ahead of the refusal).
    if let Err(
        EngineError::FleetHalted(_) | EngineError::ProjectHalted(_) | EngineError::QuotaParked(_),
    ) = &planned
    {
        return Err(to_failure(planned.unwrap_err()));
    }
    if let Some(message) = commits_warning(&request.commits, &request.reviewing) {
        eprintln!("{message}");
    }
    if let Some(message) = critic_vendor_warning(
        request.role.as_deref(),
        &request.reviewing,
        &request.exclude_vendor,
    ) {
        eprintln!("{message}");
    }
    let plan = match planned {
        Err(EngineError::AtCapacity(refusal) | EngineError::SeatsFull { refusal, .. }) => {
            return enqueue_or_refuse(engine, &request, *refusal, out)
        }
        planned => planned.map_err(to_failure)?,
    };
    if dry_run {
        // `render_card`'s own report already ends in a single `\n`; Python's
        // `print(render_dry_run(...))` adds a second one on top of its own
        // trailing blank line, so the dry-run card always ends with a blank
        // line on screen (conformance seeds 9001-9004).
        let _ = writeln!(out, "{}", plan.dry_run_report);
        if let Some(reason) = plan.dry_run_refusal {
            return Err(to_failure(EngineError::Refused(reason)));
        }
        return Ok(());
    }
    let outcome = match engine.dispatch(&request, plan) {
        Err(EngineError::AtCapacity(refusal) | EngineError::SeatsFull { refusal, .. }) => {
            return enqueue_or_refuse(engine, &request, *refusal, out)
        }
        outcome => outcome.map_err(to_failure)?,
    };
    // Python `cli.py:3547-3692`: the pre-admission convergence pass runs,
    // and prints, before `_run_dispatch`'s own announcement.
    for note in &outcome.pre_dispatch_notes {
        let _ = writeln!(out, "{note}");
    }
    // Python `cli.py:3759-3764`: announced only once the runner granted a
    // slot. A refused dispatch never reaches here, so this never shows a
    // task-shaped line with no pane behind it.
    let _ = writeln!(
        out,
        "Dispatched {} on {} ({}/{}) in {}",
        outcome.role, outcome.seat, outcome.harness, outcome.model, outcome.cwd
    );
    let _ = writeln!(out, "  agent {} in pane {}", outcome.agent, outcome.pane);
    // Python `cli.py:3759-3764`: linked only once the runner granted a slot,
    // printed right after the dispatch announcement.
    for item_id in &outcome.linked_backlog {
        let _ = writeln!(
            out,
            "  backlog {item_id} linked to task {}",
            outcome.task_id
        );
    }
    for (item_id, failure) in &outcome.backlog_link_failures {
        let _ = writeln!(out, "  {}", backlog_link_failure(item_id, failure));
    }
    // Python `cli.py:3778-3780`: printed unconditionally, not only under
    // `--wait` — a writer's output that nobody can find is the same as no
    // output.
    if let (Some(worktree), Some(branch)) = (&outcome.worktree, &outcome.branch) {
        let _ = writeln!(out, "  worktree {worktree}");
        let _ = writeln!(out, "  branch   {branch}");
    }
    if outcome.wait_outcome.is_none() {
        // Python `cli.py:3781-3785`: the prompt has landed and the agent is
        // running; real work takes 30-70 minutes, and blocking here gains
        // nothing the card, worktree and brief did not already give the
        // caller. Report where to look instead of waiting to see what
        // happens.
        let _ = writeln!(out, "  task {}", outcome.task_id);
        let _ = writeln!(out, "  status file {}", outcome.status_path);
        return Ok(());
    }
    // Python `cli.py:3791-3864`: only entered under `--wait`. Everything
    // this prints goes to `out`, same as Python's own `print(..., file=out)`
    // calls here — a non-DONE/no-status outcome is reported the same way
    // `Failure::Reported` documents: already written to stdout, only the
    // exit code still needs to cross the boundary.
    if let Some(wait) = &outcome.wait_outcome {
        // Python `cli.py:3792`: printed before the status-file check, from
        // the snapshot `wait_for_turn` returned. Absent when the wait
        // timed out without a settled snapshot.
        if let Some(state) = wait.settled_state {
            let _ = writeln!(out, "  settled as {state}");
        }
        match wait.status {
            Err(reason) => {
                let _ = writeln!(out, "{}", no_status_report(wait, reason));
                return Err(Failure::Reported(crate::exit::ERROR));
            }
            Ok(status) => {
                let _ = writeln!(out, "  status {status}");
                // Q15, Python `cli.py:3808-3821`: louder than the revision
                // notice below it — a breach of the contract the brief
                // stated, not a suggestion. Reported, never reverted.
                if !wait.scope_violations.is_empty() {
                    let _ = writeln!(
                        out,
                        "\n  SCOPE VIOLATION — {} thing(s) changed in the shared checkout during this read-only turn:\n{}\n  Nothing was reverted. Check them before anything else commits them.",
                        wait.scope_violations.len(),
                        wait.scope_violations
                            .iter()
                            .map(|line| format!("    {line}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                }
                // Q21, Python `cli.py:3836-3846`: a reviewer saying "right,
                // except for one sentence" is neither pass nor fail — this
                // does not act on it, only stops the finding being
                // invisible.
                if !wait.revisions.is_empty() {
                    let _ = writeln!(
                        out,
                        "\n  THIS RESULT ASKS FOR {} CHANGE(S):\n{}\n  Nothing here has acted on that — read the result and decide.",
                        wait.revisions.len(),
                        wait.revisions
                            .iter()
                            .map(|path| format!("    {path}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                }
                // Python `cli.py:3848-3864`: §8 leaves the merge to a human
                // on purpose, but not knowing *how* is not the same as
                // choosing not to.
                if let Some(lane) = &wait.lane_handback {
                    if let Some(dirty) = &lane.dirty {
                        if !dirty.is_empty() {
                            let _ = writeln!(
                                out,
                                "  UNCOMMITTED changes in the worktree:\n{}",
                                dirty
                                    .lines()
                                    .map(|l| format!("    {l}"))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            );
                        }
                    }
                    let _ = writeln!(out);
                    for line in &lane.handback {
                        let _ = writeln!(out, "  {line}");
                    }
                }
                if status == mv_state::tasks::TaskStatus::Done {
                    let _ = writeln!(out, "  result {}", wait.result_path);
                    return Ok(());
                }
                return Err(Failure::Reported(crate::exit::ERROR));
            }
        }
    }
    Ok(())
}

/// What `--wait` prints when it has no usable status: the actual reason,
/// so a stale, garbled or resultless status file is never reported as a
/// missing one.
fn no_status_report(wait: &WaitOutcome, reason: runner::NoStatusReason) -> String {
    use runner::NoStatusReason;

    let status_path = &wait.status_path;
    let finding = match reason {
        NoStatusReason::Missing => {
            return format!(
                "  no status file at {status_path}\n  The agent settled without recording an \
                 outcome. That is either a crash or a protocol miss; the pane may still be open \
                 — read it before drawing a conclusion."
            )
        }
        NoStatusReason::Stale => {
            format!(
                "status file at {status_path} is older than this run's start, so it was ignored"
            )
        }
        NoStatusReason::Unrecognized => {
            format!("status file at {status_path} does not hold a readable done, blocked or failed")
        }
        NoStatusReason::NoResult => format!(
            "status file at {status_path} says done, but {} is missing or empty",
            wait.result_path
        ),
        NoStatusReason::NotAccepted => {
            format!("status file at {status_path} was not accepted before the wait ended")
        }
    };
    format!("  {finding}\n  The pane may still be open — read it before drawing a conclusion.")
}

/// A dispatch refused at a fleet, project, own-queue, or seat cap, or at its
/// seats' quota ceilings (card `20261208-b-b9ced6`): parked in the
/// fleet dispatch queue when [`Engine::enqueue`] takes it, printing only
/// the [`mv_engine::queue::queued_line`] on stdout and exiting 0, never the
/// `workers N/CAP; nothing was started` refusal. Otherwise `refusal`
/// stands with its exit code unchanged.
fn enqueue_or_refuse(
    engine: &dyn Engine,
    request: &Request,
    refusal: EngineError,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    match engine.enqueue(request).map_err(to_failure)? {
        Some(queued) => {
            let _ = writeln!(
                out,
                "{}",
                mv_engine::queue::queued_line(&queued.task_id, queued.position)
            );
            Ok(())
        }
        None => Err(to_failure(refusal)),
    }
}

// ---------------------------------------------------------------------
// RealEngine: config -> chain -> selection -> rendered card
// ---------------------------------------------------------------------

/// Title-cases `word` ("execute" -> "Execute"). Used for the card's
/// `column` field, the stage name — not a role, so never touched by the
/// role rename.
fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// Read `config.toml` at the path `cli_override`/`$MULTIVERSE_CONFIG`/the
/// default would resolve to — the same precedence `commands::mod::
/// load_config` gives every other subcommand's `--config` flag (smoke
/// finding 2: this function used to hardcode `None` here, so `dispatch
/// --config PATH` silently fell back to the environment/default instead) —
/// tolerating retired `[roles.<old>]` / `<old> = […]` chain keys by
/// migrating them in memory first — `mv_config::load::load_config_str`
/// refuses those outright otherwise. Never writes the migrated document
/// back; see this file's module doc.
fn load_config(cli_override: Option<&str>) -> Result<Config, EngineError> {
    let path = load::resolve_config_path_from_env(cli_override.map(Path::new)).map_err(|e| {
        EngineError::ProjectResolution(format!("could not resolve config path: {e}"))
    })?;
    let text = std::fs::read_to_string(&path).map_err(|e| {
        EngineError::ProjectResolution(format!(
            "{}: could not read config (see config.example.toml, or set MULTIVERSE_CONFIG): {e}",
            path.display()
        ))
    })?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| {
        EngineError::ProjectResolution(format!("{}: malformed TOML: {e}", path.display()))
    })?;
    mv_config::migrate::migrate_role_keys(&mut doc);
    load::load_config_str(&doc.to_string(), &path)
        .map_err(|e| EngineError::ProjectResolution(e.message().to_string()))
}

/// Open the project file without following a final symlink or blocking on a
/// FIFO. All checks use this descriptor.
fn open_lane_env_file(path: &Path) -> Result<std::fs::File, mv_config::error::ConfigError> {
    use rustix::fs::{open, Mode, OFlags};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| {
        mv_config::lane_env::error(
            path,
            1,
            "cannot open regular file without following symlinks",
        )
    })?;
    Ok(std::fs::File::from(fd))
}

/// Validate the project file through [`open_lane_env_file`]'s descriptor;
/// only validated key names escape.
pub(super) fn validate_lane_env_file(
    path: &Path,
) -> Result<Vec<String>, mv_config::error::ConfigError> {
    mv_config::lane_env::validate(
        path,
        open_lane_env_file(path)?,
        rustix::process::getuid().as_raw(),
    )
}

/// Subdirectory of the fleet state dir holding per-launch `lane_env_file`
/// snapshots — never the worktree or `.multiverse/`, whose task dirs are
/// archived and rescued (card `20261218-b-ff0aed`).
const LANE_ENV_SNAPSHOT_DIR: &str = "lane-env";

/// A snapshot this old was left by a dispatch process that died before
/// [`LaneEnvSnapshot`]'s own removal ran; a live launch releases its
/// snapshot when its prompt phase ends, far sooner than this.
const LANE_ENV_SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// A private copy of exactly the bytes [`snapshot_lane_env_file`] validated,
/// for one launch line to source instead of the live configured path. The
/// file is removed when this value drops; the held directory descriptor
/// keeps that removal inside the directory it was created in.
pub(super) struct LaneEnvSnapshot {
    dir: rustix::fd::OwnedFd,
    name: String,
    path: PathBuf,
}

impl LaneEnvSnapshot {
    /// The snapshot's path, the only lane environment path a launch sources.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LaneEnvSnapshot {
    fn drop(&mut self) {
        let _ = rustix::fs::unlinkat(&self.dir, self.name.as_str(), rustix::fs::AtFlags::empty());
    }
}

/// Open `<state_dir>/lane-env` without following a symlink and require it
/// to be a directory owned by `uid` with no group or world permissions.
/// `create` makes it (mode 0700) first when it is missing.
fn open_lane_env_snapshot_dir(
    state_dir: &Path,
    uid: rustix::process::Uid,
    create: bool,
) -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{fstat, open, FileType, Mode, OFlags};
    use std::os::unix::fs::DirBuilderExt;
    let dir = state_dir.join(LANE_ENV_SNAPSHOT_DIR);
    if create {
        std::fs::create_dir_all(state_dir)?;
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
    }
    let fd = open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != uid.as_raw()
        || stat.st_mode & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "lane-env snapshot dir is not private",
        ));
    }
    Ok(fd)
}

/// Remove snapshots older than [`LANE_ENV_SNAPSHOT_MAX_AGE`] — leftovers of
/// a dispatch killed before its [`LaneEnvSnapshot`] dropped. Best effort, and
/// only inside a directory [`open_lane_env_snapshot_dir`] verified private.
fn sweep_stale_lane_env_snapshots(state_dir: &Path) {
    let Ok(dir) = open_lane_env_snapshot_dir(state_dir, rustix::process::getuid(), false) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(state_dir.join(LANE_ENV_SNAPSHOT_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry.metadata().is_ok_and(|meta| {
            meta.is_file()
                && meta
                    .modified()
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age > LANE_ENV_SNAPSHOT_MAX_AGE)
        });
        if stale {
            let _ = rustix::fs::unlinkat(&dir, entry.file_name(), rustix::fs::AtFlags::empty());
        }
    }
}

/// Validate the project file and copy exactly the validated bytes — read
/// once, from the checked descriptor — into a fresh snapshot: created with
/// `O_CREAT | O_EXCL | O_NOFOLLOW`, mode 0600, inside the private (0700)
/// `<state_dir>/lane-env`. A launch line sources this snapshot, so a live
/// file replaced after validation is never what a pane reads (card
/// `20261218-b-ff0aed`). Fails closed: a snapshot that cannot be made
/// safely is a validation error, never a fallback to the live path.
pub(super) fn snapshot_lane_env_file(
    path: &Path,
    state_dir: &Path,
) -> Result<LaneEnvSnapshot, mv_config::error::ConfigError> {
    use rustix::fs::{fchmod, openat, Mode, OFlags};
    let uid = rustix::process::getuid();
    let (_, bytes) =
        mv_config::lane_env::read_validated(path, open_lane_env_file(path)?, uid.as_raw())?;
    let fail = || mv_config::lane_env::error(path, 1, "cannot create a private launch snapshot");
    let dir = open_lane_env_snapshot_dir(state_dir, uid, true).map_err(|_| fail())?;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for attempt in 0..16 {
        let name = format!("{}-{stamp}-{attempt}.env", std::process::id());
        let fd = match openat(
            &dir,
            name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::EXIST) => continue,
            Err(_) => return Err(fail()),
        };
        let path = state_dir.join(LANE_ENV_SNAPSHOT_DIR).join(&name);
        let snapshot = LaneEnvSnapshot {
            dir: dir.try_clone().map_err(|_| fail())?,
            name,
            path,
        };
        // Exactly 0600 regardless of umask; dropping `snapshot` on any
        // failure below removes the partial file.
        fchmod(&fd, Mode::RUSR | Mode::WUSR).map_err(|_| fail())?;
        std::fs::File::from(fd)
            .write_all(&bytes)
            .map_err(|_| fail())?;
        return Ok(snapshot);
    }
    Err(fail())
}

/// `target`, made absolute against `cwd` and canonicalized (following
/// symlinks, unlike `mv_config::load::resolve_config_path` — this is a
/// project *path*, not a config path; see `spec-config.md` §C).
///
/// `pub(super)`: shared with `commands::backlog`'s `list` project
/// resolution (card `20261117-b-a59293`), not only used here.
pub(super) fn resolve_user_path(raw: &str, cwd: &Path) -> Result<PathBuf, String> {
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    std::fs::canonicalize(&candidate)
        .map_err(|e| format!("{raw:?} does not resolve to a usable path: {e}"))
}

/// `config.project_for_path` (longest-configured-root-prefix match):
/// every `[projects.<name>]` whose own (canonicalized) `path` is `target`
/// or an ancestor of it is a candidate; the deepest one wins, so a project
/// nested inside another beats the outer one.
///
/// `pub(super)`: shared with `commands::backlog`'s `list` project
/// resolution (card `20261117-b-a59293`), not only used here.
pub(super) fn resolve_project<'c>(config: &'c Config, target: &Path) -> Option<(&'c str, PathBuf)> {
    let mut best: Option<(&str, PathBuf)> = None;
    for (name, project) in &config.projects {
        let Some(raw) = project.path.value() else {
            continue;
        };
        let Ok(root) = std::fs::canonicalize(raw) else {
            continue;
        };
        if target == root || target.starts_with(&root) {
            let is_deeper = best
                .as_ref()
                .is_none_or(|(_, prior)| root.components().count() > prior.components().count());
            if is_deeper {
                best = Some((name.as_str(), root));
            }
        }
    }
    best
}

fn no_project_message(target: &Path, config: &Config) -> String {
    let mut names: Vec<&str> = config.projects.keys().map(String::as_str).collect();
    names.sort_unstable();
    let bullets = names
        .iter()
        .map(|n| format!("  - {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "\nno configured project contains {}.\nConfigured projects:\n{bullets}\nAdd a [projects.<name>] table with this path, and a chain for the role you want to dispatch.",
        target.display()
    )
}

/// `task_id_for` (`dispatch.py:410-457`), narrowed to this lane's needs: no
/// seat suffix (advisory either way — conformance only needs *a* stable,
/// `<ID>`-shaped token, not byte parity with Python's digest). Hashes
/// `project_path + NUL + role + NUL + task` with SHA-256, keeps the first
/// six hex characters, and prefixes the UTC date. `role_key` is the
/// role's current config key on every path — a `--dry-run` card and a
/// real dispatch mint the same shape of id (see [`RealEngine::resolve_with`]).
fn task_id_for(project_root: &Path, role_key: &str, task: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project_root.as_os_str().as_encoded_bytes());
    hasher.update([0u8]);
    hasher.update(role_key.as_bytes());
    hasher.update([0u8]);
    hasher.update(task.as_bytes());
    let digest = hasher.finalize();
    let hex6 = digest[..3]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let today = time::OffsetDateTime::now_utc().date();
    format!(
        "{:04}{:02}{:02}-{role_key}-{hex6}",
        today.year(),
        u8::from(today.month()),
        today.day()
    )
}

/// Critic finding 5: `task_id_for` is a pure hash of (project, role, task
/// text, UTC date) — a second dispatch of identical material on the same
/// day mints the exact same id. Finds the first of `base`, `base-2`,
/// `base-3`, … (`unique_agent_name`'s own scheme, reused here for the same
/// reason: small, bounded, and already proven) that `taken` reports as
/// free, under whatever lock the caller already holds.
fn rebind_free_task_id(
    base: &str,
    mut taken: impl FnMut(&str) -> Result<bool, RunnerError>,
) -> Result<String, RunnerError> {
    if !taken(base)? {
        return Ok(base.to_string());
    }
    for attempt in 2..100 {
        let candidate = format!("{base}-{attempt}");
        if !taken(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(RunnerError::Refused(format!(
        "no free task id for {base:?}"
    )))
}

/// Whether `project_root/.multiverse/routing.log` already names `task_id`
/// as an exact `task=` field — a failed-to-start record, a dispatch, or
/// any later result. Prefix matches (`task=foo` vs `task=foo-2`) are not
/// records of `foo`. Returns `None` when the log exists but cannot
/// be located or read: a caller about to delete something must not read
/// that as "unrecorded". Damaged records are skipped by the shared history
/// reader. An absent log names nothing (`Some(false)`).
fn routing_log_names_task_checked(project_root: &Path, task_id: &str) -> Option<bool> {
    let (_, snapshot) = mv_state::log::read_history_for_root(project_root).ok()?;
    Some(
        snapshot
            .records(mv_state::index::Selector::All)
            .iter()
            .filter_map(|record| record.parse().ok())
            .any(|record| record.fields.get("task").is_some_and(|id| id == task_id)),
    )
}

/// `AccountLookup` over a loaded [`Config`] — a newtype rather than `impl
/// AccountLookup for Config` because both the trait and the type are
/// foreign to this crate.
struct ConfigAccounts<'a>(&'a Config);

impl engine_dispatch::AccountLookup for ConfigAccounts<'_> {
    fn all_vendors(&self) -> Vec<String> {
        self.0.accounts.values().map(|a| a.vendor.clone()).collect()
    }
    fn all_account_names(&self) -> Vec<String> {
        self.0.accounts.keys().cloned().collect()
    }
    fn all_kinds(&self) -> Vec<String> {
        self.0.accounts.values().map(|a| a.kind.clone()).collect()
    }
    fn vendor_exists(&self, raw: &str) -> bool {
        self.0.accounts.values().any(|a| a.vendor == raw)
    }
    fn vendor_of_account(&self, raw: &str) -> Option<String> {
        self.0.accounts.get(raw).map(|a| a.vendor.clone())
    }
    fn vendors_of_kind(&self, raw: &str) -> Vec<String> {
        self.0
            .accounts
            .values()
            .filter(|a| a.kind == raw)
            .map(|a| a.vendor.clone())
            .collect()
    }
    fn resolve_account_name(&self, raw: &str) -> Option<String> {
        self.0
            .accounts
            .get(raw)
            .or_else(|| self.0.accounts.values().find(|a| a.short == raw))
            .map(|a| a.name.clone())
    }
}

/// Stamp `task_id`'s owning lane as reviewed after a Critic started. The
/// plan already refused unreadable history, so a log that became unreadable
/// since then is a warning: the marker is skipped rather than written
/// against `task_id` itself, which may not be the lane that was reviewed.
fn record_reviewed_lane(project_root: &Path, task_id: &str, reviewed_commit: Option<&str>) {
    match engine_dispatch::resolve_reviewing_lane_in_root(project_root, task_id) {
        Ok(target) => {
            mv_state::worktrees::record_reviewed(
                project_root,
                &target.lane_task_id,
                reviewed_commit,
            );
        }
        Err(error) => {
            eprintln!("warning: review marker for {task_id:?} not recorded: {error}");
        }
    }
}

/// Read only this project's dispatch history; planning never creates an index.
/// Also the live [`engine_dispatch::ReviewBudget`]: the rolling 24h Critic
/// count comes from [`engine_dispatch::recent_reviewer_dispatch_count`].
struct ProjectRouting<'a> {
    project: &'a str,
    root: &'a Path,
}
impl engine_dispatch::RoutingLookup for ProjectRouting<'_> {
    fn dispatch_for_task(
        &self,
        project: &str,
        task_id: &str,
    ) -> Result<Option<engine_dispatch::LoggedDispatch>, mv_state::log::HistoryUnreadable> {
        engine_dispatch::ProjectLogRouting {
            project: self.project,
            root: self.root,
        }
        .dispatch_for_task(project, task_id)
    }
}

impl engine_dispatch::ReviewBudget for ProjectRouting<'_> {
    fn reviewer_dispatch_count(&self, project: &str, _now: Instant) -> u32 {
        if project != self.project {
            return 0;
        }
        // The trait's `now` is a monotonic Instant (`--wait-for-seat`).
        // The budget window is wall-clock, the same clock
        // `multiverse review-policy` stamps used/limit with.
        match engine_dispatch::recent_reviewer_dispatch_count(self.root, mv_core::time::now_utc()) {
            Ok(count) => u32::try_from(count).unwrap_or(u32::MAX),
            // Unreadable logs must not look like an unused budget
            // (`recent_reviewer_dispatch_count`'s own contract). The trait
            // cannot surface the error, so fail closed: any finite window
            // then refuses.
            Err(_) => u32::MAX,
        }
    }
}

/// The real fleet halt marker: `commands::halt` already owns reading and
/// writing it for `multiverse halt on|off|status` and `doctor`/`sweep`'s
/// own status lines (`commands::halt::read_halt_state`); this reuses that
/// exact reader rather than a second parser for the same file. `state.at`
/// already carries the recorded wall-clock timestamp (the same string
/// `doctor`/`sweep` print) — `DispatchError::FleetHaltActive`'s `Display`
/// renders it exactly as Python's `_fleet_halt_line` does
/// (`cli.py:3241-3246`), so it is passed through rather than discarded.
struct RealHalt<'a> {
    state_dir: &'a Path,
}
impl engine_dispatch::HaltQuery for RealHalt<'_> {
    fn read(&self) -> Result<Option<engine_dispatch::FleetHalt>, String> {
        let state = mv_state::halt::read_halt_state(self.state_dir);
        if !state.halted {
            return Ok(None);
        }
        Ok(Some(engine_dispatch::FleetHalt {
            reason: state
                .reason
                .unwrap_or_else(|| "no reason given".to_string()),
            since: state.at,
        }))
    }
}

/// One live `agent list` call, folded into the set of pane ids Herdr
/// currently reports — the liveness check [`breaker::StoreBreakerQuery`]
/// needs to decide whether an expired half-open trial's pane is still
/// around to reclaim. `None` (Herdr unreadable) reads as "every pane is
/// live": [`breaker::with_active_trial`]'s own doc comment requires a
/// liveness-check failure to fail open rather than silently expiring a
/// trial on a flaky call.
fn live_pane_ids() -> Option<HashSet<String>> {
    let mut herdr = runner::ProcessHerdr;
    let result = herdr
        .call(&argv::agent_list(), Duration::from_secs(10))
        .ok()?;
    let agents = result
        .ok()
        .then(|| {
            result
                .payload
                .as_ref()
                .and_then(|p| p["result"]["agents"].as_array().cloned())
        })
        .flatten()?;
    Some(
        agents
            .iter()
            .filter_map(|a| a["pane_id"].as_str().map(str::to_owned))
            .collect(),
    )
}

/// The real [`selector::BreakerQuery`] (card `20261102-b-02df4c`): backed
/// by `mv_engine::breaker::StoreBreakerQuery` over the real
/// `breaker-state.json`/`gauge-state.json` stores, rather than this file's
/// earlier hand-rolled "any entry at all" stand-in — `StoreBreakerQuery`
/// already carries the wall-clock-to-`Instant` bridge
/// ([`breaker::ClockBridge`]), the gauge-triggered reopen check, and
/// half-open trial-claim tracking that comment used to flag as missing.
/// `gauge_for_pool`/`is_pane_live` are the two Herdr/state reads
/// `StoreBreakerQuery` takes as injected closures rather than owning
/// itself; both are lazy — `is_pane_live` only ever calls Herdr when a
/// pool is actually half-open with an expired trial to re-check, not on
/// every status read.
///
/// `pub(super)`: `commands::council`'s own `RealEngine::seat` calls this
/// too, so a council's roster and an ordinary dispatch read FENCED/
/// AVAILABLE off the exact same decision rather than council keeping a
/// second, independently-drifting `BreakerQuery` impl. Dispatch opts into
/// the persisting adapter at its selection/recheck sites; the factory stays
/// pure for council roster previews. The adapter respects read-only mode.
pub(super) fn real_breaker(
    config_dir: &Path,
) -> breaker::StoreBreakerQuery<
    '_,
    impl Fn(&str) -> Option<breaker::GaugeReading> + '_,
    impl Fn(&str) -> bool,
> {
    breaker::StoreBreakerQuery {
        config_dir,
        clock: breaker::ClockBridge::now(),
        gauge_for_pool: move |pool: &str| {
            mv_state::gauge::load(config_dir)
                .get(pool)
                .and_then(breaker::gauge_reading_from_entry)
        },
        is_pane_live: |pane: &str| live_pane_ids().is_none_or(|live| live.contains(pane)),
    }
}

fn to_selector_policy(policy: ConfigFallbackPolicy) -> selector::FallbackPolicy {
    match policy {
        ConfigFallbackPolicy::Degrade => selector::FallbackPolicy::Degrade,
        ConfigFallbackPolicy::DegradeOnce => selector::FallbackPolicy::DegradeOnce,
        ConfigFallbackPolicy::Queue => selector::FallbackPolicy::Queue,
        ConfigFallbackPolicy::Warn => selector::FallbackPolicy::Warn,
        // `Shrink` only has meaning for a whole-batch council selection,
        // which this file does not build; approximated as `Degrade` until
        // council dispatch lands. Not exercised by this lane's scenarios.
        ConfigFallbackPolicy::Shrink => selector::FallbackPolicy::Degrade,
    }
}

/// `_reorder_chain_by_preference` (`accounts.py:890-930`): float any
/// `accounts prefer`red seat ahead of its same-`kind` siblings, without
/// disturbing a differently-kinded seat's position or a kind's own
/// unpreferred relative order. Confined to each kind's own slots in
/// `chain` rather than one global sort, exactly as the Python original
/// partitions — a preference recorded for `claude` must never move where
/// a `codex` seat sits. Purely local state (`seatstate::is_preferred`,
/// already read by nothing in this file before now); no live Herdr call.
pub(crate) fn reorder_chain_by_preference(
    chain: &[String],
    accounts: &BTreeMap<String, Account>,
    config_dir: &Path,
) -> Result<Vec<String>, mv_state::breaker_store::StoreError> {
    let state = mv_state::seatstate_store::load(config_dir)?;
    let mut result = chain.to_vec();
    let mut positions_by_kind: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, name) in chain.iter().enumerate() {
        positions_by_kind
            .entry(accounts[name].kind.as_str())
            .or_default()
            .push(index);
    }
    for positions in positions_by_kind.values() {
        if positions.len() < 2 {
            continue;
        }
        let names: Vec<&String> = positions.iter().map(|&i| &chain[i]).collect();
        let (preferred, rest): (Vec<&String>, Vec<&String>) = names.iter().partition(|name| {
            state
                .get(name.as_str())
                .is_some_and(|entry| entry.prefer == Some(true))
        });
        if preferred.is_empty() {
            continue;
        }
        for (&index, name) in positions.iter().zip(preferred.into_iter().chain(rest)) {
            result[index] = name.clone();
        }
    }
    Ok(result)
}

/// `project_slots_grace_counts`'s open-task reading, narrowed to this
/// lane's local-only scope: a task this project dispatched but whose
/// `routing.log` has no `event=result` yet (`SweepTask::recorded`) is
/// still occupying a slot, the same "in progress" count `multiverse
/// sweep` itself reports as `in_progress_before` — *unless* its own
/// status file already reads terminal (`SweepTask::file_status`): a lane
/// that wrote `done`/`blocked`/`failed` has finished even though nobody
/// has reconciled/recorded it yet, and must not go on holding a
/// `max_concurrent` slot until a Nexus gets to it (card
/// `20261110-b-fa4365`: a fleet sat at 15/15 while 7 finished lanes held
/// slots for 25+ minutes).
///
/// On a listing, a terminal status file frees the slot only once
/// [`terminal_lane_is_settled`], the rule [`fleet_open_counts`] applies to
/// `max_concurrent`: a lane still working (a fix round after its first
/// `done`) or holding uncommitted `done` work is one `tasks --reconcile`
/// leaves unrecorded, and the queue drain that follows started a lane past
/// `max_slots` beside it (card `20261225-b-7005f3`). Own queues keep the
/// status-file reading alone, the one [`project_worker_lanes`] counts
/// against `max_lanes`. `live_statuses` of `None` keeps it too.
///
/// This reading stays here rather than moving into `mv_state::tasks`:
/// "finished but unrecorded does not hold a capacity slot" is a
/// capacity-specific interpretation of two fields `SweepTask` already
/// exposes (`recorded`, `file_status`), not an invariant of the type
/// itself — `sweep`'s own "still open" question differs
/// (`is_reconcile_candidate` also weighs pane liveness and lane
/// dirtiness before it will touch a task), so folding this one caller's
/// rule into the shared type would hand `mv_state` an opinion about
/// capacity it does not otherwise hold. `commands::council` used to keep
/// its own copy of this history count; it now calls this function instead
/// (same card).
///
/// With a listing, applies the same live-listing lag correction
/// [`fleet_open_counts`] applies to the fleet total (card
/// `20261210-b-c2904d`): a stranded unrecorded task whose pane the listing
/// proves gone, and that is past its account's startup grace, does not
/// hold a project-ceiling slot. `live_statuses` of `None` (listing failed
/// or never asked) is the conservative history count — an unknown never
/// frees a slot, no live Herdr call. Role-inclusive: a busy Nexus pane
/// still occupies a project slot even though it does not occupy a fleet
/// slot.
pub(super) fn live_project_open(
    project_root: &Path,
    config: &Config,
    live_statuses: Option<&HashMap<String, String>>,
) -> Result<u32, mv_state::log::HistoryUnreadable> {
    let tasks = mv_state::tasks::sweep_tasks_checked(project_root)?;
    let settling_statuses = live_statuses.filter(|_| {
        !std::fs::canonicalize(project_root)
            .is_ok_and(|root| own_queue_projects(config).contains_key(&root))
    });
    // A reissued agent name answers only for its newest dispatch.
    let reissued = |task: &mv_state::tasks::SweepTask| {
        task.agent.is_some()
            && tasks.iter().any(|other| {
                other.agent == task.agent && other.dispatch_ordinal > task.dispatch_ordinal
            })
    };
    let mut lanes = super::board_data::LaneProbeCache::new();
    Ok(tasks
        .iter()
        .filter(|task| !task.recorded)
        .filter(|task| is_task_pane_still_open(config, task, live_statuses))
        .filter(|task| {
            task.file_status.is_none()
                || settling_statuses.is_some_and(|statuses| {
                    !reissued(task)
                        && !terminal_lane_is_settled(project_root, task, statuses, &mut lanes)
                })
        })
        .count() as u32)
}

/// Whether a `SweepTask::role` (current or retired config key) is Nexus —
/// shared by [`fleet_open_counts`]/[`mv_engine::seatstate::working_cap_counts`]/[`mv_engine::seatstate::startup_cap_counts`],
/// and reused by `commands::council`'s own mirrors of those three, so a
/// busy Nexus pane is identified one way, not re-derived per caller.
pub(super) fn is_nexus_role(role: &str) -> bool {
    Role::from_any_config_key(role).is_ok_and(|role| role == Role::Nexus)
}

/// Fleet-wide open count of **worker** panes only (every configured project
/// whose `path` resolves), plus each *other* project's own floor gap
/// (`min_slots` not yet met by its own, still role-inclusive, open count)
/// for `FleetCapacityInputs::other_floor_gaps`.
///
/// Card `20261115-b-65fe80`: the fleet-wide `max_concurrent` check counts
/// worker panes only — a busy Nexus pane must never cost a worker dispatch
/// its last fleet slot. Only the `fleet_open` sum this feeds to
/// `check_fleet_capacity`'s `max_concurrent` comparison is narrowed; a
/// project's own floor gap is unchanged (not part of this card's decision).
///
/// `pub(super)`, like [`is_nexus_role`]/[`live_project_open`] above. The
/// `fleet_open` half is [`fleet_worker_count_from_tagged`] — the very number
/// `commands::workers` prints as `workers N/CAP` (card
/// `20261123-b-a80bc1`; it used to be a second join `workers` was only
/// tested against, card `20261116-b-ed6d3c`). Unrecorded worker tasks
/// count unless a live listing and terminal status establish a settled
/// outcome (card `20261207-b-1f61a3`), several tasks under one reissued
/// agent name count once, and a live, dispatched-named pane no history
/// accounts for counts too.
///
/// `live_statuses` is this moment's [`live_agent_statuses`] reading (agent
/// name to raw `agent_status`), or `None` for the conservative count —
/// every unrecorded worker task holds its slot, liveness unchecked, no
/// Herdr call made. A stranded task (no recorded result, no live pane, past
/// grace) frees its slot only on a real listing (card
/// `20261116-b-8b5b22`); an untracked live pane can only be seen on one.
/// Dispatch's admission recheck, under the fleet lock, therefore always
/// asks for a listing (card `20261123-b-a80bc1`: its cheap first pass,
/// which skipped the listing whenever it did not already refuse, admitted
/// past a fleet `workers` read as full); plan time keeps that cheap pass
/// so a dry run stays Herdr-free, as Python's does. A failed listing (`None` from an actual
/// attempt) keeps the conservative count: an unknown never frees a slot.
/// A project's own floor gap (`other_floor_gaps`) is unchanged, same as
/// card `20261115-b-65fe80` left it.
///
/// Occupancy and gaps come from one [`fleet_capacity_snapshot`] walk.
pub(super) fn fleet_open_counts(
    config: &Config,
    current_project: &str,
    live_statuses: Option<&HashMap<String, String>>,
) -> Result<(u32, Vec<(String, u32)>), mv_state::log::HistoryUnreadable> {
    let snapshot = fleet_capacity_snapshot(config, current_project, live_statuses)?;
    Ok((snapshot.occupied.total(), snapshot.other_floor_gaps))
}

/// Occupancy plus other-project floor gaps from a single fleet-histories
/// walk. Same totals, gaps, order, and placeholder/own-queue handling as
/// calling [`fleet_worker_occupancy`] then [`fleet_open_counts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FleetCapacitySnapshot {
    pub occupied: engine_dispatch::OccupiedList,
    pub other_floor_gaps: Vec<(String, u32)>,
}

/// One history walk for a capacity count: occupancy from the same join
/// [`fleet_worker_occupancy`] uses, and the same other-project floor-gap
/// loop [`fleet_open_counts`] used to run after a second walk.
pub(super) fn fleet_capacity_snapshot(
    config: &Config,
    current_project: &str,
    live_statuses: Option<&HashMap<String, String>>,
) -> Result<FleetCapacitySnapshot, mv_state::log::HistoryUnreadable> {
    let histories = fleet_histories(config)?;
    let mut other_floor_gaps = Vec::new();
    for (name, project) in &config.projects {
        if name == current_project || config.placement(name).is_own_queue() {
            continue;
        }
        let Some((_, tasks)) = canonical_project_root(project)
            .and_then(|root| histories.iter().find(|(seen, _)| *seen == root))
        else {
            continue;
        };
        let open = tasks
            .iter()
            .filter(|task| !task.recorded && task.file_status.is_none())
            .count() as u32;
        let gap = project.min_slots.saturating_sub(open);
        if gap > 0 {
            other_floor_gaps.push((name.clone(), gap));
        }
    }
    Ok(FleetCapacitySnapshot {
        occupied: fleet_occupancy(config, &histories, live_statuses),
        other_floor_gaps,
    })
}

/// Occupancy behind [`fleet_open_counts`]: sorted brief task ids plus a
/// count of untagged slots (live dispatched panes no history accounts for,
/// or rows with an empty task id). Same join, same order of filters; never
/// carries pane text or agent names.
pub(super) fn fleet_worker_occupancy(
    config: &Config,
    live_statuses: Option<&HashMap<String, String>>,
) -> Result<engine_dispatch::OccupiedList, mv_state::log::HistoryUnreadable> {
    Ok(fleet_occupancy(
        config,
        &fleet_histories(config)?,
        live_statuses,
    ))
}

/// A project's `path`, canonicalized; `None` for a placeholder or a path
/// that no longer resolves.
fn canonical_project_root(project: &mv_config::load::Project) -> Option<PathBuf> {
    std::fs::canonicalize(project.path.value()?).ok()
}

#[cfg(test)]
thread_local! {
    static FLEET_HISTORIES_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_fleet_histories_reads() {
    FLEET_HISTORIES_READS.with(|count| count.set(0));
}

#[cfg(test)]
pub(super) fn fleet_histories_reads() -> u32 {
    FLEET_HISTORIES_READS.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static ENQUEUE_HISTORY_SWAP: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

type FleetHistories = Vec<(PathBuf, Vec<mv_state::tasks::SweepTask>)>;

/// Every configured project's task history, once per distinct root — two
/// config entries naming the same checkout must not count its lanes twice.
fn fleet_histories(config: &Config) -> Result<FleetHistories, mv_state::log::HistoryUnreadable> {
    #[cfg(test)]
    FLEET_HISTORIES_READS.with(|count| count.set(count.get() + 1));
    let mut histories: Vec<(PathBuf, Vec<mv_state::tasks::SweepTask>)> = Vec::new();
    for project in config.projects.values() {
        let Some(raw) = project.path.value() else {
            continue;
        };
        let root =
            std::fs::canonicalize(raw).map_err(|error| mv_state::log::HistoryUnreadable {
                path: PathBuf::from(raw),
                reason: format!(
                    "project {:?}: cannot resolve project path: {error}",
                    project.name
                ),
            })?;
        if histories.iter().any(|(seen, _)| *seen == root) {
            continue;
        }
        let tasks = mv_state::tasks::sweep_tasks_checked(&root).map_err(|mut error| {
            error.reason = format!("project {:?}: {}", project.name, error.reason);
            error
        })?;
        histories.push((root, tasks));
    }
    Ok(histories)
}

/// [`fleet_worker_count_from_tagged`] over [`fleet_histories`], with
/// own-queue tasks attributed per seat by the shared counter.
fn fleet_occupancy(
    config: &Config,
    histories: &[(PathBuf, Vec<mv_state::tasks::SweepTask>)],
    live_statuses: Option<&HashMap<String, String>>,
) -> engine_dispatch::OccupiedList {
    fleet_worker_occupancy_from_tagged(
        config,
        histories
            .iter()
            .flat_map(|(root, tasks)| tasks.iter().map(move |task| (root.as_path(), task, true))),
        live_statuses,
    )
}

/// Working fleet workers, using the same deduplicated histories and queue
/// tags as capacity, restricted to panes currently reported working.
pub(super) fn fleet_working_count(
    config: &Config,
    working: &HashMap<String, String>,
) -> Result<u32, mv_state::log::HistoryUnreadable> {
    let histories = fleet_histories(config)?;
    Ok(fleet_worker_count_from_tagged(
        config,
        histories.iter().flat_map(|(root, tasks)| {
            tasks
                .iter()
                .filter(|task| live_status_for_task(task, working).is_some())
                .map(move |task| (root.as_path(), task, true))
        }),
        Some(working),
    ))
}

/// Whether a seat borrows fleet capacity from outside this project's pin.
/// Unpinned own queues keep all their seats on their own queue.
pub(super) fn seat_is_off_pin(config: &Config, project: &str, seat: &str) -> bool {
    config
        .placement(project)
        .seat
        .as_deref()
        .is_some_and(|pinned| seat != pinned)
}

/// The fleet gate for an own-queue dispatch of `off_pin` seats off its
/// project's pin: a foreign seat is a fleet resource, so those seats must
/// fit under `max_concurrent` and leave room for other projects' unmet
/// `min_slots` floors. This project's open count and fleet slot settings
/// do not apply: its own queue already enforces `max_lanes`, including
/// on-pin lanes that never use the fleet. `fleet` is the project's
/// fleet-queue inputs, before [`engine_dispatch::own_queue_capacity_inputs`]
/// substitutes its own queue. With no off-pin seats this always passes,
/// so on-pin dispatches stay fleet-exempt. Shared by plan time, final
/// admission, and `council::check_council_capacity`.
pub(super) fn check_off_pin_fleet_capacity(
    fleet: &engine_dispatch::FleetCapacityInputs,
    off_pin: u32,
) -> Result<(), engine_dispatch::DispatchError> {
    if off_pin == 0 {
        return Ok(());
    }
    engine_dispatch::check_fleet_capacity(&engine_dispatch::FleetCapacityInputs {
        project_open: 0,
        project_min_slots: 0,
        project_max_slots: None,
        batch_count: off_pin,
        ..fleet.clone()
    })
}

/// Own-queue projects keyed by canonical root, matching history deduplication.
/// One root maps to one project: config load already refuses two entries
/// that resolve to the same path (`mv_config::load`'s
/// `validate_project_paths_and_shorts`), so no pin depends on iteration order.
fn own_queue_projects(config: &Config) -> HashMap<PathBuf, &str> {
    config
        .projects
        .values()
        .filter(|project| config.placement(&project.name).is_own_queue())
        .filter_map(|project| {
            canonical_project_root(project).map(|root| (root, project.name.as_str()))
        })
        .collect()
}

/// Whether `task` holds one of its project's worker lanes: unrecorded,
/// no status file yet, and not a Nexus — the lanes an own queue's
/// `max_lanes` and a project's `seat_caps` count.
fn holds_worker_lane(task: &mv_state::tasks::SweepTask) -> bool {
    !task.recorded && task.file_status.is_none() && !is_nexus_role(&task.role)
}

/// This project's own worker lanes, for an own queue's `max_lanes` (card
/// `20261207-b-540d0a`). Like [`live_project_open`] with `None`, read from
/// history with no Herdr call, but a Nexus never takes one of the
/// project's lanes.
/// Foreign councillors also hold fleet slots; the project's lane ceiling
/// still covers its whole council, as it does at convene admission.
pub(super) fn project_worker_lanes(
    project_root: &Path,
) -> Result<u32, mv_state::log::HistoryUnreadable> {
    Ok(worker_lane_count(&mv_state::tasks::sweep_tasks_checked(
        project_root,
    )?))
}

/// [`project_worker_lanes`] over an already-read history.
pub(super) fn worker_lane_count(tasks: &[mv_state::tasks::SweepTask]) -> u32 {
    tasks.iter().filter(|task| holds_worker_lane(task)).count() as u32
}

/// This project's worker lanes per seat (configured account name), for
/// its `seat_caps` — the same lanes [`project_worker_lanes`] counts,
/// attributed by [`resolve_task_account`].
pub(super) fn project_seat_lanes(
    config: &Config,
    tasks: &[mv_state::tasks::SweepTask],
) -> std::collections::BTreeMap<String, u32> {
    let mut lanes = std::collections::BTreeMap::new();
    for task in tasks.iter().filter(|task| holds_worker_lane(task)) {
        if let Some(account) = resolve_task_account(task, config) {
            *lanes.entry(account.name.clone()).or_insert(0) += 1;
        }
    }
    lanes
}

/// The one fleet-wide worker count `max_concurrent` is enforced against,
/// and the `N` `multiverse workers` prints as `workers N/CAP` (card
/// `20261123-b-a80bc1`: dispatch was admitting while `workers` read
/// 10/10, because the two were separate joins that disagreed on rows
/// neither side's tests covered). `commands::workers` passes its already-folded
/// per-project task snapshots (deduplicated by canonical project root) so the
/// two stay one calculation without re-reading every routing log.
///
/// A slot is held by:
/// - every unrecorded, non-Nexus task (the newest dispatch under its
///   agent name) whose agent Herdr still lists, or which is still inside
///   its account's startup grace, unless it has a terminal status file,
///   is no longer working, and has no dirty `done` lane. Idle/done and
///   `waiting-on-shell` panes without a terminal status still hold slots;
/// - every live pane Herdr lists under a dispatched worker name (the
///   naming `workers` recognizes) that no task history accounts for.
///
/// Nexus sessions never hold one, by task role or by session name.
/// `live_statuses` of `None` (Herdr could not be asked) keeps the
/// conservative reading [`fleet_open_counts`] documents: every unrecorded
/// worker task holds its slot, and no untracked pane can be seen.
///
/// Each task carries whether it counts toward `max_concurrent`. Own-queue
/// tags are refined per task here, including callers that still tag by root:
/// only seats off a project's pin count toward the fleet, and a pinned
/// project's task whose seat is unknown counts too. Excluded tasks
/// still claim their agent names, so the live fallback cannot count them
/// again. Untracked panes use the same seat-vs-pin rule.
pub(super) fn fleet_worker_count_from_tagged<'a>(
    config: &Config,
    tagged: impl IntoIterator<Item = (&'a Path, &'a mv_state::tasks::SweepTask, bool)>,
    live_statuses: Option<&HashMap<String, String>>,
) -> u32 {
    fleet_worker_occupancy_from_tagged(config, tagged, live_statuses).total()
}

/// Occupancy [`fleet_worker_count_from_tagged`] counted: sorted brief task
/// ids for tracked unrecorded worker tasks, plus an `untagged` count for
/// counted tasks with an empty task id and live dispatched panes no task
/// history accounts for. Never carries pane text or agent names.
pub(super) fn fleet_worker_occupancy_from_tagged<'a>(
    config: &Config,
    tagged: impl IntoIterator<Item = (&'a Path, &'a mv_state::tasks::SweepTask, bool)>,
    live_statuses: Option<&HashMap<String, String>>,
) -> engine_dispatch::OccupiedList {
    let worker_names = super::workers::WorkerNames::new(config);
    let nexus_names = super::workers::NexusNames::new(config);
    let own_projects = own_queue_projects(config);
    let mut projects_by_root: HashMap<&Path, Option<&str>> = HashMap::new();
    let tagged: Vec<(&Path, &mv_state::tasks::SweepTask, bool)> = tagged
        .into_iter()
        .map(|(root, task, counts)| {
            let project = projects_by_root.entry(root).or_insert_with(|| {
                std::fs::canonicalize(root)
                    .ok()
                    .and_then(|canonical| own_projects.get(&canonical).copied())
            });
            let counts = project.map_or(counts, |project| {
                // The durable dispatch account is authoritative; only old
                // records without one fall back to a recognized pane name.
                // In a pinned project, a seat neither names counts, as an
                // unrecognized untracked pane does: an unknown never frees a
                // slot. An unpinned own queue keeps every seat.
                task.account
                    .as_deref()
                    .or_else(|| {
                        task.agent
                            .as_deref()
                            .and_then(|name| worker_names.recognize(name))
                            .map(|(_, recognized)| recognized.seat)
                    })
                    .map_or_else(
                        || config.placement(project).seat.is_some(),
                        |seat| seat_is_off_pin(config, project, seat),
                    )
            });
            (root, task, counts)
        })
        .collect();
    let tasks: Vec<&mv_state::tasks::SweepTask> = tagged.iter().map(|(_, task, _)| *task).collect();
    // Only the newest dispatch under a reissued agent name answers for
    // it, joined fleet-wide the way `workers` joins a live pane to history.
    let mut latest_ordinal: HashMap<&str, u64> = HashMap::new();
    for task in &tasks {
        if let Some(agent) = task.agent.as_deref() {
            let ordinal = latest_ordinal.entry(agent).or_default();
            *ordinal = (*ordinal).max(task.dispatch_ordinal);
        }
    }
    let mut lane_caches: HashMap<&Path, super::board_data::LaneProbeCache> = HashMap::new();
    let mut task_ids: Vec<String> = Vec::new();
    let mut untagged: u32 = 0;
    for (_, task, _) in tagged
        .iter()
        .filter(|(_, _, counts)| *counts)
        .filter(|(_, task, _)| !task.recorded)
        .filter(|(_, task, _)| !is_nexus_role(&task.role))
        .filter(|(_, task, _)| {
            task.agent.as_deref().is_none_or(|agent| {
                latest_ordinal.get(agent).copied() == Some(task.dispatch_ordinal)
                    && !nexus_names.contains(agent)
            })
        })
        .filter(|(_, task, _)| is_task_pane_still_open(config, task, live_statuses))
        .filter(|(root, task, _)| {
            !live_statuses.is_some_and(|statuses| {
                terminal_lane_is_settled(
                    root,
                    task,
                    statuses,
                    lane_caches.entry(*root).or_default(),
                )
            })
        })
    {
        let id = task.task_id.trim();
        if id.is_empty() {
            untagged = untagged.saturating_add(1);
        } else {
            task_ids.push(id.to_string());
        }
    }
    if let Some(statuses) = live_statuses {
        let untracked_panes = statuses
            .keys()
            .filter(|name| !latest_ordinal.contains_key(name.as_str()))
            .filter(|name| !nexus_names.contains(name))
            .filter(|name| worker_names.is_dispatched(name))
            .filter(|name| {
                worker_names
                    .recognize(name)
                    .is_none_or(|(project, recognized)| {
                        !config.placement(project).is_own_queue()
                            || seat_is_off_pin(config, project, recognized.seat)
                    })
            })
            .count() as u32;
        untagged = untagged.saturating_add(untracked_panes);
    }
    engine_dispatch::OccupiedList::new(task_ids, untagged)
}

/// Live `agent_status` for `task`. The fleet map is keyed by agent name
/// (`agent_status_by_name`); reconcile keys the same question by pane.
/// When `task.agent` is missing, look the task up by `task.pane` so a
/// pane-only row is still counted. `pub(super)` so `commands::council`'s
/// seat-cap fold reuses this join rather than a third copy (card
/// `20261211-b-9cfbb4`).
pub(super) fn live_status_for_task<'a>(
    task: &mv_state::tasks::SweepTask,
    statuses: &'a HashMap<String, String>,
) -> Option<&'a str> {
    if let Some(agent) = task.agent.as_deref().filter(|name| !name.is_empty()) {
        return statuses.get(agent).map(String::as_str);
    }
    task.pane
        .as_deref()
        .filter(|pane| !pane.is_empty())
        .and_then(|pane| statuses.get(pane))
        .map(String::as_str)
}

/// Whether `task` has a terminal status file and nothing left in flight, so
/// it no longer holds a slot though its outcome is unrecorded: its agent is
/// not working, and a writing role's `done` lane is known clean. Shared by
/// the fleet count and the project ceiling ([`live_project_open`]).
fn terminal_lane_is_settled(
    root: &Path,
    task: &mv_state::tasks::SweepTask,
    statuses: &HashMap<String, String>,
    cache: &mut super::board_data::LaneProbeCache,
) -> bool {
    task.file_status.is_some()
        && live_status_for_task(task, statuses) != Some("working")
        // Match reconcile's dirty-done gate for a *known-clean* tree, using
        // the reader's probe so counting never refreshes Git's index. A
        // missing worktree is never dirty by omission (`lane_porcelain`).
        // `None` for an existing directory is unreadable git: unknown never
        // frees a slot.
        && (task.file_status != Some(mv_state::tasks::TaskStatus::Done)
            || !mv_state::tasks::is_writing_role(&task.role)
            || lane_porcelain_is_known_clean(root, task, cache))
}

/// Whether a writing-role `done` lane is known clean for capacity. A
/// missing worktree is never dirty by omission; an existing directory
/// whose `git status --porcelain` could not be read is unknown and must
/// not free a slot.
fn lane_porcelain_is_known_clean(
    root: &Path,
    task: &mv_state::tasks::SweepTask,
    cache: &mut super::board_data::LaneProbeCache,
) -> bool {
    match super::board_data::cached_lane_porcelain(root, mv_state::tasks::lane_task_id(task), cache)
    {
        Some(porcelain) => mv_state::tasks::without_lane_state(&porcelain).is_empty(),
        None => !root
            .join(".multiverse/worktrees")
            .join(mv_state::tasks::lane_task_id(task))
            .is_dir(),
    }
}

/// Whether an unrecorded task still holds a live pane or agent —
/// [`fleet_open_counts`]'s own join, matched to the `workers N/CAP` row
/// count: live when Herdr's listing still lists the task's dispatched
/// agent name at all, whatever its `agent_status` (card
/// `20261122-b-4ad223`: an idle/done lane waiting on its own background
/// shell still holds its pane), or — when `task.agent` is missing — its
/// pane id, or when the task is still within its
/// account's post-dispatch
/// [`mv_engine::seatstate::startup_cap_counts`]-style startup grace (so a pane Herdr has not
/// caught up on yet is never mistaken for stranded). `live_statuses` of
/// `None` (the listing itself could not be asked) always reads as still
/// open — the conservative, pre-card-`20261116-b-8b5b22` posture, so an
/// unknown never frees a slot. An unresolvable account (a renamed or
/// retired seat) only forfeits the grace: a pane Herdr still lists holds
/// its slot whatever account it was dispatched on, as `workers` counts it
/// (card `20261123-b-a80bc1`). The shared counter separately excludes
/// terminal, non-working tasks without dirty `done` work, so recording
/// their outcomes cannot change the capacity count.
fn is_task_pane_still_open(
    config: &Config,
    task: &mv_state::tasks::SweepTask,
    live_statuses: Option<&HashMap<String, String>>,
) -> bool {
    let Some(statuses) = live_statuses else {
        return true;
    };
    if live_status_for_task(task, statuses).is_some() {
        return true;
    }
    let Some(account) = resolve_task_account(task, config) else {
        return false;
    };
    let grace = time::Duration::seconds(account.startup_grace_seconds.unwrap_or(600).into());
    let now = time::OffsetDateTime::now_utc();
    match task.started_at {
        Some(started_at) => now - started_at <= grace,
        None => task
            .dispatched_at
            .is_some_and(|dispatched_at| now - dispatched_at <= grace),
    }
}

/// One live `agent list` call, folded to each agent's own raw
/// `agent_status` — [`fleet_open_counts`]'s sole source of truth for
/// [`is_task_pane_still_open`]. `None` means Herdr could not be asked at
/// all (spawn failure or a non-`ok` reply) or its reply had no usable
/// `agents` listing; the fleet count stays conservative, so callers must
/// never read that as "every pane is gone". Per-seat caps fail open with
/// a warning in [`live_open_counts`].
///
/// `pub(super)`, like [`fleet_open_counts`]/[`is_nexus_role`] above, so
/// `commands::council` can retry its own conservative `fleet_open_counts`
/// call with a real listing the same way `plan_dispatch`'s own
/// `capacity_source` does, rather than keeping a second copy of this call
/// (card `20261117-b-f2b742`).
pub(super) fn live_agent_statuses() -> Option<HashMap<String, String>> {
    let result = live_agent_listing().ok()?;
    checked_agent_statuses(&result)
}

/// One live `agent list` reply, or the last-attempt failure kind when
/// Herdr could not be asked or its reply had no usable `agents` array —
/// the single round trip [`live_agent_statuses`] and [`live_open_counts`]
/// each fold. Card `20261209-b-648fa2`: one retry, then the kind of the
/// last attempt. [`RealDispatchStore::recheck_admission`] uses
/// [`live_agent_listing_fresh`] instead, so a failure under the fleet lock
/// fails closed rather than retrying into a later roster.
fn live_agent_listing() -> Result<CommandResult, AgentListError> {
    mv_engine::mv_herdr::run::list_agents()
}

/// One `agent list` with no retry. [`RealDispatchStore::recheck_admission`]
/// asks this under the fleet lock so a transient failure fails closed
/// (every recorded task stays occupied) instead of sleeping on the lock
/// and retrying into a roster that may omit a pane another drain just
/// created. [`mv_engine::queue::DrainHost::begin_round`] takes the same
/// single attempt once per drain round and memos it for occupancy;
/// admission still calls this itself at the moment it admits.
fn live_agent_listing_fresh() -> Result<CommandResult, AgentListError> {
    mv_engine::mv_herdr::run::list_agents_fresh()
}

/// `result`'s agent-status map, or `None` when `result.agents` is missing
/// or not a JSON array. An exit-0 Herdr reply with a `result` object but no
/// usable `agents` field (version skew, a partial write, a Herdr-side bug)
/// is a listing failure, not an empty roster, and must fail closed exactly
/// like a process or protocol error — folding it to `Some(HashMap::new())`
/// would read every live, unrecorded task fleet-wide as gone and zero out
/// [`fleet_open_counts`], the opposite of "an unknown never frees a slot"
/// (card `20261117-b-d49eb3`). An `agents` array that is present but empty
/// is a genuine "nobody live" answer and still folds to `Some(empty)`.
/// Both the fleet and per-seat counts use this validation before folding
/// a listing, so a missing `agents` field stays unknown.
fn checked_agent_statuses(result: &CommandResult) -> Option<HashMap<String, String>> {
    result
        .payload
        .as_ref()
        .and_then(|p| p["result"]["agents"].as_array())?;
    Some(agent_status_by_name(result))
}

/// Whether a Herdr `agent_status` counts as "open" for a seat cap —
/// Python's `_OPEN_AGENT_STATES` (`accounts.py:623-624`): only
/// `working`/`blocked` hold a slot. `unknown` is excluded on purpose, by
/// Python's own stated rationale — "not evidence of anything, open or
/// otherwise", the same reason `is_terminal_for_turn` excludes it — so a
/// flaky or just-restarted Herdr never holds a seat's cap hostage on a
/// guess. Critic finding 3 (card `20261105-b-5e4d10`): this used to also
/// match `unknown`, overcounting against a cap until the status resolved.
#[cfg(test)]
fn is_open_agent_status(status: &str) -> bool {
    matches!(status, "working" | "blocked")
}

/// Every agent `name` Herdr's listing reports, with its raw
/// `agent_status` — Python's `status_by_name` (`accounts.py:816-819`),
/// which [`mv_engine::seatstate::startup_cap_counts`] consults to tell "Herdr already calls this
/// one open" (already counted by [`mv_engine::seatstate::working_cap_counts`]) from "Herdr has not
/// caught up on it yet".
fn agent_status_by_name(result: &CommandResult) -> HashMap<String, String> {
    let mut statuses = HashMap::new();
    let Some(agents) = result
        .payload
        .as_ref()
        .and_then(|p| p["result"]["agents"].as_array())
    else {
        return statuses;
    };
    for agent in agents {
        let Some(status) = agent["agent_status"].as_str() else {
            continue;
        };
        if let Some(name) = agent["name"].as_str().filter(|name| !name.is_empty()) {
            statuses.insert(name.to_string(), status.to_string());
        }
        // Pane-only history rows look this map up by `task.pane` when
        // `task.agent` is None (`live_status_for_task`).
        if let Some(pane) = agent["pane_id"].as_str().filter(|pane| !pane.is_empty()) {
            statuses.insert(pane.to_string(), status.to_string());
        }
    }
    statuses
}

/// Latest routing-log task per occupancy join key, across every configured
/// project — Python's `latest` dict (`accounts.py:769-781`). A name is
/// reissued once its previous occupant is no longer live (`naming.py`), so
/// several routing-log records sharing one reissued name must collapse to
/// the newest dispatch — the one whose own account this lane's counts
/// should answer about, not whichever record happened to be read first.
/// Ordered by [`mv_state::tasks::SweepTask::dispatch_ordinal`] (the log's
/// own append order), never by `sweep_tasks`'s returned order, which is an
/// alphabetical task-id sort with no chronology of its own. Critic finding
/// 4 (card `20261105-b-5e4d10`).
///
/// The join key is the agent name when `task.agent` is present, otherwise
/// `task.pane` — the same order [`live_status_for_task`] looks a task up
/// (card `20261211-b-9cfbb4`), so a pane-only row still occupies its
/// seat's cap.
#[cfg(test)]
fn latest_tasks_by_agent(config: &Config) -> HashMap<String, mv_state::tasks::SweepTask> {
    mv_engine::seatstate::latest_cap_tasks(config).unwrap()
}

/// Seat-cap / fleet occupancy join key for a routing-log task: agent name
/// when present and non-empty, otherwise pane id. Matches the lookup
/// order in [`live_status_for_task`]. `pub(super)` so council's `latest`
/// map keys the same way.
pub(super) fn occupancy_join_key(task: &mv_state::tasks::SweepTask) -> Option<&str> {
    task.agent
        .as_deref()
        .filter(|name| !name.is_empty())
        .or_else(|| task.pane.as_deref().filter(|pane| !pane.is_empty()))
}

/// Shared routing-log attribution, also used by fleet occupancy.
pub(crate) fn resolve_task_account<'a>(
    task: &mv_state::tasks::SweepTask,
    config: &'a Config,
) -> Option<&'a Account> {
    mv_engine::seatstate::resolve_task_account(task, config)
}

#[cfg(test)]
fn live_seat_counts(
    statuses: &HashMap<String, String>,
    latest: &HashMap<String, mv_state::tasks::SweepTask>,
    config: &Config,
) -> HashMap<String, u32> {
    mv_engine::seatstate::working_cap_counts(statuses, latest, config)
}

#[cfg(test)]
fn grace_open_counts(
    config: &Config,
    statuses: &HashMap<String, String>,
    latest: &HashMap<String, mv_state::tasks::SweepTask>,
    now: time::OffsetDateTime,
) -> HashMap<String, u32> {
    mv_engine::seatstate::startup_cap_counts(config, statuses, latest, now)
}

/// One live `agent list` call, folded into per-seat open counts —
/// `None` when Herdr could not be asked or its listing is malformed,
/// allowing a capped seat with a visible warning rather than claiming it
/// is full; `Some` otherwise, even if no seat is open. Startup grace is
/// folded in here so every caller sees the post-start grace window
/// without having to ask for it separately.
fn live_open_counts(
    config: &Config,
) -> Result<Option<HashMap<String, u32>>, mv_state::log::HistoryUnreadable> {
    // Read even if Herdr is unavailable: unknown history is not a free seat.
    mv_engine::seatstate::latest_cap_tasks(config)?;
    match live_agent_listing() {
        Ok(result) => {
            if checked_agent_statuses(&result).is_some() {
                Ok(Some(open_counts_from_listing(config, &result)?))
            } else {
                Ok(None)
            }
        }
        Err(kind) => {
            warn_unknown_seat_count(Some(kind));
            Ok(None)
        }
    }
}

fn unknown_seat_count_warning(kind: Option<AgentListError>) -> String {
    let unreachable = match kind {
        Some(kind) => format!("Herdr unreachable: {kind}"),
        None => "Herdr unreachable".to_owned(),
    };
    format!(
        "warning: open-agent count unreadable ({unreachable}); \
         per-seat caps unchecked, fleet-wide max_concurrent still enforced"
    )
}

fn warn_unknown_seat_count(kind: Option<AgentListError>) {
    eprintln!("{}", unknown_seat_count_warning(kind));
}

/// [`live_open_counts`]'s fold of an already-fetched `agent list` reply.
fn open_counts_from_listing(
    config: &Config,
    result: &CommandResult,
) -> Result<HashMap<String, u32>, mv_state::log::HistoryUnreadable> {
    let Some(payload) = result.payload.as_ref() else {
        return mv_engine::seatstate::latest_cap_tasks(config).map(|_| HashMap::new());
    };
    Ok(mv_engine::seatstate::cap_counts_from_payload_checked(
        config,
        payload,
        time::OffsetDateTime::now_utc(),
    )?
    .unwrap_or_default())
}

/// One chain entry's config, joined with the live seatstate reads
/// `mv_engine::seatstate` already exposes (cap/lend, `unavailable_until`
/// still not parsed — no scenario in this lane's conformance group sets
/// it) and, for a *capped* seat only, a live per-seat open-agent count
/// (card `20261102-b-15ee38`) folded from `live_counts` — `None` there
/// (Herdr could not be asked, or was never asked because nothing in this
/// chain is capped) reads as "unreadable", same as before this card.
/// `live_counts` is computed once per `plan`/`dispatch` call, outside this
/// function, so a chain of several capped seats costs one Herdr round
/// trip rather than one per seat — Python's own `_open_counts` caching for
/// the same reason.
fn seat_from_account(
    account: &Account,
    config_dir: &Path,
    live_counts: &Option<HashMap<String, u32>>,
    quota: &selector::QuotaSnapshot,
    seat_max_lanes: Option<u32>,
) -> Result<Seat, mv_state::breaker_store::StoreError> {
    // Card 20261207-b-540d0a: the operator's `[seats.<seat>] max_lanes`
    // ceiling joins the state-file cap; the lower of the two applies.
    let cap = engine_dispatch::seat_limit(
        mv_engine::seatstate::get_cap(config_dir, &account.name)?,
        seat_max_lanes,
    );
    let open_count = cap.and_then(|_| {
        live_counts
            .as_ref()
            .map(|counts| counts.get(&account.short).copied().unwrap_or(0))
    });
    let (quota_primary_percent, quota_secondary_percent) = quota
        .gauges
        .get(&account.pool)
        .map(|entry| {
            super::accounts::fresh_window_percents(entry, config_dir, &account.pool, quota.now)
        })
        .transpose()?
        .unwrap_or((None, None));
    Ok(Seat {
        name: account.name.clone(),
        vendor: account.vendor.clone(),
        pool: account.pool.clone(),
        kind: account.kind.clone(),
        available: account.available,
        unavailable_reason: account.unavailable_reason.clone(),
        unavailable_until: None,
        lent: mv_engine::seatstate::is_lent(config_dir, &account.name)?,
        // Selector still sees a model here: chain validation only checks
        // `[roles.<role>.models]` when that table exists. A miss is turned
        // into `NeedsConfig` by [`model_for_account`], not a panic.
        has_model: true,
        roles_allowed: account
            .roles_allowed
            .as_ref()
            .map(|roles| roles.iter().map(|r| r.config_key().to_string()).collect()),
        max_brief_chars: account.max_brief_chars.map(|v| v as usize),
        has_command: !account.command.trim().is_empty(),
        cap,
        open_count,
        quota_primary_percent,
        quota_secondary_percent,
        local_alive: (account.vendor == "local")
            .then(|| selector::HttpLocalLivenessProbe.probe(&account.name, &account.health_url)),
    })
}

/// Evaluate one pool gauge candidate using [`selector::QuotaSnapshot`]'s own
/// freshness, manual-reset, rate-limit, and headroom rules.
fn pool_gauge_eval(
    entry: &mv_state::gauge::GaugeEntry,
    pool: &str,
    policy: mv_config::load::DispatchQuota,
    breakers: &mv_state::breaker_store::BreakerMap,
    now: time::OffsetDateTime,
) -> (
    Option<time::OffsetDateTime>,
    Option<selector::QuotaHeadroom>,
    Option<time::OffsetDateTime>,
) {
    let mut gauges = mv_state::gauge::GaugeMap::new();
    gauges.insert(pool.to_owned(), entry.clone());
    let mut pool_breakers = mv_state::breaker_store::BreakerMap::new();
    if let Some(breaker) = breakers.get(pool) {
        pool_breakers.insert(pool.to_owned(), breaker.clone());
    }
    let mut eval_policy = policy;
    eval_policy.enabled = true;
    let probe = selector::QuotaSnapshot {
        policy: eval_policy,
        gauges,
        breakers: pool_breakers,
        now,
    };
    let rate_limited_until = policy
        .enabled
        .then(|| probe.rate_limited_until(pool))
        .flatten();
    let headroom = probe.headroom(pool);
    let latest_observed = entry
        .observed_at
        .as_deref()
        .into_iter()
        .chain(mv_engine::limits::secondary_observed_at(entry))
        .filter_map(mv_engine::breaker::parse_stored_timestamp)
        .max();
    (rate_limited_until, headroom, latest_observed)
}

/// Order two gauge readings sharing `pool` so the more constraining (and on
/// ties, fresher) active reading wins regardless of account declaration order.
fn compare_pool_gauges(
    a: &mv_state::gauge::GaugeEntry,
    b: &mv_state::gauge::GaugeEntry,
    pool: &str,
    policy: mv_config::load::DispatchQuota,
    breakers: &mv_state::breaker_store::BreakerMap,
    now: time::OffsetDateTime,
) -> std::cmp::Ordering {
    let (a_rl, a_headroom, a_obs) = pool_gauge_eval(a, pool, policy, breakers, now);
    let (b_rl, b_headroom, b_obs) = pool_gauge_eval(b, pool, policy, breakers, now);

    a_rl.cmp(&b_rl)
        .then_with(|| {
            match (
                a_headroom.map(|h| h.used_percent),
                b_headroom.map(|h| h.used_percent),
            ) {
                (Some(au), Some(bu)) => au.total_cmp(&bu),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            }
        })
        .then_with(|| {
            match (
                a_headroom.and_then(|h| h.projected_threshold_at),
                b_headroom.and_then(|h| h.projected_threshold_at),
            ) {
                // Earlier projected threshold breach before reset is more constraining.
                (Some(ap), Some(bp)) => bp.cmp(&ap),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            }
        })
        .then_with(|| {
            match (
                a_headroom.and_then(|h| h.pace),
                b_headroom.and_then(|h| h.pace),
            ) {
                // Lower pace ratio `r` is more constraining.
                (Some(ap), Some(bp)) => bp.total_cmp(&ap),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            }
        })
        .then_with(|| a_obs.cmp(&b_obs))
        .then_with(|| {
            serde_json::to_string(a)
                .ok()
                .cmp(&serde_json::to_string(b).ok())
        })
}

/// Read-only normalized quota snapshot for dispatch seat selection, built
/// from the same [`super::accounts::read_seat_gauge`] view used by `accounts`
/// and `board`. When multiple accounts share a pool, keeps the most
/// constraining (and on ties, freshest) reading for that pool regardless of
/// account name order.
fn dispatch_quota_snapshot(
    config: &Config,
    state_dir: &Path,
) -> Result<selector::QuotaSnapshot, mv_state::breaker_store::StoreError> {
    let mut quota = selector::QuotaSnapshot::load(config.dispatch_quota, state_dir)?;
    let stored = std::mem::take(&mut quota.gauges);
    let mut accounts: Vec<&Account> = config.accounts.values().collect();
    accounts.sort_by(|a, b| a.name.cmp(&b.name));
    let mut configured_pools = std::collections::HashSet::new();
    for account in accounts {
        configured_pools.insert(account.pool.as_str());
        if let Some(gauge) =
            super::accounts::read_seat_gauge(account, state_dir, &stored, quota.now).display
        {
            match quota.gauges.entry(account.pool.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(gauge);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if compare_pool_gauges(
                        &gauge,
                        slot.get(),
                        &account.pool,
                        quota.policy,
                        &quota.breakers,
                        quota.now,
                    )
                    .is_gt()
                    {
                        slot.insert(gauge);
                    }
                }
            }
        }
    }
    for (pool, entry) in stored {
        if !configured_pools.contains(pool.as_str()) {
            quota.gauges.insert(pool, entry);
        }
    }
    Ok(quota)
}

/// Account `model`, else `[roles.<role>.models.<kind>]`. `[roles.<role>]`
/// is optional at load — `validate_chain_entry` only checks models when
/// that table exists — so a miss is a config error, never a panic.
fn model_for_account(
    account: &Account,
    role_settings: Option<&RoleSettings>,
    role_display: &str,
) -> Result<String, EngineError> {
    if let Some(model) = &account.model {
        return Ok(model.clone());
    }
    if let Some(model) =
        role_settings.and_then(|settings| settings.models.get(&account.kind).cloned())
    {
        return Ok(model);
    }
    if account.kind == "antigravity" {
        return Ok(String::new());
    }
    Err(EngineError::NeedsConfig(format!(
        "{role_display} has no model for kind {:?}",
        account.kind
    )))
}

/// True when every skip was marked transient at its construction site.
/// The marker is a typed field on [`selector::Skip`], never inferred
/// from [`selector::Skip::reason`] text and never from matching the
/// whole [`selector::Cause::Unavailable`] kind (that kind also covers
/// operator-disabled and lent-off seats, which must keep today's
/// chain-exhausted text for `dispatch-chain-exhausted` and
/// `dispatch-degrade-once-budget`).
fn chain_exhausted_skips_are_transient(skipped: &[selector::Skip]) -> bool {
    !skipped.is_empty() && skipped.iter().all(|s| s.transient)
}

/// Printed only when a seat outside the chain would have had room
/// ([`RefusalContext::room_outside_chain`]): anywhere else it blames routing
/// for a refusal that caps, quota, or flags caused. The selector ends its own
/// generic refusal with this same sentence.
const ROUTE_BY_PATH: &str =
    "Multiverse will not route to an account outside the chain (route by path, never by quota).";

/// What a chain-exhausted refusal can say beyond the skips themselves. The
/// default claims nothing.
#[derive(Debug, Default)]
struct RefusalContext {
    /// The flag that excluded each [`selector::Cause::VendorExcluded`] seat.
    excluded_by: BTreeMap<String, &'static str>,
    /// A configured seat the chain does not name would have taken this
    /// dispatch.
    room_outside_chain: bool,
}

/// The flag behind each vendor-excluded seat in `skipped`, read from the
/// exclusion trail's notes ([`engine_dispatch::author_exclusions`]), which
/// name the first source that excluded each vendor.
fn excluding_flags(
    skipped: &[selector::Skip],
    config: &Config,
    notes: &[String],
) -> BTreeMap<String, &'static str> {
    skipped
        .iter()
        .filter(|skip| skip.cause == selector::Cause::VendorExcluded)
        .filter_map(|skip| {
            let prefix = format!("{:?} ", config.accounts.get(&skip.seat)?.vendor);
            let note = notes.iter().find(|note| note.starts_with(&prefix))?;
            let flag = if note.ends_with("--reviewing)") {
                "--reviewing"
            } else {
                "--exclude-vendor"
            };
            Some((skip.seat.clone(), flag))
        })
        .collect()
}

/// One seat's real cause in a few words: `grok at its cap 6/6`, `codex at its
/// quota ceiling 93%`, `claude excluded by --exclude-vendor`. Any other skip
/// keeps the selector's own reason.
fn skip_cause(skip: &selector::Skip, context: &RefusalContext) -> String {
    let seat = &skip.seat;
    let reason = &skip.reason;
    let cause = match skip.cause {
        // `seatstate::cap_status`'s two shapes.
        selector::Cause::AtCapacity => reason
            .strip_prefix("at cap: ")
            .and_then(|rest| rest.split_once(" open agents"))
            .map(|(counts, _)| format!("at its cap {counts}"))
            .or_else(|| {
                let (open, rest) = reason.split_once(" counted, cap ")?;
                let cap = rest.split(' ').next()?;
                Some(format!("over its cap {open}/{cap}"))
            }),
        selector::Cause::Draining => reason
            .strip_prefix("quota hard ceiling ")
            .and_then(|rest| rest.split_once("% used"))
            .map(|(percent, _)| format!("at its quota ceiling {percent}%")),
        selector::Cause::VendorExcluded => context
            .excluded_by
            .get(seat)
            .map(|flag| format!("excluded by {flag}")),
        _ => None,
    };
    match cause {
        Some(cause) => format!("{seat} {cause}"),
        None => format!("{seat}: {reason}"),
    }
}

/// Every skipped seat's [`skip_cause`], on one line.
fn seat_causes(skipped: &[selector::Skip], context: &RefusalContext) -> String {
    skipped
        .iter()
        .map(|skip| skip_cause(skip, context))
        .collect::<Vec<_>>()
        .join("; ")
}

/// What opens the [`seat_causes`] line of a refusal.
const NO_SEAT_ADMITTED: &str = "No seat was admitted: ";

/// The [`seat_causes`] line inside a rendered refusal, for a drain's skip
/// reason. `None` when the seats are not what refused.
fn refusal_causes(refusal: &str) -> Option<&str> {
    refusal
        .lines()
        .find_map(|line| line.strip_prefix(NO_SEAT_ADMITTED))
}

/// How every chain-exhausted refusal ends: one line naming each seat's cause,
/// then [`ROUTE_BY_PATH`] only where it is true.
fn refusal_tail(skipped: &[selector::Skip], context: &RefusalContext) -> String {
    let mut tail = format!("{NO_SEAT_ADMITTED}{}", seat_causes(skipped, context));
    if context.room_outside_chain {
        tail.push('\n');
        tail.push_str(ROUTE_BY_PATH);
    }
    tail
}

/// The selector's exhaustion error inside `error`, when the seats are what
/// refused.
fn exhausted_chain(
    error: &mut engine_dispatch::DispatchError,
) -> Option<&mut selector::ChainExhaustedError> {
    match error {
        engine_dispatch::DispatchError::ChainExhausted(err)
        | engine_dispatch::DispatchError::Wait(selector::WaitError::ChainExhausted(err))
        | engine_dispatch::DispatchError::Wait(selector::WaitError::TimedOut {
            error: err, ..
        }) => Some(err),
        _ => None,
    }
}

/// Ends the selector's own message with [`refusal_tail`] in place of its
/// unconditional [`ROUTE_BY_PATH`]. The messages without that sentence
/// (every seat at its cap, a `queue`/`warn` policy stop) already name their
/// causes on one line and stay as they are.
fn retail_selector_message(err: &mut selector::ChainExhaustedError, context: &RefusalContext) {
    if let Some(body) = err.message.strip_suffix(ROUTE_BY_PATH) {
        err.message = format!("{body}{}", refusal_tail(&err.skipped, context));
    }
}

/// The one line a `--wait-for-seat` dispatch prints on stderr before its
/// first sleep. Without it a caller that gives up on the wait (a tool
/// timeout, Ctrl-C) sees a dispatch that printed nothing and started nothing.
fn wait_notice(message: &str, limit_seconds: f64) -> String {
    let first = message.lines().next().unwrap_or(message);
    format!("dispatch: nothing started yet (--wait-for-seat, up to {limit_seconds:.0}s): {first}")
}

fn render_chain_exhausted(
    err: &selector::ChainExhaustedError,
    role_display: &str,
    project: &str,
) -> String {
    render_chain_exhausted_with_source(
        err,
        role_display,
        project,
        false,
        &RefusalContext::default(),
    )
}

fn chain_source_note(locally_overridden: bool) -> &'static str {
    if locally_overridden {
        " (.multiverse/roster.toml overrides config.toml)"
    } else {
        ""
    }
}

fn render_chain_exhausted_with_source(
    err: &selector::ChainExhaustedError,
    role_display: &str,
    project: &str,
    locally_overridden: bool,
    context: &RefusalContext,
) -> String {
    let bullets = err
        .skipped
        .iter()
        .map(|s| format!("  - {}: {}", s.seat, s.reason))
        .collect::<Vec<_>>()
        .join("\n");
    let mut message = format!(
        "\nevery account in the {role_display} chain for '{project}'{} is unavailable:\n{bullets}",
        chain_source_note(locally_overridden)
    );
    // When every skip is marked transient, the chain is fine and the
    // seats will free; say so after the bullets and before the closing
    // cause line. Any configuration skip gets no such hint.
    //
    // The fleet dispatch queue parks a chain whose seats are at a cap or a
    // quota ceiling (`queue::seats_to_wait_for`), so the operator reads this
    // only when the queue was off, declined, or could not help (every seat
    // fenced); the hint therefore does not name the queue as an option.
    if chain_exhausted_skips_are_transient(&err.skipped) {
        message.push('\n');
        message.push_str(
            "Every seat in the chain is busy or out of quota, not misconfigured: retry later, or add --wait-for-seat.",
        );
    }
    if err.policy == Some(selector::FallbackPolicy::DegradeOnce) {
        message.push_str(&format!(
            "\n\n{role_display}'s fallback policy is degrade_once, which accepts only one \
             step down the chain before refusing. That step is already spent on the seats \
             above, so any seat further down the chain was never tried."
        ));
    }
    message.push('\n');
    message.push_str(&refusal_tail(&err.skipped, context));
    // Python `cli.py:14929` prints AccountSelectionError as
    // `print(f"\n{exc}\n")`, which adds a trailing blank line after this
    // body. The leading `\n` is already in the message; this trailing `\n`
    // is the other half. Found via `conformance/diff_fuzz.py` seed 9000.
    message.push('\n');
    message
}

fn unix_now() -> i64 {
    mv_core::time::now_utc().unix_timestamp()
}

fn unreadable_grant_state_warning(err: &impl std::fmt::Display) -> String {
    format!("warning: grant state unreadable ({err}); grants ignored, ordinary caps enforced")
}

fn warn_unreadable_grant_state(err: &impl std::fmt::Display) {
    eprintln!("{}", unreadable_grant_state_warning(err));
}

/// Read `grant-state.json` for plan-time checks without creating `dispatch.lock`
/// when no grant state file exists yet (so `--dry-run` stays read-only on a
/// clean state directory). Whenever `grant-state.json` exists — or `metadata`
/// fails with anything other than `NotFound` — delegates to `grant_store::load`
/// so reads are serialized under `dispatch.lock`. On a load error, emits one
/// warning via `emit_warning` and returns empty grant state so ordinary
/// fleet/seat/project caps still hold without blocking dispatch fleet-wide.
fn load_grants_for_plan_with_warn(
    state_dir: &Path,
    warned: &std::cell::Cell<bool>,
    mut emit_warning: impl FnMut(&str),
) -> mv_state::grant_store::GrantState {
    let path = mv_state::grant_store::store_path(state_dir);
    match std::fs::metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            mv_state::grant_store::GrantState::default()
        }
        Ok(_) | Err(_) => match mv_state::grant_store::load(state_dir) {
            Ok(state) => state,
            Err(err) => {
                if !warned.replace(true) {
                    emit_warning(&unreadable_grant_state_warning(&err));
                }
                mv_state::grant_store::GrantState::default()
            }
        },
    }
}

fn load_grants_for_plan(
    state_dir: &Path,
    warned: &std::cell::Cell<bool>,
) -> mv_state::grant_store::GrantState {
    load_grants_for_plan_with_warn(state_dir, warned, |msg| eprintln!("{msg}"))
}

/// Fleet readers annotate the culprit in `reason`; local readers leave it bare.
pub(super) fn routing_history_refusal(
    project: &str,
    error: mv_state::log::HistoryUnreadable,
) -> String {
    if error.reason.starts_with("project ")
        && !error.reason.starts_with(&format!("project {project:?}: "))
    {
        format!("while dispatching to {project:?}: {error}")
    } else {
        format!("project {project:?}: {error}")
    }
}

fn to_engine_error(
    error: engine_dispatch::DispatchError,
    role_display: &str,
    project: &str,
) -> EngineError {
    match error {
        engine_dispatch::DispatchError::ChainExhausted(chain_err)
            if chain_err
                .skipped
                .iter()
                .any(|skip| skip.cause == selector::Cause::AdmissionState) =>
        {
            EngineError::Refused(chain_err.to_string())
        }
        engine_dispatch::DispatchError::ChainExhausted(chain_err) => {
            EngineError::NeedsConfig(render_chain_exhausted(&chain_err, role_display, project))
        }
        // A fleet halt is `EXIT_ERROR` (1), matching `commands::mod::
        // authorization`'s own fixed halt refusal and Python's
        // `cli.py:3277-3283` — never `EXIT_NEEDS_CONFIG` (3), which is for
        // a config/selection problem, not an operator-imposed pause.
        // `EngineError::FleetHalted` keeps the real reason and "use
        // --force" wording `DispatchError`'s own `Display` already
        // renders (rather than discarding it for a generic message) and
        // lets `run` recognize this specific refusal to skip the
        // warnings Python never reaches once it has exited on its own
        // halt check, ahead of both of them.
        halt @ (engine_dispatch::DispatchError::FleetHaltActive { .. }
        | engine_dispatch::DispatchError::FleetHaltUnreadable { .. }) => {
            EngineError::FleetHalted(halt.to_string())
        }
        park @ (engine_dispatch::DispatchError::QuotaParked { .. }
        | engine_dispatch::DispatchError::QuotaParkUnreadable { .. }) => {
            EngineError::QuotaParked(park.to_string())
        }
        // Card 20261207-b-540d0a: a seat-pinned project whose seat cannot
        // take this dispatch refuses as an operation (`EXIT_ERROR`), naming
        // the seat and its cap, rather than as a selection question.
        pin @ (engine_dispatch::DispatchError::SeatPinUnavailable { .. }
        | engine_dispatch::DispatchError::SeatPinExcluded { .. }) => {
            EngineError::Refused(pin.to_string())
        }
        engine_dispatch::DispatchError::AdmissionState(error) => {
            EngineError::Refused(error.to_string())
        }
        engine_dispatch::DispatchError::Wait(selector::WaitError::ChainExhausted(ref error))
            if error
                .skipped
                .iter()
                .any(|skip| skip.cause == selector::Cause::AdmissionState) =>
        {
            EngineError::Refused(error.to_string())
        }
        engine_dispatch::DispatchError::RoutingHistoryUnreadable(history) => {
            EngineError::Refused(routing_history_refusal(project, history))
        }
        // A fleet-cap refusal already leads with the `workers N/CAP` count
        // in `DispatchError`'s own `Display` (card `20261122-b-8a6be8`).
        other => EngineError::NeedsConfig(other.to_string()),
    }
}

/// [`to_engine_error`], wrapped in [`EngineError::AtCapacity`] when
/// `queue_gate` is open and `error` is a cap refusal the fleet dispatch
/// queue may park ([`mv_engine::queue::is_capacity_refusal`]).
fn capacity_engine_error(
    error: engine_dispatch::DispatchError,
    queue_gate: bool,
    role_display: &str,
    project: &str,
) -> EngineError {
    let capped = queue_gate && mv_engine::queue::is_capacity_refusal(&error);
    let refusal = to_engine_error(error, role_display, project);
    if capped {
        EngineError::AtCapacity(Box::new(refusal))
    } else {
        refusal
    }
}

/// A minimal JSON string literal for `value` — `mv-cli` has no production
/// `serde_json` dependency (it is a dev-dependency only, for tests), and
/// widening `Cargo.toml` to add one is outside this file's write scope, so
/// `record_dispatch`'s `title=` field (critic finding 9) is escaped by hand
/// rather than by pulling in a JSON library for one field. Quotes,
/// backslashes, and the standard short escapes are covered; any other
/// control character falls back to `\u00XX`. Unlike Python's
/// `json.dumps(..., ensure_ascii=True)` default, a non-ASCII character is
/// left as UTF-8 rather than `\uXXXX`-escaped — still valid JSON, just not
/// byte-identical to the Python oracle's own encoding.
fn json_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

const CARD_RULE: &str =
    "──────────────────────────────────────────────────────────────────────────";

fn section(out: &mut String, title: &str) {
    out.push_str(&format!("\n{title}\n{CARD_RULE}\n"));
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn wrap_prompt(prompt: &str) -> String {
    let mut out = String::new();
    let mut column = 0;
    for word in prompt.split_whitespace() {
        if column > 0 {
            if column + 1 + word.chars().count() > 72 {
                out.push('\n');
                column = 0;
            } else {
                out.push(' ');
                column += 1;
            }
        }
        for c in word.chars() {
            if column == 72 {
                out.push('\n');
                column = 0;
            }
            out.push(c);
            column += 1;
        }
    }
    indent(&out)
}

fn task_prompt(task_dir: &Path) -> String {
    format!("Read `{}` and execute it. Follow its write scope exactly. Write your findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
        task_dir.join("brief.md").display(), task_dir.join("result.md").display(), task_dir.join("status").display())
}

/// Seat `command` on [`PreparedLaunch`]: `Some` when the account command has
/// a non-whitespace program, `None` when it is empty or whitespace-only so
/// [`runner::pane_label`] falls back to `kind`. Shared by the `--dry-run`
/// preview and [`RealDispatchStore::prepare`] so the pane-rename line cannot
/// drift (card `20261208-b-5f847a`).
fn launch_command(account: &Account) -> Option<String> {
    (!account.command.trim().is_empty()).then(|| account.command.clone())
}

/// The complete Python plan-card structure. All work here is prediction or
/// local reading: no store preparation, pane calls, copies, or log writes.
fn render_card(
    resolved: &Resolved,
    request: &Request,
) -> Result<(String, Option<String>), EngineError> {
    let refused = |e: RunnerError| EngineError::Refused(e.to_string());
    let mut store = RealDispatchStore::new(resolved.clone(), request);
    store.isolated = store.write_scope != "none";
    let cwd = if let Some(into) = &resolved.into {
        if !store.isolated {
            return Err(EngineError::Refused(format!(
                "--into requires a writing role; {} has write scope \"none\"",
                resolved.role_display
            )));
        }
        if !mv_state::paths::is_valid_task_id(into) {
            return Err(EngineError::Refused(format!(
                "invalid --into task id {into:?}"
            )));
        }
        let lane = resolved
            .project_root
            .join(".multiverse/worktrees")
            .join(into);
        if !lane.join(".git").is_file() {
            return Err(EngineError::Refused(format!(
                "--into {into:?}: no existing lane at {}",
                lane.display()
            )));
        }
        lane
    } else if store.isolated {
        resolved
            .project_root
            .join(".multiverse/worktrees")
            .join(&resolved.task_id)
    } else {
        resolved.project_root.clone()
    };
    let mut inputs = Vec::new();
    let mut context = Vec::new();
    let mut seen = HashSet::new();
    let invocation_cwd =
        std::env::current_dir().map_err(|e| EngineError::Refused(e.to_string()))?;
    for raw in request.inputs.iter().filter(|_| store.isolated) {
        let source = resolve_user_path(raw, &invocation_cwd).map_err(EngineError::Refused)?;
        let basename = source
            .file_name()
            .ok_or_else(|| EngineError::Refused(format!("--input {raw:?}: no file name")))?;
        if !source.is_file() || !seen.insert(basename.to_owned()) {
            return Err(EngineError::Refused(format!(
                "--input {raw:?}: not a file or duplicate basename"
            )));
        }
        let relative = PathBuf::from(".multiverse/inputs")
            .join(&resolved.task_id)
            .join(basename);
        context.push(format!("Input file: `{}` — copied in from {} before you started; read it at that path, not the original.", relative.display(), source.display()));
        inputs.push((source, cwd.join(relative)));
    }
    let brief = store
        .build_brief(&cwd, context, &resolved.role_display)
        .map_err(refused)?;
    let account = &store.account;
    let project = &resolved.config.projects[&resolved.project_name];
    let name = runner::naming::agent_name(
        &resolved.project_name,
        role_short(resolved.role),
        None,
        &account.short,
        project.short.as_deref().unwrap_or(""),
    )
    .map_err(refused)?;
    let paths = cwd.join(".multiverse/tasks").join(&resolved.task_id);
    // Card 20261219-b-888291: preview which cited results would be copied
    // — resolved and read like a real launch, never written.
    let cited = resolve_cited_results(
        &resolved.project_root,
        &cited_task_ids(&resolved.task_text, &[&resolved.task_id]),
    );
    let prompt = task_prompt(&paths);
    let title = resolved_title(request.title.as_deref(), &resolved.task_text)?;
    let mut out = format!("DRY RUN — nothing was created. No pane, no agent, no files, no log entry.\n\nCARD  {}\n{CARD_RULE}\n", resolved.task_id);
    out.push_str(&format!("  role        {}\n  column      {}  (stage, not a role — spec §12)\n  harness     {}{}\n  model       {}\n  account     {}   (pool: {})\n  cwd         {}\n  agent       {}\n  write scope {}\n", resolved.role_display, capitalize(&store.column), account.kind,
        if account.kind == "grok" { "   ⚠ no state integration available — heuristic detection only" } else { "" },
        store.model, account.name, account.pool, cwd.display(), name, store.write_scope));
    if store.isolated {
        for path in &request.scope {
            out.push_str(&format!("  scope       {path}\n"));
        }
    }
    if let Some(into) = &resolved.into {
        out.push_str(&format!("  into        {into}  (adopts that task's existing lane — `git worktree add` is not run)\n"));
    }
    section(
        &mut out,
        "ACCOUNT SELECTION  (spec §7 — explicit and logged, never inferred)",
    );
    out.push_str(&format!(
        "  project     {}  →  {}\n  chain       {}\n",
        resolved.project_name,
        resolved.project_root.display(),
        format_args!(
            "{}{}",
            resolved.chain_names.join(" → "),
            chain_source_note(resolved.locally_overridden)
        ),
    ));
    if let Some(pref) = resolved
        .selection
        .preference
        .as_ref()
        .filter(|p| !p.is_empty())
    {
        let source = pref
            .source
            .map(selector::PreferenceSource::label)
            .unwrap_or("preference");
        out.push_str(&format!(
            "  prefer      {} ({source})\n",
            pref.seats.join(" → ")
        ));
    }
    out.push_str(&format!(
        "  selected    {}\n  outcome     {}\n  reason      {}\n",
        account.name, store.outcome, store.reason
    ));
    if let Some(seat) = &resolved.pinned_seat {
        out.push_str(&format!(
            "  pinned      {seat} (project seat; no fallback to another seat)\n"
        ));
    }
    if resolved.single_vendor_review {
        out.push_str(
            "  review      single_vendor_review (Critic on the pinned seat's own vendor)\n",
        );
    }
    for note in &resolved.exclusion_notes {
        out.push_str(&format!("  excluded    {note}\n"));
    }
    for skip in &resolved.selection.skipped {
        out.push_str(&format!("  skipped     {}: {}\n", skip.seat, skip.reason));
    }
    out.push_str(&format!(
        "  env         {}={}\n",
        account.config_dir_var,
        account.config_dir.as_raw()
    ));
    out.push_str(&format!(
        "  env         MULTIVERSE_CONFIG={}\n  env         MULTIVERSE_STATE_DIR={}\n",
        resolved.config.source_path.display(),
        resolved.config_dir.display()
    ));
    let sandboxed = match store.reader_sandbox() {
        Some(_) => runner::reader_sandbox_applies(resolved.role.config_key(), &account.kind),
        None => Ok(false),
    };
    if let Ok(true) = sandboxed {
        out.push_str(&format!(
            "  sandbox     {} runs launch.sh; the project is read-only except .multiverse/\n",
            runner::SANDBOX_EXEC_PATH
        ));
    }
    section(
        &mut out,
        "WOULD LOG  (not written — routing.log is untouched on a dry run)",
    );
    // A real dispatch's routing-log line always leads with a timestamp and
    // trails with `branch=` (`RealDispatchStore::record_dispatch` below) —
    // this preview previously omitted both. `branch=` is always empty here
    // regardless of write scope: no worktree exists yet on a dry run, same
    // as Python's own `card.selection.log_line(task=..., title=...)` call,
    // which never passes a `branch` either.
    let when = mv_core::time::now_stamp();
    out.push_str(&format!("  {when}\tevent=dispatch\ttask={}\tproject={}\trole={}\taccount={}\tpool={}\toutcome={}\treason={}", resolved.task_id, resolved.project_name, resolved.minted_role_key, account.name, account.pool, store.outcome, store.reason));
    if !title.is_empty() {
        out.push_str(&format!("\ttitle={}", json_quote(&title)));
    }
    out.push_str("\tbranch=");
    if resolved.single_vendor_review {
        out.push_str("\tsingle_vendor_review=true");
    }
    if resolved.borrowed_critic {
        out.push_str("\tborrowed_critic=true");
    }
    out.push('\n');
    section(&mut out, "PROMPT  (what the agent would receive)");
    out.push_str(&wrap_prompt(&prompt));
    out.push('\n');
    section(&mut out, "WOULD CREATE  (paths only — nothing was written)");
    out.push_str(&format!(
        "  {}\n  {}      (written by the agent)\n  {}         (written by the agent)\n",
        paths.join("brief.md").display(),
        paths.join("result.md").display(),
        paths.join("status").display()
    ));
    for (source, dest) in inputs {
        out.push_str(&format!(
            "  {}   (copied from {})\n",
            dest.display(),
            source.display()
        ));
    }
    for entry in &cited {
        if let CitedOutcome::Copied { origin, .. } = &entry.outcome {
            out.push_str(&format!(
                "  {}   (read-only copy of {}'s result.md, from {origin})\n",
                paths.join("cited").join(entry.copy_name()).display(),
                entry.id
            ));
        }
    }
    section(&mut out, "BRIEF  (content of brief.md)");
    let mut rendered = brief.render_with(request.full);
    if let Some(section) = cited_results_section(&resolved.task_id, &cited) {
        rendered = splice_cited_results(&rendered, &section);
    }
    out.push_str(&indent(rendered.trim_end()));
    out.push('\n');
    if !request.full {
        out.push_str("\n  Plus, appended to brief.md and omitted here for length:\n");
        for (label, loaded) in [
            (
                "role",
                mv_engine::prompts::role_prompt(resolved.role.config_key()),
            ),
            ("stage", mv_engine::prompts::column_prompt(&store.column)),
        ] {
            let loaded = loaded.map_err(|e| EngineError::Refused(e.to_string()))?;
            out.push_str(&format!(
                "    {label:<6} {}  ({} lines)\n",
                loaded.source.display(),
                loaded.line_count()
            ));
        }
        out.push_str("  Re-run with --full to print them inline.\n");
    }
    section(&mut out, "WOULD RUN");
    let native = argv::native_args(&store.model, &account.kind, store.effort.as_deref(), &cwd);
    let multiverse_config = resolved.config.source_path.display().to_string();
    let multiverse_state_dir = resolved.config_dir.display().to_string();
    let env = [
        (account.config_dir_var.as_str(), account.config_dir.as_raw()),
        ("MULTIVERSE_CONFIG", multiverse_config.as_str()),
        ("MULTIVERSE_STATE_DIR", multiverse_state_dir.as_str()),
    ];
    let mut commands = vec![argv::pane_split(
        &cwd,
        &env,
        None,
        false,
        Some("right"),
        false,
    )];
    let command = launch_command(account);
    let launch = PreparedLaunch {
        project_root: resolved.project_root.clone(),
        cwd: cwd.clone(),
        task_id: resolved.task_id.clone(),
        agent_name: name.clone(),
        role: resolved.minted_role_key.into(),
        kind: account.kind.clone(),
        model: store.model.clone(),
        seat: account.name.clone(),
        brief: String::new(),
        native_args: native.clone(),
        environment: Vec::new(),
        clear_auth: Vec::new(),
        command: command.clone(),
    };
    commands.push(argv::pane_rename(
        "<new-pane>",
        &runner::pane_label(&launch),
    ));
    let cd = format!("cd {}", shell_quote(&cwd.to_string_lossy()));
    let mut launcher = None;
    let mut refusal = None;
    if let Some(command) = command.as_deref() {
        // Card 20261124-b-258fad: the runner writes this line to the task's
        // `launch.sh` and types only a short line sourcing it, since Herdr
        // refuses a typed line of 1024 bytes or more. Card
        // 20261207-b-942d0e: the line comes from the runner's own quoting,
        // so it byte-equals what `launch.sh` would hold, and malformed
        // quoting surfaces the runner's own refusal instead of READY.
        let script = cwd
            .join(".multiverse/tasks")
            .join(&resolved.task_id)
            .join("launch.sh");
        let line = format!("{cd} && . {}", shell_quote(&script.to_string_lossy()));
        match runner::command_launch_line_with_env(
            &cwd,
            command,
            &native,
            store.lane_env_file.as_deref(),
        ) {
            Ok(full) => launcher = Some((commands.len(), script, full)),
            Err(error) => refusal = Some(error.to_string()),
        }
        commands.push(argv::pane_run("<new-pane>", &line));
        commands.push(argv::agent_rename("<new-pane>", &name));
    } else {
        commands.push(argv::pane_run(
            "<new-pane>",
            &if let Some(path) = store.lane_env_file.as_deref() {
                let mut vars = AUTH_VARS_TO_CLEAR.to_vec();
                vars.push("MULTIVERSE_NEXUS_TOKEN");
                runner::environment_setup_line(&cd, &vars, Some(path))
            } else {
                format!("{cd} && {}", argv::clear_auth_script(AUTH_VARS_TO_CLEAR))
            },
        ));
        commands.push(argv::agent_start(
            &name,
            &account.kind,
            "<new-pane>",
            Some(60_000),
            &native,
        ));
    }
    commands.push(argv::agent_prompt(&name, &prompt, false, None));
    for (index, command) in commands.into_iter().enumerate() {
        if let Some((_, script, line)) = launcher.as_ref().filter(|l| l.0 == index) {
            out.push_str(&format!(
                "  # write {} (mode 0700) for `pane run` to source\n  {line}\n\n",
                script.display()
            ));
        }
        out.push_str(&format!(
            "  # {}\n  {}\n\n",
            command.purpose,
            command.shell()
        ));
    }
    out.push_str(&format!(
        "  # wait_for_turn locally (timeout: {} seconds)\n",
        request.timeout_seconds
    ));
    out.push_str("  Note: the account's config-dir variable rides on `pane split --env`,\n  not on the `agent start` client process. Spec §6 has this wrong —\n  see VERIFICATION.md A4. The client only sends a socket request; the\n  agent is started by the herdr server, which does not inherit the\n  client's environment.\n");
    let mut unresolved = Vec::new();
    if account.config_dir.is_placeholder() {
        unresolved.push(format!(
            "accounts.{}.config_dir = {}",
            account.name,
            account.config_dir.as_raw()
        ));
    }
    if mv_config::placeholder::is_placeholder(&store.model) {
        unresolved.push(if account.model.is_some() {
            format!("accounts.{}.model = {}", account.name, store.model)
        } else {
            format!(
                "roles.{}.models.{} = {}",
                resolved.minted_role_key, account.kind, store.model
            )
        });
    }
    if mv_config::placeholder::is_placeholder(&account.kind) {
        unresolved.push(format!("accounts.{}.kind = {}", account.name, account.kind));
    }
    let mut remedy = format!(
        "Fix accounts.{}.command before dispatching this card.",
        account.name
    );
    if refusal.is_none() {
        if let Err(error) = &sandboxed {
            refusal = Some(error.to_string());
            remedy = format!(
                "Pick another seat, or remove projects.{}.reader_sandbox.",
                resolved.project_name
            );
        }
    }
    if let Some(reason) = &refusal {
        section(&mut out, "REFUSED  (the runner would not launch this card)");
        out.push_str(&format!("  {reason}\n\n  {remedy}\n"));
    }
    if unresolved.is_empty() {
        if refusal.is_none() {
            section(&mut out, "READY");
            out.push_str("  Every value is resolved. This card is dispatchable.\n");
        }
    } else {
        section(&mut out, "UNRESOLVED  (config values still to fill in)");
        for item in unresolved {
            out.push_str(&format!("  {item}\n"));
        }
        out.push_str("\n  This card cannot be dispatched for real until these are set.\n  Multiverse will not guess them (spec §0). They are printed\n  verbatim above so you can see exactly what reaches the agent.\n");
    }
    let dry_run_refusal = refusal.map(|reason| {
        format!(
            "dispatch: {} on {}: {reason}",
            resolved.role_display, account.name
        )
    });
    Ok((out, dry_run_refusal))
}

fn shell_quote(value: &str) -> String {
    argv::posix_quote(value)
}

fn resolved_title(title_override: Option<&str>, task_text: &str) -> Result<String, EngineError> {
    let title = title_override.map(str::to_owned).unwrap_or_else(|| {
        task_text
            .trim()
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect()
    });
    if title.contains(['\t', '\n', '\r']) {
        return Err(EngineError::Refused(
            "--title must not contain a tab or newline".into(),
        ));
    }
    Ok(redact_text(&title))
}

/// The column (stage) a dispatched role's agent is told to work from —
/// Python's `roles.py:86-100` + `dispatch.py:1689,1503-1505` table,
/// carried over onto the current role names: a reading role (Scout,
/// Archivist, Watcher) gets Explore; a writing role (Builder, Artisan)
/// gets Execute; a reviewing role (Critic, Seer) and Council get Review.
/// Critic finding 3: this file used to hand every live brief
/// `column_prompt("execute")` unconditionally, so a Scout was told to
/// implement and a Critic was handed the Execute stage contract.
fn stage_for_role(role: Role) -> &'static str {
    match role {
        Role::Scout | Role::Archivist | Role::Watcher => "explore",
        Role::Builder | Role::Artisan => "execute",
        Role::Critic | Role::Seer | Role::Council => "review",
        // Never dispatched as a task (`role_not_implemented` refuses it
        // first); named so this match stays exhaustive against a future
        // role rather than silently defaulting one.
        Role::Nexus => "execute",
    }
}

/// Every role `dispatch` can actually start as a task — every
/// [`crate::args::WORKER_ROLES`] key except `council`, which Python's
/// `DISPATCHABLE_ROLES` (`roles.py:170-179`) also excludes (alongside
/// `orchestrator`, already refused upstream of this file: `nexus` is not
/// in `WORKER_ROLES` at all, so `commands::mod::validate` turns it into a
/// generic "unknown role" before this module ever sees it).
fn dispatchable_roles() -> Vec<&'static str> {
    let mut roles: Vec<&'static str> = crate::args::WORKER_ROLES
        .iter()
        .copied()
        .filter(|r| *r != "council")
        .collect();
    roles.sort_unstable();
    roles
}

/// Python's `RoleNotImplementedError` message for `role` (`roles.py:275
/// -306`), narrowed to the one role this port ever reaches with (`council`
/// — see [`dispatchable_roles`]).
fn role_not_implemented(role_display: &str) -> EngineError {
    EngineError::RoleNotImplemented(format!(
        "{role_display} cannot be dispatched as a task. Council fans out to several agents \
         across DISTINCT vendors and synthesizes them; a chain is an ordered fallback, so a \
         Council card would dispatch one agent and call the result a council. Dispatchable: {}.",
        dispatchable_roles().join(", ")
    ))
}

/// Everything [`RealEngine::plan`] and [`RealEngine::dispatch`] both need,
/// resolved once from a [`Request`] — config through to the chosen seat.
/// Factored out so a real dispatch rechecks admission against *fresh*
/// fleet state (`RealDispatchStore::recheck_admission`, under the fleet
/// lock) rather than trusting this same, now-stale, plan-time answer —
/// while still sharing every other resolution step (config load, project/
/// role lookup, chain build, capacity inputs, selection) with the
/// `--dry-run` card so the two paths cannot drift apart.
///
/// `role_display`/`minted_role_key` hold the role's current display
/// name/key (`Role::display_name()`/`Role::config_key()`) on every path —
/// the `--dry-run` card and a real dispatch render the same name; see
/// this file's module doc.
#[derive(Clone)]
struct Resolved {
    config: Config,
    config_dir: PathBuf,
    project_name: String,
    project_root: PathBuf,
    role: Role,
    role_display: String,
    minted_role_key: &'static str,
    chain_names: Vec<String>,
    locally_overridden: bool,
    task_id: String,
    task_text: String,
    into: Option<String>,
    selection: selector::Selection,
    model: String,
    exclusion_notes: Vec<String>,
    /// Set when `--scope` was given for a read-only role — Python
    /// `cli.py:3320-3334`. [`RealEngine::plan`] prints it exactly once;
    /// [`RealEngine::dispatch`] does not re-print it on its own, separate
    /// `resolve()` call for a real dispatch.
    scope_warning: Option<String>,
    /// Seconds this dispatch has spent waiting under `--wait-for-seat` so
    /// far — the `already_waited` it was resolved with plus whatever this
    /// resolve's own plan-time waits slept (card `20261122-b-4c82c5`).
    waited: f64,
    /// True if this dispatch has already warned on stderr about unreadable
    /// `grant-state.json`.
    grant_state_warned: bool,
    refreshed_usage_providers: bool,
    /// The project's `seat` pin when it applies to this dispatch (card
    /// `20261207-b-540d0a`); `None` when unpinned or a borrowing Critic.
    pinned_seat: Option<String>,
    /// A pinned project's Critic reviewing on the pinned seat's vendor —
    /// recorded as `single_vendor_review=true` on its dispatch line.
    single_vendor_review: bool,
    borrowed_critic: bool,
}

/// [`selector::RealSleeper`], tallying how long it slept so
/// [`RealEngine::resolve_with`] can report a plan-time wait's length to
/// [`RealEngine::dispatch`]: `--wait-for-seat-seconds` bounds the time
/// spent waiting, not the planning and admission work around it (card
/// `20261122-b-4c82c5`).
#[derive(Default)]
struct TallyingSleeper {
    slept: f64,
}

impl selector::Sleeper for TallyingSleeper {
    fn sleep(&mut self, duration: Duration) {
        self.slept += duration.as_secs_f64();
        selector::RealSleeper.sleep(duration);
    }
}

/// One seat [`RealDispatchStore::recheck_admission`] refused because it
/// was already at its open-agent cap by the time the fleet lock was held
/// — selection saw room, another dispatch took it in between (card
/// `20261122-b-e78b3b`). [`RealEngine::dispatch`] re-runs selection with
/// every such seat pinned at this count, so the chain falls through to the
/// next entry the role's own fallback policy allows rather than refusing
/// outright.
#[derive(Debug, Clone)]
struct FullAtAdmission {
    seat: String,
    open_now: u32,
    cap: u32,
}

/// The refusal [`RealEngine::dispatch`] returns once a chain fallthrough
/// (card `20261122-b-e78b3b`) has run out of seats: names every seat
/// admission found full, then — when it was re-selection rather than the
/// chain's length that stopped the walk — the selector's own refusal.
/// Always [`EngineError::Refused`] (`EXIT_ERROR`), the same exit an
/// admission-time seat-cap refusal had before any fallthrough existed; the
/// caller wraps it in [`EngineError::AtCapacity`] when the queue may park it.
fn no_seat_admitted(
    role_display: &str,
    tried: &[FullAtAdmission],
    reselection: Option<EngineError>,
) -> EngineError {
    let seats = tried
        .iter()
        .map(|f| format!("{} ({}/{} open)", f.seat, f.open_now, f.cap))
        .collect::<Vec<_>>()
        .join(", ");
    let mut message = format!(
        "dispatch: {role_display}: no seat could be admitted; each seat tried was at its \
         open-agent cap by admission: {seats}"
    );
    if let Some(error) = reselection {
        let text = engine_error_text(error);
        message.push_str(&format!("\nre-selection without them refused: {text}"));
    }
    EngineError::Refused(message)
}

/// Plan-time extras [`RealEngine::resolve_with`] does not take: enqueue
/// ignores capacity, and lifts full seats' limits, so the parked ticket still
/// names a seat; a drain round reuses
/// [`mv_engine::queue::DrainHost::begin_round`]'s listing, and its probe,
/// which holds no lock, only looks.
struct ResolvePlanOpts<'a> {
    ignore_capacity: bool,
    /// Chain seats planned as if under their open-agent cap and quota
    /// ceiling. Only [`RealEngine::enqueue`] names any: the seats its ticket
    /// waits for ([`EngineError::SeatsFull`]). Every other rule (vendor and
    /// role exclusions, breakers, availability) still applies to them.
    lifted: &'a [String],
    /// Never wait on `dispatch.lock` for the grant state, and never take a
    /// half-open breaker trial (card `20261225-b-6f856c`).
    probe: bool,
    round_listing: Option<&'a Result<CommandResult, AgentListError>>,
}

/// The real [`Engine`]: reads `config.toml`, resolves the project and
/// role, walks the chain through `mv_engine::dispatch::plan_dispatch`, and
/// renders a `--dry-run` card. See this file's module doc for the
/// remaining retired-role-name scope choice, and `result.md` for the
/// scenarios this does not reach.
pub struct RealEngine;

impl RealEngine {
    /// Shared by [`RealEngine::plan`]'s `--dry-run` card and
    /// [`RealEngine::dispatch`]'s real launch: both resolve the same way
    /// now, so `role_display`/`minted_role_key` on the returned
    /// [`Resolved`] (and the task id minted from it) always use the
    /// role's current name — task `20261103-fixer-fa9c70` (this file's
    /// module doc; previously the `--dry-run` card alone used the
    /// retired name, task `20261102-fixer-e1e2c3`).
    #[cfg(test)]
    fn resolve(&self, request: &Request) -> Result<Resolved, EngineError> {
        let grant_state_warned = std::cell::Cell::new(false);
        self.resolve_with(request, &[], 0.0, &grant_state_warned, !request.dry_run)
    }

    /// [`RealEngine::resolve_with`], with every seat in `full_at_admission`
    /// read as at its cap regardless of what the live count says now —
    /// [`RealEngine::dispatch`]'s chain fallthrough (card
    /// `20261122-b-e78b3b`). Pinned rather than dropped from the chain, so
    /// the role's own `on_exhausted` policy still decides whether an
    /// `AtCapacity` skip may fall through, exactly as it would have had
    /// selection seen the fresh count in the first place; and pinned
    /// rather than re-read, so a seat whose count flickers cannot be
    /// picked, refused, and picked again.
    ///
    /// Under `--wait-for-seat` the pin holds for this re-selection's first
    /// chain read only (card `20261123-b-03108f`): every later poll of the
    /// wait re-reads each seat's live count, so a seat admission found
    /// full is picked up again once it actually frees, rather than read as
    /// full for the rest of the wait.
    ///
    /// `already_waited` is how long this dispatch has already spent
    /// waiting under `--wait-for-seat` (card `20261122-b-4c82c5`): `0.0`
    /// on a first resolve, the elapsed wait when [`RealEngine::dispatch`]
    /// re-plans after `plan` or after admission found the fleet full, so the
    /// `--wait-for-seat-seconds` budget bounds the whole dispatch.
    fn resolve_with(
        &self,
        request: &Request,
        full_at_admission: &[FullAtAdmission],
        already_waited: f64,
        grant_state_warned: &std::cell::Cell<bool>,
        refresh_providers: bool,
    ) -> Result<Resolved, EngineError> {
        self.resolve_planned(
            request,
            full_at_admission,
            already_waited,
            grant_state_warned,
            refresh_providers,
            ResolvePlanOpts {
                ignore_capacity: false,
                lifted: &[],
                probe: false,
                round_listing: None,
            },
        )
    }

    /// [`RealEngine::resolve_with`]'s body. [`ResolvePlanOpts::ignore_capacity`]
    /// re-plans a dispatch already refused at cap as if the fleet, project,
    /// and own queue had room ([`mv_engine::queue::unbounded_capacity_inputs`]),
    /// so [`RealEngine::enqueue`] learns the seat its frozen brief names;
    /// every seat-level check still applies (card `20261208-b-b9ced6`),
    /// except the cap and quota of a seat in [`ResolvePlanOpts::lifted`].
    /// [`ResolvePlanOpts::round_listing`] is the drain round's memo from
    /// [`mv_engine::queue::DrainHost::begin_round`]: occupancy and per-seat
    /// open counts use it instead of a fresh retrying `agent list` (card
    /// `20261210-b-44e471`). A live dispatch passes `None`.
    fn resolve_planned(
        &self,
        request: &Request,
        full_at_admission: &[FullAtAdmission],
        already_waited: f64,
        grant_state_warned: &std::cell::Cell<bool>,
        refresh_providers: bool,
        opts: ResolvePlanOpts<'_>,
    ) -> Result<Resolved, EngineError> {
        let ResolvePlanOpts {
            ignore_capacity,
            lifted,
            probe,
            round_listing,
        } = opts;
        if request.from_revise.is_some() && !request.task.trim().is_empty() {
            return Err(EngineError::Refused(
                "--from-revise cannot be combined with a positional task description".into(),
            ));
        }

        // Resolved before `config.toml` is ever read: a path that does not
        // exist refuses on that fact alone, with no dependency on — or
        // need to load — whatever config happens to be on this machine.
        let cwd = std::env::current_dir().map_err(|e| {
            EngineError::Refused(format!("could not read the current directory: {e}"))
        })?;
        let target =
            resolve_user_path(&request.project_path, &cwd).map_err(EngineError::Refused)?;

        let config = load_config(request.config_override.as_deref())?;
        let config_dir = state_dir_from_config(&config.source_path);

        let Some((project_name, project_root)) = resolve_project(&config, &target) else {
            return Err(EngineError::NeedsConfig(no_project_message(
                &target, &config,
            )));
        };
        let project_name = project_name.to_string();
        if let Some(reason) = mv_state::halt::project_halt_refusal(&config_dir, &project_name) {
            return Err(EngineError::ProjectHalted(reason));
        }

        let from_revise = match &request.from_revise {
            Some(source_task_id) => Some(
                mv_engine::brief::load_from_revise(&project_root, source_task_id)
                    .map_err(|e| EngineError::Refused(e.to_string()))?,
            ),
            None => None,
        };

        // `--role` is new input, not a history read: `commands::mod::
        // validate`'s `WORKER_ROLES` check already refuses a retired name
        // before this ever runs in production, but `Role::from_config_key`
        // (not `::from_any_config_key`) is the one that belongs here on its
        // own terms — this file's `Engine` can be driven directly (tests,
        // a future caller), and a write surface must refuse a retired role
        // name itself rather than depend on an upstream check it does not
        // own (card `20261102-b-47a7b3`).
        let role = match &request.role {
            Some(raw) => {
                Role::from_config_key(raw).map_err(|e| EngineError::NeedsConfig(e.to_string()))?
            }
            None => from_revise
                .as_ref()
                .and_then(|r| r.original_role)
                .unwrap_or(Role::Scout),
        };
        let minted_role_key = role.config_key();
        let role_display = role.display_name().to_string();

        // Card 20261102-b-3b5de0: a council is seated and convened through
        // `multiverse council`, never dispatched as a single-seat task —
        // refused here, before a chain is even looked up, the same point
        // Python's `planner.plan` raises `RoleNotImplementedError` from.
        if role == Role::Council {
            return Err(role_not_implemented(&role_display));
        }

        if let Some(path) = config.lane_env_files.get(&project_name) {
            validate_lane_env_file(path).map_err(|e| EngineError::NeedsConfig(e.to_string()))?;
        }
        let project: &Project = &config.projects[&project_name];
        // Card 20261207-b-540d0a: a seat-pinned project resolves every
        // role's chain to its one seat — no configured chain, `--prefer`,
        // fleet preference, or `accounts prefer` reordering applies.
        let placement = config.placement(&project_name);
        let seat_pin = {
            let resolved_excludes: Vec<String> = request
                .exclude_vendor
                .iter()
                .filter_map(|raw| {
                    engine_dispatch::resolve_exclude_vendor(raw, &ConfigAccounts(&config)).ok()
                })
                .flatten()
                .collect();
            let seat_vendor = placement
                .seat
                .as_deref()
                .and_then(|seat| config.accounts.get(seat))
                .map(|account| account.vendor.as_str())
                .unwrap_or("");
            engine_dispatch::resolve_seat_pin(
                &project_name,
                placement.seat.as_deref(),
                seat_vendor,
                placement.borrow_critic,
                minted_role_key,
                Role::Critic.config_key(),
                &resolved_excludes,
            )
            .map_err(|e| to_engine_error(e, &role_display, &project_name))?
        };
        let pinned_seat = seat_pin.pinned_seat().map(str::to_owned);
        let pinned_vendor = seat_pin
            .single_vendor_review()
            .then_some(pinned_seat.as_deref())
            .flatten()
            .and_then(|seat| config.accounts.get(seat))
            .map(|account| account.vendor.clone());
        let fleet_prefer = if pinned_seat.is_some() {
            Vec::new()
        } else {
            selector::load_fleet_prefer(&config_dir)
        };
        let dispatch_prefer: &[String] = if pinned_seat.is_some() {
            &[]
        } else {
            &request.prefer
        };
        let chain_names = match &pinned_seat {
            Some(seat) => {
                if already_waited == 0.0 && lifted.is_empty() {
                    if request.prefer.iter().any(|raw| raw != seat) {
                        eprintln!(
                            "note: --prefer ignored: project {project_name:?} is pinned to seat \
                             {seat:?}"
                        );
                    }
                    if seat_pin.single_vendor_review() {
                        eprintln!(
                            "note: project {project_name:?} is pinned to seat {seat:?}; this \
                             review runs on the same seat (single_vendor_review). Set \
                             borrow_critic = true and pass --exclude-vendor to borrow another \
                             vendor"
                        );
                    }
                }
                vec![seat.clone()]
            }
            None => {
                let chain_names = project.chains.get(&role).cloned().ok_or_else(|| {
                    EngineError::NeedsConfig(format!(
                        "no chain configured for role {role_display:?} in project {project_name:?}"
                    ))
                })?;
                if request.prefer.is_empty() && fleet_prefer.is_empty() {
                    reorder_chain_by_preference(&chain_names, &config.accounts, &config_dir)
                        .map_err(|error| EngineError::Refused(error.to_string()))?
                } else {
                    chain_names
                }
            }
        };
        let roster = mv_config::roster::load_roster(&project_root.join(".multiverse/roster.toml"))
            .map_err(|e| EngineError::NeedsConfig(e.to_string()))?;
        let locally_overridden = pinned_seat.is_none()
            && mv_config::roster::is_locally_overridden(roster.as_ref(), role);
        // Validate explicit preferences before capacity checks, provider refresh,
        // or enqueue admission. Fleet preferences may still name off-chain seats.
        let preferred =
            engine_dispatch::resolve_preferred_seats(dispatch_prefer, &ConfigAccounts(&config))
                .map_err(|e| to_engine_error(e, &role_display, &project_name))?;
        if let Some(seat) = engine_dispatch::preferred_seat_outside_chain(&preferred, &chain_names)
        {
            let source = if locally_overridden {
                ".multiverse/roster.toml (overrides config.toml)"
            } else {
                "config.toml"
            };
            return Err(EngineError::InvalidPreference(format!(
                "--prefer seat {seat:?} is outside the {role_display} chain: {} (from {source})",
                chain_names.join(" → ")
            )));
        }
        // This project's own lanes per seat, for its `seat_caps`. Read once
        // per chain read (history only, no Herdr call).
        let project_seat_lanes_now = || {
            if placement.seat_caps.is_empty() {
                Ok(std::collections::BTreeMap::new())
            } else {
                mv_state::tasks::sweep_tasks_checked(&project_root)
                    .map(|tasks| project_seat_lanes(&config, &tasks))
            }
        };

        let read_only = std::env::var("MULTIVERSE_READ_ONLY").is_ok_and(|value| value == "1");
        let refreshed_usage_providers = if refresh_providers
            && !request.dry_run
            && !read_only
            && !mv_state::halt::read_halt_state(&config_dir).halted
        {
            mv_engine::usage::refresh_configured_usage_providers(
                chain_names
                    .iter()
                    .filter_map(|name| config.accounts.get(name)),
                &config_dir,
                mv_core::time::now_utc(),
            );
            true
        } else {
            false
        };

        // Card 20261102-b-15ee38: one live `agent list` call, made only
        // when at least one chain entry is actually capped — see
        // `live_open_counts`/`seat_from_account`'s own doc comments.
        let last_quota = std::cell::RefCell::new(None::<selector::QuotaSnapshot>);
        let last_counts = std::cell::RefCell::new(None::<HashMap<String, u32>>);
        let read_chain = |pin: bool| -> Result<Vec<Seat>, engine_dispatch::DispatchError> {
            mv_state::log::probe_history_for_root(&project_root)?;
            let quota = dispatch_quota_snapshot(&config, &config_dir)?;
            let state = mv_state::seatstate_store::load(&config_dir)?;
            let needs_open_counts = chain_names.iter().any(|name| {
                quota
                    .effective_cap(
                        &config.accounts[name].pool,
                        engine_dispatch::seat_limit(
                            state
                                .get(name)
                                .and_then(|entry| entry.cap)
                                .filter(|cap| *cap >= 1),
                            config.seat_max_lanes(name),
                        ),
                    )
                    .is_some()
            });
            let live_counts = if !needs_open_counts {
                None
            } else if let Some(listing) = round_listing {
                listing
                    .as_ref()
                    .ok()
                    .filter(|result| checked_agent_statuses(result).is_some())
                    .map(|result| open_counts_from_listing(&config, result))
                    .transpose()?
            } else {
                live_open_counts(&config)?
            };
            let seat_lanes = project_seat_lanes_now()?;
            let seats = chain_names
                .iter()
                .map(|name| {
                    let mut seat = seat_from_account(
                        &config.accounts[name],
                        &config_dir,
                        &live_counts,
                        &quota,
                        config.seat_max_lanes(name),
                    )?;
                    if quota.effective_cap(&seat.pool, seat.cap).is_some() {
                        seat.open_count = live_counts.as_ref().map(|counts| {
                            counts
                                .get(&config.accounts[name].short)
                                .copied()
                                .unwrap_or(0)
                        });
                    }
                    (seat.cap, seat.open_count) = engine_dispatch::bind_project_seat_cap(
                        seat.cap,
                        seat.open_count,
                        placement.seat_caps.get(name).copied(),
                        seat_lanes.get(name).copied().unwrap_or(0),
                    );
                    if let Some(full) = full_at_admission.iter().find(|f| pin && &f.seat == name) {
                        seat.cap = Some(full.cap);
                        seat.open_count = Some(full.open_now.max(full.cap));
                    }
                    if lifted.contains(name) {
                        seat.cap = None;
                        seat.open_count = None;
                        seat.quota_primary_percent = None;
                        seat.quota_secondary_percent = None;
                    }
                    Ok(seat)
                })
                .collect::<Result<Vec<_>, mv_state::breaker_store::StoreError>>()?;
            *last_quota.borrow_mut() = Some(quota);
            *last_counts.borrow_mut() = live_counts;
            Ok(seats)
        };
        let seats: Vec<Seat> = read_chain(true)
            .map_err(|error| to_engine_error(error, &role_display, &project_name))?;

        let role_settings = config.roles.get(&role);
        let on_exhausted = role_settings
            .map(|r| r.on_exhausted)
            .unwrap_or(ConfigFallbackPolicy::Degrade);
        let write_scope = role_settings
            .map(|r| r.write_scope.as_str())
            .unwrap_or("none");

        let effective_into = request.into.clone().or_else(|| {
            (write_scope != "none")
                .then(|| from_revise.as_ref().and_then(|r| r.existing_lane.clone()))
                .flatten()
        });
        let effective_task = from_revise
            .map(|r| r.goal)
            .unwrap_or_else(|| request.task.clone());

        let scope_warning = check_read_only_flags(request, &role_display, write_scope)?;
        check_cited_inputs(
            &effective_task,
            &role_display,
            &project_root,
            write_scope,
            &request.inputs,
        )?;

        let task_id = task_id_for(&project_root, minted_role_key, &effective_task);

        let review_policy = engine_dispatch::ReviewPolicy {
            batch_max_lanes: config.review_policy.batch_max_lanes as usize,
            min_quota_percent: Some(config.review_policy.min_quota_percent as f64),
            budget_per_window: config.review_policy.budget_per_window,
        };
        // A callback rather than a single snapshot (card 20261110-b-c314f9):
        // `plan_dispatch`'s own `--wait-for-seat` poll re-counts this on
        // every attempt, so a slot a Nexus reconciles mid-wait is seen the
        // next time around rather than only at the moment this dispatch
        // started waiting.
        // Drain-round occupancy uses the memo `begin_round` already took
        // (card `20261210-b-44e471`); a live dispatch still starts
        // conservative (`None`) and pays for a listing only when that
        // count would refuse.
        let round_live = round_listing
            .and_then(|listing| listing.as_ref().ok().and_then(checked_agent_statuses));
        let project_capacity = || {
            Ok::<_, mv_state::log::HistoryUnreadable>(engine_dispatch::FleetCapacityInputs {
                max_concurrent: config.max_concurrent,
                fleet_open: 0,
                project_open: live_project_open(&project_root, &config, round_live.as_ref())?,
                project_min_slots: project.min_slots,
                project_max_slots: project.max_slots,
                other_floor_gaps: Vec::new(),
                occupied: engine_dispatch::OccupiedList::default(),
                batch_count: 1,
            })
        };
        let fleet_capacity = || {
            let inputs = project_capacity()?;
            let snapshot = fleet_capacity_snapshot(&config, &project_name, round_live.as_ref())?;
            Ok::<_, mv_state::log::HistoryUnreadable>(engine_dispatch::FleetCapacityInputs {
                fleet_open: snapshot.occupied.total(),
                other_floor_gaps: snapshot.other_floor_gaps,
                occupied: snapshot.occupied,
                ..inputs
            })
        };
        let load_grants = || {
            if probe {
                mv_state::grant_store::load_snapshot(&config_dir).unwrap_or_default()
            } else {
                load_grants_for_plan(&config_dir, grant_state_warned)
            }
        };
        let mut capacity_source = || {
            if ignore_capacity {
                return Ok(mv_engine::queue::unbounded_capacity_inputs());
            }
            // Card 20261207-b-540d0a: an own queue checks its own lanes
            // against its own `max_lanes`, never the fleet's count.
            if let Some(max_lanes) = placement.max_lanes {
                return Ok(engine_dispatch::own_queue_capacity_inputs(
                    &project_capacity()?,
                    project_worker_lanes(&project_root)?,
                    max_lanes,
                ));
            }
            let mut inputs = fleet_capacity()?;
            // Card 20261116-b-8b5b22: the conservative count above already
            // matches today's behavior and costs no Herdr round trip — pay
            // for a live `agent list` only when that conservative count
            // would actually refuse this dispatch, so a stranded task (no
            // recorded result, no status file, no live pane) does not go
            // on costing a fleet or project-ceiling slot once that refusal
            // is the only thing standing in the way. A fleet nowhere near
            // its cap never makes this call at all, so a dry run stays
            // Herdr-free.
            // A drain round already has that live answer in `round_listing`
            // (card `20261210-b-44e471`); never fetch a retrying listing
            // per Ready ticket, nor again under `dispatch.lock`. Admission
            // (`RealDispatchStore::recheck_admission`) is the authoritative
            // check and always takes a fresh listing (card
            // `20261123-b-a80bc1`): this plan-time pass cannot see a live
            // worker pane no task history accounts for.
            let grant_state = load_grants();
            let view = engine_dispatch::grant_capacity_view(
                &grant_state,
                &project_name,
                minted_role_key,
                unix_now(),
            );
            let needs_live_recount =
                engine_dispatch::check_fleet_capacity_with_grants(&inputs, &view).is_err();
            if needs_live_recount && round_listing.is_none() {
                let live_statuses = live_agent_statuses();
                let occupied = fleet_worker_occupancy(&config, live_statuses.as_ref())?;
                inputs.fleet_open = occupied.total();
                inputs.occupied = occupied;
                inputs.project_open =
                    live_project_open(&project_root, &config, live_statuses.as_ref())?;
            }
            Ok(inputs)
        };
        // Card 20261013-b-531383 / `cli.py:3401-3405`: a dry run never
        // waits on a capped seat regardless of `--wait-for-seat`; a real
        // dispatch opts in only when the operator asked, via either the
        // bare flag or an explicit `--wait-for-seat-seconds`.
        let wait_for_capacity =
            !request.dry_run && (request.wait_for_seat || request.wait_for_seat_seconds.is_some());
        // Card 20261208-b-b9ced6: a cap refusal this dispatch may park in
        // the fleet dispatch queue is returned as `EngineError::AtCapacity`.
        // One its seats refused is returned as `EngineError::SeatsFull`, also
        // to `enqueue`'s capacity-blind re-plan, which needs the seats.
        let seat_gate = lifted.is_empty()
            && mv_engine::queue::EnqueueGate {
                enabled: config.queue.enabled,
                dry_run: request.dry_run,
                wait_for_seat: request.wait_for_seat || request.wait_for_seat_seconds.is_some(),
                no_queue: request.no_queue,
            }
            .allows();
        let queue_gate = seat_gate && !ignore_capacity;
        // Card `20261130-b-f39dae` slice 6: refuse a quota-parked project
        // (sidecar `quota-pending`/`quota-wrapped`) next to the fleet halt
        // check. `--dry-run` is not exempt; `--force` overrides and we
        // print the overridden reason. Fleet `pending`/`wrapped`/`up`
        // read as `None` and keep their current behaviour.
        let quota_park = engine_dispatch::read_quota_park(&project_root, &project_name)
            .map_err(|e| to_engine_error(e, &role_display, &project_name))?;
        if let Some(note) = engine_dispatch::check_quota_park(quota_park.as_ref(), request.force)
            .map_err(|e| to_engine_error(e, &role_display, &project_name))?
        {
            if already_waited == 0.0 && lifted.is_empty() {
                eprintln!("{note}");
            }
        }
        let req = engine_dispatch::DispatchRequest {
            role: minted_role_key,
            reviewer_role: Role::Critic.config_key(),
            nexus_role: Role::Nexus.config_key(),
            project: &project_name,
            task_id: &task_id,
            task_len_chars: effective_task.chars().count(),
            reviewing: &request.reviewing,
            explicit_exclude_vendor: &request.exclude_vendor,
            dispatch_prefer,
            fleet_prefer: &fleet_prefer,
            pinned_vendor: pinned_vendor.as_deref(),
            chain: &seats,
            policy: to_selector_policy(on_exhausted),
            review_policy,
            fleet_min_quota_percent: Some(config.dispatch_min_quota_percent as f64),
            wait_for_capacity,
            capacity_timeout: Some(
                request
                    .wait_for_seat_seconds
                    .unwrap_or(selector::DEFAULT_SEAT_WAIT_TIMEOUT_SECS),
            ),
            already_waited,
            force: request.force,
            dry_run: request.dry_run,
            quota_park,
        };

        let breaker = real_breaker(&config_dir)
            .persisting()
            .with_persistence(!request.dry_run)
            .with_claim_preview(probe);
        let halt = RealHalt {
            state_dir: &config_dir,
        };
        let routing = ProjectRouting {
            project: &project_name,
            root: &project_root,
        };
        let exclusions = engine_dispatch::author_exclusions(
            &project_name,
            &request.reviewing,
            &request.exclude_vendor,
            &routing,
            &ConfigAccounts(&config),
        )
        .map_err(|e| to_engine_error(e, &role_display, &project_name))
        .map(|mut trail| {
            // A pinned Critic reviews on its own vendor: that vendor's
            // exclusion is dropped by `plan_dispatch` (`pinned_vendor`),
            // so the card must not list it either.
            if let Some(vendor) = &pinned_vendor {
                let prefix = format!("{vendor:?} ");
                trail.notes.retain(|note| !note.starts_with(&prefix));
            }
            trail
        })?;
        // Card 20261123-b-31b32b: a `--wait-for-seat` poll re-reads every
        // capped seat's live open count, so a seat that frees mid-wait is
        // picked up; the first poll reuses the read just made above rather
        // than paying for a second `agent list` straight away. Card
        // 20261123-b-03108f: later polls drop the admission pins too.
        let mut first_chain = Some(seats.clone());
        let mut chain_source = || {
            first_chain
                .take()
                .map(Ok)
                .unwrap_or_else(|| read_chain(false))
        };
        let load_grant_view = || -> engine_dispatch::GrantCapacityView {
            let grant_state = load_grants();
            let view = engine_dispatch::grant_capacity_view(
                &grant_state,
                &project_name,
                minted_role_key,
                unix_now(),
            );
            if placement.is_own_queue() {
                // Preserve role authorization, but make max_lanes non-bypassable.
                engine_dispatch::own_queue_grant_view(&view)
            } else {
                view
            }
        };
        // Whether a configured seat the chain does not name would have taken
        // this dispatch. Asked only once the chain has refused, and only to
        // word that refusal: it claims no breaker trial and writes nothing.
        // Anything it cannot read answers no.
        let room_outside_chain = |skipped: &[selector::Skip]| -> bool {
            // A grant's seat target, or unreadable admission state, refuses
            // every other seat too.
            if skipped.iter().any(|skip| {
                matches!(
                    skip.cause,
                    selector::Cause::GrantSeatMismatch | selector::Cause::AdmissionState
                )
            }) {
                return false;
            }
            let quota = last_quota.borrow().clone();
            let (Some(quota), Ok(seat_lanes)) = (quota, project_seat_lanes_now()) else {
                return false;
            };
            let counts = last_counts.borrow().clone();
            let vendors: Vec<String> = exclusions
                .vendors
                .iter()
                .filter(|vendor| pinned_vendor.as_ref() != Some(*vendor))
                .cloned()
                .collect();
            let params = selector::SelectParams {
                role: req.role,
                reviewer_role: req.reviewer_role,
                nexus_role: req.nexus_role,
                exclude_vendors: &vendors,
                task_len_chars: req.task_len_chars,
                floors: selector::QuotaFloors {
                    reviewer_min_quota_percent: if req.role == req.reviewer_role {
                        req.review_policy.min_quota_percent
                    } else {
                        None
                    },
                    fleet_min_quota_percent: req.fleet_min_quota_percent,
                },
                policy: req.policy,
                task_id: req.task_id,
                trial_token: None,
                project: req.project,
            };
            let reader = real_breaker(&config_dir);
            // The seats that pass every check, an unread count aside.
            let willing: Vec<Seat> = config
                .accounts
                .values()
                .filter(|account| {
                    // What `mv-config` requires of a seat in this role's chain.
                    !chain_names.contains(&account.name)
                        && (!account.interactive || config.lend_interactive_to_workers)
                        && role_settings.is_none_or(|r| r.models.contains_key(&account.kind))
                        && model_for_account(account, role_settings, &role_display).is_ok()
                })
                .filter_map(|account| {
                    let mut seat = seat_from_account(
                        account,
                        &config_dir,
                        &counts,
                        &quota,
                        config.seat_max_lanes(&account.name),
                    )
                    .ok()?;
                    if quota.effective_cap(&seat.pool, seat.cap).is_some() {
                        seat.open_count = counts
                            .as_ref()
                            .map(|counts| counts.get(&account.short).copied().unwrap_or(0));
                    }
                    (seat.cap, seat.open_count) = engine_dispatch::bind_project_seat_cap(
                        seat.cap,
                        seat.open_count,
                        placement.seat_caps.get(&account.name).copied(),
                        seat_lanes.get(&account.name).copied().unwrap_or(0),
                    );
                    selector::check_seat_with_quota_and_grants(
                        &seat,
                        &params,
                        &reader,
                        Instant::now(),
                        Some(&quota),
                        None,
                    )
                    .is_ok()
                    .then_some(seat)
                })
                .collect();
            if willing.iter().any(|seat| {
                seat.open_count.is_some() || quota.effective_cap(&seat.pool, seat.cap).is_none()
            }) {
                return true;
            }
            // Only capped seats with an unread count are left. One listing
            // settles them; a drain round never takes a second one.
            if willing.is_empty() || round_listing.is_some() {
                return false;
            }
            let Some(counts) = live_agent_listing_fresh()
                .ok()
                .filter(|listing| checked_agent_statuses(listing).is_some())
                .and_then(|listing| open_counts_from_listing(&config, &listing).ok())
            else {
                return false;
            };
            willing.iter().any(|seat| {
                let open = counts
                    .get(&config.accounts[&seat.name].short)
                    .copied()
                    .unwrap_or(0);
                quota
                    .effective_cap(&seat.pool, seat.cap)
                    .is_none_or(|cap| open < cap)
            })
        };
        // One line per dispatch: a re-plan that has already waited said it.
        let wait_limit = request
            .wait_for_seat_seconds
            .unwrap_or(selector::DEFAULT_SEAT_WAIT_TIMEOUT_SECS);
        let mut wait_noted = already_waited > 0.0;
        let mut on_wait = |message: &str| {
            if !wait_noted {
                wait_noted = true;
                eprintln!("{}", wait_notice(message, wait_limit));
            }
        };
        let mut sleeper = TallyingSleeper::default();
        let selection = engine_dispatch::plan_dispatch_checked_with_quota_and_grants(
            &req,
            &routing,
            &ConfigAccounts(&config),
            &routing,
            &mut capacity_source,
            &mut chain_source,
            &halt,
            &breaker,
            &mut sleeper,
            &mut on_wait,
            Instant::now(),
            // The hard ceiling, pacing, and soft caps are the snapshot's.
            &|| {
                lifted
                    .is_empty()
                    .then(|| last_quota.borrow().clone())
                    .flatten()
            },
            &load_grant_view,
        )
        .map_err(|mut e| {
            let mut context = RefusalContext::default();
            let mut waits_for = Vec::new();
            let mut causes = String::new();
            if let Some(err) = exhausted_chain(&mut e) {
                context = RefusalContext {
                    excluded_by: excluding_flags(&err.skipped, &config, &exclusions.notes),
                    // `enqueue` prints none of this text.
                    room_outside_chain: !ignore_capacity && room_outside_chain(&err.skipped),
                };
                if seat_gate {
                    waits_for = mv_engine::queue::seats_to_wait_for(err);
                    causes = seat_causes(&err.skipped, &context);
                }
                retail_selector_message(err, &context);
            }
            let parkable = |refusal: EngineError| {
                if waits_for.is_empty() {
                    refusal
                } else {
                    EngineError::SeatsFull {
                        refusal: Box::new(refusal),
                        seats: waits_for,
                        causes,
                    }
                }
            };
            let e = if placement.is_own_queue() {
                engine_dispatch::own_queue_error(e, &project_name)
            } else {
                e
            };
            let e = match (&pinned_seat, e) {
                (
                    Some(seat),
                    e @ (engine_dispatch::DispatchError::ChainExhausted(_)
                    | engine_dispatch::DispatchError::Wait(_)),
                ) => engine_dispatch::DispatchError::SeatPinUnavailable {
                    project: project_name.clone(),
                    seat: seat.clone(),
                    limit: match project_seat_lanes_now() {
                        Ok(lanes) => pinned_seat_limit_text(
                            &config,
                            &config_dir,
                            seat,
                            &placement,
                            seats.first(),
                            &lanes,
                        ),
                        Err(error) => {
                            return to_engine_error(error.into(), &role_display, &project_name)
                        }
                    },
                    reason: match &e {
                        engine_dispatch::DispatchError::ChainExhausted(chain_err) => {
                            render_chain_exhausted_with_source(
                                chain_err,
                                &role_display,
                                &project_name,
                                false,
                                &context,
                            )
                        }
                        other => other.to_string(),
                    },
                },
                (_, e) => e,
            };
            if let engine_dispatch::DispatchError::ChainExhausted(ref chain_err) = e {
                // Unreadable admission state keeps its own refusal and exit
                // code in `to_engine_error`.
                let unreadable = chain_err
                    .skipped
                    .iter()
                    .any(|skip| skip.cause == selector::Cause::AdmissionState);
                if locally_overridden || !unreadable {
                    return parkable(EngineError::NeedsConfig(
                        render_chain_exhausted_with_source(
                            chain_err,
                            &role_display,
                            &project_name,
                            locally_overridden,
                            &context,
                        ),
                    ));
                }
            }
            parkable(capacity_engine_error(
                e,
                queue_gate,
                &role_display,
                &project_name,
            ))
        })?;
        // `breaker` is an opaque `impl Trait` (closures capturing
        // `&config_dir`); the borrow checker conservatively extends such a
        // type's borrow to the end of scope unless it is dropped
        // explicitly, which would otherwise conflict with moving
        // `config_dir` into `Resolved` below.
        drop(breaker);

        // scout2-gaps.md row #30 / Python `dispatch.py:1677-1684`: checked
        // right after an account is actually selected, before anything
        // else about this dispatch is built — `card_from_selection`'s own
        // placement. A project with a backlog item a human answered and
        // nobody closed refuses every dispatch (dry-run included, since
        // `plan` and `dispatch` both call this), until `backlog done
        // <item> --evidence ...` closes it; there is no `--force`-style
        // escape, matching `AnsweredItemsUnclosedError`'s own docstring.
        let unclosed = engine_dispatch::unclosed_answered_items(&project_root)
            .map_err(|error| to_engine_error(error, &role_display, &project_name))?;
        if !unclosed.is_empty() {
            return Err(EngineError::NeedsConfig(
                engine_dispatch::answered_items_unclosed_message(&project_name, &unclosed),
            ));
        }

        // A foreign seat is a fleet resource: an own-queue dispatch that
        // selected a seat off its project's pin (a borrowed Critic) must
        // also fit under `max_concurrent`, as foreign councillors must
        // (`council::check_council_capacity`). On-pin dispatches stay
        // fleet-exempt. Like `capacity_source`, a live listing is paid for
        // only when the conservative count would refuse, and a drain round
        // reuses `round_listing` instead of fetching. A `--wait-for-seat`
        // dispatch leaves this to final admission, whose fleet-full
        // refusal it waits out and re-plans from.
        if placement.is_own_queue()
            && !wait_for_capacity
            && !ignore_capacity
            && seat_is_off_pin(&config, &project_name, &selection.seat.name)
        {
            let mut fleet = fleet_capacity()
                .map_err(|error| to_engine_error(error.into(), &role_display, &project_name))?;
            if check_off_pin_fleet_capacity(&fleet, 1).is_err() && round_listing.is_none() {
                let live_statuses = live_agent_statuses();
                let occupied = fleet_worker_occupancy(&config, live_statuses.as_ref())
                    .map_err(|error| to_engine_error(error.into(), &role_display, &project_name))?;
                fleet.fleet_open = occupied.total();
                fleet.occupied = occupied;
            }
            check_off_pin_fleet_capacity(&fleet, 1)
                .map_err(|e| capacity_engine_error(e, queue_gate, &role_display, &project_name))?;
        }

        let selected_account = &config.accounts[&selection.seat.name];
        let model = model_for_account(selected_account, role_settings, &role_display)?;

        Ok(Resolved {
            config,
            config_dir,
            project_name,
            project_root,
            role,
            role_display,
            minted_role_key,
            chain_names,
            locally_overridden,
            task_id,
            task_text: effective_task,
            into: effective_into,
            selection,
            model,
            exclusion_notes: exclusions.notes,
            scope_warning,
            waited: already_waited + sleeper.slept,
            grant_state_warned: grant_state_warned.get(),
            refreshed_usage_providers,
            pinned_seat,
            single_vendor_review: seat_pin.single_vendor_review(),
            borrowed_critic: matches!(seat_pin, engine_dispatch::SeatPin::BorrowedCritic { .. }),
        })
    }
}

/// The seat-pin refusal's "seat and its cap" clause (card
/// `20261207-b-540d0a`): the seat's fleet-wide limit (the lower of
/// `accounts limit` and `[seats.<seat>] max_lanes`) against its open lanes
/// across every project, and this project's own `seat_caps` entry against
/// its own lanes there.
fn pinned_seat_limit_text(
    config: &Config,
    config_dir: &Path,
    seat: &str,
    placement: &mv_config::load::ProjectPlacement,
    read: Option<&Seat>,
    project_lanes: &std::collections::BTreeMap<String, u32>,
) -> String {
    let cap = match mv_engine::seatstate::get_cap(config_dir, seat) {
        Ok(cap) => cap,
        Err(error) => return format!("degraded: {error}"),
    };
    let limit = engine_dispatch::seat_limit(cap, config.seat_max_lanes(seat));
    let mut text = match limit {
        Some(cap) => {
            let open = read
                .filter(|s| s.cap == Some(cap))
                .and_then(|s| s.open_count)
                .map_or_else(|| "open count unknown".to_string(), |n| format!("{n} open"));
            format!("seat cap {cap}, {open} across all projects")
        }
        None => "no seat cap".to_string(),
    };
    if let Some(cap) = placement.seat_caps.get(seat) {
        let used = project_lanes.get(seat).copied().unwrap_or(0);
        text.push_str(&format!("; project cap {cap}, {used} open in this project"));
    }
    text
}

impl Engine for RealEngine {
    fn plan(&self, request: &Request) -> Result<Plan, EngineError> {
        let grant_state_warned = std::cell::Cell::new(false);
        let resolved =
            self.resolve_with(request, &[], 0.0, &grant_state_warned, !request.dry_run)?;
        if let Some(warning) = &resolved.scope_warning {
            eprintln!("{warning}");
        }
        let (report, dry_run_refusal) = render_card(&resolved, request)?;

        Ok(Plan {
            role: resolved.minted_role_key.to_string(),
            seat: resolved.selection.seat.name.clone(),
            task_id: resolved.task_id,
            dry_run_report: report,
            dry_run_refusal,
            pre_dispatch_notes: Vec::new(),
            worktree: None,
            branch: None,
            linked_backlog: Vec::new(),
            backlog_link_failures: Vec::new(),
            // Unused: the `--dry-run` preview prints `dry_run_report` and
            // returns before any of these fields are read.
            harness: String::new(),
            model: String::new(),
            cwd: String::new(),
            agent: String::new(),
            pane: String::new(),
            status_path: String::new(),
            wait_outcome: None,
            grant_state_warned: resolved.grant_state_warned,
            waited: resolved.waited,
            refreshed_usage_providers: resolved.refreshed_usage_providers,
        })
    }

    /// Builds a [`RealDispatchStore`] from the same resolution `plan`
    /// used, and calls `mv_engine::runner::dispatch` on it — Python's
    /// `cli.py:3728` calling `DispatchRunner.dispatch` on the card
    /// `DispatchPlanner.plan` just built. `_plan` (the `--dry-run` answer
    /// from a possibly-earlier moment) is intentionally not reused for the
    /// real launch: admission, the chosen seat, and even the chain's
    /// shape can have moved on since, and [`resolve_with`](RealEngine::resolve_with)
    /// — plus `RealDispatchStore::recheck_admission` under the fleet lock
    /// — is what re-answers all of that against *now*, not then.
    fn dispatch(&self, request: &Request, plan: Plan) -> Result<Plan, EngineError> {
        // Critic finding 9: a title is validated before anything is
        // created — `record_dispatch`'s routing-log line is tab-delimited,
        // so an embedded tab or newline would corrupt it or a later field.
        if let Some(title) = &request.title {
            if title.contains(['\t', '\n', '\r']) {
                return Err(EngineError::Refused(
                    "--title must not contain a tab or newline".into(),
                ));
            }
        }

        // Card `20261122-b-4c82c5`: `--wait-for-seat`'s budget covers every
        // wait this dispatch makes — `plan`'s own (`Plan::waited`), this
        // re-plan's (`Resolved::waited`), and any wait after admission
        // finds the fleet full.
        let waiting =
            !request.dry_run && (request.wait_for_seat || request.wait_for_seat_seconds.is_some());
        let wait_budget = request
            .wait_for_seat_seconds
            .unwrap_or(selector::DEFAULT_SEAT_WAIT_TIMEOUT_SECS);

        let grant_state_warned = std::cell::Cell::new(plan.grant_state_warned);
        let resolved = self.resolve_with(
            request,
            &[],
            plan.waited,
            &grant_state_warned,
            !plan.refreshed_usage_providers,
        )?;
        let role_display = resolved.role_display.clone();
        let minted_role_key = resolved.minted_role_key;
        let mut seat_name = resolved.selection.seat.name.clone();
        let mut waited = resolved.waited;
        let chain_len = resolved.chain_names.len();

        // Critic finding 1 / card 20261102-b-0a4062: Python refuses
        // `--into` outright for a non-writer (`LaneAdoptionNotWritingError`)
        // rather than silently proceeding in the shared checkout a reader
        // would otherwise use — there is no lane for a reader to adopt.
        if resolved.into.is_some() {
            let write_scope = resolved
                .config
                .roles
                .get(&resolved.role)
                .map(|r| r.write_scope.as_str())
                .unwrap_or("none");
            if write_scope == "none" {
                return Err(EngineError::Refused(format!(
                    "--into requires a writing role; {role_display} has write scope \"none\""
                )));
            }
        }

        // Card 20261208-b-b9ced6: an admission-time fleet-full or seat-full
        // refusal of a dispatch the queue may park is returned as
        // `AtCapacity`; `enqueue` re-plans it and finds the seats' causes.
        let queue_gate = mv_engine::queue::EnqueueGate {
            enabled: resolved.config.queue.enabled,
            dry_run: request.dry_run,
            wait_for_seat: waiting,
            no_queue: request.no_queue,
        }
        .allows();
        // `warn` rules out capacity waits (`queue::seats_to_wait_for`).
        let seat_gate = queue_gate
            && resolved
                .config
                .roles
                .get(&resolved.role)
                .is_none_or(|r| r.on_exhausted != ConfigFallbackPolicy::Warn);
        let admission_capped: bool;

        let mut store = RealDispatchStore::new(resolved, request);
        let mut herdr = runner::ProcessHerdr;
        let current_pane = std::env::var("HERDR_PANE_ID").unwrap_or_default();
        let timing = runner::Timing::for_host();

        // Python `runner.py:2642-2645`: taken before the agent exists, so
        // anything that appears afterwards is its doing. Only a read-only
        // role runs here at all — a writer gets its own worktree instead.
        let tree_before = (store.write_scope == "none")
            .then(|| tree_state(&store.project_root))
            .flatten();

        // Card `20261122-b-e78b3b`: a seat selection saw room on can be
        // full by the time admission holds the fleet lock — another
        // dispatch took its last slot in between. Rather than refusing,
        // re-run selection with that seat pinned at its cap and try the
        // seat the chain falls through to, at most once per chain entry.
        // Only the selected seat's own open-agent cap falls through
        // ([`RealDispatchStore::admission_seat_full`]); a fleet-wide
        // `max_concurrent` or project-slot refusal applies to every seat
        // alike, so it is still returned as-is. A refusal at admission
        // happens before any routing-log line, pane, or lane exists, and
        // `runner::dispatch` has already released this attempt's breaker
        // trial, so the next attempt starts clean.
        let mut full_at_admission: Vec<FullAtAdmission> = Vec::new();
        let mut fallthrough_notes: Vec<String> = Vec::new();
        let mut noted_fleet_wait = false;
        let attempt = loop {
            let attempt = runner::dispatch(&mut store, &mut herdr, &current_pane, &timing);
            if attempt.is_err() {
                store.discard_unrecorded_attempt();
            }
            if store.grant_state_warned {
                grant_state_warned.set(true);
            }
            // Card `20261122-b-4c82c5`: selection saw a free fleet slot
            // (or waited for one), but by the time admission held the fleet
            // lock the fleet was full again — a sibling `--wait-for-seat`
            // dispatch woke on the same freed slot, or the cap was lowered
            // under live agents. Without `--wait-for-seat` that is still a
            // refusal; with it, wait a poll interval and re-plan on fresh
            // counts (plan-time waits again if still full) until the budget
            // runs out, then refuse saying how long was waited.
            if let Some(full) = attempt
                .is_err()
                .then(|| store.admission_fleet_full.take())
                .flatten()
            {
                if !waiting {
                    admission_capped = queue_gate;
                    break attempt;
                }
                if waited >= wait_budget {
                    let detail = engine_dispatch::append_waited_note(&full, waited);
                    return Err(EngineError::Refused(format!(
                        "dispatch: {role_display} on {seat_name}: {detail}"
                    )));
                }
                fallthrough_notes.append(&mut store.reconcile_notes);
                if !noted_fleet_wait {
                    noted_fleet_wait = true;
                    let summary = full.lines().next().unwrap_or(&full);
                    // The note below prints only once this dispatch starts;
                    // an earlier wait has already printed its own line.
                    if waited == 0.0 {
                        let message = format!("admission found the fleet full: {summary}");
                        eprintln!("{}", wait_notice(&message, wait_budget));
                    }
                    fallthrough_notes.push(format!(
                        "  admission found the fleet full ({summary}); waited for a free slot \
                         (--wait-for-seat)"
                    ));
                }
                let pause = selector::DEFAULT_POLL_INTERVAL_SECS.min(wait_budget - waited);
                thread::sleep(Duration::from_secs_f64(pause));
                let next = self.resolve_with(
                    request,
                    &full_at_admission,
                    waited + pause,
                    &grant_state_warned,
                    true,
                )?;
                waited = next.waited;
                seat_name = next.selection.seat.name.clone();
                store = RealDispatchStore::new(next, request);
                continue;
            }
            let Some((open_now, cap)) = attempt
                .is_err()
                .then(|| store.admission_seat_full.take())
                .flatten()
            else {
                admission_capped = seat_gate && attempt.is_err() && store.admission_seat_draining;
                break attempt;
            };
            fallthrough_notes.append(&mut store.reconcile_notes);
            // Card `20261123-b-03108f`: under `--wait-for-seat`, a seat full
            // at admission is waited on like a full fleet rather than
            // refused once the chain runs out of seats. Re-planning pins it
            // for the first read only (see [`RealEngine::resolve_with`]),
            // so each round either falls through to a seat not yet pinned
            // or waits at least one poll and re-reads live counts — the
            // `--wait-for-seat-seconds` budget bounds the whole loop, and
            // a timed-out wait refuses saying how long it waited.
            if waiting {
                match full_at_admission.iter_mut().find(|f| f.seat == seat_name) {
                    Some(full) => {
                        full.open_now = open_now;
                        full.cap = cap;
                    }
                    None => full_at_admission.push(FullAtAdmission {
                        seat: seat_name.clone(),
                        open_now,
                        cap,
                    }),
                }
                let next = self.resolve_with(
                    request,
                    &full_at_admission,
                    waited,
                    &grant_state_warned,
                    true,
                )?;
                let action = if next.selection.seat.name == seat_name {
                    "waited for it to free (--wait-for-seat)".to_string()
                } else {
                    format!("falling through to {:?}", next.selection.seat.name)
                };
                fallthrough_notes.push(format!(
                    "  seat {seat_name:?} reached its open-agent cap before admission \
                     ({open_now}/{cap} open); {action}"
                ));
                waited = next.waited;
                seat_name = next.selection.seat.name.clone();
                store = RealDispatchStore::new(next, request);
                continue;
            }
            full_at_admission.push(FullAtAdmission {
                seat: seat_name.clone(),
                open_now,
                cap,
            });
            if full_at_admission.len() >= chain_len {
                // A one-seat chain had nowhere to fall through to: keep
                // its refusal exactly as it always read.
                if full_at_admission.len() == 1 {
                    admission_capped = seat_gate;
                    break attempt;
                }
                let refusal = no_seat_admitted(&role_display, &full_at_admission, None);
                return Err(if seat_gate {
                    EngineError::AtCapacity(Box::new(refusal))
                } else {
                    refusal
                });
            }
            let next = match self.resolve_with(
                request,
                &full_at_admission,
                waited,
                &grant_state_warned,
                true,
            ) {
                Ok(next) => next,
                Err(
                    halt @ (EngineError::FleetHalted(_)
                    | EngineError::ProjectHalted(_)
                    | EngineError::QuotaParked(_)),
                ) => return Err(halt),
                Err(capped @ EngineError::AtCapacity(_)) => return Err(capped),
                Err(other) => {
                    let parkable = matches!(other, EngineError::SeatsFull { .. });
                    let refusal = no_seat_admitted(&role_display, &full_at_admission, Some(other));
                    return Err(if parkable {
                        EngineError::AtCapacity(Box::new(refusal))
                    } else {
                        refusal
                    });
                }
            };
            fallthrough_notes.push(format!(
                "  seat {seat_name:?} reached its open-agent cap before admission \
                 ({open_now}/{cap} open); falling through to {:?}",
                next.selection.seat.name
            ));
            waited = next.waited;
            seat_name = next.selection.seat.name.clone();
            store = RealDispatchStore::new(next, request);
        };

        match attempt {
            Ok(dispatched) => {
                let worktree = store
                    .isolated
                    .then(|| dispatched.launch.cwd.display().to_string());
                let branch = store.isolated.then(|| store.branch.clone());
                let (linked_backlog, backlog_link_failures) = record_dispatch_backlog_links(
                    &store.project_root,
                    &store.task_text,
                    &dispatched.launch.task_id,
                );
                // Scout-gaps #27, card `20261105-b-5e4d10`: Python's own
                // placement — after the agent has actually started, never
                // earlier (card `20261015-fixer-ea95a9`). A Critic that
                // failed to start never reaches this `Ok` arm, so a doomed
                // dispatch cannot advance the marker past work nothing
                // read. `--commits`' last entry, when given, names exactly
                // what was reviewed — which may end before the branch's
                // live tip — so it is stamped directly rather than the tip,
                // the same reasoning `record_reviewed` itself documents.
                if should_record_reviewed(
                    store.role,
                    &store.reviewing,
                    &store.config.review_policy.scope,
                ) {
                    let reviewed_commit = request.commits.last().map(String::as_str);
                    for task_id in &store.reviewing {
                        record_reviewed_lane(&store.project_root, task_id, reviewed_commit);
                    }
                }
                // Python `cli.py:3791-3864`: `--wait` blocks here, after the
                // pane exists, for the agent's own turn. `settled_state` is
                // `live.settled.state` — the raw Herdr agent_status at
                // settle — returned alongside the status file by
                // `wait_for_result` (shared with `mv_engine::council`).
                let wait_outcome = request.wait.then(|| {
                    let task_dir = dispatched
                        .launch
                        .cwd
                        .join(".multiverse/tasks")
                        .join(&dispatched.launch.task_id);
                    let timeout = Duration::from_secs_f64(request.timeout_seconds.max(0.0));
                    let (status, settled_state) = match runner::wait_for_result(
                        &mut herdr,
                        &dispatched,
                        timeout,
                        timing.poll,
                    ) {
                        Ok((status, state)) => (status, Some(state)),
                        Err(_) => (None, None),
                    };
                    let status = status.ok_or_else(|| runner::no_status_reason(&dispatched));
                    // Python `runner.py:2906-2907`: `close_pane_when_done`
                    // defaults true and no caller turns it off, so a `--wait`
                    // that settles with a usable `done` result always closes
                    // the agent's pane and tidies the row behind it, rather
                    // than leaving a finished pane open until a later `tasks
                    // --reclaimable` sweeps it up.
                    if status == Ok(mv_state::tasks::TaskStatus::Done) {
                        runner::teardown(&mut herdr, &dispatched.pane, &current_pane);
                    }
                    let tree_after = tree_state(&store.project_root);
                    let violations = scope_violations(
                        &store.write_scope,
                        tree_before.as_ref(),
                        tree_after.as_ref(),
                    );
                    let revisions = read_revisions(&task_dir);
                    // Python `runner.py:2869-2877`: the dispatch's own
                    // completion record, written the moment the wait
                    // observes a settled turn with a usable status — see
                    // `record_wait_result`'s own doc comment for why this is
                    // never gated by `--no-reconcile` and never skipped in
                    // favor of a later reconciler's guess.
                    if let (Ok(status), Some(state)) = (status, settled_state) {
                        store.record_wait_result(
                            &dispatched.launch.task_id,
                            status,
                            state,
                            revisions.len(),
                            &dispatched.pane,
                        );
                    }
                    // Scout-gaps #4 remainder: a writer's own lane gets the
                    // same uncommitted-changes/handback report Python prints
                    // unconditionally once a lane exists — `lane_task_id`'s
                    // own scheme (`mv_state::tasks::lane_task_id`), since an
                    // `--into` adoption's branch names its *owner's* lane,
                    // never this task's own id.
                    let lane_handback = store.isolated.then(|| {
                        let lane_task = store
                            .branch
                            .strip_prefix("multiverse/")
                            .unwrap_or(&store.branch);
                        LaneHandback {
                            dirty: mv_state::worktrees::uncommitted_changes(&dispatched.launch.cwd),
                            handback: mv_state::worktrees::handback(
                                &store.project_root,
                                lane_task,
                                &store.branch,
                                &dispatched.launch.cwd,
                            ),
                        }
                    });
                    WaitOutcome {
                        status,
                        settled_state,
                        result_path: task_dir.join("result.md").display().to_string(),
                        status_path: task_dir.join("status").display().to_string(),
                        scope_violations: violations,
                        revisions,
                        lane_handback,
                    }
                });
                Ok(Plan {
                    role: minted_role_key.to_string(),
                    seat: dispatched.launch.seat.clone(),
                    task_id: dispatched.launch.task_id.clone(),
                    dry_run_report: String::new(),
                    dry_run_refusal: None,
                    pre_dispatch_notes: {
                        fallthrough_notes.append(&mut store.reconcile_notes);
                        fallthrough_notes
                    },
                    worktree,
                    branch,
                    linked_backlog,
                    backlog_link_failures,
                    harness: dispatched.launch.kind.clone(),
                    model: dispatched.launch.model.clone(),
                    cwd: dispatched.launch.cwd.display().to_string(),
                    agent: dispatched.launch.agent_name.clone(),
                    pane: dispatched.pane.clone(),
                    status_path: dispatched
                        .launch
                        .cwd
                        .join(".multiverse/tasks")
                        .join(&dispatched.launch.task_id)
                        .join("status")
                        .display()
                        .to_string(),
                    wait_outcome,
                    grant_state_warned: grant_state_warned.get(),
                    waited,
                    refreshed_usage_providers: true,
                })
            }
            // Critic finding 2 / the smoke finding's exit-code bug: a
            // needs-attention pane (trust dialog or any other) is a failed
            // start of *this* CLI invocation — the prompt was never sent,
            // so we must not print `Dispatched …` and exit 0. A pane still
            // parked on a trust dialog is not recorded `failed-to-start`
            // (card `20261122-b-1961a6`); the task stays AWAITING on that
            // live pane and `tasks --reconcile` / `sweep` re-delivers the
            // brief once a later pass finds the dialog gone (card
            // `20261122-b-19f279`). Every other needs-attention pane is
            // recorded `failed-to-start` by `runner::dispatch`'s own
            // cleanup. Reported like any other failed start: non-zero
            // exit, with the pane named (via `RunnerError`'s own
            // `Display`) so a human knows where to look.
            Err(error) => {
                if let Some(reason) =
                    mv_state::halt::project_halt_refusal(&store.config_dir, &store.project_name)
                {
                    return Err(EngineError::ProjectHalted(reason));
                }
                if let Some(message) = store.lane_env_error {
                    return Err(EngineError::NeedsConfig(message));
                }
                let refusal = EngineError::Refused(format!(
                    "dispatch: {role_display} on {seat_name}: {error}"
                ));
                if admission_capped {
                    Err(EngineError::AtCapacity(Box::new(refusal)))
                } else {
                    Err(refusal)
                }
            }
        }
    }

    /// Card `20261208-b-b9ced6` slice 2: park a dispatch refused at fleet,
    /// project, or own-queue cap, or by seats at their open-agent cap or
    /// quota ceiling. Re-plans it with capacity ignored. When its seats
    /// still refuse and some are only full ([`EngineError::SeatsFull`]), it
    /// re-plans once more with those seats' limits lifted and records every
    /// seat's cause as the ticket's first skip reason. All other seat-level
    /// rules apply both times: a dispatch that would still refuse on its own
    /// seats, inputs, or flags is not parked and its refusal stands
    /// (`Ok(None)`). The drain re-checks every limit before it starts the
    /// ticket.
    ///
    /// Mints the task id as a live dispatch does — its collision rebind,
    /// plus any id already queued — renders the brief through
    /// [`RealDispatchStore::build_brief`], and freezes both with a
    /// [`mv_engine::queue::FrozenRequest`] under the fleet lock. Writes no routing-log line, task directory, worktree, or
    /// pane.
    fn enqueue(&self, request: &Request) -> Result<Option<Queued>, EngineError> {
        // Critic finding 9's check, as `dispatch` makes it before anything
        // is created.
        if let Some(title) = &request.title {
            if title.contains(['\t', '\n', '\r']) {
                return Err(EngineError::Refused(
                    "--title must not contain a tab or newline".into(),
                ));
            }
        }
        // `plan` already warned about an unreadable grant state.
        let grant_state_warned = std::cell::Cell::new(true);
        let replan = |lifted: &[String]| {
            self.resolve_planned(
                request,
                &[],
                0.0,
                &grant_state_warned,
                false,
                ResolvePlanOpts {
                    ignore_capacity: true,
                    lifted,
                    probe: false,
                    round_listing: None,
                },
            )
        };
        let mut waits_on = None;
        let replanned = match replan(&[]) {
            Err(EngineError::SeatsFull { seats, causes, .. }) => {
                waits_on = Some(causes);
                replan(&seats)
            }
            replanned => replanned,
        };
        let resolved = match replanned {
            Ok(resolved) => resolved,
            Err(
                halt @ (EngineError::FleetHalted(_)
                | EngineError::ProjectHalted(_)
                | EngineError::QuotaParked(_)),
            ) => return Err(halt),
            Err(_) => return Ok(None),
        };
        let role_display = resolved.role_display.clone();
        let project_name = resolved.project_name.clone();
        let project_root = resolved.project_root.clone();
        let config_dir = resolved.config_dir.clone();
        let config_path = resolved.config.source_path.display().to_string();
        let chain = resolved.chain_names.clone();
        let task_text = resolved.task_text.clone();
        let placement = resolved.config.placement(&project_name);
        let seat_pin = if resolved.borrowed_critic {
            engine_dispatch::SeatPin::BorrowedCritic {
                seat: placement.seat.clone().unwrap_or_default(),
            }
        } else if let Some(seat) = &resolved.pinned_seat {
            engine_dispatch::SeatPin::Pinned {
                seat: seat.clone(),
                single_vendor_review: resolved.single_vendor_review,
            }
        } else {
            engine_dispatch::SeatPin::Unpinned
        };
        let pool = mv_engine::queue::pool_label(
            &project_name,
            placement.is_own_queue(),
            seat_is_off_pin(
                &resolved.config,
                &project_name,
                &resolved.selection.seat.name,
            ),
        );

        let mut store = RealDispatchStore::new(resolved, request);
        // Nothing starts now: give back a half-open breaker trial the
        // re-plan claimed.
        if let Err(error) = store.release_trial() {
            eprintln!("warning: {error}");
        }
        store.trial = None;
        if store.into.is_some() && store.write_scope == "none" {
            return Err(EngineError::Refused(format!(
                "--into requires a writing role; {role_display} has write scope \"none\""
            )));
        }

        // `dispatch.lock` before `queue.lock` (the queue store's lock
        // order): no live dispatch or other enqueue can claim this id
        // between the rebind and the ticket.
        let _fleet = mv_core::lock::acquire(
            &config_dir.join(FLEET_LOCK_FILENAME),
            "fleet",
            mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
        )
        .map_err(|e| EngineError::Refused(format!("fleet lock: {e}")))?;
        let queue = mv_state::queue_store::QueueStore::new(&config_dir);
        let queued_ids: HashSet<String> = queue
            .snapshot()
            .map_err(|e| EngineError::Refused(format!("dispatch queue: {e}")))?
            .waiting
            .into_iter()
            .map(|entry| entry.ticket.task_id)
            .collect();
        let task_id = rebind_free_task_id(&store.task_id_base, |candidate| {
            Ok(queued_ids.contains(candidate) || store.task_id_taken(candidate)?)
        })
        .map_err(|e| EngineError::Refused(e.to_string()))?;
        store.task_id = task_id;

        let brief = queued_brief(&mut store, &role_display)?;
        let invocation_cwd = std::env::current_dir().map_err(|e| {
            EngineError::Refused(format!("could not read the current directory: {e}"))
        })?;
        let inputs = request
            .inputs
            .iter()
            .map(|raw| {
                resolve_user_path(raw, &invocation_cwd)
                    .map(|path| path.display().to_string())
                    .map_err(|e| EngineError::Refused(format!("--input {raw:?}: {e}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let title = resolved_title(request.title.as_deref(), &task_text)?;
        #[cfg(test)]
        ENQUEUE_HISTORY_SWAP.with(|slot| {
            if let Some(log) = slot.borrow_mut().take() {
                std::fs::remove_file(&log).unwrap();
                std::fs::create_dir(&log).unwrap();
            }
        });
        let backlog = mv_state::backlog::read_items_checked(&project_root, false)
            .map_err(|error| EngineError::Refused(error.to_string()))?;
        let card = item_id_candidates(&task_text)
            .into_iter()
            .find(|id| backlog.iter().any(|item| &item.item == id))
            .unwrap_or_default();
        let role_key = store.role.config_key().to_string();
        let ticket = mv_state::queue_store::Ticket {
            schema_version: mv_state::queue_store::SCHEMA_VERSION,
            task_id: store.task_id.clone(),
            project: project_name,
            card,
            role: role_key.clone(),
            priority: 0,
            enqueued_at: mv_core::time::now_stamp(),
            seat_chain: chain,
            prefer: request.prefer.clone(),
            pin: mv_engine::queue::pin_label(&seat_pin),
            pool,
            reviewing: request.reviewing.clone(),
            into: store.into.clone(),
            exclude_vendor: request.exclude_vendor.clone(),
            commits: request.commits.clone(),
            scope: request.scope.clone(),
            input: inputs.clone(),
            title: (!title.is_empty()).then_some(title),
            column: request.column.clone(),
            full: request.full,
            from_revise: request.from_revise.clone(),
        };
        let frozen = mv_engine::queue::FrozenRequest {
            schema_version: mv_engine::queue::REQUEST_SCHEMA_VERSION,
            project_path: project_root.display().to_string(),
            config_path,
            task: task_text,
            role: role_key,
            into: store.into.clone(),
            from_revise: request.from_revise.clone(),
            inputs,
            scope: request.scope.clone(),
            exclude_vendor: request.exclude_vendor.clone(),
            prefer: request.prefer.clone(),
            reviewing: request.reviewing.clone(),
            commits: request.commits.clone(),
            full: request.full,
            column: request.column.clone(),
            timeout_seconds: request.timeout_seconds,
            force: request.force,
            title: request.title.clone(),
            wait: request.wait,
            no_reconcile: request.no_reconcile,
        };
        let enqueued = mv_engine::queue::enqueue(&queue, &ticket, &brief, &frozen)
            .map_err(|e| EngineError::Refused(format!("dispatch queue: {e}")))?;
        // One warning is enough when the telemetry file cannot be written.
        let warning = enqueued
            .telemetry_warning
            .or_else(|| mv_engine::queue::record_wait(&queue, &ticket, waits_on.as_deref()?));
        if let Some(warning) = warning {
            eprintln!("warning: dispatch queue telemetry: {warning}");
        }
        Ok(Some(Queued {
            task_id: ticket.task_id,
            position: enqueued.position,
        }))
    }
}

/// The brief a queued dispatch freezes (card `20261208-b-b9ced6`):
/// [`RealDispatchStore::build_brief`], the builder a live launch uses, for
/// the lane [`DispatchStore::prepare`] would use — a writer's own
/// worktree, its `--into` lane, or the shared checkout for a reader — and
/// the same `--input` context lines. Predicts paths only; creates nothing.
fn queued_brief(store: &mut RealDispatchStore, role_display: &str) -> Result<String, EngineError> {
    store.isolated = store.write_scope != "none";
    let lanes = store.project_root.join(".multiverse/worktrees");
    let cwd = match &store.into {
        Some(into) => {
            if !mv_state::paths::is_valid_task_id(into) {
                return Err(EngineError::Refused(format!(
                    "invalid --into task id {into:?}"
                )));
            }
            let lane = lanes.join(into);
            if !lane.join(".git").is_file() {
                return Err(EngineError::Refused(format!(
                    "--into {into:?}: no existing lane at {}",
                    lane.display()
                )));
            }
            lane
        }
        None if store.isolated => lanes.join(&store.task_id),
        None => store.project_root.clone(),
    };
    let mut context = Vec::new();
    if store.isolated && !store.inputs.is_empty() {
        let invocation_cwd = std::env::current_dir().map_err(|e| {
            EngineError::Refused(format!("could not read the current directory: {e}"))
        })?;
        let mut seen = HashSet::new();
        for raw in &store.inputs {
            let source = resolve_user_path(raw, &invocation_cwd)
                .map_err(|e| EngineError::Refused(format!("--input {raw:?}: {e}")))?;
            let basename = source
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    EngineError::Refused(format!("--input {raw:?} has no usable file name"))
                })?
                .to_string();
            if !source.is_file() {
                return Err(EngineError::Refused(format!("--input {raw:?}: not a file")));
            }
            if !seen.insert(basename.clone()) {
                return Err(EngineError::Refused(format!(
                    "--input {raw:?}: another --input already uses the basename {basename:?}"
                )));
            }
            context.push(format!(".multiverse/inputs/{}/{basename}", store.task_id));
        }
    }
    let brief = store
        .build_brief(&cwd, context, role_display)
        .map_err(|e| EngineError::Refused(e.to_string()))?;
    Ok(brief.render())
}

// ---------------------------------------------------------------------
// Queue drain: this file's start path, for mv_engine::queue::drain (card
// 20261208-b-b9ced6 slice 3).
// ---------------------------------------------------------------------

/// Start queued dispatches while there is room, through
/// [`mv_engine::queue::drain`] and this file's own start path. Called by
/// `sweep` (bare and `--tick`, under `sweep.lock`) and `tasks --reconcile`;
/// never by a read-only command. An empty queue returns at once: no config
/// read, no lock, no Herdr call. Returns the stdout lines to print;
/// warnings go to stderr here.
///
/// The drain itself is always fleet-wide: a slot freed in one project can
/// start any project's ticket. `scope` only shapes the output, per
/// [`drain_lines`]: `None` (sweep, or the hub's widened reconcile) for the
/// whole fleet, else the projects the triggering command was run for.
///
/// Both callers skip unreadable project histories before any ticket
/// cleanup: such a project's tickets stay queued, named, and the rest of
/// the fleet drains as usual.
pub(super) fn drain_queue_for_reconcile(
    config_path: &Path,
    scope: Option<&[String]>,
) -> Vec<String> {
    drain_queue_checked(config_path, scope, true)
}

fn drain_queue_checked(
    config_path: &Path,
    scope: Option<&[String]>,
    check_history: bool,
) -> Vec<String> {
    drain_queue_checked_with_history_warnings(config_path, scope, check_history, |warning| {
        eprintln!("{warning}");
    })
}

fn drain_queue_checked_with_history_warnings(
    config_path: &Path,
    scope: Option<&[String]>,
    check_history: bool,
    mut emit_warning: impl FnMut(&str),
) -> Vec<String> {
    let state_dir = state_dir_from_config(config_path);
    let store = mv_state::queue_store::QueueStore::new(&state_dir);
    match store.snapshot() {
        Ok(snapshot) if snapshot.waiting.is_empty() => return Vec::new(),
        Ok(_) => {}
        Err(error) => {
            eprintln!("{}", super::queue::drain_snapshot_warning(&error));
            return Vec::new();
        }
    }
    let override_path = config_path.display().to_string();
    let config = match load_config(Some(override_path.as_str())) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("warning: dispatch queue: {}", engine_error_text(error));
            return Vec::new();
        }
    };
    let settings = mv_engine::queue::DrainSettings {
        max_per_project: config.queue.max_per_project,
        round_robin: config.queue.round_robin,
    };
    let mut host = RealDrainHost {
        check_history,
        config,
        config_path: config_path.to_path_buf(),
        state_dir,
        started_this_drain: Vec::new(),
        round_listing: None,
        round_histories: None,
        history_warnings: BTreeSet::new(),
    };
    let result = mv_engine::queue::drain(&store, settings, &mut host);
    // Keep damaged-history warnings visible even when the drain later fails.
    for warning in &host.history_warnings {
        emit_warning(warning);
    }
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            eprintln!("warning: dispatch queue: {error}");
            return Vec::new();
        }
    };
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    drain_lines(&report, scope)
}

/// One stdout line per started or dropped ticket, and per project/reason
/// group still queued, each naming its project: the drain walks the whole
/// fleet's queue, so a reason such as "project already has 2 agent(s)
/// running" must not read as being about the project the command ran in.
///
/// With a `scope`, still-queued tickets of projects outside it fold into
/// one count line: the command neither touched them nor was asked about
/// them, but hiding them outright would leave no trace that the drain saw
/// work it left waiting. Started and dropped tickets always get their own
/// line, whatever their project: those are actions this command took.
fn drain_lines(report: &mv_engine::queue::DrainReport, scope: Option<&[String]>) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(reason) = &report.blocked {
        // A later round's block (a listing that failed after earlier
        // rounds started tickets) must not read as "nothing started".
        if report.started.is_empty() {
            lines.push(format!("queue: nothing started ({reason})"));
        } else {
            lines.push(format!("queue: stopped ({reason})"));
        }
    }
    for start in &report.started {
        lines.push(match &start.outcome {
            Ok(summary) => format!(
                "queue: started {} for {}: {summary}",
                start.task_id, start.project
            ),
            Err(error) => format!(
                "queue: started {} for {}, but it failed to start: {}",
                start.task_id,
                start.project,
                compact_reason(error)
            ),
        });
    }
    for dropped in &report.dropped {
        lines.push(format!(
            "queue: dropped {} for {} ({})",
            dropped.task_id, dropped.project, dropped.reason
        ));
    }
    let started: HashSet<&str> = report
        .started
        .iter()
        .map(|start| start.task_id.as_str())
        .collect();
    let mut kept: Vec<&mv_engine::queue::DrainedTicket> = Vec::new();
    for skipped in &report.skipped {
        if started.contains(skipped.task_id.as_str()) {
            continue;
        }
        match kept.iter().position(|seen| seen.task_id == skipped.task_id) {
            Some(index) => kept[index] = skipped,
            None => kept.push(skipped),
        }
    }
    let in_scope = |project: &str| scope.is_none_or(|names| names.iter().any(|n| n == project));
    let mut elsewhere = 0usize;
    let mut groups: Vec<(&mv_engine::queue::DrainedTicket, usize)> = Vec::new();
    for skipped in kept {
        if !in_scope(&skipped.project) {
            elsewhere += 1;
            continue;
        }
        match groups
            .iter_mut()
            .find(|(seen, _)| seen.project == skipped.project && seen.reason == skipped.reason)
        {
            Some((_, count)) => *count += 1,
            None => groups.push((skipped, 1)),
        }
    }
    for (skipped, count) in groups {
        if count == 1 {
            lines.push(format!(
                "queue: still queued {} for {} ({})",
                skipped.task_id, skipped.project, skipped.reason
            ));
        } else {
            lines.push(format!(
                "queue: {count} ticket(s) still queued for {} ({})",
                skipped.project, skipped.reason
            ));
        }
    }
    match elsewhere {
        0 => {}
        1 => lines.push(
            "queue: 1 ticket for another project still queued (see `multiverse queue`)".to_string(),
        ),
        n => lines.push(format!(
            "queue: {n} tickets for other projects still queued (see `multiverse queue`)"
        )),
    }
    lines
}

/// A refusal folded onto one line: its first few non-empty lines, trimmed.
fn compact_reason(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Operator decision 3: a Critic's chain ran out only because every seat
/// left after the author-vendor exclusion is below the review floor.
fn is_critic_quota_floor(refusal: &str) -> bool {
    let skipped: Vec<&str> = refusal
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- "))
        .collect();
    let below_floor = |seat: &&str| seat.contains("below critic's quota floor");
    skipped.iter().any(below_floor)
        && skipped
            .iter()
            .all(|seat| below_floor(seat) || seat.contains("excluded"))
}

/// The live [`Request`] a drained ticket starts from: its frozen fields,
/// planned against the config whose state directory holds the queue. Never
/// waits, never blocks on the agent's turn, never re-enqueues
/// (`no_queue`), and skips the pre-admission reconcile the triggering
/// `sweep` or `tasks --reconcile` already ran. `task` already holds a
/// `--from-revise` goal, and `into` its lane.
fn drain_request(frozen: &mv_engine::queue::FrozenRequest, config_path: &Path) -> Request {
    Request {
        project_path: frozen.project_path.clone(),
        task: frozen.task.clone(),
        role: Some(frozen.role.clone()),
        into: frozen.into.clone(),
        from_revise: None,
        inputs: frozen.inputs.clone(),
        scope: frozen.scope.clone(),
        exclude_vendor: frozen.exclude_vendor.clone(),
        prefer: frozen.prefer.clone(),
        reviewing: frozen.reviewing.clone(),
        commits: frozen.commits.clone(),
        full: frozen.full,
        column: frozen.column.clone(),
        timeout_seconds: frozen.timeout_seconds,
        force: frozen.force,
        title: frozen.title.clone(),
        wait_for_seat: false,
        wait_for_seat_seconds: None,
        wait: false,
        dry_run: false,
        no_reconcile: true,
        config_override: Some(config_path.display().to_string()),
        no_queue: true,
    }
}

/// One Herdr listing's records, read through [`parse_herdr_listing`] with
/// `cwd` required, or why Herdr could not list them: a failed call, a
/// non-`ok` reply, or a reply that parser rejects (no `result.<key>` array,
/// or a record without a string `pane_id` or `cwd`). A present, empty
/// array is a real answer and stays `Ok`; a malformed record never reads
/// as "not inside this project".
fn herdr_records(
    command: argv::HerdrCommand,
    listing: HerdrListing,
) -> Result<Vec<HerdrRecord>, String> {
    let mut herdr = runner::ProcessHerdr;
    let result = herdr
        .call(&command, Duration::from_secs(10))
        .map_err(|error| error.to_string())?;
    if !result.ok() {
        return Err(result.message());
    }
    parse_herdr_listing(&result.stdout, listing, NeedsCwd::Always)
}

/// Whether a Herdr pane or agent record's working directory is `root` or
/// inside it.
fn cwd_inside(record: &HerdrRecord, root: &Path) -> bool {
    record.cwd.as_deref().is_some_and(|cwd| {
        std::fs::canonicalize(cwd)
            .unwrap_or_else(|_| PathBuf::from(cwd))
            .starts_with(root)
    })
}

/// Where a drained ticket's pane opens (operator decision): beside its
/// project's Nexus pane (a `-nexu-` agent, or the retired `-orch-`), else
/// beside any live pane whose working directory is inside the project,
/// else in a new workspace named after the project. Never `HERDR_PANE_ID`:
/// whatever pane ran the trigger is not the project's.
///
/// `Err` (why) when either listing fails or is malformed: an unknown
/// placement is not "no project pane", and opening a workspace then could
/// start the ticket in a second workspace beside a live Nexus. Only
/// well-formed listings that found no project pane open a new workspace.
///
/// `admission` is the `agent list` reply admission just read under the same
/// `dispatch.lock`, reused so the lock is not held for a second one (card
/// `20261225-b-6f856c`); `None` asks Herdr.
fn drain_pane_placement(
    project_name: &str,
    project_root: &Path,
    admission: Option<&CommandResult>,
) -> Result<runner::PanePlacement, String> {
    let inside = |record: &HerdrRecord| cwd_inside(record, project_root);
    let is_nexus = |record: &HerdrRecord| {
        record.name.as_deref().is_some_and(|name| {
            ["-nexu", "-orch"]
                .iter()
                .any(|code| name.contains(&format!("{code}-")) || name.ends_with(code))
        })
    };
    let pane_of =
        |record: &HerdrRecord| (!record.pane_id.trim().is_empty()).then(|| record.pane_id.clone());
    let agents = match admission {
        Some(result) => {
            parse_herdr_listing(&result.stdout, HerdrListing::Agents, NeedsCwd::Always)?
        }
        None => herdr_records(argv::agent_list(), HerdrListing::Agents)?,
    };
    if let Some(pane) = agents
        .iter()
        .filter(|&record| inside(record) && is_nexus(record))
        .find_map(pane_of)
    {
        return Ok(runner::PanePlacement::Beside(pane));
    }
    let panes = herdr_records(argv::pane_list(None), HerdrListing::Panes)?;
    if let Some(pane) = panes
        .iter()
        .filter(|&record| inside(record))
        .find_map(pane_of)
    {
        return Ok(runner::PanePlacement::Beside(pane));
    }
    Ok(runner::PanePlacement::NewWorkspace {
        label: project_name.to_string(),
    })
}

/// Whether `project_root`'s routing log records `task_id` as dispatched or
/// started (`event=dispatch` / `event=started`), with an exact `task=`
/// field. Use the same checked history reader as queue cancel: damaged
/// records are skipped, but an unreadable file is never "not started".
fn routing_log_records_start(
    project_root: &Path,
    task_id: &str,
    warnings: &mut BTreeSet<String>,
) -> Result<bool, mv_state::log::HistoryUnreadable> {
    let (path, snapshot) = mv_state::log::read_history_for_root(project_root)?;
    let records = snapshot.records(mv_state::index::Selector::All);
    warnings.extend(mv_state::log::history_warnings(&path, &records));
    Ok(records
        .iter()
        .filter_map(|record| record.parse().ok())
        .any(|record| {
            matches!(record.event(), "dispatch" | "started")
                && record.fields.get("task").is_some_and(|id| id == task_id)
        }))
}

/// The self-ignoring marker `Worktrees::create` writes into a fresh lane,
/// relative to that lane, and its exact bytes. Keep in sync with
/// `mv_state::worktrees::ensure_state_dir`.
const LANE_STATE_MARKER: &str = ".multiverse/.gitignore";
const LANE_STATE_MARKER_BYTES: &[u8] = b"# Multiverse's own artifacts. Not the project's.\n*\n\n\
# ...except the one file a human writes: this project's own role\n\
# chains (OPEN-QUESTIONS.md Q18). A routing decision that cannot be\n\
# committed is one that vanishes with the checkout.\n\
!roster.toml\n";

/// Remove what an unrecorded start of a drained ticket left under the
/// ticket's own id: a reader's task directory, an `--into` lane's task and
/// input directories for it, or the fresh writer lane `prepare` created,
/// with its branch and base ref. A failure between `prepare` and
/// `record_dispatch` (or a crash there) leaves these, and
/// [`RealDispatchStore::collision_rebind`] would otherwise read them as a
/// collision and refuse the ticket forever (card `20261208-b-b9ced6`).
///
/// Only call this when the routing log does not name `task_id`: then no
/// agent ever ran under it, and since a queued ticket reserves its id,
/// nothing else can own these. A lane some live pane still has as its
/// working directory, a lane branch holding commits, or a pane listing
/// Herdr cannot give is left alone (`Err`), so the start is skipped.
fn discard_unrecorded_leftovers(
    fleet_state: &Path,
    project_root: &Path,
    task_id: &str,
    into: Option<&str>,
    scaffold: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<(), String> {
    let state = project_root.join(".multiverse");
    let mut directories = vec![state.join("tasks").join(task_id)];
    if let Some(into) = into {
        let adopted = state.join("worktrees").join(into).join(".multiverse");
        directories.push(adopted.join("tasks").join(task_id));
        directories.push(adopted.join("inputs").join(task_id));
    }
    for directory in directories {
        match std::fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("could not remove {}: {error}", directory.display()));
            }
        }
    }
    let lane = state.join("worktrees").join(task_id);
    let worktrees = match mv_state::worktrees::Worktrees::new(project_root) {
        Ok(worktrees) => worktrees,
        // Not a repository root: no lane of this id can exist either. A git
        // that ran out of time has not said that.
        Err(error) if !lane.exists() && !error.timed_out() => return Ok(()),
        Err(error) => return Err(format!("worktree: {error}")),
    };
    let branch = worktrees
        .branch_exists(task_id)
        .map_err(|error| format!("worktree: {error}"))?;
    if !branch && !lane.exists() {
        return Ok(());
    }
    if branch {
        match mv_state::worktrees::has_commits(project_root, task_id) {
            Ok(true) => return Err(format!("lane {task_id} already holds commits")),
            Ok(false) => {}
            Err(error) => return Err(format!("worktree: {error}")),
        }
    }
    if lane.exists() {
        // `worktree remove --force` below discards uncommitted work; only
        // this module's own `.multiverse/` scaffolding may be there.
        if lane_has_uncommitted_changes(&lane, scaffold)? {
            return Err(format!("lane {task_id} has uncommitted changes"));
        }
        let panes =
            herdr_records(argv::pane_list(None), HerdrListing::Panes).map_err(|reason| {
                format!("herdr could not list panes to check lane {task_id}: {reason}")
            })?;
        if panes.iter().any(|pane| cwd_inside(pane, &lane)) {
            return Err(format!("a live pane is inside lane {task_id}"));
        }
        let path = lane
            .to_str()
            .ok_or_else(|| format!("lane {task_id} has a non-UTF-8 path"))?;
        lane_git(project_root, &["worktree", "remove", "--force", path])?;
        if let Err(error) = mv_engine::runner::remove_lane_guard(fleet_state, project_root, task_id)
        {
            eprintln!("warning: guard dir cleanup failed for {task_id}: {error}");
        }
    }
    if branch {
        worktrees
            .reclaim(task_id)
            .map_err(|error| format!("lane {task_id}: {error}"))?;
        // The lane's recorded cut point; a fresh `create` would rewrite it.
        let base = format!("refs/multiverse/base/{task_id}");
        let _ = lane_git(project_root, &["update-ref", "-d", base.as_str()]);
    }
    Ok(())
}

/// Whether `lane` has any changes except unchanged, untracked files this
/// attempt wrote. Include ignored files: a project's `.gitignore` must not
/// hide unrelated task state from a forced worktree removal. An earlier,
/// crashed start of a queue ticket left no in-memory ownership evidence;
/// [`RealDispatchStore::crashed_start_scaffold`] rebuilds it.
fn lane_has_uncommitted_changes(
    lane: &Path,
    scaffold: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<bool, String> {
    let output = bounded_git(
        lane,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored",
        ],
    )?;
    if !output.ok() {
        return Err(format!("git status in lane: {}", output.stderr.trim()));
    }
    for record in output.stdout.split('\0').filter(|r| !r.is_empty()) {
        // All tracked/index changes count, including renames and copies.
        if !record.starts_with("?? ") && !record.starts_with("!! ") {
            return Ok(true);
        }
        let path = &record[3..];
        // The runner decodes lossily: this path was not UTF-8, so not ours.
        if path.contains(char::REPLACEMENT_CHARACTER) {
            return Ok(true);
        }
        let Some(expected) = scaffold.get(Path::new(path)) else {
            return Ok(true);
        };
        // Refuse symlinks at every component, even if they resolve to the
        // expected bytes. Only regular files in real directories are ours.
        let mut full = lane.to_path_buf();
        for component in Path::new(path).components() {
            full.push(component);
            let metadata = std::fs::symlink_metadata(&full)
                .map_err(|error| format!("inspect {}: {error}", full.display()))?;
            if metadata.file_type().is_symlink() {
                return Ok(true);
            }
        }
        if !full.is_file()
            || std::fs::read(&full).map_err(|error| format!("read {}: {error}", full.display()))?
                != *expected
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One `git -C project_root` call for [`discard_unrecorded_leftovers`];
/// `Err` carries git's own stderr, or why git gave no answer.
fn lane_git(project_root: &Path, args: &[&str]) -> Result<(), String> {
    let output = bounded_git(project_root, args)?;
    if output.ok() {
        Ok(())
    } else {
        Err(format!("git {}: {}", args.join(" "), output.stderr.trim()))
    }
}

/// The fleet [`mv_engine::queue::drain`] starts queued work on.
struct RealDrainHost {
    check_history: bool,
    config: Config,
    config_path: PathBuf,
    state_dir: PathBuf,
    /// Fleet tickets this drain already started (`task_id`, `project`).
    /// Admission counts them even when a fresh Herdr listing has not
    /// caught up yet — the live path's post-start grace window, held in
    /// the drain itself.
    started_this_drain: Vec<(String, String)>,
    /// This round's [`live_agent_listing_fresh`] (no retry). Cleared at
    /// [`mv_engine::queue::DrainHost::begin_round`]. `None` before the
    /// first listing; `Some(Err)` is a failed listing that already ended
    /// the round as blocked, kept so a later count still fails closed.
    round_listing: Option<Result<CommandResult, AgentListError>>,
    /// Checked lazily for fleet fairness, so a foreign history cannot block
    /// an own-queue ticket. Admission still re-reads under lock.
    round_histories: Option<Result<FleetHistories, mv_state::log::HistoryUnreadable>>,
    /// Distinct damaged-history warnings across every ticket and round of this drain.
    history_warnings: BTreeSet<String>,
}

/// A drained ticket whose seat is reserved: `D` is the dispatch waiting for
/// its agent ([`runner::ReservedDispatch`]), then for its prompt
/// ([`runner::StartedDispatch`]).
struct DrainPending<D> {
    store: RealDispatchStore,
    dispatch: D,
    commits: Vec<String>,
}

/// Give back a half-open breaker trial a drain's re-plan claimed.
fn release_drain_trial(store: &mut RealDispatchStore) {
    if let Err(error) = store.release_trial() {
        eprintln!("warning: {error}");
    }
    store.trial = None;
}

impl RealDrainHost {
    fn unreadable_history(&self, ticket: &mv_state::queue_store::Ticket) -> Option<String> {
        if !self.check_history {
            return None;
        }
        let root = self
            .config
            .projects
            .get(&ticket.project)
            .and_then(canonical_project_root)?;
        mv_state::log::check_history(&root)
            .err()
            .map(|error| error.to_string())
    }

    /// This round's live statuses, from one [`live_agent_listing_fresh`].
    /// A failed listing is `None`, so occupancy stays conservative.
    fn round_live_statuses(&mut self) -> Option<HashMap<String, String>> {
        let listing = self
            .round_listing
            .get_or_insert_with(live_agent_listing_fresh);
        listing.as_ref().ok().and_then(checked_agent_statuses)
    }

    /// Fleet occupancy plus workers this drain already started.
    fn occupancy_including_drain_starts(
        &mut self,
    ) -> Result<engine_dispatch::OccupiedList, mv_state::log::HistoryUnreadable> {
        let live = self.round_live_statuses();
        let occupied = fleet_worker_occupancy(&self.config, live.as_ref())?;
        let extra: Vec<String> = self
            .started_this_drain
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| !occupied.task_ids.iter().any(|seen| seen == id))
            .collect();
        if extra.is_empty() {
            Ok(occupied)
        } else {
            let mut ids = occupied.task_ids;
            ids.extend(extra);
            Ok(engine_dispatch::OccupiedList::new(ids, occupied.untagged))
        }
    }

    /// Why a fleet ticket must wait: the fleet is at `max_concurrent`,
    /// counting workers started earlier in this drain.
    fn fleet_full_reason(&mut self) -> Option<String> {
        let occupied = match self.occupancy_including_drain_starts() {
            Ok(occupied) => occupied,
            Err(error) => return Some(error.to_string()),
        };
        let running = occupied.total();
        (running >= self.config.max_concurrent).then(|| {
            compact_reason(
                &engine_dispatch::DispatchError::FleetCapExceeded {
                    running,
                    cap: self.config.max_concurrent,
                    occupied,
                }
                .to_string(),
            )
        })
    }

    /// A removed project may return; keep its ticket until then or cancellation.
    fn unconfigured_project_reason(
        &self,
        ticket: &mv_state::queue_store::Ticket,
    ) -> Option<String> {
        (!self.config.projects.contains_key(&ticket.project)).then(|| {
            format!(
                "project {} is not configured; restore it in the config or run `multiverse queue cancel <task-id>` to remove a ticket",
                ticket.project
            )
        })
    }

    /// A ticket that can never start: the backlog card it names is closed.
    fn drop_reason(&self, ticket: &mv_state::queue_store::Ticket) -> Option<String> {
        let project = self.config.projects.get(&ticket.project)?;
        if ticket.card.is_empty() {
            return None;
        }
        let root = canonical_project_root(project)?;
        // An unreadable history cannot prove a card closed. Keep the ticket;
        // planning and final admission must still pass their checked reads.
        mv_state::backlog::read_items_checked(&root, false)
            .ok()?
            .into_iter()
            .find(|item| item.item == ticket.card)
            .filter(|item| item.state == "done")
            .map(|item| format!("card {} is closed", item.item))
    }

    /// The ticket's frozen brief and request, re-planned: seat selection
    /// within its frozen chain and pin, every capacity and seat check as a
    /// live dispatch makes them, nothing else. Occupancy and per-seat open
    /// counts use this round's memoized listing, never a fresh `agent list`.
    /// `probe` only looks ([`ResolvePlanOpts::probe`]): the trial a probe's
    /// selection names was never claimed, so there is none to release.
    fn plan(
        &self,
        ticket: &mv_state::queue_store::Ticket,
        probe: bool,
    ) -> Result<(String, Request, Resolved), String> {
        let (brief, frozen) = mv_engine::queue::read_frozen(&self.state_dir, &ticket.task_id)
            .map_err(|e| format!("frozen request unreadable: {e}"))?;
        let request = drain_request(&frozen, &self.config_path);
        // Planning warnings were printed when the ticket was queued.
        let grant_state_warned = std::cell::Cell::new(true);
        let resolved = RealEngine
            .resolve_planned(
                &request,
                &[],
                0.0,
                &grant_state_warned,
                false,
                ResolvePlanOpts {
                    ignore_capacity: false,
                    lifted: &[],
                    probe,
                    round_listing: self.round_listing.as_ref(),
                },
            )
            .map_err(|error| {
                let text = engine_error_text(error);
                let critic =
                    Role::from_any_config_key(&ticket.role).is_ok_and(|r| r == Role::Critic);
                if critic && is_critic_quota_floor(&text) {
                    mv_engine::queue::CRITIC_QUOTA_FLOOR.to_string()
                } else {
                    refusal_causes(&text).map_or_else(|| compact_reason(&text), str::to_string)
                }
            })?;
        let seat = resolved.selection.seat.name.clone();
        let refusal = match ticket.pin.strip_prefix("pinned:") {
            Some(pinned) if resolved.pinned_seat.as_deref() != Some(pinned) => Some(format!(
                "seat {pinned} is no longer project {}'s pin",
                ticket.project
            )),
            _ => (!ticket.seat_chain.contains(&seat))
                .then(|| format!("seat {seat} is not in the ticket's frozen chain")),
        };
        if let Some(reason) = refusal {
            if !probe {
                release_drain_trial(&mut RealDispatchStore::new(resolved, &request));
            }
            return Err(reason);
        }
        Ok((brief, request, resolved))
    }
}

impl mv_engine::queue::DrainHost for RealDrainHost {
    type Reserved = DrainPending<runner::ReservedDispatch>;
    type Started = DrainPending<runner::StartedDispatch>;

    fn blocked(&mut self) -> Option<String> {
        if mv_state::halt::read_halt_state(&self.state_dir).halted {
            return Some("fleet halted".to_string());
        }
        live_agent_listing()
            .is_err()
            .then(|| "herdr unreachable".to_string())
    }

    fn begin_round(&mut self) -> Option<String> {
        self.round_listing = None;
        self.round_histories = None;
        match live_agent_listing_fresh() {
            Ok(result) => {
                self.round_listing = Some(Ok(result));
                None
            }
            Err(kind) => {
                self.round_listing = Some(Err(kind));
                Some(format!("herdr unreachable: {kind}"))
            }
        }
    }

    fn already_started(&mut self, ticket: &mv_state::queue_store::Ticket) -> Result<bool, String> {
        let Some(root) = self
            .config
            .projects
            .get(&ticket.project)
            .and_then(canonical_project_root)
        else {
            return Ok(false);
        };
        routing_log_records_start(&root, &ticket.task_id, &mut self.history_warnings)
            .map_err(|error| error.to_string())
    }

    fn probe(&mut self, ticket: &mv_state::queue_store::Ticket) -> mv_engine::queue::Probe {
        if let Some(reason) = self.unconfigured_project_reason(ticket) {
            return mv_engine::queue::Probe::Skip(reason);
        }
        if let Some(error) = self.unreadable_history(ticket) {
            return mv_engine::queue::Probe::Skip(error);
        }

        if let Some(reason) = mv_state::halt::project_halt_refusal(&self.state_dir, &ticket.project)
        {
            return mv_engine::queue::Probe::Skip(reason);
        }

        if let Some(reason) = self.drop_reason(ticket) {
            return mv_engine::queue::Probe::Drop(reason);
        }
        if ticket.pool == "fleet" {
            if let Some(reason) = self.fleet_full_reason() {
                return mv_engine::queue::Probe::Skip(reason);
            }
        }
        match self.plan(ticket, true) {
            Ok(_) => mv_engine::queue::Probe::Ready,
            Err(reason) => mv_engine::queue::Probe::Skip(reason),
        }
    }

    fn fleet_workers(&mut self, project: &str) -> u32 {
        let Some(root) = self
            .config
            .projects
            .get(project)
            .and_then(canonical_project_root)
        else {
            return 0;
        };
        let live = self.round_live_statuses();
        let histories = self
            .round_histories
            .get_or_insert_with(|| fleet_histories(&self.config));
        let Ok(histories) = histories else {
            // Unknown fleet history never gives a project fairness headroom.
            return u32::MAX;
        };
        let Some((_, tasks)) = histories.iter().find(|(seen, _)| *seen == root) else {
            // Only unresolved projects are absent after a successful read.
            return 0;
        };
        let occupied = fleet_worker_occupancy_from_tagged(
            &self.config,
            tasks.iter().map(|task| (root.as_path(), task, true)),
            live.as_ref(),
        );
        let extra: Vec<String> = self
            .started_this_drain
            .iter()
            .filter(|(id, started_project)| {
                started_project == project && !occupied.task_ids.iter().any(|seen| seen == id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        if extra.is_empty() {
            occupied.task_ids.len() as u32
        } else {
            let mut ids = occupied.task_ids;
            ids.extend(extra);
            engine_dispatch::OccupiedList::new(ids, occupied.untagged)
                .task_ids
                .len() as u32
        }
    }

    fn at_fleet_capacity(&mut self) -> bool {
        self.fleet_full_reason().is_some()
    }

    fn start(
        &mut self,
        ticket: &mv_state::queue_store::Ticket,
    ) -> mv_engine::queue::StartOutcome<Self::Reserved> {
        use mv_engine::queue::StartOutcome;
        if let Some(reason) = self.unconfigured_project_reason(ticket) {
            return StartOutcome::Skip(reason);
        }
        if let Some(error) = self.unreadable_history(ticket) {
            return StartOutcome::Skip(error);
        }
        if let Some(reason) = self.drop_reason(ticket) {
            return StartOutcome::Drop(reason);
        }
        if ticket.pool == "fleet" {
            if let Some(reason) = self.fleet_full_reason() {
                return StartOutcome::Skip(reason);
            }
        }
        let (brief, request, resolved) = match self.plan(ticket, false) {
            Ok(planned) => planned,
            Err(reason) => return StartOutcome::Skip(reason),
        };
        let project_name = resolved.project_name.clone();
        let project_root = resolved.project_root.clone();
        let into = request.into.clone();
        let mut store = RealDispatchStore::new(resolved, &request);
        if store.task_id != ticket.task_id {
            // The re-plan claimed any half-open trial under the id it
            // derived itself, which this start no longer uses.
            release_drain_trial(&mut store);
        }
        store.task_id = ticket.task_id.clone();
        store.task_id_base = ticket.task_id.clone();
        store.queued_task = Some(ticket.task_id.clone());
        store.frozen_brief = Some(brief);
        // The id is this ticket's own. Whatever an earlier, unrecorded start
        // of it left behind is not another task's collision; clear it, or
        // `collision_rebind` refuses the ticket on every drain.
        match routing_log_names_task_checked(&project_root, &ticket.task_id) {
            Some(true) => {}
            None => {
                release_drain_trial(&mut store);
                return StartOutcome::Skip(
                    "routing log could not be read to prove the task unrecorded".to_string(),
                );
            }
            Some(false) => {
                if let Err(reason) = discard_unrecorded_leftovers(
                    &self.state_dir,
                    &project_root,
                    &ticket.task_id,
                    into.as_deref(),
                    &store.crashed_start_scaffold(),
                ) {
                    release_drain_trial(&mut store);
                    return StartOutcome::Skip(format!("leftovers of an earlier start: {reason}"));
                }
            }
        }
        // `FleetLock::AlreadyHeld` skips admission; run it here, under the
        // drain's own `dispatch.lock`, re-counting as a live dispatch does.
        if let Err(error) = store.recheck_admission() {
            release_drain_trial(&mut store);
            return StartOutcome::Skip(compact_reason(&error.to_string()));
        }
        let admission = store.admission_listing.take();
        let placement = match drain_pane_placement(&project_name, &project_root, admission.as_ref())
        {
            Ok(placement) => placement,
            Err(reason) => {
                release_drain_trial(&mut store);
                eprintln!(
                    "warning: placement for {} unknown: {}",
                    ticket.task_id,
                    compact_reason(&reason)
                );
                return StartOutcome::Skip(mv_engine::queue::PLACEMENT_UNKNOWN.to_string());
            }
        };
        let mut herdr = runner::ProcessHerdr;
        match runner::reserve_dispatch_at(
            &mut store,
            &mut herdr,
            &placement,
            runner::FleetLock::AlreadyHeld,
        ) {
            Ok(dispatch) => StartOutcome::Reserved(DrainPending {
                store,
                dispatch,
                commits: request.commits,
            }),
            Err(error) => match routing_log_names_task_checked(&project_root, &ticket.task_id) {
                // Recorded failed-to-start: the id is spent, so is the ticket.
                Some(true) => StartOutcome::Drop(format!(
                    "failed to start: {}",
                    compact_reason(&error.to_string())
                )),
                None => StartOutcome::Skip(format!(
                    "could not start: {}; routing log could not be read to prove the task \
                     unrecorded",
                    compact_reason(&error.to_string())
                )),
                // Nothing recorded: roll back what this attempt created under
                // the ticket's id, so the next drain starts it under that id.
                Some(false) => {
                    if let Err(cleanup) = discard_unrecorded_leftovers(
                        &self.state_dir,
                        &project_root,
                        &ticket.task_id,
                        into.as_deref(),
                        &store.unrecorded_scaffold,
                    ) {
                        eprintln!(
                            "warning: dispatch queue: {} left leftovers: {cleanup}",
                            ticket.task_id
                        );
                    }
                    StartOutcome::Skip(format!(
                        "could not start: {}",
                        compact_reason(&error.to_string())
                    ))
                }
            },
        }
    }

    fn launch(
        &mut self,
        ticket: &mv_state::queue_store::Ticket,
        reserved: Self::Reserved,
    ) -> Result<Self::Started, String> {
        let DrainPending {
            mut store,
            dispatch,
            commits,
        } = reserved;
        let started = runner::launch_reserved(
            &mut store,
            &mut runner::ProcessHerdr,
            dispatch,
            &runner::Timing::for_host(),
            runner::FleetLock::Acquire,
        )
        .map_err(|error| format!("failed to start: {}", compact_reason(&error.to_string())))?;
        if ticket.pool == "fleet" {
            self.started_this_drain
                .push((ticket.task_id.clone(), ticket.project.clone()));
        }
        Ok(DrainPending {
            store,
            dispatch: started,
            commits,
        })
    }

    fn finish(&mut self, pending: Self::Started) -> Result<String, String> {
        let DrainPending {
            mut store,
            dispatch: started,
            commits,
        } = pending;
        let mut herdr = runner::ProcessHerdr;
        let timing = runner::Timing::for_host();
        let dispatched = runner::prompt_dispatch(&mut store, &mut herdr, started, &timing)
            .map_err(|error| error.to_string())?;
        // What a live dispatch records once its agent has started.
        record_drained_backlog_links(
            &store.project_root,
            &store.task_text,
            &dispatched.launch.task_id,
            |warning| eprintln!("{warning}"),
        );
        if should_record_reviewed(
            store.role,
            &store.reviewing,
            &store.config.review_policy.scope,
        ) {
            let reviewed_commit = commits.last().map(String::as_str);
            for task_id in &store.reviewing {
                record_reviewed_lane(&store.project_root, task_id, reviewed_commit);
            }
        }
        Ok(format!(
            "{} on {} in pane {}",
            store.role.display_name(),
            dispatched.launch.seat,
            dispatched.pane
        ))
    }
}

// ---------------------------------------------------------------------
// RealDispatchStore: the production mv_engine::runner::DispatchStore
// adapter over mv-state (routing log, task dirs, briefs, worktrees).
// ---------------------------------------------------------------------

/// Current role codes, on both the `--dry-run` preview and a real
/// dispatch — the preview used to preserve Python's retired codes
/// (`expl`/`fix`/…) for the same reason the card's `role` field did; see
/// this file's module doc.
fn role_short(role: Role) -> &'static str {
    match role {
        Role::Nexus => "nexu",
        Role::Scout => "scou",
        Role::Builder => "buil",
        Role::Archivist => "arch",
        Role::Critic => "crit",
        Role::Seer => "seer",
        Role::Council => "coun",
        Role::Artisan => "arti",
        Role::Watcher => "watc",
    }
}

/// The dispatch record's human-readable `reason` field — delegated to
/// [`selector::Selection::describe_reason`] so selection business rules stay
/// in `mv-engine`.
pub(super) fn dispatch_reason(
    selection: &selector::Selection,
    role_display: &str,
    project_name: &str,
) -> String {
    selection.describe_reason(role_display, project_name)
}

/// Either lock `DispatchStore::lock_fleet`/`lock_project` can hand back —
/// a fleet-wide `flock` or the project's own routing-log lock. Opaque to
/// `mv_engine::runner::dispatch`, which only ever holds and drops it — both
/// variants carry a live RAII guard that unlocks on `Drop` and are
/// otherwise never read.
#[allow(dead_code)]
pub(super) enum StoreGuard {
    Fleet(mv_core::lock::LockGuard),
    Project(mv_state::log::ProjectLock),
}

/// The production [`DispatchStore`]: everything [`PreparedLaunch`] needs,
/// resolved once by [`RealEngine::resolve_with`] and carried here for
/// `mv_engine::runner::dispatch` to call back into while the fleet/project
/// locks it manages are held. See this file's module doc and `result.md`
/// for what is and is not ported to full Python parity.
///
/// `pub(super)` (task `20261102-fixer-62c3b7`): `commands::council`'s own
/// `RealEngine` builds one of these per seated councillor (`convene` needs
/// N concurrent `DispatchStore`s, one per active seat, where `dispatch`
/// only ever needs one) via [`RealDispatchStore::for_seat`], reusing this
/// type's whole `DispatchStore` impl — worktree/no-worktree handling,
/// routing-log lines, lane setup, the real halt/capacity rechecks — rather
/// than a second adapter that could drift from this one.
pub(super) struct RealDispatchStore {
    config: Config,
    config_dir: PathBuf,
    project_name: String,
    project_root: PathBuf,
    role: Role,
    account: Account,
    model: String,
    task_id: String,
    /// `task_id` as first minted, before any collision-suffix rebind —
    /// Python's own `card.task_id_base` (`dispatch.py`), finalized once at
    /// construction and never touched again. [`Self::collision_rebind`]
    /// always rebinds from this, not from `task_id`, so a second rebind
    /// (`recheck_admission`'s early one, then `prepare`'s authoritative
    /// one) lands on the same candidate rather than drifting further on
    /// every call (card `20261105-b-28cb36`).
    task_id_base: String,
    task_text: String,
    reviewing: Vec<String>,
    column: String,
    inputs: Vec<String>,
    scope: Vec<String>,
    write_scope: String,
    effort: Option<String>,
    skills: Vec<String>,
    lane_setup: Option<String>,
    lane_env_file: Option<PathBuf>,
    /// The private snapshot [`prepare`](DispatchStore::prepare) made of the
    /// bytes it validated — what the launch line sources — until
    /// [`release_lane_env`](DispatchStore::release_lane_env) drops it.
    lane_env_snapshot: Option<LaneEnvSnapshot>,
    lane_env_error: Option<String>,
    force: bool,
    outcome: &'static str,
    reason: String,
    /// Explicit `--title`, or the goal's first 120 characters, validated before a
    /// worktree or task dir ever exists (critic finding 9) and carried as
    /// the routing log's optional `title=` field.
    title: Option<String>,
    /// `--into <TASK_ID>`: adopt that lane's already-existing worktree
    /// instead of carving a fresh one from HEAD (critic finding 1, card
    /// `20261102-b-0a4062`). Refused at [`RealEngine::dispatch`] before
    /// this store is even built when the role has no write scope.
    into: Option<String>,
    /// Set by [`prepare`](DispatchStore::prepare) once it knows whether
    /// this launch got its own worktree.
    isolated: bool,
    /// The worktree's branch name, or empty for a reader (never given a
    /// lane) — the routing log's `branch=` field is always written, empty
    /// or not (`accounts.py:240-253`).
    branch: String,
    /// Set by [`setup_lane`](DispatchStore::setup_lane) on its own
    /// failure, so [`record_failed_to_start_reason`](DispatchStore::record_failed_to_start_reason)
    /// can record `state=lane-setup-failed` instead of the generic
    /// `state=failed-to-start` (critic finding 8).
    lane_setup_failed: bool,
    /// Held from this dispatch's reservation until its outcome is recorded
    /// ([`hold_interrupts`](DispatchStore::hold_interrupts)).
    signal_hold: Option<SignalHold>,
    /// The pool and token [`RealEngine::resolve_with`]'s selection actually
    /// claimed a half-open breaker trial under, if any — carried so
    /// [`release_trial`](DispatchStore::release_trial) can release the
    /// exact trial this dispatch holds on a failed start (card
    /// `20261102-b-02df4c`).
    trial: Option<(String, String)>,
    /// `--no-reconcile`: skip the pre-admission fleet-wide convergence pass
    /// [`DispatchStore::converge_before_admission`] otherwise runs — Python
    /// `cli.py:3539` (`args.no_reconcile`). `false` (reconcile runs) for a
    /// council seat, which has no such flag of its own.
    no_reconcile: bool,
    /// `--commits SHA...`, oldest-first — [`Self::review_scope`]'s own
    /// explicit diff override, only meaningful with exactly one
    /// `reviewing` lane (Python `dispatch.py:1001`). Always empty for a
    /// council seat, which has no `--commits` of its own.
    commits: Vec<String>,
    /// Pre-dispatch "reconciled"/"reclaimed"/"superseded"/"lease-expired"
    /// lines [`converge_before_admission`](DispatchStore::converge_before_admission)
    /// fills in — Python `cli.py:3547-3692`, printed by `cmd_dispatch` before its
    /// own `_run_dispatch` call. Always empty for a council seat, which
    /// skips the pass entirely (`FleetLock::AlreadyHeld`).
    reconcile_notes: Vec<String>,
    /// `(open_now, cap)` when [`recheck_admission`](DispatchStore::recheck_admission)
    /// refused because this store's own seat was at its open-agent cap —
    /// the one admission refusal [`RealEngine::dispatch`] answers by
    /// falling through to the next chain entry (card `20261122-b-e78b3b`)
    /// rather than returning. `None` for every other refusal.
    admission_seat_full: Option<(u32, u32)>,
    /// Whether [`recheck_admission`](DispatchStore::recheck_admission) refused
    /// because this store's own seat ran out of quota after selection. It
    /// does not fall through, but the dispatch queue may park it.
    admission_seat_draining: bool,
    /// The `agent list` reply the last
    /// [`recheck_admission`](DispatchStore::recheck_admission) counted from,
    /// for [`drain_pane_placement`] to reuse under the same fleet lock.
    /// `None` when Herdr could not be asked.
    admission_listing: Option<CommandResult>,
    /// The refusal text when [`recheck_admission`](DispatchStore::recheck_admission)
    /// refused because the fleet (or this project's slots) was already
    /// full under the fleet lock — the admission refusal a `--wait-for-seat`
    /// dispatch answers by waiting and re-planning (card
    /// `20261122-b-4c82c5`) rather than returning at once. `None` for
    /// every other refusal.
    admission_fleet_full: Option<String>,
    /// Matching operator grant id verified by
    /// [`recheck_admission`](DispatchStore::recheck_admission) while holding
    /// `dispatch.lock`, to be consumed atomically inside
    /// [`record_dispatch`](DispatchStore::record_dispatch) once preparation,
    /// validation, and brief writing succeed (still under the same fleet lock)
    /// so a failed launch never burns a lane.
    admitted_grant_id: Option<String>,
    /// True once this dispatch invocation has already printed the unreadable
    /// `grant-state.json` warning to stderr, preventing duplicate warnings.
    grant_state_warned: bool,
    /// [`Resolved::single_vendor_review`]: appended to the dispatch record
    /// as `single_vendor_review=true` (card `20261207-b-540d0a`).
    single_vendor_review: bool,
    borrowed_critic: bool,
    /// [`Resolved::pinned_seat`], so an admission-time refusal names the
    /// pin too.
    pinned_seat: Option<String>,
    /// A drained queue ticket's own, already-minted task id (card
    /// `20261208-b-b9ced6`): [`Self::collision_rebind`] keeps it rather
    /// than rebinding, and [`Self::task_id_taken`] does not count the
    /// ticket itself as a holder. `None` for every live dispatch.
    queued_task: Option<String>,
    /// The collision-suffixed task id whose predecessor
    /// [`Self::settle_own_lane`] already settled, so admission does not ask
    /// Herdr about it a second time under `dispatch.lock`.
    settled_redispatch: Option<String>,
    /// Set by [`Self::settle_retry_originals`] when this dispatch is a `-N`
    /// retry: which run it retries, and why.
    /// [`record_dispatch`](DispatchStore::record_dispatch) writes it on the
    /// dispatch line and prints it.
    retry: Option<RetryRecord>,
    /// Card `20261220-b-9f452d`: the task id [`prepare`](DispatchStore::prepare)
    /// found wholly unused — no task or input directory, lane, or branch
    /// under it — before creating anything. Forced lane removal still
    /// requires per-file ownership evidence after a failed attempt.
    /// Read by [`Self::discard_unrecorded_attempt`].
    claimed_task: Option<String>,
    /// Exact relative paths and bytes written by this attempt before the
    /// dispatch record. Never infer ownership from a task directory prefix.
    /// Status and launch files are written only after the record, so neither
    /// is disposable during unrecorded-start cleanup.
    unrecorded_scaffold: BTreeMap<PathBuf, Vec<u8>>,
    /// A drained queue ticket's frozen brief, which
    /// [`prepare`](DispatchStore::prepare) launches instead of rendering a
    /// fresh one. `None` for every live dispatch.
    frozen_brief: Option<String>,
    /// Card `20261219-b-888291`: the cited task results
    /// [`prepare`](DispatchStore::prepare) resolved and listed in the brief,
    /// written into the task directory by
    /// [`record_dispatch`](DispatchStore::record_dispatch) — the first store
    /// hook after `runner::write_brief` has created that directory.
    cited: Vec<CitedResult>,
}

impl RealDispatchStore {
    fn new(resolved: Resolved, request: &Request) -> Self {
        let role_settings = resolved.config.roles.get(&resolved.role);
        let write_scope = role_settings
            .map(|r| r.write_scope.clone())
            .unwrap_or_else(|| "none".to_string());
        let effort = if resolved.role == Role::Critic {
            Some(resolved.config.review_policy.effort.clone())
        } else {
            role_settings.and_then(|r| r.effort.clone())
        };
        let skills = role_settings.map(|r| r.skills.clone()).unwrap_or_default();
        let lane_setup = resolved
            .config
            .projects
            .get(&resolved.project_name)
            .and_then(|p| p.lane_setup.clone());
        let outcome = resolved.selection.outcome();
        let reason = format!(
            "{}{}",
            dispatch_reason(
                &resolved.selection,
                &resolved.role_display,
                &resolved.project_name,
            ),
            chain_source_note(resolved.locally_overridden)
        );
        let lane_env_file = resolved
            .config
            .lane_env_files
            .get(&resolved.project_name)
            .cloned();
        let account = resolved.config.accounts[&resolved.selection.seat.name].clone();
        let title = resolved_title(request.title.as_deref(), &resolved.task_text)
            .ok()
            .filter(|s| !s.is_empty());

        Self {
            config: resolved.config,
            config_dir: resolved.config_dir,
            project_name: resolved.project_name,
            project_root: resolved.project_root,
            role: resolved.role,
            account,
            model: resolved.model,
            task_id_base: resolved.task_id.clone(),
            task_id: resolved.task_id,
            task_text: resolved.task_text,
            reviewing: request.reviewing.clone(),
            commits: request.commits.clone(),
            column: request
                .column
                .clone()
                .unwrap_or_else(|| stage_for_role(resolved.role).into()),
            inputs: request.inputs.clone(),
            scope: request.scope.clone(),
            write_scope,
            effort,
            skills,
            lane_setup,
            lane_env_file,
            lane_env_snapshot: None,
            lane_env_error: None,
            force: request.force,
            outcome,
            reason,
            title,
            into: resolved.into,
            isolated: false,
            branch: String::new(),
            lane_setup_failed: false,
            signal_hold: None,
            no_reconcile: request.no_reconcile,
            trial: resolved
                .selection
                .trial_token
                .clone()
                .map(|token| (resolved.selection.seat.pool.clone(), token)),
            reconcile_notes: Vec::new(),
            admission_seat_full: None,
            admission_seat_draining: false,
            admission_listing: None,
            admission_fleet_full: None,
            admitted_grant_id: None,
            grant_state_warned: resolved.grant_state_warned,
            single_vendor_review: resolved.single_vendor_review,
            borrowed_critic: resolved.borrowed_critic,
            pinned_seat: resolved.pinned_seat,
            queued_task: None,
            settled_redispatch: None,
            retry: None,
            claimed_task: None,
            unrecorded_scaffold: BTreeMap::new(),
            frozen_brief: None,
            cited: Vec::new(),
        }
    }

    fn validate_lane_env(&mut self) -> Result<(), RunnerError> {
        if let Some(path) = &self.lane_env_file {
            if let Err(error) = validate_lane_env_file(path) {
                let message = error.to_string();
                self.lane_env_error = Some(message.clone());
                return Err(RunnerError::Refused(message));
            }
        }
        Ok(())
    }

    /// [`validate_lane_env`](Self::validate_lane_env) at actual launch
    /// time, keeping a fresh private snapshot of the validated bytes for the
    /// launch line (card `20261218-b-ff0aed`). Any earlier attempt's
    /// snapshot is dropped first, and stale leftovers are swept.
    fn snapshot_lane_env(&mut self) -> Result<(), RunnerError> {
        self.lane_env_snapshot = None;
        sweep_stale_lane_env_snapshots(&self.config_dir);
        if let Some(path) = &self.lane_env_file {
            match snapshot_lane_env_file(path, &self.config_dir) {
                Ok(snapshot) => self.lane_env_snapshot = Some(snapshot),
                Err(error) => {
                    let message = error.to_string();
                    self.lane_env_error = Some(message.clone());
                    return Err(RunnerError::Refused(message));
                }
            }
        }
        Ok(())
    }

    fn seat_requires_role_bypass(&self) -> bool {
        self.account
            .roles_allowed
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&self.role))
    }

    /// Build a store for one council seat, already resolved by
    /// `commands::council`'s own `RealEngine` (config, project, account,
    /// model, task id, brief text) — a council seat has no `--into`/
    /// `--scope`/`--force`/`--wait-for-seat` of its own, so this does not
    /// take a `dispatch::Request` the way [`RealDispatchStore::new`] does.
    ///
    /// `is_fallback`: Python's `Selection.outcome` is `chain-fallback`
    /// whenever seating this account skipped at least one earlier chain
    /// entry first (`accounts.py:1546-1549`) — true of every council seat
    /// but, in practice, the very first one, since each later seat's own
    /// walk restarts from the top of the chain with every already-seated
    /// vendor excluded, and those earlier entries are themselves skipped
    /// (`SkipCause.VENDOR_EXCLUDED`) before this seat's account is reached.
    /// Previously hardcoded `"chain-primary"` here on the mistaken premise
    /// that council "never falls back within the one seat it tries per
    /// vendor" — true of a single seat's own walk, but council seats run
    /// several walks against the *same* chain, and it is walks after the
    /// first whose own outcome this missed (card `<this task>`, scout2-
    /// gaps.md row #30's accompanying council divergence).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn for_seat(
        config: Config,
        config_dir: PathBuf,
        project_name: String,
        project_root: PathBuf,
        role: Role,
        account: Account,
        model: String,
        task_id: String,
        task_text: String,
        reason: String,
        is_fallback: bool,
    ) -> Self {
        let role_settings = config.roles.get(&role);
        let write_scope = role_settings
            .map(|r| r.write_scope.clone())
            .unwrap_or_else(|| "none".to_string());
        let effort = if role == Role::Critic {
            Some(config.review_policy.effort.clone())
        } else {
            role_settings.and_then(|r| r.effort.clone())
        };
        let skills = role_settings.map(|r| r.skills.clone()).unwrap_or_default();
        let lane_setup = config
            .projects
            .get(&project_name)
            .and_then(|p| p.lane_setup.clone());
        Self {
            config,
            config_dir,
            project_name,
            project_root,
            role,
            account,
            model,
            task_id_base: task_id.clone(),
            task_id,
            task_text,
            reviewing: Vec::new(),
            commits: Vec::new(),
            column: stage_for_role(role).into(),
            inputs: Vec::new(),
            scope: Vec::new(),
            write_scope,
            effort,
            skills,
            lane_setup,
            lane_env_file: None,
            lane_env_snapshot: None,
            lane_env_error: None,
            force: false,
            outcome: if is_fallback {
                "chain-fallback"
            } else {
                "chain-primary"
            },
            reason,
            title: None,
            into: None,
            isolated: false,
            branch: String::new(),
            lane_setup_failed: false,
            signal_hold: None,
            trial: None,
            no_reconcile: false,
            reconcile_notes: Vec::new(),
            admission_seat_full: None,
            admission_seat_draining: false,
            admission_listing: None,
            admission_fleet_full: None,
            admitted_grant_id: None,
            grant_state_warned: false,
            single_vendor_review: false,
            borrowed_critic: false,
            pinned_seat: None,
            queued_task: None,
            settled_redispatch: None,
            retry: None,
            claimed_task: None,
            unrecorded_scaffold: BTreeMap::new(),
            frozen_brief: None,
            cited: Vec::new(),
        }
    }

    /// The `## What to review` section of a Critic's `--reviewing` card —
    /// port of Python's `_render_reviewer_scope_section` (card
    /// `20261102-b-82436e`: the diff's own `base`/`stat_text`/`truncated`
    /// metadata, plus the `require_cross_vendor_for` risk-question block;
    /// task `20261106-fixer-fbf55c` then ported the `--commits`/`rereview`-
    /// aware re-diffing Python's own docstring describes under "EXACT
    /// INPUTS"). The lane's own `## review guide` section is still not
    /// ported — out of this task's scope.
    fn review_scope(&self) -> Result<String, RunnerError> {
        if self.reviewing.is_empty() {
            return Ok(String::new());
        }
        let policy = &self.config.review_policy;
        let mut parts = vec!["## What to review".to_string()];
        if policy.scope == "diff" {
            parts.push("Read ONLY the files each lane's diff below touches, plus any direct caller you name yourself — do not explore the rest of the repo. That is what keeps a cross-vendor review cheap on a scarce seat.".into());
            if !policy.run_tests {
                parts.push("The Nexus has already run the mutations and the full suite for the work below — do NOT run tests or the suite yourself; read and reason only.".into());
            }
            if self.project_root.join(".multiverse/codemap.md").is_file() {
                parts.push("Project codemap: `.multiverse/codemap.md` — read it directly if you need orientation; not inlined here.".into());
            }
        }
        // Python `dispatch.py:1001`: an explicit `--commits` override is
        // only meaningful when it can name a single lane unambiguously —
        // `commits_warning` (`run`, above) already told the operator it is
        // ignored otherwise, so this mirrors that same one-lane guard
        // rather than re-deriving a different answer here.
        let explicit_commits: &[String] = if self.reviewing.len() == 1 {
            &self.commits
        } else {
            &[]
        };
        for task in &self.reviewing {
            let target = engine_dispatch::resolve_reviewing_lane_in_root(&self.project_root, task)
                .map_err(|error| RunnerError::Refused(format!("--reviewing {task:?}: {error}")))?;
            let lane = target.lane_task_id.as_str();
            parts.push(format!("\n### Lane {lane}"));
            if policy.scope == "diff" {
                let (diff, diff_note): (mv_engine::lane_diff::LaneDiff, &'static str) =
                    if !explicit_commits.is_empty() {
                        (
                            mv_engine::lane_diff::commit_set_diff(
                                &self.project_root,
                                explicit_commits,
                                policy.max_diff_lines,
                            )
                            .map_err(|e| {
                                RunnerError::Refused(engine_dispatch::format_reviewing_lane_error(
                                    &target, &e,
                                ))
                            })?,
                            "against `--commits`'s own explicit list",
                        )
                    } else {
                        // Python `dispatch.py:1016-1025`: a lane already
                        // reviewed once (`last_reviewed_commit` finds a
                        // mark) under `rereview = "diff"` gets only its own
                        // fix-round commits since that mark — not the whole
                        // lane again. First review, or `rereview = "full"`,
                        // still gets the full `lane_diff` against the
                        // lane's own cut point.
                        let since =
                            mv_state::worktrees::last_reviewed_commit(&self.project_root, lane);
                        match since {
                            Some(since) if policy.rereview == "diff" => {
                                let fix_commits = mv_engine::lane_diff::fix_round_commits(
                                    &self.project_root,
                                    lane,
                                    &since,
                                )
                                .map_err(|e| {
                                    RunnerError::Refused(
                                        engine_dispatch::format_reviewing_lane_error(&target, &e),
                                    )
                                })?;
                                (
                                    mv_engine::lane_diff::commit_set_diff(
                                        &self.project_root,
                                        &fix_commits,
                                        policy.max_diff_lines,
                                    )
                                    .map_err(|e| {
                                        RunnerError::Refused(
                                            engine_dispatch::format_reviewing_lane_error(
                                                &target, &e,
                                            ),
                                        )
                                    })?,
                                    "against this lane's own fix-round commits since its last \
                                     review — not the whole lane again",
                                )
                            }
                            _ => (
                                mv_engine::lane_diff::lane_diff(
                                    &self.project_root,
                                    lane,
                                    policy.max_diff_lines,
                                )
                                .map_err(|e| {
                                    RunnerError::Refused(
                                        engine_dispatch::format_reviewing_lane_error(&target, &e),
                                    )
                                })?,
                                "against this lane's own cut point",
                            ),
                        }
                    };
                parts.push(format!("Diffed {diff_note}, from `{}`.", diff.base));
                parts.push("\nTouched files:".into());
                if diff.touched_files.is_empty() {
                    parts.push("- (none)".into());
                }
                for path in &diff.touched_files {
                    parts.push(format!("- {path}"));
                }
                parts.push("\nDiff stat:".into());
                parts.push("```".into());
                parts.push(if diff.stat_text.is_empty() {
                    "(empty)".to_string()
                } else {
                    diff.stat_text.clone()
                });
                parts.push("```".into());
                let truncation_note = if diff.truncated {
                    format!(
                        " (truncated at {} lines — read the rest from the lane's own branch if you need it)",
                        policy.max_diff_lines
                    )
                } else {
                    String::new()
                };
                parts.push(format!("\nUnified diff{truncation_note}:"));
                parts.push(format!(
                    "```diff\n{}\n```",
                    redact_text(if diff.body_text.is_empty() {
                        "(empty)"
                    } else {
                        diff.body_text.trim_end()
                    })
                ));
            } else {
                let branch = mv_state::worktrees::branch_name(lane)
                    .map_err(|e| RunnerError::Refused(e.to_string()))?;
                parts.push(format!("`review_scope = \"repo\"` — explore the repository as needed. This lane's work is on branch `{branch}`."));
            }
        }
        let questions = mv_engine::risk_paths::risk_questions(&policy.require_cross_vendor_for);
        if !questions.is_empty() {
            parts.push("\nRisk questions this policy calls out:".into());
            for question in questions {
                parts.push(format!("- {question}"));
            }
        }
        Ok(parts.join("\n"))
    }

    fn build_brief(
        &self,
        cwd: &Path,
        context: Vec<String>,
        role_display: &str,
    ) -> Result<mv_engine::brief::Brief, RunnerError> {
        // Critic finding 7: a missing role/stage/skills prompt file used to
        // be swallowed by `.unwrap_or_default()`, so a bad prompts
        // directory still started a pane with an empty contract instead of
        // failing the dispatch at plan time — `mv_engine::prompts`'s own
        // `MissingPromptError` already exists precisely so this does not
        // have to be guessed from an empty string.
        let role_prompt = mv_engine::prompts::role_prompt(self.role.config_key())
            .map_err(|e| RunnerError::Refused(format!("role prompt: {e}")))?
            .body();
        let stage_prompt = mv_engine::prompts::column_prompt(&self.column)
            .map_err(|e| RunnerError::Refused(format!("stage prompt: {e}")))?
            .body();
        let skill_names: Vec<&str> = self.skills.iter().map(String::as_str).collect();
        let skills_prompt = mv_engine::skills::render(&skill_names)
            .map_err(|e| RunnerError::Refused(format!("skills: {e}")))?;

        let mut brief = mv_engine::brief::Brief::new(
            self.task_id.clone(),
            role_display,
            self.account.name.clone(),
            cwd.to_path_buf(),
            self.task_text.clone(),
        );
        brief.isolated = self.isolated;
        brief.context = context;
        if self.write_scope == "none" && !self.inputs.is_empty() {
            let invocation_cwd = std::env::current_dir().map_err(|e| {
                RunnerError::Refused(format!(
                    "--input: could not read the current directory: {e}"
                ))
            })?;
            for raw in &self.inputs {
                let source = resolve_user_path(raw, &invocation_cwd)
                    .map_err(|e| RunnerError::Refused(format!("--input {raw:?}: {e}")))?;
                if !source.is_file() {
                    return Err(RunnerError::Refused(format!("--input {raw:?}: not a file")));
                }
                brief.read_inputs.push(source.display().to_string());
            }
        }
        brief.write_scope = self.write_scope.clone();
        brief.scope = self.scope.clone();
        brief.result_path = format!(".multiverse/tasks/{}/result.md", self.task_id);
        brief.status_path = format!(".multiverse/tasks/{}/status", self.task_id);
        brief.revise_path = format!(".multiverse/tasks/{}/revise", self.task_id);
        brief.role_prompt = role_prompt;
        brief.stage_prompt = stage_prompt;
        brief.skills_prompt = skills_prompt;

        // Critic finding 6: definition-of-done and constraints were left
        // empty, rendering as the brief template's own "(not specified)"/
        // "- (none)" placeholders on every live dispatch. An observable
        // DoD always names this task's own result/status paths; a
        // read-only role additionally leads its constraints with the rule
        // that actually governs it, ahead of the two standing bullets
        // every dispatch gets.
        brief.definition_of_done = format!(
            "`{}` contains the findings, and `{}` contains `done`.",
            brief.result_path, brief.status_path
        );
        let mut constraints = Vec::new();
        if self.write_scope == "none" {
            constraints.push(
                "**Read-only.** Do not create, modify, or delete any file except \
                 the result and status paths named above."
                    .to_string(),
            );
        }
        constraints.push("Do not refactor beyond the stated scope.".to_string());
        constraints.push(
            "Reference paths and line numbers; do not paste file contents into the result."
                .to_string(),
        );
        // Card 20261117-b-249af1: Codex has no flag that restricts what it
        // can *read* (only `-C`/`--cd`, pinning where it is rooted, is
        // passed at launch — `argv::native_args`), so the lane itself has
        // to be told not to search above its own worktree.
        if self.account.kind == "codex" {
            constraints.push(
                "Your root is this worktree. Codex has no sandbox flag that restricts \
                 reads, so do not list, search, or read anything above it: no `..`, \
                 no parent directories, and no other project checkouts."
                    .to_string(),
            );
        }
        // Opt-in only. This is deliberately a read-only inspection of the
        // selected seat's rules, shared by previews, queued and live briefs.
        if self.account.kind == "codex" {
            let project =
                super::project_for_path(&self.config, &self.project_root).map(|(name, _)| name);
            if project.is_some_and(|name| self.config.heavy.suites.contains_key(name)) {
                let rule = std::env::current_exe().ok().and_then(|exe| {
                    self.account.config_dir.value().and_then(|home| {
                        mv_engine::codex_execpolicy::SuiteRule::new(
                            &exe,
                            &self.config.source_path,
                            Path::new(home),
                        )
                        .ok()
                        .filter(|rule| rule.validate_locations(&self.config).is_ok())
                    })
                });
                let rule_status = rule.as_ref().map(|rule| rule.status());
                if let Some(rule) = rule.filter(|_| {
                    rule_status == Some(mv_engine::codex_execpolicy::RuleStatus::Matching)
                }) {
                    constraints.push(format!(
                        "Run the registered remote heavy suite with exactly `{}`. It accepts no extra arguments and files a request in your own lane. An operator outside Codex must run `multiverse heavy suite-serve` to execute it. If no supervisor picks it up, list the suite as owed in result.md. Do not invoke the main-checkout script directly.",
                        rule.command()
                    ));
                } else {
                    let reason = match rule_status {
                        Some(mv_engine::codex_execpolicy::RuleStatus::Stale) => {
                            "stale after an upgrade"
                        }
                        Some(mv_engine::codex_execpolicy::RuleStatus::Conflict) => {
                            "conflicting or unsafe"
                        }
                        _ => "missing",
                    };
                    eprintln!("warning: registered heavy suite Codex rule is {reason}; the operator must run multiverse heavy suite-rule --install --yes");
                    constraints.push(format!("List the registered remote heavy suite as owed in result.md. Its Codex rule is {reason}; ask the operator to run multiverse heavy suite-rule --install --yes outside a lane. Do not work around the sandbox."));
                }
            }
        }
        brief.constraints = constraints;

        // Review metadata is shared by the preview and the dispatched brief.
        if self.role == Role::Critic {
            brief.review_lanes = self
                .reviewing
                .iter()
                .map(|task| {
                    engine_dispatch::resolve_reviewing_lane_in_root(&self.project_root, task)
                        .map(|target| target.lane_task_id)
                        .map_err(|error| {
                            RunnerError::Refused(format!("--reviewing {task:?}: {error}"))
                        })
                })
                .collect::<Result<_, _>>()?;
            brief.review_scope_section = self.review_scope()?;
            let rp = &self.config.review_policy;
            brief.review_policy = format!(
                "effort = {:?}\nscope = {:?}\nmax_diff_lines = {}\ntimeout_minutes = {}\n\
                 batch_max_lanes = {}\nmin_quota_percent = {}\nrun_tests = {}\n\
                 require_cross_vendor_for = {:?}",
                rp.effort,
                rp.scope,
                rp.max_diff_lines,
                rp.timeout_minutes,
                rp.batch_max_lanes,
                rp.min_quota_percent,
                rp.run_tests,
                rp.require_cross_vendor_for,
            );
        }

        Ok(brief)
    }

    fn task_dir(&self, cwd: &Path) -> PathBuf {
        cwd.join(".multiverse").join("tasks").join(&self.task_id)
    }

    /// The collision-rebind check [`prepare`](DispatchStore::prepare) has
    /// always used — an isolated writer's candidate is taken when its
    /// branch already exists, a reader's when its task directory already
    /// exists in the shared checkout — pulled apart so
    /// [`DispatchStore::recheck_admission`] can also run it, early and
    /// read-only, under the fleet lock alone (card `20261105-b-28cb36`,
    /// finding 5's remainder). `--into` / `--from-revise` still reuse an
    /// *existing* lane's branch under a brand-new id, but that id is taken
    /// when a previous attempt already left a failed-to-start record or a
    /// leftover task directory (card `20261205-b-7bc954`): `write_brief`
    /// then dies with `File exists` if we reuse it. Calling this twice on
    /// the same free candidate is idempotent (`rebind_free_task_id`'s own
    /// `taken(base)` check returns it unchanged), which is what makes
    /// `prepare`'s own later call, under the project lock, a safe
    /// authoritative re-check rather than a second independent rebind.
    ///
    /// A drained queue ticket ([`Self::queued_task`]) never rebinds: its
    /// frozen brief already names its id, so an id something else now
    /// holds refuses the start instead.
    fn collision_rebind(&self, base: &str) -> Result<String, RunnerError> {
        if self.queued_task.as_deref() == Some(base) {
            if self.task_id_taken(base)? {
                return Err(RunnerError::Refused(format!(
                    "queued task id {base} is already in use"
                )));
            }
            return Ok(base.to_string());
        }
        rebind_free_task_id(base, |candidate| self.task_id_taken(candidate))
    }

    /// Whether `candidate` is already in use as a task id: a writer's
    /// owner branch (the non-`--into` path), a reader's task directory in
    /// the shared checkout, or leftovers of a previous attempt at this
    /// same derived id — a failed-to-start record, an evidence capture, or
    /// a task directory inside the adopted `--into` lane. `--into` must
    /// consult those leftovers: it deliberately does not treat the adopted
    /// lane's *branch* as a collision, so without this check a second
    /// `--into` / `--from-revise` of the same material reuses the id and
    /// `write_brief`'s `create_new` fails with `File exists (os error 17)`.
    /// A ticket waiting in the fleet dispatch queue also holds its id (card
    /// `20261208-b-b9ced6`): enqueue creates none of the artifacts above.
    fn task_id_taken(&self, candidate: &str) -> Result<bool, RunnerError> {
        // Lock-free snapshot: enqueue only writes a ticket under
        // `dispatch.lock`, which a live dispatch also holds here. A drained
        // ticket's own entry is not another holder of its id.
        if self.queued_task.as_deref() != Some(candidate)
            && mv_state::queue_store::QueueStore::new(&self.config_dir)
                .snapshot()
                .map_err(|e| RunnerError::Refused(format!("dispatch queue: {e}")))?
                .waiting
                .iter()
                .any(|entry| entry.ticket.task_id == candidate)
        {
            return Ok(true);
        }
        if self.write_scope != "none" && self.into.is_none() {
            let worktrees = mv_state::worktrees::Worktrees::new(&self.project_root)
                .map_err(|e| RunnerError::Refused(format!("worktree: {e}")))?;
            if worktrees
                .branch_exists(candidate)
                .map_err(|e| RunnerError::Refused(format!("worktree: {e}")))?
            {
                return Ok(true);
            }
        }
        if self.write_scope == "none"
            && self
                .project_root
                .join(".multiverse/tasks")
                .join(candidate)
                .exists()
        {
            return Ok(true);
        }
        Ok(self.task_id_has_leftovers(candidate))
    }

    /// Card `20261220-b-9f452d`: whether nothing at all exists under
    /// `candidate` yet — every directory [`discard_unrecorded_leftovers`]
    /// would remove, the lane path, and the owner branch. Checked under the
    /// project lock just before [`prepare`](DispatchStore::prepare) creates
    /// anything, so a later rollback can only ever remove what this attempt
    /// itself created, subject to the lane's per-file ownership check.
    /// Anything it cannot inspect counts as present.
    fn task_id_unused(&self, candidate: &str) -> bool {
        let state = self.project_root.join(".multiverse");
        let mut paths = vec![
            state.join("tasks").join(candidate),
            state.join("worktrees").join(candidate),
        ];
        if let Some(into) = &self.into {
            let adopted = state.join("worktrees").join(into).join(".multiverse");
            paths.push(adopted.join("tasks").join(candidate));
            paths.push(adopted.join("inputs").join(candidate));
        }
        let absent = |path: &PathBuf| matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        if !paths.iter().all(absent) {
            return false;
        }
        match mv_state::worktrees::Worktrees::new(&self.project_root) {
            Ok(worktrees) => matches!(worktrees.branch_exists(candidate), Ok(false)),
            // Not a repository root: no lane or branch can exist under it.
            // A git that ran out of time has not said that.
            Err(error) => !error.timed_out(),
        }
    }

    /// Card `20261220-b-9f452d`: after a failed [`runner::dispatch`], roll
    /// back what this attempt created under its own task id when the
    /// routing log does not name it — a failure (or crash) between
    /// `prepare` / `write_brief` and `record_dispatch` that nothing would
    /// otherwise ever reconcile. The same [`discard_unrecorded_leftovers`]
    /// a drained queue ticket's unrecorded start uses, with its safety
    /// rules: a lane holding commits or uncommitted changes, one a live
    /// pane is inside, or one Herdr cannot list panes for is kept, with a
    /// warning. Runs only for an id [`Self::task_id_unused`] proved empty
    /// before `prepare` created anything; a recorded failed start is kept
    /// for inspection, and an unreadable routing log keeps everything.
    fn discard_unrecorded_attempt(&mut self) {
        let Some(task_id) = self.claimed_task.take() else {
            return;
        };
        match routing_log_names_task_checked(&self.project_root, &task_id) {
            Some(false) => {}
            Some(true) => return,
            None => {
                eprintln!(
                    "warning: dispatch: kept what {task_id} created: the routing log could not \
                     be read to prove it unrecorded"
                );
                return;
            }
        }
        if let Err(reason) = discard_unrecorded_leftovers(
            &self.config_dir,
            &self.project_root,
            &task_id,
            self.into.as_deref(),
            &self.unrecorded_scaffold,
        ) {
            eprintln!("warning: dispatch: {task_id} left leftovers: {reason}");
        }
    }

    /// `brief` with the task results it cites listed in it, and those
    /// results as they stand now.
    fn with_cited_results(&self, brief: String) -> (String, Vec<CitedResult>) {
        let ids = cited_task_ids(&self.task_text, &[&self.task_id, &self.task_id_base]);
        let cited = resolve_cited_results(&self.project_root, &ids);
        let brief = match cited_results_section(&self.task_id, &cited) {
            Some(section) => splice_cited_results(&brief, &section),
            None => brief,
        };
        (brief, cited)
    }

    /// The files an earlier start of this queue ticket can have written into
    /// its own fresh lane before it died, between `prepare` and
    /// `record_dispatch`: the state marker, the `--input` copies, the launch
    /// id, the frozen brief, and the cited results. Contents are re-derived
    /// from the ticket and the originals, never read back from the lane, so
    /// a file that differs still counts as someone's work. The launch id is
    /// random: only one [`mv_state::tasks::read_launch_id`] accepts is
    /// listed.
    fn crashed_start_scaffold(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut scaffold = BTreeMap::from([(
            PathBuf::from(LANE_STATE_MARKER),
            LANE_STATE_MARKER_BYTES.to_vec(),
        )]);
        let inputs = Path::new(".multiverse/inputs").join(&self.task_id);
        for raw in &self.inputs {
            let source = Path::new(raw);
            // A queued request names its inputs by absolute path. One that
            // is gone or unreadable proves nothing about its copy.
            if let (Some(name), Ok(bytes)) = (source.file_name(), std::fs::read(source)) {
                scaffold.insert(inputs.join(name), bytes);
            }
        }
        let task = Path::new(".multiverse/tasks").join(&self.task_id);
        let lane = self
            .project_root
            .join(".multiverse/worktrees")
            .join(&self.task_id);
        if let Some(id) = mv_state::tasks::read_launch_id(&lane.join(&task)) {
            scaffold.insert(task.join(mv_state::tasks::LAUNCH_ID_FILE), id.into_bytes());
        }
        if let Some(frozen) = &self.frozen_brief {
            let (brief, cited) = self.with_cited_results(frozen.clone());
            scaffold.insert(task.join("brief.md"), brief.into_bytes());
            for entry in cited {
                let name = entry.copy_name();
                if let CitedOutcome::Copied { bytes, .. } = entry.outcome {
                    scaffold.insert(task.join("cited").join(name), bytes);
                }
            }
        }
        scaffold
    }

    /// Leftovers a previous dispatch of `candidate` left behind, even when
    /// that id never got its own worktree branch (the `--into` /
    /// `--from-revise` case: the new id lives inside the adopted lane).
    fn task_id_has_leftovers(&self, candidate: &str) -> bool {
        if self
            .project_root
            .join(".multiverse/tasks")
            .join(candidate)
            .exists()
        {
            return true;
        }
        if let Some(into) = &self.into {
            if self
                .project_root
                .join(".multiverse/worktrees")
                .join(into)
                .join(".multiverse/tasks")
                .join(candidate)
                .exists()
            {
                return true;
            }
        }
        let evidence = self.project_root.join(".multiverse/evidence");
        for name in [
            format!("{candidate}-failed-to-start.txt"),
            format!("{candidate}-failed-start-pane.txt"),
            format!("{candidate}-never-started-first-pane.txt"),
        ] {
            if evidence.join(name).exists() {
                return true;
            }
        }
        // An unreadable log cannot prove this id free for another task.
        routing_log_names_task_checked(&self.project_root, candidate).unwrap_or(true)
    }

    fn append_routing(&self, line: &str) -> Result<(), RunnerError> {
        mv_state::log::ProjectLog::new(&self.project_root)
            .append(line)
            .map_err(|e| RunnerError::Refused(format!("routing log: {e}")))?;
        Ok(())
    }

    /// Python `accounts.append_outcome_log`, called from
    /// `DispatchRunner.dispatch`'s own `--wait` leg (`runner.py:2869-2877`)
    /// the instant its own wait observes a settled turn with a usable
    /// status file. Deliberately unconditional — never gated by
    /// `--no-reconcile` (which only gates the pre-admission hygiene pass in
    /// [`reconcile_and_reclaim_fleet`]) and never skipped because a poorer
    /// record already exists: this is the authoritative result, from the
    /// runner that actually watched the turn settle, not a reconciler's
    /// later guess (`state=reconciled`, no pane, revisions=0) — Python's own
    /// doc comment on `append_outcome_log` calls exactly that scenario "exactly
    /// backwards". `state` is the raw Herdr `agent_status` at settle
    /// (`live.settled.state`), distinct from `status`, the agent's own
    /// status file — same two fields `WaitOutcome` already carries for
    /// `--wait`'s own printed report. Best-effort like `record_started`: a
    /// logging failure here must not turn an otherwise-successful `--wait`
    /// into a reported error.
    fn record_wait_result(
        &self,
        task_id: &str,
        status: mv_state::tasks::TaskStatus,
        state: AgentState,
        revisions: usize,
        pane: &str,
    ) {
        let when = mv_core::time::now_stamp();
        let mut line = format!(
            "{when}\tevent=result\ttask={task_id}\tstatus={status}\tstate={state}\trevisions={revisions}"
        );
        if !pane.is_empty() {
            line.push_str(&format!("\tpane={pane}"));
        }
        if let Err(error) = mv_state::log::with_lock_retry(|| {
            mv_state::log::ProjectLog::new(&self.project_root).append(&line)
        }) {
            eprintln!("warning: {error}; did not record wait result for {task_id}");
        }
    }
}

/// Closes every reclaimable pane `reclaimable_panes` found at `root`,
/// re-confirming each one is still live, under its own task's agent, and
/// ready for input, immediately before closing it — the same "confirm
/// right before mutation" posture `commands::tasks::reclaimable_and_report`
/// already takes for `tasks --reclaimable --yes` (`reclaim_pane_is_safe`),
/// and `sweep_project`'s own second listing (`mv_state::tasks`). A pane id
/// is reusable: a bare pane-id match against a possibly-stale `list()`
/// snapshot can agree with an unrelated agent that now occupies the
/// recorded task's old pane, and closing on that match alone destroys
/// that agent's session instead of merely freeing a slot nobody needs
/// anymore (critic-grok3.md row 1, card `20261105-b-28cb36`). Never
/// reconciles (`reconcile_settled`) or converges leases for `root`: a
/// foreign project must never be mutated beyond this reclaim predicate by
/// a dispatch whose own admission can still be refused afterward (Python's
/// "finding 2", `cli.py:3463-3470`).
///
/// The `stale` half of `reclaimable_panes`'s return (a recorded, clean
/// task whose pane is already gone — nothing here to close) is
/// deliberately left unwritten: Python's own pre-dispatch pass discards it
/// too (`_candidates, _ = _reclaimable_panes(...)`, `cli.py:3600`;
/// `candidates, _stale = reclaimable_panes(...)`, `cli.py:2699`). Only the
/// explicit `tasks --reclaimable --yes` operator command
/// (`commands::tasks::reclaimable_and_report`) records that bookkeeping —
/// a `dispatch` call must never write it as a side effect, recorded or
/// not, of trying to admit a different task.
///
/// Card `20261122-b-4ad223`: a Claude pane whose footer still shows a
/// running background shell ([`reclaim_shell_check`]) is kept open, and
/// so is one whose text could not be read to rule that out. The second
/// count returned is the panes kept as `waiting-on-shell`.
fn reclaim_stale_panes(
    config: &Config,
    root: &Path,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> (usize, usize) {
    let (candidates, _stale) = mv_state::tasks::reclaimable_panes(root, agents);
    if candidates.is_empty() {
        return (0, 0);
    }
    // A failed probe is "nothing known live", never "nothing is live" —
    // the same posture `AgentPanes::list_checked`'s own doc comment
    // requires, and the same read `supersede_collision_predecessor` and
    // `sweep_project` already give it.
    let Some(live_now) = agents.list_checked() else {
        return (0, 0);
    };
    let tasks = match mv_state::tasks::sweep_tasks_checked(root) {
        Ok(tasks) => tasks,
        Err(error) => {
            eprintln!("{error}");
            return (0, 0);
        }
    };
    // The candidate's own agent is in its recorded pane, ready for input.
    let still_its_own = |candidate: &mv_state::tasks::ReclaimCandidate,
                         live: &[mv_state::tasks::LiveAgentStatus]| {
        live.iter().any(|current| {
            current.pane_id == candidate.pane
                && candidate.agent.as_deref().unwrap_or("") == current.name.as_deref().unwrap_or("")
                && current
                    .status
                    .is_some_and(mv_engine::mv_herdr::envelope::AgentState::is_ready_for_input)
        })
    };
    let mut reclaimed = 0;
    let mut kept_waiting = 0;
    for candidate in &candidates {
        if !still_its_own(candidate, &live_now) {
            continue;
        }
        match reclaim_shell_check(config, &tasks, candidate, agents) {
            ReclaimShellCheck::Clear => {}
            ReclaimShellCheck::WaitingOnShell | ReclaimShellCheck::WaitingOnTask => {
                kept_waiting += 1;
                continue;
            }
            ReclaimShellCheck::Unreadable => continue,
        }
        // Card `20261225-b-e067c8`: this pass runs without `dispatch.lock`,
        // so another dispatch may have closed this pane, and a new agent
        // taken its reusable id, since `live_now` was read. Ask again.
        if !agents
            .list_checked()
            .is_some_and(|live| still_its_own(candidate, &live))
        {
            continue;
        }
        if agents.close(&candidate.pane) {
            reclaimed += 1;
        }
    }
    (reclaimed, kept_waiting)
}

/// [`reclaim_shell_check`]'s verdict on one reclaim candidate's pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReclaimShellCheck {
    /// Nothing in the pane says a background job is still running (or the
    /// seat is neither Claude nor Antigravity).
    Clear,
    /// The pane's footer still shows a running shell or monitor
    /// ([`mv_engine::sweep_nudges::waiting_on_shell`]): keep it open.
    WaitingOnShell,
    /// An Antigravity pane still shows a running background task: keep it open.
    WaitingOnTask,
    /// A Claude or Antigravity pane whose text could not be read, so running
    /// background work cannot be ruled out: keep it open too.
    Unreadable,
}

/// Whether a recorded reclaim candidate's pane is still waiting on work it
/// started. A recorded lane can have finished its result while its suite is
/// still running, and Herdr reports that pane idle/done like a finished one.
/// Claude and Antigravity panes are read; other kinds are clear without a
/// Herdr call. Shared by pre-dispatch reclaim and `tasks --reclaimable`.
pub(super) fn reclaim_shell_check(
    config: &Config,
    tasks: &[mv_state::tasks::SweepTask],
    candidate: &mv_state::tasks::ReclaimCandidate,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> ReclaimShellCheck {
    let kind = tasks
        .iter()
        .find(|task| task.task_id == candidate.task_id)
        .and_then(|task| task.account.as_deref())
        .and_then(|account| config.accounts.get(account))
        .map(|account| account.kind.as_str());
    let Some(kind @ ("claude" | "antigravity")) = kind else {
        return ReclaimShellCheck::Clear;
    };
    match agents.read_visible(&candidate.pane) {
        Some(text) if engine_dispatch::pane_busy_with_background_work(kind, &text) => {
            if kind == "antigravity" {
                ReclaimShellCheck::WaitingOnTask
            } else {
                ReclaimShellCheck::WaitingOnShell
            }
        }
        Some(_) => ReclaimShellCheck::Clear,
        None => ReclaimShellCheck::Unreadable,
    }
}

/// `{account name: minutes}` for every account with its own
/// `awaiting_lease_minutes_override` — [`mv_state::tasks::expire_awaiting`]'s
/// per-account lease, consulted before `config.awaiting_lease_minutes`.
/// Mirrors Python `cli.py:_awaiting_lease_overrides`; duplicated here
/// (rather than shared with `commands::sweep`'s own private helper of the
/// same shape) since this file's write scope does not extend to
/// `sweep.rs`.
fn lease_overrides(config: &Config) -> HashMap<String, u32> {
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

/// Python `cli.py:3452-3543`: before admitting a new pane anywhere, converge
/// every configured project's recorded state and free anything already
/// safely reclaimable. One `self.project_name` — the one actually being
/// dispatched into — gets the full pass (reconcile its own
/// settled-but-unrecorded tasks, auto-supersede/lease-expire whatever is
/// still genuinely AWAITING past `awaiting_lease_minutes`, then reclaim);
/// every other configured project gets the reclaim leg only. Skipped
/// entirely by `--no-reconcile`. `require_live: true` mirrors Python's own
/// `if live is None: return` — a Herdr probe that failed must never be
/// read as grounds to lease-expire or auto-supersede anything.
///
/// The collision-suffixed-retry predecessor supersede
/// (`supersede_open_redispatch`) Python runs even under `--no-reconcile` is
/// deliberately not folded into this function — it runs from
/// [`RealDispatchStore::settle_own_lane`] directly, before this function is
/// even called, via [`supersede_collision_predecessor`] (card
/// `20261105-b-28cb36`), since it needs the rebound `task_id` and must run
/// unconditionally on `--no-reconcile`, which this function's own caller
/// skips calling entirely. Also unlike Python's single fleet-wide
/// `agent list`, each project here gets its own fresh listing
/// (`AgentPanes::list`/`reclaimable_panes` each call it internally) rather
/// than one shared snapshot — more Herdr calls, not a correctness
/// difference.
fn reconcile_and_reclaim_fleet(
    config: &Config,
    dispatching_project: &str,
    dispatching_root: &Path,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> Vec<String> {
    let overrides = lease_overrides(config);
    let outcome = mv_state::tasks::reconcile_project(
        dispatching_root,
        mv_state::tasks::ReconcileRequest {
            only_task: None,
            close_panes: false,
            expire_stale: true,
            lease_minutes: config.awaiting_lease_minutes,
            lease_overrides: &overrides,
            now: mv_core::time::now_utc(),
            require_live: true,
        },
        agents,
    );
    let (reclaimed, kept_waiting) = reclaim_stale_panes(config, dispatching_root, agents);
    // Python `cli.py:3669-3692`: reconciled, then reclaimed, then
    // superseded, then lease-expired — in that order, each only when its
    // own count is nonzero.
    let mut notes = Vec::new();
    if !outcome.adopted.is_empty() {
        notes.push(format!(
            "  adopted {} running lane(s) recorded failed-to-start in {dispatching_project} \
             before dispatching",
            outcome.adopted.len()
        ));
    }
    if !outcome.recorded.is_empty() {
        notes.push(format!(
            "  reconciled {} outcome(s) in {dispatching_project} before dispatching",
            outcome.recorded.len()
        ));
    }
    if reclaimed > 0 {
        notes.push(format!(
            "  reclaimed {reclaimed} pane(s) in {dispatching_project} before dispatching"
        ));
    }
    if kept_waiting > 0 {
        notes.push(waiting_on_shell_note(kept_waiting, dispatching_project));
    }
    if !outcome.superseded.is_empty() {
        notes.push(format!(
            "  superseded {} stale record(s) in {dispatching_project} before dispatching",
            outcome.superseded.len()
        ));
    }
    if outcome.expired > 0 {
        notes.push(format!(
            "  lease-expired {} task(s) in {dispatching_project} before dispatching",
            outcome.expired
        ));
    }
    for (name, project) in &config.projects {
        if name == dispatching_project {
            continue;
        }
        let Some(raw) = project.path.value() else {
            continue;
        };
        let Ok(root) = std::fs::canonicalize(raw) else {
            continue;
        };
        let (reclaimed, kept_waiting) = reclaim_stale_panes(config, &root, agents);
        if reclaimed > 0 {
            notes.push(format!(
                "  reclaimed {reclaimed} pane(s) in {name} before dispatching"
            ));
        }
        if kept_waiting > 0 {
            notes.push(waiting_on_shell_note(kept_waiting, name));
        }
    }
    notes
}

/// The pre-dispatch note for reclaimable panes [`reclaim_stale_panes`]
/// kept open because a background shell is still running in them.
fn waiting_on_shell_note(kept: usize, project: &str) -> String {
    format!(
        "  kept {kept} waiting-on-shell pane(s) in {project} open before dispatching \
         (a background shell is still running)"
    )
}

/// Port of Python's `dispatch.redispatch_predecessor_ids`
/// (`dispatch.py:549-567`): every id a collision-suffixed `task_id` could
/// have superseded, nearest suffix first, so a live `base-2` lane is
/// preferred over an older unsuffixed `base` lane. `()` (here, an empty
/// `Vec`) whenever `task_id` is not itself a `base-N` suffix of `base`, or
/// `N < 2` — `rebind_free_task_id` never mints `base-0`/`base-1`, so
/// neither has a predecessor to settle.
fn redispatch_predecessor_ids(task_id: &str, base: &str) -> Vec<String> {
    let Some(suffix) = task_id
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return Vec::new();
    };
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return Vec::new();
    }
    let Ok(instance) = suffix.parse::<u64>() else {
        return Vec::new();
    };
    if instance < 2 {
        return Vec::new();
    }
    let mut ids: Vec<String> = (2..instance).rev().map(|n| format!("{base}-{n}")).collect();
    ids.push(base.to_string());
    ids
}

/// The base id of a queue ticket's `<base>-N` id, or `task_id` itself when it
/// has no such suffix: [`task_id_for`]'s id ends in six hex digits, and
/// [`rebind_free_task_id`] adds 2 to 99.
fn queued_retry_base(task_id: &str) -> &str {
    let Some((base, suffix)) = task_id.rsplit_once('-') else {
        return task_id;
    };
    let is_suffix = suffix.parse::<u64>().is_ok_and(|n| (2..100).contains(&n));
    let is_base = base.rsplit_once('-').is_some_and(|(_, digest)| {
        digest.len() == 6 && digest.bytes().all(|b| b.is_ascii_hexdigit())
    });
    if is_suffix && is_base {
        base
    } else {
        task_id
    }
}

/// Port of Python's `runner.supersede_open_redispatch` (`runner.py:222-
/// 372`), called from [`DispatchStore::recheck_admission`] once a collision
/// rebind has actually happened (`task_id != task_id_base`): settle and
/// close a still-live predecessor lane before this new, collision-suffixed
/// dispatch is admitted, so a redispatch of identical material never
/// leaves two panes open for the same lineage.
///
/// A `-N` dispatch never runs beside the run it retries. Every earlier run
/// under the same base id is probed first ([`probe_retry_originals`]): one
/// that is alive, or that Herdr cannot answer for, refuses the retry, and a
/// lane wrongly recorded failed-to-start is adopted on the way. Only then is
/// an original's pane closed and confirmed gone, whether its agent is idle
/// ([`close_idle_original`]) or no longer there ([`close_dead_original`]).
/// The returned [`RetryRecord`] says why the retry runs; it is `None` when
/// `task_id` is not a retry.
///
/// Safety gates sit in front of the close, using checks this codebase
/// already established elsewhere rather than inventing new ones (card
/// `20261105-b-28cb36`, "SAFETY FIRST"):
///
/// - **Wrong occupant, never closed.** A pane id is reusable: finding the
///   predecessor's recorded pane still listed is not evidence that the
///   predecessor is still *in* it. Every match against `live`/`fresh` below
///   also requires the live agent's name to equal the predecessor's own
///   recorded `agent=` (`SweepTask.agent`), exactly as
///   [`mv_state::tasks::reclaimable_panes`]'s sibling confirmations do —
///   never a bare pane-id match (review finding 1).
/// - **Dirty lane, never closed.** [`mv_state::worktrees::uncommitted_changes`]
///   — the same probe [`Worktrees::adopt`](mv_state::worktrees::Worktrees::adopt)'s
///   own clean check is built on — refuses the new dispatch outright
///   (mirrors Python's `RedispatchRefusedError`) rather than closing a pane
///   over uncommitted work. An unreadable tree (git itself failed) refuses
///   the same way as a dirty one: "could not tell" is never read as "safe
///   to close", matching Python's own `except WorktreeError`.
/// - **Unrescued output, never closed.** [`mv_state::tasks::lanes_holding_unrescued_output`]
///   — the exact check `commands::stop` already refuses to close a pane
///   over — is consulted before the close here too.
/// - **Working/blocked/unknown pane, never closed.** Only a pane Herdr
///   reports ready for input (`AgentState::is_ready_for_input`, the same
///   gate `worktrees::occupant_refusal` already uses for an `--into`
///   occupant) is closed. A predecessor that is still working is left
///   alone, and the new dispatch is refused rather than run beside it.
///
/// All four gates above run twice: once on the first listing, to decide
/// whether this predecessor is even worth pursuing, and a second time,
/// fresh, immediately before the close — both re-checks (identity,
/// readiness, dirty, unrescued output) under the single project lock taken
/// just before them. A human prompting the pane, or another process
/// dirtying the lane or writing output, between the first snapshot and
/// here must abort the close rather than race it; mirrors Python's own
/// second, race-narrowing `uncommitted_changes` check immediately before
/// the close itself (`runner.py:330-369`), broadened to cover every gate
/// this port added, not just the one Python re-checks (review finding 2).
///
/// The close itself only runs once lifecycle evidence
/// (`append_supersede_if_absent`/`record_stranded_closure`) has actually
/// been written — an append that errors refuses the whole call rather than
/// closing a pane with nothing on record to explain why. `agents.close`'s
/// own boolean is checked too: a close that fails after evidence was
/// written refuses the call (never a silent `Ok(())`), because the
/// predecessor is still live and the new dispatch must not be admitted
/// alongside it (review finding 3).
///
/// Card `20261105-b-bfc75b` ("codex re-review", beyond Python parity):
/// pane id plus agent name, both read from one `list`/`list_checked`
/// snapshot, is not *durable* identity — a pane id is reusable and (same
/// role/seat) an agent name is reissuable by a later, unrelated dispatch —
/// and the readiness snapshot above can still go stale in the gap between
/// the last check and the `pane close` call itself (Python has the same
/// window; this port cannot close it to zero without either a naming
/// change that would break cross-implementation parity, or an atomic
/// close-if-name primitive Herdr itself does not expose). What this port
/// *can* do, and now does: every confirmation from the two-gates-above
/// discovery onward asks Herdr directly for the predecessor's own name
/// ([`mv_state::tasks::AgentPanes::confirm_live`], backed by `agent get
/// <name>` rather than another `agent list` scan), carries its
/// `state_change_seq` forward as a same-session witness (a continuing
/// session's own counter never goes backwards, so a lower value later is
/// proof of a *different* session wearing the same name), and runs that
/// confirmation as the very last read before the write and the close —
/// after, not before, the slower dirty/unrescued-output rechecks — so the
/// window between "confirmed" and "closed" is as narrow as this client can
/// make it.
///
/// Card `20261106-b-9d70c7`: name, pane id, readiness, and a forward
/// `state_change_seq` all still agree the instant a Herdr restart reissues
/// this exact deterministic name into a *recycled* pane id — the static
/// race the card above's window-narrowing cannot see, because it was
/// never a timing gap. The last two reads before the close add the one
/// witness that *is* dispatch-unique: the pane's own `label`
/// ([`mv_state::tasks::AgentPanes::pane_label`], backed by `pane get`),
/// which `runner::pane_rename` always ends with the dispatching task's
/// own id, and — when the predecessor has its own worktree — the live
/// `cwd` [`mv_state::tasks::AgentPanes::confirm_live`] now also carries.
/// Either mismatch, or either read failing outright, aborts the close
/// exactly like every other gate here: no outcome recorded, nothing
/// closed, the new dispatch refused. The next one probes again. Only a
/// label that already named another task at the first probe reads as "the
/// predecessor's pane is gone".
///
/// What is **not** closed by this: the window between this function's own
/// last read and the `pane close` call itself (the `20261105-b-bfc75b`
/// residual race above) is unchanged — a pane-id recycle landing in that
/// exact gap still races this client. Closing it to zero needs an atomic
/// close-if-name primitive Herdr itself does not expose today; the
/// natural shape would be `herdr pane close <pane_id> --if-agent <name>`
/// (refusing the close, rather than silently succeeding, when `<name>` is
/// no longer the occupant), requested as a follow-on rather than modeled
/// here — `fake-herdr` must not grow a `--if-agent` flag real Herdr does
/// not have, since a test passing against an imagined flag proves nothing
/// about the real binary.
fn supersede_collision_predecessor(
    root: &Path,
    task_id: &str,
    task_id_base: &str,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> Result<Option<RetryRecord>, RunnerError> {
    let predecessor_ids = redispatch_predecessor_ids(task_id, task_id_base);
    let Some(nearest) = predecessor_ids.first() else {
        return Ok(None);
    };
    let originals = probe_retry_originals(root, task_id, &predecessor_ids, agents)?;
    let mut retry = None;
    for (original, occupancy) in &originals {
        let outcome = original_outcome(root, original);
        let pane = original.pane.as_deref().unwrap_or("");
        let closed = match occupancy {
            OriginalPane::Never => None,
            OriginalPane::Reused => Some(false),
            OriginalPane::Idle(agent) => {
                close_idle_original(root, task_id, original, agent, agents)?;
                Some(true)
            }
            OriginalPane::NoAgent => {
                Some(close_dead_original(root, task_id, original, pane, agents)?)
            }
        };
        let fate = match closed {
            None => "it never had a pane".to_string(),
            Some(false) => format!("its pane {pane} was already gone"),
            Some(true) => format!("its pane {pane} was closed first"),
        };
        retry.get_or_insert_with(|| RetryRecord {
            of: original.task_id.clone(),
            reason: format!("{} {outcome}; {fate}", original.task_id),
        });
    }
    Ok(Some(retry.unwrap_or_else(|| RetryRecord {
        of: nearest.clone(),
        reason: format!("{nearest} was already taken, but no run of it is recorded"),
    })))
}

/// Why a `-N` dispatch runs: the earlier run it retries, and what became of
/// that run and its pane.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RetryRecord {
    /// The nearest earlier run's task id.
    of: String,
    reason: String,
}

/// What is in an earlier run's own pane, for a run that is not alive.
#[derive(Debug)]
enum OriginalPane {
    /// The run never recorded a pane.
    Never,
    /// Another agent, or another task's label, is on that pane id now.
    Reused,
    /// The run's own agent, ready for input.
    Idle(mv_state::tasks::LiveAgentStatus),
    /// Herdr lists no agent there. The pane itself may still be open.
    NoAgent,
}

/// How long an earlier run that has reported nothing may still be coming up:
/// the default `startup_grace_seconds`. Its agent starts outside
/// `dispatch.lock`, so Herdr may not list it yet.
const ORIGINAL_START_GRACE: time::Duration = time::Duration::minutes(10);

/// How often, and how many times, a closed pane is looked for before the
/// close counts as unconfirmed.
const PANE_GONE_POLL: Duration = Duration::from_millis(200);
const PANE_GONE_PROBES: usize = 10;

/// `task_id` was not started, because `why`.
fn retry_refused(task_id: &str, why: &str) -> RunnerError {
    RunnerError::Refused(format!("no retry {task_id} was started: {why}"))
}

/// Whether a pane's label is the one `runner::pane_label` gave `task_id`'s
/// own pane. The label ends with the task id, and a retry's id (`<id>-2`)
/// contains its original's, so a substring is not enough here.
fn label_ends_with_task(label: Option<&str>, task_id: &str) -> bool {
    label.is_some_and(|label| label.trim_end().ends_with(task_id))
}

/// Look at every earlier run of a retry before anything is closed, nearest
/// first, and refuse the retry if one of them may still be running.
///
/// A run recorded failed-to-start whose agent is alive and on its brief is
/// adopted ([`mv_state::tasks::adopt_failed_start`], the check `tasks` and
/// `sweep` make): it is recorded as started, and the retry is refused.
fn probe_retry_originals(
    root: &Path,
    task_id: &str,
    predecessor_ids: &[String],
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> Result<Vec<(mv_state::tasks::SweepTask, OriginalPane)>, RunnerError> {
    let live = agents.list_checked();
    let mut tasks = mv_state::tasks::sweep_tasks_checked(root)
        .map_err(|error| RunnerError::Refused(error.to_string()))?;
    let own_pane = |task: &mv_state::tasks::SweepTask| task.pane.clone().filter(|p| !p.is_empty());
    let live = match live {
        Some(live) => live,
        None => {
            let unanswered = tasks
                .iter()
                .find(|task| predecessor_ids.contains(&task.task_id) && own_pane(task).is_some());
            if let Some(original) = unanswered {
                return Err(retry_refused(
                    task_id,
                    &format!(
                        "herdr could not list its agents, so {} cannot be confirmed gone",
                        original.task_id
                    ),
                ));
            }
            Vec::new()
        }
    };
    for original in predecessor_ids {
        use mv_state::tasks::FailedStart;
        match mv_state::tasks::adopt_failed_start(root, &mut tasks, &live, original, agents) {
            FailedStart::NotRunning => {}
            FailedStart::Adopted => {
                return Err(retry_refused(
                    task_id,
                    &format!(
                        "{original} was recorded failed-to-start, but its agent is alive and on \
                         its brief; adopted it as started"
                    ),
                ));
            }
            FailedStart::RunningNotRecorded => {
                return Err(retry_refused(
                    task_id,
                    &format!(
                        "{original} is alive and on its brief, but could not be recorded as \
                         started; run `multiverse tasks --reconcile`"
                    ),
                ));
            }
        }
    }

    let now = time::OffsetDateTime::now_utc();
    let mut originals = Vec::new();
    for id in predecessor_ids {
        let Some(task) = tasks.iter().find(|task| task.task_id == *id) else {
            continue;
        };
        let starting = !task.recorded
            && task.file_status.is_none()
            && task
                .started_at
                .or(task.dispatched_at)
                .is_some_and(|since| now - since <= ORIGINAL_START_GRACE);
        if starting {
            return Err(retry_refused(
                task_id,
                &format!(
                    "{id} was dispatched within the last {} minutes and has reported nothing \
                     yet, so it may still be running",
                    ORIGINAL_START_GRACE.whole_minutes()
                ),
            ));
        }
        let Some(pane) = own_pane(task) else {
            originals.push((task.clone(), OriginalPane::Never));
            continue;
        };
        let Some(occupant) = live.iter().find(|agent| agent.pane_id == pane) else {
            originals.push((task.clone(), OriginalPane::NoAgent));
            continue;
        };
        let name = occupant.name.as_deref().unwrap_or("");
        let same_name = name == task.agent.as_deref().unwrap_or("");
        let label = agents.pane_label(&pane);
        if (!same_name && !name.is_empty())
            || (label.is_some() && !label_ends_with_task(label.as_deref(), id))
        {
            originals.push((task.clone(), OriginalPane::Reused));
            continue;
        }
        if !same_name || !ready_for_input(occupant) {
            let state = occupant
                .status
                .map_or_else(|| "unknown".to_string(), |status| status.to_string());
            return Err(retry_refused(
                task_id,
                &format!(
                    "the agent of {id} is still in pane {pane} ({state}); wait for it, or close \
                     that pane if it is stuck"
                ),
            ));
        }
        originals.push((task.clone(), OriginalPane::Idle(occupant.clone())));
    }
    Ok(originals)
}

fn ready_for_input(agent: &mv_state::tasks::LiveAgentStatus) -> bool {
    agent.status.is_some_and(AgentState::is_ready_for_input)
}

/// How an earlier run ended, for a [`RetryRecord`].
fn original_outcome(root: &Path, original: &mv_state::tasks::SweepTask) -> String {
    if !original.recorded {
        return match original.file_status {
            Some(status) => format!("wrote status {status} but was never recorded"),
            None => "never reported an outcome".to_string(),
        };
    }
    let status = original
        .status
        .map_or_else(|| "with no status".to_string(), |status| status.to_string());
    let mut text = format!("was recorded {status}");
    if let Some(state) = original
        .outcome_state
        .as_deref()
        .filter(|state| *state != status)
    {
        text.push_str(&format!(", {state}"));
        if state == mv_state::tasks::FAILED_TO_START {
            if let Some(tag) = failed_start_tag(root, &original.task_id) {
                text.push_str(&format!(" ({tag})"));
            }
        }
    }
    text
}

/// The `reason=` tag on `task_id`'s newest `event=result`, such as
/// `never-started`.
fn failed_start_tag(root: &Path, task_id: &str) -> Option<String> {
    let (_, snapshot) = mv_state::log::read_history_for_root(root).ok()?;
    let result = snapshot
        .records(mv_state::index::Selector::All)
        .iter()
        .filter_map(|record| record.parse().ok())
        .rfind(|record| {
            record.event() == "result" && record.fields.get("task").is_some_and(|id| id == task_id)
        })?;
    result
        .fields
        .get("reason")
        .filter(|tag| !tag.is_empty())
        .cloned()
}

/// Refuse to close an earlier run's pane while its lane holds uncommitted
/// changes or output nobody has rescued.
fn refuse_unrescued_lane(
    root: &Path,
    task_id: &str,
    predecessor: &mv_state::tasks::SweepTask,
) -> Result<(), RunnerError> {
    let lane = mv_state::tasks::lane_task_id(predecessor);
    let lane_root = root.join(".multiverse/worktrees").join(lane);
    if lane_root.is_dir() {
        match mv_state::worktrees::uncommitted_changes(&lane_root) {
            None => {
                return Err(RunnerError::Refused(format!(
                    "cannot safely re-dispatch over {:?}: could not inspect its lane {}. \
                     Resume or rescue the old task first.",
                    predecessor.task_id,
                    lane_root.display()
                )))
            }
            Some(status) if !status.is_empty() => {
                return Err(RunnerError::Refused(format!(
                    "refusing to re-dispatch {task_id:?}: predecessor {:?}'s lane {} has \
                     uncommitted changes. Resume or rescue the old task first; nothing was \
                     closed.",
                    predecessor.task_id,
                    lane_root.display()
                )))
            }
            Some(_) => {}
        }
    }
    let held = mv_state::tasks::lanes_holding_unrescued_output(root)
        .map_err(|e| RunnerError::Refused(format!("checking lane output: {e}")))?;
    if held.iter().any(|held| held == lane) {
        return Err(RunnerError::Refused(format!(
            "refusing to re-dispatch {task_id:?}: predecessor {:?}'s lane {lane} holds \
             unrescued task output. Resume or rescue the old task first; nothing was closed.",
            predecessor.task_id
        )));
    }
    Ok(())
}

/// Record an earlier run that never got an outcome as superseded, before its
/// pane is closed. An append that fails refuses the retry.
fn record_original_superseded(
    root: &Path,
    task_id: &str,
    predecessor: &mv_state::tasks::SweepTask,
) -> Result<(), RunnerError> {
    let status = predecessor
        .file_status
        .unwrap_or(mv_state::tasks::TaskStatus::Failed);
    if mv_state::tasks::record_stranded_closure(
        root,
        &predecessor.task_id,
        status,
        mv_state::tasks::SUPERSEDED_REDISPATCHED,
        predecessor.pane.as_deref(),
    ) {
        return Ok(());
    }
    Err(RunnerError::Refused(format!(
        "refusing to re-dispatch {task_id:?}: could not record predecessor {:?} superseded; \
         nothing was closed.",
        predecessor.task_id
    )))
}

/// Close an earlier run's pane and wait until Herdr no longer lists it. The
/// retry must not start on the strength of the close call alone.
fn close_original_pane(
    task_id: &str,
    original: &str,
    pane: &str,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> Result<(), RunnerError> {
    let closed = agents.close(pane);
    let probes = if closed { PANE_GONE_PROBES } else { 1 };
    for probe in 0..probes {
        if probe > 0 {
            thread::sleep(PANE_GONE_POLL);
        }
        if agents.probe_pane(pane) == mv_state::tasks::PaneProbe::Gone {
            return Ok(());
        }
    }
    let what = if closed {
        "was closed, but herdr does not confirm it is gone"
    } else {
        "could not be closed"
    };
    Err(RunnerError::Refused(format!(
        "refusing to re-dispatch {task_id:?}: predecessor {original:?}'s pane {pane:?} {what}. \
         Investigate the pane manually before retrying; the new dispatch must not be admitted \
         alongside a predecessor that may still be live."
    )))
}

/// Close the pane of an earlier run that has no agent in it, if it is still
/// open and still labelled for that run. `false` means it was already gone.
fn close_dead_original(
    root: &Path,
    task_id: &str,
    original: &mv_state::tasks::SweepTask,
    pane: &str,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> Result<bool, RunnerError> {
    match agents.probe_pane(pane) {
        mv_state::tasks::PaneProbe::Gone => return Ok(false),
        mv_state::tasks::PaneProbe::Unknown => {
            return Err(retry_refused(
                task_id,
                &format!(
                    "herdr could not list its panes, so pane {pane} of {} cannot be confirmed \
                     gone",
                    original.task_id
                ),
            ));
        }
        // Every dispatched pane carries its task's label, so without it this
        // is somebody else's pane under a recycled id.
        mv_state::tasks::PaneProbe::Open { label } => {
            if !label_ends_with_task(label.as_deref(), &original.task_id) {
                return Ok(false);
            }
        }
    }
    if !original.recorded {
        refuse_unrescued_lane(root, task_id, original)?;
    }
    // The agent may have come up since the first listing.
    let still_empty = agents
        .list_checked()
        .is_some_and(|live| !live.iter().any(|agent| agent.pane_id == pane));
    if !still_empty {
        return Err(original_changed(task_id, original));
    }
    if !original.recorded {
        record_original_superseded(root, task_id, original)?;
    }
    close_original_pane(task_id, &original.task_id, pane, agents)?;
    Ok(true)
}

/// An earlier run's pane no longer looks as it did at the first probe.
fn original_changed(task_id: &str, original: &mv_state::tasks::SweepTask) -> RunnerError {
    retry_refused(
        task_id,
        &format!(
            "the pane of {} changed while it was being checked, or could not be read again; \
             nothing was closed. Dispatch again to re-check it",
            original.task_id
        ),
    )
}

/// Record an earlier run superseded and close its pane, whose own agent is
/// idle. Every gate [`supersede_collision_predecessor`] documents runs again
/// just before the close, and one that no longer holds refuses the retry.
fn close_idle_original(
    root: &Path,
    task_id: &str,
    predecessor: &mv_state::tasks::SweepTask,
    live_agent: &mv_state::tasks::LiveAgentStatus,
    agents: &mut impl mv_state::tasks::AgentPanes,
) -> Result<(), RunnerError> {
    // Card 20261105-b-bfc75b: pane id + agent name read from one `list`/
    // `list_checked` snapshot is not durable identity across time — a
    // pane id is reusable, and (same role/seat) an agent name is
    // reissuable by a later, unrelated dispatch. From here on, every
    // further confirmation asks Herdr directly for this exact name
    // ([`mv_state::tasks::AgentPanes::confirm_live`]) rather than
    // re-deriving identity from another bare listing, and carries
    // `state_change_seq` forward as a same-session witness: a continuing
    // session's own counter never goes backwards, so a lower value at the
    // close-time recheck below is proof this is a *different* session now
    // wearing the same name, not a stale read of the one found here.
    let agent_name = live_agent.name.clone().unwrap_or_default();
    let Some(baseline) = agents.confirm_live(&live_agent.pane_id, &agent_name) else {
        return Err(original_changed(task_id, predecessor));
    };
    if !baseline.ready {
        return Err(original_changed(task_id, predecessor));
    }

    let lane_root = root
        .join(".multiverse/worktrees")
        .join(mv_state::tasks::lane_task_id(predecessor));
    refuse_unrescued_lane(root, task_id, predecessor)?;

    // Finding 2: re-verify every gate immediately before the close. This
    // used to run under an explicit `_project_lock` ("the project lock
    // that now also guards the write"), but that held `routing.log.lock`
    // across every Herdr round trip below — `confirm_live`, `pane_label`,
    // and the close itself — long enough to block a concurrent `activity
    // send` into the same project for the duration (card
    // `20261115-b-078277`). No explicit lock is needed here: the two
    // writes this function can reach, `mv_state::tasks::
    // append_supersede_if_absent` and `record_stranded_closure`, already
    // take and release `routing.log.lock` themselves, scoped to just the
    // append; holding a second, wider lock around them and the Herdr
    // calls on either side only serialized this function against other
    // writers for no benefit the self-locking append does not already
    // give. The re-checks immediately below are what re-validates the
    // state this close depends on and fails closed if it changed — the
    // mechanism card `20261105-b-bfc75b` added stays, just no longer
    // paired with a lock a Herdr call must never be held under.
    //
    // Card 20261105-b-bfc75b's close-time TOCTOU: dirty and
    // unrescued-output are re-checked first — both can take real wall
    // time (a git subprocess, a filesystem walk) — so the identity/
    // readiness/same-session confirmation below is the very last read
    // before the write and the close, not before these slower ones. This
    // is as narrow as this client can make the window without an atomic
    // close-if-name primitive in Herdr itself; Python has the same
    // residual window (card's own note).
    refuse_unrescued_lane(root, task_id, predecessor)?;
    let Some(confirmed) = agents.confirm_live(&live_agent.pane_id, &agent_name) else {
        return Err(original_changed(task_id, predecessor));
    };
    if !confirmed.ready {
        return Err(original_changed(task_id, predecessor));
    }
    if let (Some(base_seq), Some(fresh_seq)) =
        (baseline.state_change_seq, confirmed.state_change_seq)
    {
        if fresh_seq < base_seq {
            // A different session is now answering to the same name in
            // the same pane — not the predecessor we found above.
            return Err(original_changed(task_id, predecessor));
        }
    }

    // Card 20261106-b-9d70c7: name + pane id, even re-confirmed live,
    // ready, and with a forward `state_change_seq`, is still not durable
    // identity across a Herdr restart that reissues this exact
    // deterministic name into a recycled pane id —
    // `RealDispatchStore::unfinished_agent_names` reserves a name only
    // until its agent has started, so after that uniqueness at mint time is
    // only the live `agent list` (`runner::unique_agent_name`). The pane's
    // own label
    // (`runner::pane_rename` always ends it with the dispatching task's
    // own id) and, when the predecessor has its own worktree, the live
    // `agent get` cwd are both dispatch-unique in a way the name alone is
    // not — the last two reads before the close, immediately after the
    // identity/readiness/seq confirmation above.
    let Some(label) = agents.pane_label(&live_agent.pane_id) else {
        return Err(original_changed(task_id, predecessor));
    };
    if !label_ends_with_task(Some(label.as_str()), &predecessor.task_id) {
        return Err(original_changed(task_id, predecessor));
    }
    if lane_root.is_dir()
        && !mv_state::tasks::cwd_confirms_lane(confirmed.cwd.as_deref(), &lane_root)
    {
        return Err(original_changed(task_id, predecessor));
    }

    let reason = format!(
        "superseded by re-dispatch {task_id:?}; its live pane {:?} was closed",
        live_agent.pane_id
    );
    if predecessor.recorded {
        let supersedes = predecessor.outcome_ordinal.ok_or_else(|| {
            RunnerError::Refused(format!(
                "refusing to re-dispatch {task_id:?}: predecessor {:?} is recorded with no \
                 supersedable outcome; nothing was closed.",
                predecessor.task_id
            ))
        })?;
        let status = predecessor
            .status
            .unwrap_or(mv_state::tasks::TaskStatus::Failed);
        mv_state::tasks::append_supersede_if_absent(
            root,
            &predecessor.task_id,
            supersedes,
            status.as_str(),
            mv_state::tasks::SUPERSEDED_REDISPATCHED,
            &reason,
            predecessor.revisions,
            None,
        )
        .map_err(|e| {
            RunnerError::Refused(format!(
                "refusing to re-dispatch {task_id:?}: could not record predecessor {:?} \
                 superseded: {e}; nothing was closed.",
                predecessor.task_id
            ))
        })?;
    } else {
        record_original_superseded(root, task_id, predecessor)?;
    }

    close_original_pane(task_id, &predecessor.task_id, &live_agent.pane_id, agents)
}

/// Adoption first verifies the lane's registration, then asks this observer
/// to reclaim its own terminal idle panes before the ordinary live-pane
/// refusal. Local status and process-cwd checks still follow the close.
struct ReclaimingLaneObserver<'a> {
    project: &'a Path,
    config: &'a Config,
}

impl mv_state::worktrees::LaneObserver for ReclaimingLaneObserver<'_> {
    fn check(
        &mut self,
        lane: &mv_state::worktrees::Lane,
        force: bool,
    ) -> Result<(), mv_state::worktrees::WorktreeError> {
        let mut agents = mv_state::tasks::HerdrAgents;
        let tasks = mv_state::tasks::sweep_tasks_checked(self.project)
            .map_err(|error| mv_state::worktrees::WorktreeError::Refused(error.to_string()))?;
        engine_dispatch::reclaim_into_lane(
            self.project,
            &lane.task,
            &mut agents,
            |candidate, agents| {
                reclaim_shell_check(self.config, &tasks, candidate, agents)
                    == ReclaimShellCheck::Clear
            },
        )
        .map_err(mv_state::worktrees::WorktreeError::Refused)?;
        let mut observer = mv_state::worktrees::HerdrLaneObserver::new(self.project);
        mv_state::worktrees::LaneObserver::check(&mut observer, lane, force)
    }

    fn record_prune(
        &mut self,
        _lane: &mv_state::worktrees::Lane,
        _task_records: &[mv_state::index::IndexedRecord],
    ) -> Result<(), mv_state::worktrees::WorktreeError> {
        Ok(())
    }
}

/// Stands in for [`mv_state::worktrees::HerdrLaneObserver`] on
/// [`RealDispatchStore::prepare`]'s own `adopt` call — the one that runs
/// under `runner::start_dispatch`'s project lock. That call's job is to
/// re-verify the *local* (filesystem) conditions `Worktrees::adopt`
/// checks — registered, terminal statuses, process cwd — immediately
/// before this launch actually claims the lane, failing closed if any of
/// them changed since `recheck_admission` looked; it is never the one
/// that talks to Herdr. The live-occupant probe `HerdrLaneObserver::check`
/// would otherwise run (`agent list`) already ran once, for real, in
/// [`RealDispatchStore::recheck_admission`] — under the fleet lock alone,
/// before any project lock exists — and the fleet lock stays held
/// continuously from there through this call, so nothing else admitted
/// into this fleet can hand the lane a new live occupant in between.
/// Asking Herdr again here would reintroduce the exact defect this type
/// exists to avoid: `routing.log.lock` held across a Herdr round trip
/// (card `20261115-b-078277`).
struct AlreadyCheckedLaneObserver;

impl mv_state::worktrees::LaneObserver for AlreadyCheckedLaneObserver {
    fn check(
        &mut self,
        _lane: &mv_state::worktrees::Lane,
        _force: bool,
    ) -> std::result::Result<(), mv_state::worktrees::WorktreeError> {
        Ok(())
    }

    fn record_prune(
        &mut self,
        _lane: &mv_state::worktrees::Lane,
        _task_records: &[mv_state::index::IndexedRecord],
    ) -> std::result::Result<(), mv_state::worktrees::WorktreeError> {
        Ok(())
    }
}

impl RealDispatchStore {
    /// What must hold for this dispatch's own task before any fleet count:
    /// readable history, no project halt, a valid `lane_env_file`, a free
    /// task id, and an adoptable `--into` lane. The caller holds the fleet
    /// lock. [`DispatchStore::converge_before_admission`] runs it ahead of
    /// the reconcile pass and [`DispatchStore::recheck_admission`] runs it
    /// again, because the lock was free in between.
    ///
    /// Finding 5's remainder (card `20261105-b-28cb36`).
    /// `prepare` is the only place that ever rebinds a colliding `task_id`,
    /// and it only runs later, under the project lock `runner::dispatch`
    /// takes around it — too late to know, here, whether *this* dispatch is
    /// itself a collision retry. Python does not have this problem because
    /// `card.task_id` is finalized long before any lock
    /// (`cli.py:3502`/`3563`). Rebinding here too, under the fleet lock
    /// alone (no project lock exists yet, so this is sequential with
    /// `prepare`'s own later acquire, never nested), recovers the same
    /// ordering: once the real id is known, a still-live predecessor under
    /// an earlier suffix (or the bare base) is settled and its pane closed
    /// — [`supersede_collision_predecessor`] — before this new pane is ever
    /// admitted. Runs even under `--no-reconcile`, matching Python's own
    /// `cli.py:3502-3525`; only the broader reconcile/reclaim pass is
    /// skipped under that flag.
    fn settle_own_lane(&mut self) -> Result<(), RunnerError> {
        mv_state::log::check_history(&self.project_root).map_err(|error| {
            RunnerError::Refused(format!("project {:?}: {error}", self.project_name))
        })?;
        if let Some(reason) =
            mv_state::halt::project_halt_refusal(&self.config_dir, &self.project_name)
        {
            return Err(RunnerError::Refused(reason));
        }
        self.validate_lane_env()?;
        self.admitted_grant_id = None;
        match self.into.clone() {
            None => {
                self.task_id = self.collision_rebind(&self.task_id_base)?;
                self.settle_retry_originals()?;
            }
            // `--into`'s own liveness probe. `prepare` (which still has to
            // run under `runner::start_dispatch`'s project lock, to do the
            // same filesystem-based rebind/verification every other branch
            // here does) used to make this exact Herdr call
            // (`Worktrees::adopt`'s `HerdrLaneObserver::check`, an `agent
            // list`) itself, which held `routing.log.lock` across it —
            // card `20261115-b-078277`, the same defect class
            // `dispatch_releases_the_project_lock_before_pane_creation`
            // already fixed for the default (non-`--into`) path. Run it
            // here instead, under the fleet lock alone, before any project
            // lock exists — the same ordering this function's `None` arm
            // already relies on for `collision_rebind`/
            // `supersede_collision_predecessor`. `prepare`'s own later
            // `adopt` call trusts this result (via
            // [`AlreadyCheckedLaneObserver`]) rather than asking Herdr a
            // second time; it still re-verifies every local condition
            // `Worktrees::adopt` checks and fails closed if one changed.
            Some(into) => {
                // Card `20261205-b-7bc954`: `--into` reuses the adopted
                // lane's branch, but the *task id* is still a same-day hash
                // of the goal. A previous failed-to-start of this same
                // material left leftovers under that id; rebind here so
                // admission sees the real id. Its agent may have come up
                // late, so ask before `adopt` below refuses the lane as
                // merely occupied.
                self.task_id = self.collision_rebind(&self.task_id_base)?;
                if self.settled_redispatch.as_ref() != Some(&self.task_id) {
                    let ids = redispatch_predecessor_ids(&self.task_id, self.retry_base());
                    if !ids.is_empty() {
                        let mut agents = mv_state::tasks::HerdrAgents;
                        probe_retry_originals(
                            &self.project_root,
                            &self.task_id,
                            &ids,
                            &mut agents,
                        )?;
                    }
                }
                let worktrees = mv_state::worktrees::Worktrees::new(&self.project_root)
                    .map_err(|e| RunnerError::Refused(format!("worktree: {e}")))?;
                let mut observer = ReclaimingLaneObserver {
                    project: worktrees.project(),
                    config: &self.config,
                };
                worktrees
                    .adopt(&into, &mut observer)
                    .map_err(|e| RunnerError::Refused(format!("--into {into:?}: {e}")))?;
                // Whatever pane the earlier attempt still has is closed only
                // once the lane is known to be this dispatch's to take.
                self.settle_retry_originals()?;
            }
        }
        Ok(())
    }

    /// The base id this dispatch's `-N` suffix was added to. A queue ticket
    /// got its suffix when it was queued, so its own id is all it has.
    fn retry_base(&self) -> &str {
        match &self.queued_task {
            Some(ticket) => queued_retry_base(ticket),
            None => &self.task_id_base,
        }
    }

    /// [`supersede_collision_predecessor`] for this dispatch's task id, once
    /// per id, keeping the [`RetryRecord`] for the dispatch line. Asks Herdr
    /// nothing when the id is not a retry's.
    fn settle_retry_originals(&mut self) -> Result<(), RunnerError> {
        if self.settled_redispatch.as_ref() == Some(&self.task_id) {
            return Ok(());
        }
        self.retry = supersede_collision_predecessor(
            &self.project_root,
            &self.task_id,
            self.retry_base(),
            &mut mv_state::tasks::HerdrAgents,
        )?;
        self.settled_redispatch = self.retry.is_some().then(|| self.task_id.clone());
        Ok(())
    }

    /// Say on stderr why this dispatch is a retry, once it is on record.
    fn announce_retry(&self) {
        if let Some(retry) = &self.retry {
            eprintln!(
                "dispatch: {} is a retry of {}: {}",
                self.task_id, retry.of, retry.reason
            );
        }
    }
}

impl DispatchStore for RealDispatchStore {
    type Guard = StoreGuard;

    fn lock_fleet(&mut self) -> Result<StoreGuard, RunnerError> {
        let path = self.config_dir.join(FLEET_LOCK_FILENAME);
        let guard = mv_core::lock::acquire(&path, "fleet", mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .map_err(|e| RunnerError::Refused(format!("fleet lock: {e}")))?;
        Ok(StoreGuard::Fleet(guard))
    }

    fn lock_project(&mut self) -> Result<StoreGuard, RunnerError> {
        let guard = mv_state::log::ProjectLog::new(&self.project_root)
            .lock()
            .map_err(|e| RunnerError::Refused(format!("project lock: {e}")))?;
        Ok(StoreGuard::Project(guard))
    }

    /// The fleet-wide reconcile/reclaim pass (Python `cli.py:3452-3543`),
    /// unless `--no-reconcile` was given. It lists agents at least once per
    /// configured project, so it must not hold `dispatch.lock`: ten projects
    /// against a slow Herdr held it for 40 seconds, past every other
    /// dispatch's 30-second acquire (card `20261225-b-e067c8`). The pass
    /// takes the project locks its own writes need, as `sweep`'s does.
    ///
    /// [`Self::settle_own_lane`] still comes first, so a refused dispatch
    /// reclaims nothing and a superseded predecessor is recorded as such
    /// rather than reconciled. It closes panes, so it keeps the fleet lock,
    /// released again before the pass starts.
    fn converge_before_admission(&mut self) -> Result<(), RunnerError> {
        if self.no_reconcile {
            return Ok(());
        }
        {
            let _fleet = self.lock_fleet()?;
            self.settle_own_lane()?;
        }
        let mut agents = mv_state::tasks::HerdrAgents;
        self.reconcile_notes = reconcile_and_reclaim_fleet(
            &self.config,
            &self.project_name,
            &self.project_root,
            &mut agents,
        );
        Ok(())
    }

    /// Finding 5's fresh recheck: current fleet/project capacity, then —
    /// only for a capped seat — a fresh live open-count probe for that one
    /// seat, warning and failing open when Herdr cannot be asked. Counts
    /// from its own single listing, never from what
    /// [`converge_before_admission`](DispatchStore::converge_before_admission)
    /// saw before the lock was held: another dispatch may have taken the
    /// last slot since.
    fn recheck_admission(&mut self) -> Result<(), RunnerError> {
        self.settle_own_lane()?;
        // Non-Council dispatch rechecks fleet halt and quota park before
        // admitting or committing any grant (same boundary as
        // `check_halt_before_pane_creation`).
        if self.role != Role::Council {
            let halt = RealHalt {
                state_dir: &self.config_dir,
            };
            engine_dispatch::check_halt_before_pane_creation(&halt, self.force)
                .map_err(|e| RunnerError::Refused(e.to_string()))?;
            let quota_park =
                engine_dispatch::read_quota_park(&self.project_root, &self.project_name)
                    .map_err(|e| RunnerError::Refused(e.to_string()))?;
            let _ = engine_dispatch::check_quota_park(quota_park.as_ref(), self.force)
                .map_err(|e| RunnerError::Refused(e.to_string()))?;
        }

        // Card 20261123-b-a80bc1: the same live count `plan_dispatch`'s
        // `capacity_source` and `workers N/CAP` use, asked fresh under the
        // fleet lock — never a conservative pass that skips the listing
        // when it happens not to refuse. One `agent list` serves both this
        // count and the seat-cap probe below. A single attempt: retrying
        // here sleeps on `dispatch.lock` and can succeed with a roster that
        // omits a pane another drain just created.
        let listing = live_agent_listing_fresh();
        self.admission_listing = listing.as_ref().ok().cloned();
        let live_statuses = listing.as_ref().ok().and_then(checked_agent_statuses);
        let grant_state = match mv_state::grant_store::load(&self.config_dir) {
            Ok(state) => state,
            Err(err) => {
                if !self.grant_state_warned {
                    warn_unreadable_grant_state(&err);
                    self.grant_state_warned = true;
                }
                mv_state::grant_store::GrantState::default()
            }
        };
        let now_unix = unix_now();
        let placement = self.config.placement(&self.project_name);
        let grant_view = engine_dispatch::grant_capacity_view(
            &grant_state,
            &self.project_name,
            self.role.config_key(),
            now_unix,
        );
        let project = &self.config.projects[&self.project_name];
        let mut capacity = engine_dispatch::FleetCapacityInputs {
            max_concurrent: self.config.max_concurrent,
            fleet_open: 0,
            project_open: live_project_open(
                &self.project_root,
                &self.config,
                live_statuses.as_ref(),
            )
            .map_err(|error| {
                RunnerError::Refused(format!("project {:?}: {error}", self.project_name))
            })?,
            project_min_slots: project.min_slots,
            project_max_slots: project.max_slots,
            other_floor_gaps: Vec::new(),
            occupied: engine_dispatch::OccupiedList::default(),
            batch_count: 1,
        };
        let off_pin = placement.is_own_queue()
            && seat_is_off_pin(&self.config, &self.project_name, &self.account.name);
        if !placement.is_own_queue() || off_pin {
            let snapshot =
                fleet_capacity_snapshot(&self.config, &self.project_name, live_statuses.as_ref())
                    .map_err(|error| {
                    RunnerError::Refused(routing_history_refusal(&self.project_name, error))
                })?;
            capacity.fleet_open = snapshot.occupied.total();
            capacity.other_floor_gaps = snapshot.other_floor_gaps;
            capacity.occupied = snapshot.occupied;
        }
        // The same off-pin fleet gate plan time applied, against this live
        // count: kept before the own-queue substitution below replaces it.
        let off_pin_fleet = off_pin.then(|| capacity.clone());
        // Card 20261207-b-540d0a: the same own-queue substitution plan
        // time made — its own lanes against its hard `max_lanes`; grants
        // may authorize a role but cannot bypass this limit.
        let grant_view = match placement.max_lanes {
            Some(max_lanes) => {
                capacity = engine_dispatch::own_queue_capacity_inputs(
                    &capacity,
                    project_worker_lanes(&self.project_root)
                        .map_err(|error| RunnerError::Refused(error.to_string()))?,
                    max_lanes,
                );
                engine_dispatch::own_queue_grant_view(&grant_view)
            }
            None => grant_view,
        };
        let requires_role_bypass = self.seat_requires_role_bypass();
        let grant_decision = match engine_dispatch::evaluate_final_admission_with_grants(
            &capacity,
            &grant_view,
            &self.account.name,
            requires_role_bypass,
        )
        .map_err(|e| {
            if placement.is_own_queue() {
                engine_dispatch::own_queue_error(e, &self.project_name)
            } else {
                e
            }
        }) {
            Ok(decision) => decision,
            Err(e) => {
                let text = e.to_string();
                if matches!(
                    e,
                    engine_dispatch::DispatchError::FleetCapExceeded { .. }
                        | engine_dispatch::DispatchError::FleetCapExceededWithGrants { .. }
                        | engine_dispatch::DispatchError::ProjectCeilingExceeded { .. }
                        | engine_dispatch::DispatchError::ProjectFloorBorrowRefused { .. }
                        | engine_dispatch::DispatchError::OwnQueueFull { .. }
                ) {
                    self.admission_fleet_full = Some(text.clone());
                }
                return Err(RunnerError::Refused(text));
            }
        };
        // A foreign seat is a fleet resource: it must also fit under
        // `max_concurrent`, refused (and waited on) like a full fleet.
        if let Some(fleet) = &off_pin_fleet {
            if let Err(e) = check_off_pin_fleet_capacity(fleet, 1) {
                let text = e.to_string();
                self.admission_fleet_full = Some(text.clone());
                return Err(RunnerError::Refused(text));
            }
        }

        if matches!(
            grant_decision,
            engine_dispatch::GrantCapacityDecision::Granted { .. }
        ) && live_statuses.is_none()
        {
            return Err(RunnerError::Refused(
                "dispatch refused: Herdr could not confirm live fleet/seat state; grant was not consumed"
                    .into(),
            ));
        }

        let quota = dispatch_quota_snapshot(&self.config, &self.config_dir)
            .map_err(|error| RunnerError::Refused(error.to_string()))?;
        let mut seat = seat_from_account(
            &self.account,
            &self.config_dir,
            &None,
            &quota,
            self.config.seat_max_lanes(&self.account.name),
        )
        .map_err(|error| RunnerError::Refused(error.to_string()))?;
        let live_counts = if quota.effective_cap(&self.account.pool, seat.cap).is_some() {
            // Seats are shared even by own queues. Keep cap history fleet-wide,
            // including when Herdr cannot supply a usable live listing.
            mv_engine::seatstate::latest_cap_tasks(&self.config).map_err(|error| {
                RunnerError::Refused(routing_history_refusal(&self.project_name, error))
            })?;
            listing
                .as_ref()
                .ok()
                .filter(|_| live_statuses.is_some())
                .map(|result| open_counts_from_listing(&self.config, result))
                .transpose()
                .map_err(|error| {
                    RunnerError::Refused(routing_history_refusal(&self.project_name, error))
                })?
        } else {
            None
        };
        if quota.effective_cap(&self.account.pool, seat.cap).is_some() {
            seat.open_count = live_counts
                .as_ref()
                .map(|counts| counts.get(&self.account.short).copied().unwrap_or(0));
        }
        // Card 20261207-b-540d0a: this project's own `seat_caps` entry,
        // against its own lanes on this seat, binds once it is full.
        if let Some(project_cap) = placement.seat_caps.get(&self.account.name).copied() {
            let project_lanes = project_seat_lanes(
                &self.config,
                &mv_state::tasks::sweep_tasks_checked(&self.project_root)
                    .map_err(|error| RunnerError::Refused(error.to_string()))?,
            )
            .get(&self.account.name)
            .copied()
            .unwrap_or(0);
            (seat.cap, seat.open_count) = engine_dispatch::bind_project_seat_cap(
                seat.cap,
                seat.open_count,
                Some(project_cap),
                project_lanes,
            );
        }
        let cap = quota.effective_cap(&self.account.pool, seat.cap);
        let open_now = seat.open_count;
        let admission_grant_rules = match &grant_decision {
            engine_dispatch::GrantCapacityDecision::Granted { grant_id, .. }
                if grant_state
                    .active
                    .get(grant_id)
                    .and_then(|g| g.role.as_deref())
                    == Some(self.role.config_key()) =>
            {
                Some(selector::GrantSelectorRules {
                    required_seats: None,
                    bypass_roles_allowed_any_seat: false,
                    bypass_roles_allowed_seats: std::collections::BTreeSet::from([self
                        .account
                        .name
                        .clone()]),
                })
            }
            _ => None,
        };
        let floors = selector::QuotaFloors {
            reviewer_min_quota_percent: if self.role == Role::Critic {
                Some(self.config.review_policy.min_quota_percent as f64)
            } else {
                None
            },
            fleet_min_quota_percent: Some(self.config.dispatch_min_quota_percent as f64),
        };
        let select_params = selector::SelectParams {
            role: self.role.config_key(),
            reviewer_role: Role::Critic.config_key(),
            nexus_role: Role::Nexus.config_key(),
            exclude_vendors: &[],
            task_len_chars: self.task_text.chars().count(),
            floors,
            policy: selector::FallbackPolicy::Degrade,
            task_id: &self.task_id_base,
            trial_token: self.trial.as_ref().map(|(_, token)| token.as_str()),
            project: &self.project_name,
        };
        let breaker = real_breaker(&self.config_dir).persisting();
        if let Err(skip) = selector::check_seat_with_quota_and_grants(
            &seat,
            &select_params,
            &breaker,
            Instant::now(),
            Some(&quota),
            admission_grant_rules.as_ref(),
        ) {
            if skip.cause == selector::Cause::AtCapacity {
                if let (Some(open_now), Some(cap)) = (open_now, cap) {
                    self.admission_seat_full = Some((open_now, cap));
                    let pin = self.pinned_seat.as_ref().map_or_else(String::new, |_| {
                        format!(
                            "; project {:?} is pinned to this seat and never falls back to \
                             another",
                            self.project_name
                        )
                    });
                    return Err(RunnerError::Refused(format!(
                        "seat {:?} is now at its open-agent cap ({open_now}/{cap} open){pin}",
                        self.account.name
                    )));
                }
            }
            self.admission_seat_draining = skip.cause == selector::Cause::Draining;
            return Err(RunnerError::Refused(format!(
                "seat {:?} cannot be admitted: {}",
                self.account.name, skip.reason
            )));
        }
        if cap.is_some() && open_now.is_none() {
            warn_unknown_seat_count(listing.as_ref().err().copied());
        }
        self.admitted_grant_id = match grant_decision {
            engine_dispatch::GrantCapacityDecision::Granted { grant_id, .. } => Some(grant_id),
            engine_dispatch::GrantCapacityDecision::Ordinary => None,
        };
        Ok(())
    }

    fn hub_root(&self) -> Result<Option<PathBuf>, String> {
        runner::configured_hub_root(&self.config)
    }

    fn lane_env_file(&self) -> Option<&Path> {
        self.lane_env_snapshot.as_ref().map(LaneEnvSnapshot::path)
    }

    fn reader_sandbox(&self) -> Option<&Path> {
        self.config
            .placement(&self.project_name)
            .reader_sandbox
            .then_some(Path::new(runner::SANDBOX_EXEC_PATH))
    }

    fn release_lane_env(&mut self) {
        self.lane_env_snapshot = None;
    }

    /// Allocate/verify the lane (a fresh worktree for a writer, the shared
    /// checkout for a reader), mint the agent name, and render the brief —
    /// everything [`PreparedLaunch`] carries. Runs under both locks.
    fn prepare(&mut self) -> Result<PreparedLaunch, RunnerError> {
        self.unrecorded_scaffold.clear();
        self.snapshot_lane_env()?;
        self.isolated = self.write_scope != "none";
        let cwd = if self.isolated {
            let worktrees = mv_state::worktrees::Worktrees::new(&self.project_root)
                .map_err(|e| RunnerError::Refused(format!("worktree: {e}")))?;

            // Critic finding 5: `task_id` is a pure hash of (project, role,
            // task text, UTC date), so a second `--yes` dispatch of
            // identical material on the same day mints the exact same id —
            // and would otherwise fail outright on the owner branch
            // `create` already refused once before. Rebind to the next
            // free numeric suffix instead, under the project lock this
            // runs inside (`runner::dispatch` holds it through `prepare`),
            // the same way `unique_agent_name` already rebinds a colliding
            // agent name. `--into` reuses an *existing* lane's branch, but
            // the new id still collides with a previous failed-to-start of
            // the same material (card `20261205-b-7bc954`), so it rebinds
            // too — against leftovers, not against the adopted branch.
            //
            // Authoritative re-check, not the only one: `recheck_admission`
            // (finding 5's remainder, card `20261105-b-28cb36`) already ran
            // this same [`Self::collision_rebind`] under the fleet lock
            // alone, before any project lock existed, so it could settle a
            // live predecessor first. Rebinding again here, from the
            // original `task_id_base` and under the project lock this
            // `prepare` call actually runs inside, is what makes that
            // earlier rebind safe to trust — idempotent in the common case,
            // a fresh answer if the candidate was claimed in between.
            self.task_id = self.collision_rebind(&self.task_id_base)?;
            self.claimed_task = self
                .task_id_unused(&self.task_id)
                .then(|| self.task_id.clone());

            // Critic finding 1 / card 20261102-b-0a4062: `--into` continues
            // this task in an already-existing writer's lane (its worktree,
            // its branch, its uncommitted work) instead of always carving a
            // fresh one from HEAD. `Engine::dispatch` already refused this
            // for a reader before this store was even built, so reaching
            // here with `into: Some(_)` means a writer asked to adopt.
            // `Worktrees::adopt` is the same check `multiverse worktrees
            // prune` already trusts to judge a lane reusable: registered,
            // not live, no occupant task still unsettled.
            //
            // `AlreadyCheckedLaneObserver`, not `HerdrLaneObserver`: this
            // call runs under the project lock `runner::start_dispatch`
            // holds through `prepare`, and `HerdrLaneObserver::check` is a
            // Herdr round trip — `recheck_admission` already made that
            // exact call, for real, before any project lock existed (card
            // `20261115-b-078277`). This second `adopt` call still
            // re-verifies every local condition it checks (registered,
            // terminal statuses, process cwd) and fails closed if one
            // changed; it only skips re-asking Herdr.
            let lane = match &self.into {
                Some(into) => {
                    let mut observer = AlreadyCheckedLaneObserver;
                    worktrees
                        .adopt(into, &mut observer)
                        .map_err(|e| RunnerError::Refused(format!("--into {into:?}: {e}")))?
                }
                None => worktrees
                    .create(&self.task_id, "HEAD")
                    .map_err(|e| RunnerError::Refused(format!("worktree create: {e}")))?,
            };
            if self.into.is_none() {
                // `Worktrees::create` also writes this self-ignoring marker.
                // Match its generated bytes, never a snapshot of whatever
                // a checkout hook may have left there.
                self.unrecorded_scaffold.insert(
                    PathBuf::from(LANE_STATE_MARKER),
                    LANE_STATE_MARKER_BYTES.to_vec(),
                );
            }
            self.branch = lane.branch;
            lane.path
        } else {
            // Critic finding 5, reader side: the collision is an
            // already-occupied task directory in the shared checkout
            // rather than a git branch. Same authoritative-re-check
            // relationship with `recheck_admission`'s early rebind as the
            // isolated branch above.
            self.task_id = self.collision_rebind(&self.task_id_base)?;
            self.claimed_task = self
                .task_id_unused(&self.task_id)
                .then(|| self.task_id.clone());
            self.project_root.clone()
        };

        // Writers receive copies inside their lane, outside the task directory
        // that `write_brief` requires to be freshly created. Readers instead
        // get absolute read-in-place pointers from `build_brief`.
        let context = if self.inputs.is_empty() || !self.isolated {
            Vec::new()
        } else {
            let invocation_cwd = std::env::current_dir().map_err(|e| {
                RunnerError::Refused(format!("could not read the current directory: {e}"))
            })?;
            let inputs_dir = cwd.join(".multiverse").join("inputs").join(&self.task_id);
            std::fs::create_dir_all(&inputs_dir)
                .map_err(|e| RunnerError::Refused(format!("--input: {e}")))?;
            std::fs::set_permissions(&inputs_dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| RunnerError::Refused(format!("--input: {e}")))?;
            let mut seen = HashSet::new();
            let mut context = Vec::with_capacity(self.inputs.len());
            for raw in &self.inputs {
                let source = resolve_user_path(raw, &invocation_cwd)
                    .map_err(|e| RunnerError::Refused(format!("--input {raw:?}: {e}")))?;
                let basename = source
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| {
                        RunnerError::Refused(format!("--input {raw:?} has no usable file name"))
                    })?
                    .to_string();
                if !seen.insert(basename.clone()) {
                    return Err(RunnerError::Refused(format!(
                        "--input {raw:?}: another --input already uses the basename {basename:?}"
                    )));
                }
                let expected = std::fs::read(&source)
                    .map_err(|e| RunnerError::Refused(format!("--input {raw:?}: {e}")))?;
                let destination = inputs_dir.join(&basename);
                let fresh = matches!(destination.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
                std::fs::copy(&source, &destination)
                    .map_err(|e| RunnerError::Refused(format!("--input {raw:?}: {e}")))?;
                let relative = format!(".multiverse/inputs/{}/{basename}", self.task_id);
                if fresh {
                    self.unrecorded_scaffold
                        .insert(PathBuf::from(&relative), expected);
                }
                context.push(relative);
            }
            context
        };

        let config_dir_value = self.account.config_dir.value().ok_or_else(|| {
            RunnerError::Refused(format!(
                "account {:?} has an unresolved config_dir placeholder",
                self.account.name
            ))
        })?;
        // Card 20261110-b-f29855: a dispatched pane otherwise inherits only
        // the seat's own auth-dir var, so its own `multiverse` falls back to
        // the default `~/.config/multiverse/config.toml`/state dir — a
        // different fleet than the one that actually planned this dispatch
        // whenever `--config`/`$MULTIVERSE_CONFIG`/`$MULTIVERSE_STATE_DIR`
        // pointed elsewhere. Both are already fully resolved, absolute paths
        // this process itself read (`RealEngine::resolve`'s `load_config`
        // and `config_state_dir_from_env`), never a default invented here.
        let environment = vec![
            (
                self.account.config_dir_var.clone(),
                config_dir_value.to_string(),
            ),
            (
                "MULTIVERSE_CONFIG".to_string(),
                self.config.source_path.display().to_string(),
            ),
            (
                "MULTIVERSE_STATE_DIR".to_string(),
                self.config_dir.display().to_string(),
            ),
        ];
        let command = launch_command(&self.account);
        let clear_auth = if command.is_some() {
            Vec::new()
        } else {
            AUTH_VARS_TO_CLEAR.iter().map(|s| s.to_string()).collect()
        };
        let mut native_args = argv::native_args(
            &self.model,
            &self.account.kind,
            self.effort.as_deref(),
            &cwd,
        );
        // Card 20261105-b-50b425: every dispatched claude seat — an
        // ordinary dispatch's own `new()` and a council seat's `for_seat()`
        // alike, since both share this one `prepare` — gets the same
        // trust/permission shape Python's `Card.agent_args` always attaches
        // to a claude harness (`--permission-mode bypassPermissions` plus
        // the Oracle's `--disallowedTools` rules). Before this, only a
        // claude-kind orchestrator launch (`mv_engine::trust::
        // claude_orchestrator_launch`, wired into `commands::start`) ever
        // carried any of this; a dispatched specialist's launch args
        // stopped at `--model`/`--effort`.
        if self.account.kind == "claude" {
            // `resolve_home_dir` (not `mv_config::load::home_dir_from_env`'s
            // `/` fallback): the result below anchors every deny-list rule
            // `claude_specialist_launch_args` builds (`~/.ssh/**`,
            // `~/.gitconfig`, ...), so an unresolved home must refuse the
            // launch rather than silently protect `/.ssh/**` instead of the
            // real one (card `20261106-reviewer-abf805`'s finding).
            let home = mv_config::load::resolve_home_dir().ok_or_else(|| {
                RunnerError::Refused(
                    "cannot resolve a home directory for the claude seat (no $HOME and no \
                     passwd entry for the current user) — refusing rather than writing \
                     deny-list rules anchored at /"
                        .to_string(),
                )
            })?;
            let directives_root = mv_engine::directives::directives_root(&self.config_dir);
            native_args.extend(mv_engine::trust::claude_specialist_launch_args(
                Path::new(config_dir_value),
                &home,
                &directives_root,
                &self.write_scope,
                &self.project_root,
            ));
        } else if self.account.kind == "grok" {
            // Card 20261220-b-cad1b8: a dispatched grok seat gets the
            // Oracle's never list (and the reader denies for a reader) as
            // repeated `--deny` rules, through the same `native_args` both
            // launch routes already quote. Same home refusal as above.
            let home = mv_config::load::resolve_home_dir().ok_or_else(|| {
                RunnerError::Refused(
                    "cannot resolve a home directory for the grok seat (no $HOME and no \
                     passwd entry for the current user) — refusing rather than writing \
                     deny-list rules anchored at /"
                        .to_string(),
                )
            })?;
            native_args.extend(mv_engine::trust::grok_specialist_launch_args(
                &home,
                &self.write_scope,
                &self.project_root,
            ));
        }
        // Task 20261225-builder-ee8c65: critics and scouts run read-only
        // commands without a prompt, and are denied the forms of them that
        // write. Empty for every other role and vendor.
        native_args.extend(mv_engine::trust::read_only_launch_args(
            &self.account.kind,
            self.role,
            &self.project_root,
        ));
        let short = self
            .config
            .projects
            .get(&self.project_name)
            .and_then(|p| p.short.as_deref())
            .unwrap_or("");
        let agent_name = runner::naming::agent_name(
            &self.project_name,
            role_short(self.role),
            None,
            &self.account.short,
            short,
        )?;

        // A drained queue ticket launches the brief frozen at enqueue
        // (card `20261208-b-b9ced6`), never a re-rendered one.
        let brief = match &self.frozen_brief {
            Some(frozen) => frozen.clone(),
            None => self
                .build_brief(&cwd, context, self.role.display_name())?
                .render(),
        };
        // Card 20261219-b-888291: cited task results are resolved here, at
        // actual launch — a queued ticket's frozen brief and an `--into`
        // round included — under the project lock, after the task id is
        // final. `record_dispatch` writes the copies.
        let (brief, cited) = self.with_cited_results(brief);
        self.cited = cited;

        Ok(PreparedLaunch {
            project_root: self.project_root.clone(),
            cwd,
            task_id: self.task_id.clone(),
            agent_name,
            role: self.role.config_key().to_string(),
            kind: self.account.kind.clone(),
            model: self.model.clone(),
            seat: self.account.name.clone(),
            brief,
            native_args,
            environment,
            clear_auth,
            command,
        })
    }

    fn unique_agent_name(
        &self,
        _base: &str,
        taken: &HashSet<String>,
    ) -> Result<String, RunnerError> {
        let short = self
            .config
            .projects
            .get(&self.project_name)
            .and_then(|p| p.short.as_deref())
            .unwrap_or("");
        runner::naming::unique_agent_name(
            &self.project_name,
            role_short(self.role),
            &self.account.short,
            short,
            taken,
        )
    }

    /// This project's dispatches with no `event=started` and no outcome
    /// yet. Their agents start outside the fleet lock, so the live
    /// `agent list` the runner adds to this set may not show them. One
    /// project is enough: every name carries its project's short name.
    /// A dispatch that died before it started keeps its name reserved
    /// until its outcome is recorded; the next one takes a numbered name.
    fn unfinished_agent_names(&mut self) -> Result<HashSet<String>, RunnerError> {
        let tasks = mv_state::tasks::sweep_tasks_checked(&self.project_root)
            .map_err(|error| RunnerError::Refused(error.to_string()))?;
        Ok(tasks
            .into_iter()
            .filter(|task| {
                !task.recorded && task.file_status.is_none() && task.started_at.is_none()
            })
            .filter_map(|task| task.agent)
            .collect())
    }

    /// `role=` is this task's own current name (task `20261102-fixer-e1e2c3`:
    /// new dispatches are new records and use the new role names; a
    /// history reader like `commands::tasks`/`mv_state::tasks` still
    /// accepts a retired name from a routing log written before this).
    ///
    /// Critic finding 9: `title=` (JSON-escaped, immediately before
    /// `branch=`) used to be dropped entirely, so `--title` never reached
    /// the log or the board.
    fn record_dispatch(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError> {
        // Card 20261219-b-888291: `write_brief` has just created the task
        // directory, fresh; the cited copies the brief lists land in it
        // before anything is logged or any agent exists.
        let relative_task = PathBuf::from(".multiverse/tasks").join(&launch.task_id);
        self.unrecorded_scaffold.insert(
            relative_task.join("brief.md"),
            launch.brief.as_bytes().to_vec(),
        );
        let task_dir = launch.cwd.join(&relative_task);
        let launch_id = mv_state::tasks::read_launch_id(&task_dir);
        if let Some(id) = &launch_id {
            self.unrecorded_scaffold.insert(
                relative_task.join(mv_state::tasks::LAUNCH_ID_FILE),
                id.as_bytes().to_vec(),
            );
        }
        write_cited_copies(&task_dir, &self.cited)
            .map_err(|e| RunnerError::Refused(format!("cited task results: {e}")))?;
        for entry in &self.cited {
            if let CitedOutcome::Copied { bytes, .. } = &entry.outcome {
                self.unrecorded_scaffold.insert(
                    relative_task.join("cited").join(entry.copy_name()),
                    bytes.clone(),
                );
            }
        }
        let when = mv_core::time::now_stamp();
        let mut line = format!(
            "{when}\tevent=dispatch\ttask={task}\tproject={project}\trole={role}\taccount={account}\t\
             pool={pool}\toutcome={outcome}\treason={reason}\tagent={agent}",
            task = self.task_id,
            project = self.project_name,
            role = self.role.config_key(),
            account = self.account.name,
            pool = self.account.pool,
            outcome = self.outcome,
            reason = self.reason,
            agent = launch.agent_name,
        );
        if let Some(title) = &self.title {
            line.push_str(&format!("\ttitle={}", json_quote(title)));
        }
        line.push_str(&format!("\tbranch={}", self.branch));
        if self.single_vendor_review {
            line.push_str("\tsingle_vendor_review=true");
        }
        if self.borrowed_critic {
            line.push_str("\tborrowed_critic=true");
        }
        if let Some(id) = &launch_id {
            line.push_str(&format!("\tlaunch_id={id}"));
        }
        if let Some(retry) = &self.retry {
            line.push_str(&format!(
                "\tretry_of={}\tretry_reason={}",
                retry.of,
                json_quote(&retry.reason)
            ));
        }
        if let Some(grant_id) = self.admitted_grant_id.clone() {
            // Re-verify fleet halt right before consuming the reservation so a
            // halt written during `prepare` never burns a lane.
            self.check_halt_before_pane_creation()?;
            let role_key = self.role.config_key();
            let seat_name = self.account.name.as_str();
            let project_name = self.project_name.as_str();
            let requires_role_bypass = self.seat_requires_role_bypass();
            let now_unix = unix_now();
            mv_state::grant_store::with_locked(&self.config_dir, |grants| {
                let grant = grants
                    .snapshot()
                    .active
                    .get(&grant_id)
                    .filter(|g| g.is_active(now_unix))
                    .ok_or_else(|| {
                        mv_state::grant_store::StoreError::Invalid(format!(
                            "operator grant {grant_id:?} is no longer active at dispatch commit"
                        ))
                    })?;
                if requires_role_bypass && grant.role.as_deref() != Some(role_key) {
                    return Err(mv_state::grant_store::StoreError::Invalid(format!(
                        "operator grant {grant_id:?} does not explicitly authorize role {role_key:?}"
                    )));
                }
                if grants
                    .consume(
                        &grant_id,
                        project_name,
                        Some(seat_name),
                        Some(role_key),
                        now_unix,
                    )
                    .is_none()
                {
                    return Err(mv_state::grant_store::StoreError::Invalid(format!(
                        "operator grant {grant_id:?} could not be consumed for \
                         {project_name}/{role_key}/{seat_name}"
                    )));
                }
                // Acquires the project lock while the fleet lock is already
                // held (fleet -> project lock order). If the routing-log write
                // fails, returning `Err` rolls back the in-memory consume so
                // `grant-state.json` is never written.
                self.append_routing(&line)
                    .map_err(|err| mv_state::grant_store::StoreError::Invalid(err.to_string()))?;
                Ok(())
            })
            .map_err(|err| RunnerError::Refused(format!("grant consumption: {err}")))?;
            self.admitted_grant_id = None;
            self.announce_retry();
            return Ok(());
        }
        self.append_routing(&line)?;
        self.announce_retry();
        Ok(())
    }

    fn check_halt_before_pane_creation(&mut self) -> Result<(), RunnerError> {
        if let Some(reason) =
            mv_state::halt::project_halt_refusal(&self.config_dir, &self.project_name)
        {
            return Err(RunnerError::Refused(reason));
        }

        // Python's `DispatchRunner.dispatch` (`runner.py`) never reads the
        // fleet halt at all — both of its halt checks live in `cli.py`'s
        // `dispatch`-specific `cmd_dispatch`/`_run_dispatch`, which
        // `council.py` never calls on its way to the same shared runner
        // (`council.py:637`: `DispatchRunner().dispatch(...)` directly). A
        // council seat refusing here (conformance seed 50003) is this
        // check applying a dispatch-only rule to a command Python never
        // gates on halt at all.
        if self.role == Role::Council {
            return Ok(());
        }
        let halt = RealHalt {
            state_dir: &self.config_dir,
        };
        engine_dispatch::check_halt_before_pane_creation(&halt, self.force)
            .map_err(|e| RunnerError::Refused(e.to_string()))
    }

    /// `event=pane` — the durable record `DispatchStore::record_pane`'s own
    /// doc comment calls for, appended the instant the pane exists so a
    /// kill before `event=started` still leaves the pane known.
    fn record_pane(&mut self, launch: &PreparedLaunch, pane: &str) -> Result<(), RunnerError> {
        let when = mv_core::time::now_stamp();
        let line = format!("{when}\tevent=pane\ttask={}\tpane={pane}", launch.task_id);
        self.append_routing(&line)
    }

    fn record_started(
        &mut self,
        launch: &PreparedLaunch,
        pane: &str,
        started_at: SystemTime,
    ) -> Result<(), RunnerError> {
        let when = mv_core::time::format_seconds_utc(time::OffsetDateTime::from(started_at));
        let line = format!(
            "{when}\tevent=started\ttask={}\tpane={pane}",
            launch.task_id
        );
        self.append_routing(&line)
    }

    /// `state=lane-setup-failed` (critic finding 8), not the generic
    /// `failed-to-start`, when [`setup_lane`](DispatchStore::setup_lane)
    /// is what actually failed — it runs after the agent has already
    /// started, so conflating the two states would read as a start/prompt
    /// miss in the log when the agent in fact came up fine and only the
    /// configured setup command failed.
    ///
    /// Overrides [`record_failed_to_start_reason`](DispatchStore::record_failed_to_start_reason)
    /// directly, rather than the plain [`record_failed_to_start`](DispatchStore::record_failed_to_start)
    /// that default delegates to, so the already-classified `reason` (card
    /// `20261115-b-dbfd1d`) reaches the real routing.log instead of being
    /// dropped by that default.
    fn record_failed_to_start_reason(
        &mut self,
        launch: &PreparedLaunch,
        pane: &str,
        reason: &str,
    ) -> Result<(), RunnerError> {
        let when = mv_core::time::now_stamp();
        let state = if self.lane_setup_failed {
            "lane-setup-failed"
        } else {
            "failed-to-start"
        };
        let mut line = format!(
            "{when}\tevent=result\ttask={}\tstatus=failed\tstate={state}\trevisions=0",
            launch.task_id
        );
        if !pane.is_empty() {
            line.push_str(&format!("\tpane={pane}"));
        }
        line.push_str(&format!("\treason={reason}"));
        self.append_routing(&line)
    }

    /// Trip this dispatch's own seat's pool breaker on a settled/failed
    /// pane's vendor-exhaustion verdict — the production wiring
    /// `DispatchStore::trip_breaker`'s own doc comment calls for.
    /// `self.account` is the exact seat `RealDispatchStore::new`/`for_seat`
    /// resolved this dispatch onto, so its `pool`/`vendor` are used rather
    /// than anything re-derived from `launch`. `breaker::trip` derives its
    /// own cooldown from `verdict.kind`, or takes the vendor's stated
    /// `verdict.reset_at` within that bound, and writes `pane_text` as evidence
    /// under `self.project_root` itself; a failure here (including the
    /// vendor `"local"` refusal, which `limits::classify` never produces a
    /// verdict for in the first place) is surfaced as an `Err` for the
    /// caller to warn on, never a panic.
    fn trip_breaker(
        &mut self,
        launch: &PreparedLaunch,
        verdict: &limits::Verdict,
        pane_text: &str,
        now: time::OffsetDateTime,
    ) -> Result<bool, RunnerError> {
        breaker::trip(
            &self.config_dir,
            &self.account.pool,
            now,
            breaker::TripRequest {
                vendor: &self.account.vendor,
                kind: verdict.kind,
                rule: &verdict.rule,
                caller: "dispatch",
                evidence_path: None,
                pane_text: Some(pane_text),
                project_root: Some(&self.project_root),
                task_id: Some(&launch.task_id),
                manual: false,
                reset_at: verdict.reset_at,
            },
        )
        .map_err(|e| RunnerError::Refused(format!("trip breaker: {e}")))?;
        Ok(true)
    }

    /// Runs `[projects.<name>].lane_setup` for a writer lane only — Python
    /// never runs lane setup in the shared checkout a reader uses, since
    /// it exists to prepare a *fresh* worktree. Synchronous, POSIX `sh`,
    /// per `AGENTS.md`, and bounded by [`LANE_SETUP_TIMEOUT`] (critic
    /// finding 8); see [`run_lane_setup`]. The combined, redacted output
    /// always lands in `lane-setup.log` beside the brief — even on a
    /// timeout kill — for the same reason a failed dispatch's pane stays
    /// open: evidence of what went wrong, with credentials scrubbed before
    /// they ever touch disk.
    fn setup_lane(&mut self, launch: &PreparedLaunch) -> Result<(), RunnerError> {
        if !self.isolated {
            return Ok(());
        }
        let Some(command) = self.lane_setup.clone().filter(|c| !c.trim().is_empty()) else {
            return Ok(());
        };
        let run = match run_lane_setup(&command, &launch.cwd, LANE_SETUP_TIMEOUT) {
            Ok(run) => run,
            Err(_) if self.signal_hold.as_ref().is_some_and(SignalHold::is_set) => {
                return Err(RunnerError::Interrupted)
            }
            Err(e) => {
                self.lane_setup_failed = true;
                return Err(RunnerError::Refused(format!("lane_setup: {e}")));
            }
        };
        let mut log = redact_text(&String::from_utf8_lossy(&run.stdout)).into_bytes();
        log.push(b'\n');
        log.extend_from_slice(redact_text(&String::from_utf8_lossy(&run.stderr)).as_bytes());
        let log_path = self.task_dir(&launch.cwd).join("lane-setup.log");
        let _ = std::fs::write(&log_path, log);

        let Some(status) = run.status else {
            self.lane_setup_failed = true;
            return Err(RunnerError::Refused(format!(
                "lane_setup did not finish within {LANE_SETUP_TIMEOUT:?}; see {}",
                log_path.display()
            )));
        };
        if !status.success() {
            self.lane_setup_failed = true;
            return Err(RunnerError::Refused(format!(
                "lane_setup exited {:?}; see {}",
                status.code(),
                log_path.display()
            )));
        }
        Ok(())
    }

    /// Releases the exact half-open trial `RealEngine::resolve`'s
    /// selection claimed on this dispatch's behalf (card
    /// `20261102-b-02df4c`), if any — `self.trial` is only `Some` when
    /// `Selection::trial_token` actually came back set, i.e. the chosen
    /// seat's pool was half-open and this dispatch is the one holding the
    /// trial. Best effort, like every other cleanup step here: a storage
    /// failure must not replace the dispatch error that caused this to run
    /// (`runner::dispatch`'s own `store.warn` path surfaces it instead).
    fn release_trial(&mut self) -> Result<(), RunnerError> {
        let Some((pool, token)) = &self.trial else {
            return Ok(());
        };
        breaker::release_trial(&self.config_dir, pool, &self.task_id, token)
            .map_err(|e| RunnerError::Refused(format!("release trial: {e}")))?;
        Ok(())
    }

    fn hold_interrupts(&mut self) -> runner::Interrupt {
        match SignalHold::acquire() {
            Ok(hold) => {
                let interrupt = hold.interrupt();
                self.signal_hold = Some(hold);
                interrupt
            }
            Err(error) => {
                self.warn(&format!(
                    "an interrupted dispatch will not clean up: {error}"
                ));
                runner::Interrupt::default()
            }
        }
    }

    fn release_interrupts(&mut self) {
        self.signal_hold = None;
    }

    /// Not `eprintln!`, which panics when stderr is gone. After the SIGHUP
    /// of a closed terminal it is, and cleanup still has work to do.
    fn warn(&mut self, message: &str) {
        let _ = writeln!(std::io::stderr(), "warning: {message}");
    }

    fn start_screen_wait(&self) -> Duration {
        Duration::from_secs(self.config.start_screen_wait_seconds.into())
    }
}

/// What one `lane_setup` command did: its exit status, or `None` when it
/// outlived its timeout and was killed, plus the output read either way.
struct LaneSetupRun {
    status: Option<ExitStatus>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run `command` with POSIX `sh` in `cwd` for at most `timeout`: a poll loop
/// over `Child::try_wait`, with stdout/stderr drained concurrently on their
/// own threads so a chatty command cannot deadlock on a full pipe while this
/// thread is only polling for exit.
///
/// The command leads its own process group, so a timeout ends everything it
/// started and not just the shell. A process the command deliberately left
/// running after exiting in time is not signalled; it only stops being
/// waited for once [`LANE_SETUP_DRAIN_GRACE`] is spent.
///
/// That group is not the terminal's foreground group, so a Ctrl-C reaches
/// only this process. A signal that arrives while the command runs is passed
/// on to the group and ends it; the run is then an `Interrupted` error, and
/// the signal ends this process once the dispatch has cleaned up and drops
/// the last [`SignalHold`].
fn run_lane_setup(command: &str, cwd: &Path, timeout: Duration) -> std::io::Result<LaneSetupRun> {
    let signals = SignalHold::acquire()?;
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let stdout = LaneSetupPipe::drain(child.stdout.take().expect("piped stdout"));
    let stderr = LaneSetupPipe::drain(child.stderr.take().expect("piped stderr"));

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                terminate_lane_setup(&mut child, Signal::TERM);
                return Err(e);
            }
        }
        if let Some(signal) = signals.pending() {
            terminate_lane_setup(&mut child, signal);
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        if start.elapsed() >= timeout {
            terminate_lane_setup(&mut child, Signal::TERM);
            break None;
        }
        thread::sleep(Duration::from_millis(100));
    };
    drop(signals);

    let deadline = Instant::now() + LANE_SETUP_DRAIN_GRACE;
    Ok(LaneSetupRun {
        status,
        stdout: stdout.finish(deadline),
        stderr: stderr.finish(deadline),
    })
}

/// Keeps SIGHUP, SIGINT and SIGTERM from ending this process while it is
/// held, following the flag pattern of `heavy`'s `SignalFlags`. When the last
/// hold is dropped, the signals get their default action back, and one that
/// arrived meanwhile ends the process as it would have without a handler.
///
/// Holds are counted per process, because they overlap: `lane_setup` runs
/// inside its dispatch's hold, and a council reserves several seats before it
/// prompts the first. A signal stays pending for all of them, so each cleans
/// up its own pane before the last one lets the process end.
struct SignalHold {
    pending: Arc<AtomicUsize>,
}

/// The handlers behind every [`SignalHold`], registered on first use and for
/// the life of the process: `signal-hook` leaves a signal ignored once its
/// handlers are unregistered, so the default action has to be a handler too,
/// switched off while anything holds.
struct HeldSignals {
    holds: usize,
    default_action: Arc<AtomicBool>,
    /// The number of the last signal that arrived during a hold, or 0.
    pending: Arc<AtomicUsize>,
}

static HELD_SIGNALS: Mutex<Option<HeldSignals>> = Mutex::new(None);

impl HeldSignals {
    fn register() -> std::io::Result<Self> {
        let default_action = Arc::new(AtomicBool::new(true));
        let pending = Arc::new(AtomicUsize::new(0));
        for signal in [SIGHUP, SIGINT, SIGTERM] {
            if starts_ignored(signal) {
                continue;
            }
            // In this order: a signal that takes its default action ends the
            // process before it could be marked pending.
            signal_hook::flag::register_conditional_default(signal, Arc::clone(&default_action))?;
            signal_hook::flag::register_usize(signal, Arc::clone(&pending), signal as usize)?;
        }
        Ok(Self {
            holds: 0,
            default_action,
            pending,
        })
    }
}

/// Whether this process was started with `signal` ignored, as `nohup` does
/// with SIGHUP and a shell without job control does with SIGINT for a
/// background command. Such a signal must stay ignored, and a handler would
/// end that. Reading the disposition needs `unsafe`, which this workspace
/// forbids, so ask a child: it inherits an ignored signal and survives
/// sending itself one.
fn starts_ignored(signal: i32) -> bool {
    std::process::Command::new("/bin/sh")
        .args(["-c", &format!("kill -{signal} $$")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

impl SignalHold {
    fn acquire() -> std::io::Result<Self> {
        let mut held = HELD_SIGNALS.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            *held = Some(HeldSignals::register()?);
        }
        let signals = held.as_mut().expect("registered above");
        signals.holds += 1;
        signals.default_action.store(false, Ordering::SeqCst);
        Ok(Self {
            pending: Arc::clone(&signals.pending),
        })
    }

    fn interrupt(&self) -> runner::Interrupt {
        runner::Interrupt::new(Arc::clone(&self.pending))
    }

    fn is_set(&self) -> bool {
        self.pending().is_some()
    }

    /// The signal that arrived, if any. It stays pending.
    fn pending(&self) -> Option<Signal> {
        pending_signal(&self.pending)
    }
}

fn pending_signal(pending: &AtomicUsize) -> Option<Signal> {
    match i32::try_from(pending.load(Ordering::SeqCst)) {
        Ok(SIGHUP) => Some(Signal::HUP),
        Ok(SIGINT) => Some(Signal::INT),
        Ok(SIGTERM) => Some(Signal::TERM),
        _ => None,
    }
}

impl Drop for SignalHold {
    /// The default action comes back before the last look at `pending`, so a
    /// signal that arrives in between still ends this process.
    fn drop(&mut self) {
        let mut held = HELD_SIGNALS.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(signals) = held.as_mut() else {
            return;
        };
        signals.holds -= 1;
        if signals.holds > 0 {
            return;
        }
        signals.default_action.store(true, Ordering::SeqCst);
        if let Some(signal) = pending_signal(&signals.pending) {
            die_by_signal(signal);
        }
    }
}

/// End this process by `signal`'s default action, so whoever waits on it sees
/// the same wait status as for a process that never handled the signal.
fn die_by_signal(signal: Signal) -> ! {
    let _ = signal_hook::low_level::emulate_default_handler(signal.as_raw());
    std::process::exit(128 + signal.as_raw())
}

/// Send `first`, then KILL, to the process group `child` leads, and reap
/// `child`. The child is not reaped before the KILL: its pid is what keeps
/// the group id from being reused while descendants are still cleaning up.
fn terminate_lane_setup(child: &mut Child, first: Signal) {
    if let Ok(group) = mv_core::proc::own_group_leader_pid(child.id()) {
        let _ = kill_process_group(group, first);
        let deadline = Instant::now() + LANE_SETUP_KILL_GRACE;
        while Instant::now() < deadline && test_kill_process_group(group) != Err(Errno::SRCH) {
            thread::sleep(LANE_SETUP_GRACE_POLL);
        }
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// One output pipe of a `lane_setup` command, read on its own thread into a
/// buffer the caller can take without waiting for the pipe to close.
struct LaneSetupPipe {
    /// `None` once [`finish`](LaneSetupPipe::finish) has taken the output.
    /// The thread then keeps reading but discards, so a process still
    /// holding the pipe neither blocks on it nor grows this buffer.
    output: Arc<Mutex<Option<Vec<u8>>>>,
    reader: thread::JoinHandle<()>,
}

impl LaneSetupPipe {
    fn drain(mut pipe: impl Read + Send + 'static) -> Self {
        let output = Arc::new(Mutex::new(Some(Vec::new())));
        let sink = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                let read = match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(output) = output.as_mut() {
                    output.extend_from_slice(&chunk[..read]);
                }
            }
        });
        Self { output, reader }
    }

    /// The output read by the time the pipe closes or `deadline` passes,
    /// whichever is first.
    fn finish(self, deadline: Instant) -> Vec<u8> {
        while !self.reader.is_finished() && Instant::now() < deadline {
            thread::sleep(LANE_SETUP_GRACE_POLL);
        }
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        output.take().unwrap_or_default()
    }
}

/// The `dispatch` subcommand's entry point from `commands::run`'s routing
/// table: binds [`run`] to the real [`RealEngine`] and stdout.
pub fn run_default(args: &ArgMatches) -> Result<(), Failure> {
    run(args, &RealEngine, &mut std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;
    use engine_dispatch::HaltQuery;
    use mv_engine::queue::DrainHost as _;

    struct Fake {
        plan: Result<Plan, EngineError>,
        dispatch: Result<Plan, EngineError>,
    }

    impl Engine for Fake {
        fn plan(&self, _request: &Request) -> Result<Plan, EngineError> {
            self.plan.clone()
        }

        fn dispatch(&self, _request: &Request, _plan: Plan) -> Result<Plan, EngineError> {
            self.dispatch.clone()
        }
    }

    fn plan() -> Plan {
        Plan {
            role: "builder".into(),
            seat: "claude".into(),
            task_id: "20261102-builder-abc123".into(),
            dry_run_report: "Would dispatch builder on claude (20261102-builder-abc123).\n".into(),
            dry_run_refusal: None,
            pre_dispatch_notes: Vec::new(),
            worktree: None,
            branch: None,
            linked_backlog: Vec::new(),
            backlog_link_failures: Vec::new(),
            harness: "claude".into(),
            model: "claude-test".into(),
            cwd: "/repo".into(),
            agent: "repo-buil-cl".into(),
            pane: "w1:p1".into(),
            status_path: "/repo/.multiverse/tasks/20261102-builder-abc123/status".into(),
            wait_outcome: None,
            grant_state_warned: false,
            waited: 0.0,
            refreshed_usage_providers: false,
        }
    }

    fn matches(argv: &[&str]) -> clap::ArgMatches {
        let m = crate::args::command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .unwrap();
        m.subcommand_matches("dispatch").unwrap().clone()
    }

    /// Backlog `20261108-b-bdd00b`: every test that can reach
    /// `mv_config::load::config_state_dir_from_env` — directly, through
    /// `RealEngine::resolve`'s `real_breaker`/gauge/seat-state reads, or
    /// through [`RealDispatchStore::trip_breaker`]'s `limits::Verdict`
    /// handling — must hold one of these instead of a bare
    /// `HerdrEnvGuard::unreachable()`. On a dev machine `AGENTS.md`'s own
    /// dispatched-lane env sets `$MULTIVERSE_STATE_DIR`/
    /// `$HERDR_PLUGIN_STATE_DIR`, which `config_state_dir_from_env`
    /// checks before any tempdir default; without this, these tests read
    /// and wrote the live fleet's `breaker-state.json`/`seat-state.json`
    /// (card `20261103-b-a5c59f`'s `trip_breaker` test left a real
    /// `codex:test`/`grok:test` breaker entry behind this way).
    ///
    /// Wraps [`HerdrEnvGuard`] — rather than taking `herdr_env::lock()` a
    /// second time — so a test that also needs `HERDR_BIN_PATH` pointed
    /// at a nonexistent binary gets that for free, and the one lock
    /// acquisition still serializes every env-mutating test in this
    /// binary, state-dir vars included.
    struct StateDirEnvGuard {
        _herdr: HerdrEnvGuard,
        _dir: tempfile::TempDir,
        previous_state_dir: Option<std::ffi::OsString>,
        previous_plugin_state_dir: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    impl StateDirEnvGuard {
        fn new() -> Self {
            Self::from_herdr(HerdrEnvGuard::unreachable())
        }

        fn with_herdr(path: &Path) -> Self {
            Self::from_herdr(HerdrEnvGuard::set(path))
        }

        fn from_herdr(herdr: HerdrEnvGuard) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous_state_dir = std::env::var_os("MULTIVERSE_STATE_DIR");
            let previous_plugin_state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR");
            let previous_config = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_STATE_DIR", dir.path());
            std::env::set_var("HERDR_PLUGIN_STATE_DIR", dir.path());
            std::env::remove_var("MULTIVERSE_CONFIG");
            Self {
                _herdr: herdr,
                _dir: dir,
                previous_state_dir,
                previous_plugin_state_dir,
                previous_config,
            }
        }
    }

    impl Drop for StateDirEnvGuard {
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

    #[test]
    fn capacity_readers_refuse_unreadable_project_history() {
        let root = tempfile::tempdir().unwrap();
        // The capacity reader canonicalizes project roots; on macOS the
        // tempdir sits under the /var -> /private/var symlink.
        let root_path = root.path().canonicalize().unwrap();
        let config = load::load_config_str(
            &format!(
                "[projects.demo]\npath = {:?}\n",
                root_path.to_string_lossy()
            ),
            &root_path.join("config.toml"),
        )
        .unwrap();
        assert_eq!(live_project_open(root.path(), &config, None).unwrap(), 0);
        let log = root_path.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let error = fleet_capacity_snapshot(&config, "demo", None).unwrap_err();
        assert_eq!(error.path, log);
        let refusal = to_engine_error(error.into(), "Scout", "demo");
        let message = match refusal {
            EngineError::Refused(message) => message,
            other => panic!("expected Refused, got {other:?}"),
        };
        assert!(message.contains("demo"), "{message}");
        assert!(message.contains("routing history unreadable"), "{message}");
        assert!(live_project_open(root.path(), &config, None).is_err());
        assert!(project_worker_lanes(root.path()).is_err());
        assert!(fleet_worker_occupancy(&config, None).is_err());
    }

    #[test]
    fn fleet_histories_refuses_an_unavailable_project_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let missing = root.join("unmounted");
        let config = load::load_config_str(
            &format!(
                "[projects.unmounted]\npath = {:?}\n",
                missing.to_string_lossy()
            ),
            &root.join("config.toml"),
        )
        .unwrap();
        let error = fleet_histories(&config).unwrap_err();
        assert_eq!(error.path, missing);
        assert!(error.to_string().contains("unmounted"));
        assert!(error.reason.contains("cannot resolve project path"));
    }

    #[test]
    fn lane_env_open_refuses_symlink_directory_fifo_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lane.env");
        let target = dir.path().join("target.env");
        std::fs::write(&target, "TOKEN=private-test-canary\n").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        for candidate in [&path, dir.path(), &dir.path().join("missing")] {
            let error = validate_lane_env_file(candidate).unwrap_err().to_string();
            assert!(error.contains(candidate.to_str().unwrap()));
            assert!(error.contains("line 1:"));
            assert!(!error.contains("private-test-canary"));
        }
        let fifo = dir.path().join("pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let error = validate_lane_env_file(&fifo).unwrap_err().to_string();
        assert!(error.contains(fifo.to_str().unwrap()));
        assert!(error.contains("line 1:"));
        assert!(error.contains("regular file"));
    }

    /// Card `20261218-b-ff0aed`: a launch sources the private snapshot of
    /// the bytes that passed validation, so replacing the live file after
    /// validation — with content validation would refuse — changes nothing
    /// the pane shell reads.
    #[test]
    fn lane_env_launch_sources_the_validated_snapshot_not_a_swapped_live_file() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let live = dir.path().join("lane.env");
        let marker = dir.path().join("hostile-ran");
        std::fs::write(&live, "# private\nTOKEN=validated-value\n").unwrap();
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o600)).unwrap();
        let snapshot = snapshot_lane_env_file(&live, &state).unwrap();

        // Swap the live file before the launch line runs.
        let hostile = dir.path().join("hostile.env");
        let marker_word = shell_quote(&marker.to_string_lossy());
        std::fs::write(
            &hostile,
            format!("TOKEN=hostile;touch {marker_word}\nOTHER=$(touch {marker_word})\n"),
        )
        .unwrap();
        std::fs::set_permissions(&hostile, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::rename(&hostile, &live).unwrap();
        assert!(validate_lane_env_file(&live).is_err());

        let cd = format!("cd {}", shell_quote(&dir.path().to_string_lossy()));
        let native = vec![
            "-c".to_string(),
            "printf '%s|%s' \"$TOKEN\" \"$OTHER\"".into(),
        ];
        let command_line = runner::command_launch_line_with_env(
            dir.path(),
            "/bin/sh",
            &native,
            Some(snapshot.path()),
        )
        .unwrap();
        let setup =
            runner::environment_setup_line(&cd, &["MULTIVERSE_NEXUS_TOKEN"], Some(snapshot.path()));
        let agent_start_line = format!("{setup} && /bin/sh -c {}", shell_quote(&native[1]));
        for line in [&command_line, &agent_start_line] {
            assert!(!line.contains(live.to_str().unwrap()), "{line}");
            assert!(!line.contains("validated-value"), "{line}");
            let output = std::process::Command::new("/bin/sh")
                .env_clear()
                .args(["-c", line])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            assert_eq!(output.stdout, b"validated-value|");
            assert!(!marker.exists(), "hostile live content was sourced");
        }

        // Private: a 0600 regular file in a 0700 directory under the state
        // dir, owned by the current uid — and removed once released.
        let uid = rustix::process::getuid().as_raw();
        let snapshot_dir = state.join(LANE_ENV_SNAPSHOT_DIR);
        assert_eq!(snapshot.path().parent(), Some(snapshot_dir.as_path()));
        let file = std::fs::symlink_metadata(snapshot.path()).unwrap();
        assert!(file.is_file());
        assert_eq!(file.mode() & 0o7777, 0o600);
        assert_eq!(file.uid(), uid);
        let folder = std::fs::symlink_metadata(&snapshot_dir).unwrap();
        assert!(folder.is_dir());
        assert_eq!(folder.mode() & 0o7777, 0o700);
        assert_eq!(folder.uid(), uid);
        let path = snapshot.path().to_owned();
        drop(snapshot);
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(&snapshot_dir).unwrap().count(), 0);

        // Replaying either launch after release must refuse, even though the
        // configured live file still exists. The agent stand-in prints a pipe
        // even without TOKEN, so empty stdout proves it never ran.
        for line in [&command_line, &agent_start_line] {
            let output = std::process::Command::new("/bin/sh")
                .env_clear()
                .args(["-c", line])
                .output()
                .unwrap();
            assert!(!output.status.success(), "{output:?}");
            assert!(output.stdout.is_empty(), "agent ran: {output:?}");
            assert_eq!(
                output.stderr,
                b"multiverse: cannot source lane environment snapshot\n"
            );
            assert!(!marker.exists(), "hostile live content was sourced");
        }
    }

    /// Card `20261218-b-ff0aed`: no snapshot is made when it cannot be made
    /// privately, and the refusal is the ordinary validation error.
    #[test]
    fn lane_env_snapshot_fails_closed_without_a_private_directory() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("lane.env");
        std::fs::write(&live, "TOKEN=private-test-canary\n").unwrap();
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o600)).unwrap();

        let loose = dir.path().join("loose");
        std::fs::create_dir_all(loose.join(LANE_ENV_SNAPSHOT_DIR)).unwrap();
        std::fs::set_permissions(
            loose.join(LANE_ENV_SNAPSHOT_DIR),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let linked = dir.path().join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, linked.join(LANE_ENV_SNAPSHOT_DIR)).unwrap();
        for state in [&loose, &linked] {
            let error = snapshot_lane_env_file(&live, state)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(live.to_str().unwrap()), "{error}");
            assert!(error.contains("line 1:"), "{error}");
            assert!(error.contains("private launch snapshot"), "{error}");
            assert!(!error.contains("private-test-canary"));
        }
        assert_eq!(
            std::fs::read_dir(loose.join(LANE_ENV_SNAPSHOT_DIR))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);

        // An invalid live file refuses before any snapshot dir is created.
        std::fs::write(&live, "TOKEN=private-test-canary;bad\n").unwrap();
        let fresh = dir.path().join("fresh");
        assert!(snapshot_lane_env_file(&live, &fresh).is_err());
        assert!(!fresh.exists());
    }

    /// Card `20261218-b-ff0aed`: a snapshot left by a killed dispatch is
    /// swept once older than [`LANE_ENV_SNAPSHOT_MAX_AGE`]; a live one stays.
    #[test]
    fn lane_env_stale_snapshots_are_swept_and_fresh_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("lane.env");
        std::fs::write(&live, "TOKEN=private-test-canary\n").unwrap();
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o600)).unwrap();
        let state = dir.path().join("state");
        let stale = snapshot_lane_env_file(&live, &state).unwrap();
        let fresh = snapshot_lane_env_file(&live, &state).unwrap();
        assert_ne!(stale.path(), fresh.path());
        std::fs::File::options()
            .write(true)
            .open(stale.path())
            .unwrap()
            .set_modified(SystemTime::now() - LANE_ENV_SNAPSHOT_MAX_AGE - Duration::from_secs(60))
            .unwrap();
        sweep_stale_lane_env_snapshots(&state);
        assert!(!stale.path().exists());
        assert!(fresh.path().exists());
    }

    #[test]
    fn request_from_captures_this_lanes_flags() {
        let args = matches(&[
            "dispatch",
            "proj",
            "task text",
            "--yes",
            "--role",
            "builder",
            "--into",
            "lane-a",
            "--input",
            "a.md",
            "--input",
            "b.md",
            "--scope",
            "src",
            "--reviewing",
            "lane-a",
            "--reviewing",
            "lane-b",
            "--full",
            "--column",
            "Review",
            "--timeout",
            "45",
            "--exclude-vendor",
            "codex",
            "--force",
            "--title",
            "title",
            "--wait-for-seat",
            "--wait-for-seat-seconds",
            "12.5",
            "--wait",
        ]);
        let request = request_from(&args);
        assert_eq!(request.project_path, "proj");
        assert_eq!(request.task, "task text");
        assert_eq!(request.role.as_deref(), Some("builder"));
        assert_eq!(request.into.as_deref(), Some("lane-a"));
        assert_eq!(request.inputs, vec!["a.md", "b.md"]);
        assert_eq!(request.scope, vec!["src"]);
        assert_eq!(request.exclude_vendor, vec!["codex"]);
        assert_eq!(request.reviewing, vec!["lane-a", "lane-b"]);
        assert!(request.commits.is_empty());
        assert!(request.full);
        assert_eq!(request.column.as_deref(), Some("Review"));
        assert_eq!(request.timeout_seconds, 45.0);
        assert!(request.force);
        assert_eq!(request.title.as_deref(), Some("title"));
        assert!(request.wait_for_seat);
        assert_eq!(request.wait_for_seat_seconds, Some(12.5));
        assert!(request.wait);
        assert!(!request.dry_run);
    }

    #[test]
    fn request_from_captures_repeatable_commits() {
        let args = matches(&[
            "dispatch",
            "proj",
            "task",
            "--reviewing",
            "lane-a",
            "--commits",
            "abc",
            "--commits",
            "def",
        ]);
        let request = request_from(&args);
        assert_eq!(request.commits, vec!["abc", "def"]);
        assert!(commits_warning(&request.commits, &request.reviewing).is_none());
        assert_eq!(
            commits_warning(&["abc".into()], &[]).unwrap(),
            "warning: --commits only applies with exactly one --reviewing id (0 given) — ignored."
        );
        assert_eq!(
            commits_warning(&["abc".into()], &["a".into(), "b".into()]).unwrap(),
            "warning: --commits only applies with exactly one --reviewing id (2 given) — ignored."
        );
    }

    #[test]
    fn critic_without_reviewing_or_exclude_vendor_warns_like_the_python_oracle() {
        // `conformance/diff_fuzz.py` seed 9000: Python prints this warning
        // on stderr before the ReviewerVendorUnknown refusal.
        assert_eq!(
            critic_vendor_warning(Some("critic"), &[], &[]).as_deref(),
            Some(
                "warning: dispatching Critic without --reviewing or --exclude-vendor — no author vendor was supplied, so vendor exclusion is not applied and review may land on the author's own vendor."
            )
        );
        assert!(critic_vendor_warning(Some("critic"), &["lane".into()], &[]).is_none());
        assert!(critic_vendor_warning(Some("builder"), &[], &[]).is_none());
    }

    #[test]
    fn cited_task_ids_match_the_task_id_shape_once_each_in_order() {
        assert_eq!(
            cited_task_ids(
                "see scout task 20261219-scout-3b8ed7's findings, `20261218-builder-aaaaaa-2`, \
                 multiverse/20261101-fixer-abcdef and 20261219-scout-3b8ed7 again; \
                 20261219-scout-3b8ed7-findings.",
                &[],
            ),
            vec![
                "20261219-scout-3b8ed7",
                "20261218-builder-aaaaaa-2",
                "20261101-fixer-abcdef",
            ]
        );
        for not_a_citation in [
            "card 20261219-b-888291",
            "20261219-scout-3b8ed7a",
            "x20261219-scout-3b8ed7",
            "lane-20261219-scout-3b8ed7",
            "2026121-scout-3b8ed7",
            "20261219-Scout-3b8ed7",
            "20261219-scout-3b8eg7",
            "20261219--3b8ed7",
        ] {
            assert!(
                cited_task_ids(not_a_citation, &[]).is_empty(),
                "{not_a_citation}"
            );
        }
        assert!(cited_task_ids(
            "continue 20261219-builder-ffc4b1",
            &["20261219-builder-ffc4b1-2", "20261219-builder-ffc4b1"]
        )
        .is_empty());
    }

    #[test]
    fn cited_results_stop_copying_at_the_file_cap_and_name_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ids: Vec<String> = (0..CITED_RESULT_MAX_FILES + 2)
            .map(|n| format!("20261219-scout-{n:06x}"))
            .collect();
        for id in &ids {
            let task = root.join(".multiverse/tasks").join(id);
            std::fs::create_dir_all(&task).unwrap();
            std::fs::write(task.join("result.md"), id).unwrap();
        }
        let cited = resolve_cited_results(&root, &ids);
        let copied = cited
            .iter()
            .filter(|c| matches!(c.outcome, CitedOutcome::Copied { .. }))
            .count();
        assert_eq!(copied, CITED_RESULT_MAX_FILES);
        assert_eq!(cited[CITED_RESULT_MAX_FILES].outcome, CitedOutcome::Skipped);
        let section = cited_results_section("20261219-builder-ffffff", &cited).unwrap();
        assert!(section.contains(&format!(
            "- {} — skipped: only the first 8 cited results are copied",
            ids[CITED_RESULT_MAX_FILES + 1]
        )));

        let task_dir = root.join("new-task");
        std::fs::create_dir(&task_dir).unwrap();
        write_cited_copies(&task_dir, &cited).unwrap();
        assert_eq!(
            std::fs::read_dir(task_dir.join("cited")).unwrap().count(),
            CITED_RESULT_MAX_FILES
        );
    }

    #[test]
    fn cited_results_refuse_a_link_to_a_file_not_named_result_md() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        let task = root.join(".multiverse/tasks/20261219-scout-abcdef");
        std::fs::create_dir_all(&task).unwrap();
        std::os::unix::fs::symlink(root.join(".env"), task.join("result.md")).unwrap();
        let cited = resolve_cited_results(&root, &["20261219-scout-abcdef".to_string()]);
        assert_eq!(
            cited[0].outcome,
            CitedOutcome::Refused("its result.md links to a file that is not a result.md")
        );
    }

    #[test]
    fn cited_results_section_lands_between_context_and_write_scope() {
        let brief = "# Task t\n\n## Goal\nwork\n\n## Context already established\n- a\n\n## Write scope\ndeclared\n";
        assert_eq!(
            splice_cited_results(brief, "## Cited task results (read-only copies)\n- x"),
            "# Task t\n\n## Goal\nwork\n\n## Context already established\n- a\n\n\
             ## Cited task results (read-only copies)\n- x\n\n## Write scope\ndeclared\n"
        );
    }

    #[test]
    fn cited_inputs_only_matches_inside_a_backtick_span() {
        assert_eq!(
            cited_inputs("read `.multiverse/input/scout-gaps.md` before you start"),
            vec!["scout-gaps.md".to_string()]
        );
        // A bare mention — no backticks — is prose describing the mechanism,
        // not a citation (this brief's own text does exactly this).
        assert!(cited_inputs("cites .multiverse/input/<name> with nothing behind it").is_empty());
        // A directory mention, with no basename after it, is not a citation.
        assert!(cited_inputs("see `.multiverse/input/` for staged files").is_empty());
        assert_eq!(
            cited_inputs("`.multiverse/input/a.md` and `.multiverse/input/b.md`"),
            vec!["a.md".to_string(), "b.md".to_string()]
        );
    }

    #[test]
    fn check_read_only_flags_accepts_input_and_warns_on_scope() {
        let mut request = Request {
            project_path: String::new(),
            task: String::new(),
            role: None,
            into: None,
            from_revise: None,
            inputs: vec!["a.md".into()],
            scope: vec![],
            exclude_vendor: vec![],
            prefer: vec![],
            reviewing: vec![],
            commits: vec![],
            full: false,
            column: None,
            timeout_seconds: 900.0,
            force: false,
            title: None,
            wait_for_seat: false,
            wait_for_seat_seconds: None,
            wait: false,
            dry_run: false,
            no_reconcile: false,
            config_override: None,
            no_queue: false,
        };
        for role in ["Scout", "Seer", "Archivist", "Critic"] {
            assert_eq!(check_read_only_flags(&request, role, "none").unwrap(), None);
        }
        // A writing role is never refused or warned, regardless of flags.
        assert_eq!(
            check_read_only_flags(&request, "Builder", "declared").unwrap(),
            None
        );
        request.inputs.clear();
        request.scope = vec!["src".into()];
        let warning = check_read_only_flags(&request, "Scout", "none")
            .unwrap()
            .unwrap();
        assert!(warning.contains("warning: --scope is for a writing role"));
        assert!(warning.contains("this path"));
        request.scope.push("tests".into());
        let warning = check_read_only_flags(&request, "Scout", "none")
            .unwrap()
            .unwrap();
        assert!(warning.contains("these paths"));
    }

    #[test]
    fn check_cited_inputs_refuses_a_citation_nothing_stages() {
        let dir = tempfile::tempdir().unwrap();
        // Writing role: a citation not among the staged --input basenames
        // refuses, even though a same-named file exists on disk elsewhere.
        let error = check_cited_inputs(
            "read `.multiverse/input/spec.md` first",
            "Builder",
            dir.path(),
            "declared",
            &["other.md".to_string()],
        )
        .unwrap_err();
        assert!(matches!(&error, EngineError::Refused(m) if m.contains("no --input landed")));
        check_cited_inputs(
            "read `.multiverse/input/spec.md` first",
            "Builder",
            dir.path(),
            "declared",
            &["/tmp/anything/spec.md".to_string()],
        )
        .unwrap();

        // Read-only role: a citation is only good if the shared checkout
        // already has that basename under `.multiverse/input/`.
        let error = check_cited_inputs(
            "read `.multiverse/input/spec.md` first",
            "Scout",
            dir.path(),
            "none",
            &[],
        )
        .unwrap_err();
        assert!(matches!(&error, EngineError::Refused(m) if m.contains("read-only")));
        let shared = dir.path().join(".multiverse").join("input");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("spec.md"), "spec").unwrap();
        check_cited_inputs(
            "read `.multiverse/input/spec.md` first",
            "Scout",
            dir.path(),
            "none",
            &[],
        )
        .unwrap();

        // No citation at all is always fine.
        check_cited_inputs("no citation here", "Scout", dir.path(), "none", &[]).unwrap();
    }

    #[test]
    fn item_id_candidates_only_matches_a_goal_that_is_exactly_one_id() {
        assert_eq!(
            item_id_candidates("20261105-b-1cb911"),
            vec!["20261105-b-1cb911".to_string()]
        );
        // A single trailing newline is tolerated, same as Python's `$`.
        assert_eq!(
            item_id_candidates("20261105-b-1cb911\n"),
            vec!["20261105-b-1cb911".to_string()]
        );
        // Embedded in prose — the common case for a real dispatch goal —
        // never matches: Python's regex has no `re.MULTILINE`, so `^`/`$`
        // anchor the whole string, not a line within it.
        assert!(item_id_candidates("Card 20261105-b-1cb911 — fix the gap").is_empty());
        assert!(item_id_candidates("20261105-b-1cb911\nmore text").is_empty());
        assert!(item_id_candidates("20261105-b-zzzzzz").is_empty());
        assert!(item_id_candidates("").is_empty());
    }

    #[test]
    fn record_dispatch_backlog_links_reports_unreadable_history_without_linking() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let (linked, failures) =
            record_dispatch_backlog_links(&root, "20261221-b-aaaaaa", "20261221-builder-bbbbbb");
        assert!(linked.is_empty());
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, "20261221-b-aaaaaa");
        assert!(failures[0].1.contains(&log.display().to_string()));
        assert!(log.is_dir());
    }

    /// A queued dispatch used to discard the failures a live one prints.
    #[test]
    fn drained_dispatch_reports_backlog_link_failures() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let mut warnings = Vec::new();
        record_drained_backlog_links(
            &root,
            "20261221-b-aaaaaa",
            "20261221-builder-bbbbbb",
            |warning| warnings.push(warning.to_owned()),
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "warning: dispatch queue: 20261221-builder-bbbbbb: \
                 backlog 20261221-b-aaaaaa link failed ("
            ),
            "{warnings:?}"
        );
        assert!(
            warnings[0].ends_with("); follow-up remains"),
            "{warnings:?}"
        );
    }

    #[test]
    fn drained_dispatch_links_a_known_backlog_item_without_warning() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let item = mv_state::backlog::add(
            &root,
            "a finding",
            "sandbox",
            "because",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        record_drained_backlog_links(&root, &item.item, "20261221-builder-bbbbbb", |warning| {
            panic!("unexpected warning: {warning}")
        });
        let items = mv_state::backlog::read_items_checked(&root, false).unwrap();
        assert_eq!(items[0].task_id, "20261221-builder-bbbbbb");
    }

    #[test]
    fn record_dispatch_backlog_links_only_links_a_goal_that_is_exactly_a_known_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        let item = mv_state::backlog::add(
            dir.path(),
            "a finding",
            "sandbox",
            "because",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();

        let (linked, failures) =
            record_dispatch_backlog_links(dir.path(), &item.item, "20261102-fixer-abc123");
        assert_eq!(linked, vec![item.item.clone()]);
        assert!(failures.is_empty());

        // Mentioned inside prose, the same id links nothing — ported quirk.
        let goal = format!("see {} for context", item.item);
        let (linked, failures) =
            record_dispatch_backlog_links(dir.path(), &goal, "20261102-fixer-def456");
        assert!(linked.is_empty());
        assert!(failures.is_empty());

        // Id-shaped but naming nothing in this project's backlog: no-op,
        // not a failure.
        let (linked, failures) =
            record_dispatch_backlog_links(dir.path(), "20261102-b-ffffff", "20261102-fixer-ghijkl");
        assert!(linked.is_empty());
        assert!(failures.is_empty());
    }

    #[test]
    fn tree_state_reads_porcelain_status_and_is_none_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(tree_state(dir.path()).is_none());
        git(dir.path(), &["init", "-q", "-b", "main"]);
        assert_eq!(tree_state(dir.path()), Some(HashSet::new()));
        std::fs::write(dir.path().join("untracked.txt"), "hi").unwrap();
        let state = tree_state(dir.path()).unwrap();
        assert_eq!(state.len(), 1);
        assert!(state.iter().next().unwrap().contains("untracked.txt"));
    }

    /// Card `20261225-b-e294eb`: a git that never answers must neither hold
    /// `dispatch.lock` nor read as a clean tree, a free task id, or a lane
    /// with nothing left in it.
    #[test]
    fn a_hung_git_never_reads_as_clean_unused_or_already_discarded() {
        use mv_state::worktrees::test_support;
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            let path = module_path!();
            let name = format!(
                "{}::a_hung_git_never_reads_as_clean_unused_or_already_discarded",
                path.split_once("::").map_or(path, |(_, rest)| rest)
            );
            test_support::rerun_with_hangable_git(&name, dir.path());
            return;
        };
        let root = fake.join("project");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "init"]);

        assert_eq!(tree_state(&root), Some(HashSet::new()));
        assert_eq!(
            test_support::while_git_hangs(&fake, "*status --porcelain", || tree_state(&root)),
            None
        );

        let task = "20261225-builder-aaaaaa";
        let store = store_for(&root, &fake, Role::Builder, task);
        assert!(store.task_id_unused(task));
        for pattern in ["rev-parse --show-toplevel", "show-ref *"] {
            assert!(
                !test_support::while_git_hangs(&fake, pattern, || store.task_id_unused(task)),
                "`git {pattern}` hung and the id read as unused"
            );
        }

        // A commitless branch, all a crashed start left behind.
        let branch = format!("multiverse/{task}");
        let base = format!("refs/multiverse/base/{task}");
        git(&root, &["branch", &branch]);
        git(&root, &["update-ref", &base, "HEAD"]);
        let discard = || discard_unrecorded_leftovers(&fake, &root, task, None, &BTreeMap::new());
        for pattern in [
            "rev-parse --show-toplevel",
            "show-ref *",
            "rev-parse --verify --quiet refs/multiverse/base/*",
            "rev-parse --verify refs/heads/*",
        ] {
            let error = test_support::while_git_hangs(&fake, pattern, discard).unwrap_err();
            assert!(error.contains("did not finish"), "{pattern}: {error}");
            assert!(!store.task_id_unused(task), "{pattern}: branch deleted");
        }
        // The same leftovers go once git answers.
        discard().unwrap();
        assert!(store.task_id_unused(task));
    }

    #[test]
    fn scope_violations_only_fires_for_a_read_only_role_with_both_snapshots() {
        let mut before = HashSet::new();
        before.insert("?? old.txt".to_string());
        let mut after = before.clone();
        after.insert("?? new.txt".to_string());

        assert_eq!(
            scope_violations("none", Some(&before), Some(&after)),
            vec!["?? new.txt".to_string()]
        );
        // A writer is never checked — it has its own worktree instead.
        assert!(scope_violations("declared", Some(&before), Some(&after)).is_empty());
        // An unreadable tree on either side yields "could not tell", not a
        // false all-clear.
        assert!(scope_violations("none", None, Some(&after)).is_empty());
        assert!(scope_violations("none", Some(&before), None).is_empty());
    }

    #[test]
    fn wait_reports_a_scope_violation_for_a_read_only_turn() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Ok(mv_state::tasks::TaskStatus::Done),
            settled_state: None,
            result_path: "/repo/result.md".into(),
            status_path: "/repo/status".into(),
            scope_violations: vec!["M  src/main.rs".into()],
            revisions: Vec::new(),
            lane_handback: None,
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("SCOPE VIOLATION — 1 thing(s) changed"));
        assert!(printed.contains("    M  src/main.rs"));
        assert!(printed.contains("Nothing was reverted"));
    }

    /// Scout-gaps #4 remainder (card `20261105-b-5e4d10`): `--wait` must
    /// surface a result's own `revise` file, not only its terminal status.
    #[test]
    fn wait_prints_a_revisions_notice_when_the_result_asks_for_changes() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Ok(mv_state::tasks::TaskStatus::Done),
            settled_state: None,
            result_path: "/repo/result.md".into(),
            status_path: "/repo/status".into(),
            scope_violations: Vec::new(),
            revisions: vec!["docs/spec.md".into(), "README.md".into()],
            lane_handback: None,
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("THIS RESULT ASKS FOR 2 CHANGE(S)"));
        assert!(printed.contains("    docs/spec.md"));
        assert!(printed.contains("    README.md"));
        assert!(printed.contains("Nothing here has acted on that"));
    }

    /// Scout-gaps #4 remainder: a writer's lane gets the uncommitted-changes
    /// report and handback instructions, not only the bare status line.
    #[test]
    fn wait_prints_uncommitted_changes_and_handback_for_a_writer() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Ok(mv_state::tasks::TaskStatus::Done),
            settled_state: None,
            result_path: "/repo/.multiverse/worktrees/t/result.md".into(),
            status_path: "/repo/.multiverse/worktrees/t/status".into(),
            scope_violations: Vec::new(),
            revisions: Vec::new(),
            lane_handback: Some(LaneHandback {
                dirty: Some("?? scratch.txt".into()),
                handback: vec![
                    "To review what the agent did:".into(),
                    "    git -C /repo diff HEAD...multiverse/t".into(),
                    "To land it:".into(),
                    "    git -C /repo merge multiverse/t".into(),
                ],
            }),
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("UNCOMMITTED changes in the worktree:"));
        assert!(printed.contains("    ?? scratch.txt"));
        assert!(printed.contains("  To land it:"));
        assert!(printed.contains("    git -C /repo merge multiverse/t"));
    }

    #[test]
    fn read_revisions_trims_blank_lines_and_keeps_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("revise"),
            "docs/spec.md\n\n  README.md  \n\n",
        )
        .unwrap();
        assert_eq!(
            read_revisions(dir.path()),
            vec!["docs/spec.md".to_string(), "README.md".to_string()]
        );
        assert!(read_revisions(&dir.path().join("no-such-dir")).is_empty());
    }

    /// Scout-gaps #27: only a Critic dispatched `--reviewing` at least one
    /// lane, under diff-scope policy, should advance the marker.
    #[test]
    fn should_record_reviewed_requires_critic_reviewing_lanes_and_diff_scope() {
        let lanes = vec!["20261101-fixer-abcdef".to_string()];
        assert!(should_record_reviewed(Role::Critic, &lanes, "diff"));
        assert!(!should_record_reviewed(Role::Critic, &lanes, "full"));
        assert!(!should_record_reviewed(Role::Critic, &[], "diff"));
        assert!(!should_record_reviewed(Role::Builder, &lanes, "diff"));
    }

    struct FakeFleetAgents {
        live: Vec<mv_state::tasks::LiveAgentStatus>,
        closed: Vec<String>,
        /// `pane get`'s own `label`, by pane id — card `20261106-b-
        /// 9d70c7`'s occupancy gate. A pane with no entry here models a
        /// fake that was never told to answer this probe, same posture
        /// as the trait default: `pane_label` returns `None`.
        labels: HashMap<String, String>,
        /// `agent read`'s visible text, by pane id; a pane with no entry
        /// reads as "could not ask", same as the trait default.
        visible: HashMap<String, String>,
    }

    impl FakeFleetAgents {
        /// `(pane, agent name)`, reported idle — the shape the identity +
        /// readiness confirmation both `reclaim_stale_panes` and
        /// `supersede_collision_predecessor` now require before closing
        /// (critic-grok3.md row 1; supersede-review.md findings 1-2).
        fn idle(pane_id: &str, name: &str) -> mv_state::tasks::LiveAgentStatus {
            mv_state::tasks::LiveAgentStatus {
                pane_id: pane_id.to_string(),
                name: Some(name.to_string()),
                status: Some(mv_engine::mv_herdr::envelope::AgentState::Idle),
            }
        }

        fn with_label(mut self, pane_id: &str, label: &str) -> Self {
            self.labels.insert(pane_id.to_string(), label.to_string());
            self
        }
    }

    impl mv_state::tasks::AgentPanes for FakeFleetAgents {
        fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
            self.live
                .iter()
                .map(|agent| mv_state::tasks::LiveAgent {
                    pane_id: agent.pane_id.clone(),
                })
                .collect()
        }

        fn close(&mut self, pane_id: &str) -> bool {
            self.live.retain(|a| a.pane_id != pane_id);
            self.closed.push(pane_id.to_string());
            true
        }

        fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
            Some(self.live.clone())
        }

        fn pane_label(&mut self, pane_id: &str) -> Option<String> {
            self.labels.get(pane_id).cloned()
        }

        fn read_visible(&mut self, pane_id: &str) -> Option<String> {
            self.visible.get(pane_id).cloned()
        }
    }

    #[test]
    fn reconcile_and_reclaim_fleet_reconciles_its_own_project_only_and_reclaims_every_others() {
        let dir = tempfile::tempdir().unwrap();
        let root_a = dir.path().join("a");
        let root_b = dir.path().join("b");
        std::fs::create_dir_all(root_a.join(".multiverse")).unwrap();
        std::fs::create_dir_all(root_b.join(".multiverse")).unwrap();

        // Project a (dispatching into): a settled-but-unrecorded task with
        // no live pane — `reconcile_settled`'s own candidate shape.
        std::fs::write(
            root_a.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tbranch=main\trole=fixer\n",
        )
        .unwrap();
        std::fs::create_dir_all(root_a.join(".multiverse/tasks/20260101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            root_a.join(".multiverse/tasks/20260101-fixer-aaaaaa/status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            root_a.join(".multiverse/tasks/20260101-fixer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        )
        .unwrap();

        // Project b (every other configured project): already recorded
        // done, clean lane, pane still live — `reclaimable_panes`'s own
        // "reclaimable" shape (mirrors
        // `reclaimable_panes_lists_a_live_recorded_clean_pane` in
        // `mv-state/src/tasks.rs`).
        std::fs::write(
            root_b.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-bbbbbb\tagent=mv-fixer-b\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-bbbbbb\tstatus=done\tstate=done\trevisions=0\tpane=w2:p1\n",
        )
        .unwrap();

        let config_toml = format!(
            "[accounts.author]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\nshort = \"cx\"\n\
             [projects.a]\npath = \"{}\"\n[projects.a.chains]\nbuilder = [\"author\"]\n\
             [projects.b]\npath = \"{}\"\n[projects.b.chains]\nbuilder = [\"author\"]\n\
             [roles.builder]\nwrite_scope = \"declared\"\nskills = []\n[roles.builder.models]\ncodex = \"gpt-test\"\n",
            dir.path().join("account").display(),
            root_a.display(),
            root_b.display(),
        );
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();

        let mut agents = FakeFleetAgents {
            live: vec![FakeFleetAgents::idle("w2:p1", "mv-fixer-b")],
            closed: Vec::new(),
            labels: HashMap::new(),
            visible: HashMap::new(),
        }
        .with_label("w2:p1", "fixer · 20260101-fixer-bbbbbb");
        reconcile_and_reclaim_fleet(&config, "a", &root_a, &mut agents);

        let log_a = std::fs::read_to_string(root_a.join(".multiverse/routing.log")).unwrap();
        assert!(
            log_a.contains("state=reconciled"),
            "project a's own settled-but-unrecorded task should be reconciled: {log_a}"
        );
        assert_eq!(
            agents.closed,
            vec!["w2:p1".to_string()],
            "project b's reclaimable pane should be closed even though it is not the \
             dispatching project"
        );
        let log_b = std::fs::read_to_string(root_b.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log_b.contains("state=reconciled"),
            "a foreign project must only be reclaimed, never reconciled: {log_b}"
        );
    }

    /// critic-grok3.md row 1 / card `20261105-b-28cb36`: a pane id is
    /// reusable. Recording task `aaaaaa`'s old pane `w1:p1` does not prove
    /// task `aaaaaa`'s own agent is still in it — closing on the bare pane
    /// id alone would destroy whatever unrelated agent now occupies it.
    #[test]
    fn reclaim_stale_panes_never_closes_a_reused_pane_under_an_unrelated_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("a");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tagent=mv-fixer-a\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();

        // The pane id is still live, but under a different, unrelated
        // agent — the old occupant already exited and something else
        // reused the id.
        let mut agents = FakeFleetAgents {
            live: vec![FakeFleetAgents::idle("w1:p1", "unrelated-agent")],
            closed: Vec::new(),
            labels: HashMap::new(),
            visible: HashMap::new(),
        };
        let config = load::load_config_str("", &dir.path().join("config.toml")).unwrap();
        reclaim_stale_panes(&config, &root, &mut agents);
        assert!(
            agents.closed.is_empty(),
            "a reused pane under an unrelated agent must never be closed: {:?}",
            agents.closed
        );
    }

    #[test]
    fn reclaim_stale_panes_keeps_panes_when_history_becomes_unreadable() {
        struct SwapAgents {
            log: PathBuf,
            calls: usize,
        }
        impl mv_state::tasks::AgentPanes for SwapAgents {
            fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
                panic!("checked listing only")
            }
            fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
                self.calls += 1;
                if self.calls == 2 {
                    std::fs::remove_file(&self.log).unwrap();
                    std::fs::create_dir(&self.log).unwrap();
                }
                Some(vec![FakeFleetAgents::idle("w1:p1", "mv-builder-a")])
            }
            fn close(&mut self, _: &str) -> bool {
                panic!("history unreadable")
            }
            fn pane_label(&mut self, _: &str) -> Option<String> {
                Some("builder · 20260101-builder-aaaaaa".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_routing_log(&root,
            "2026-01-01T00:00:00Z\tevent=dispatch\ttask=20260101-builder-aaaaaa\tagent=mv-builder-a\tbranch=main\trole=builder\n\
             2026-01-01T00:01:00Z\tevent=result\ttask=20260101-builder-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n");
        let config = load::load_config_str("", &root.join("config.toml")).unwrap();
        let mut agents = SwapAgents {
            log: root.join(".multiverse/routing.log"),
            calls: 0,
        };
        assert_eq!(reclaim_stale_panes(&config, &root, &mut agents), (0, 0));
        assert_eq!(agents.calls, 2);
        assert!(agents.log.is_dir());
    }

    /// The safe case the pass above exists for: the task's own dispatched
    /// agent is still live, idle, in its recorded pane.
    #[test]
    fn reclaim_stale_panes_closes_a_pane_confirmed_idle_under_the_same_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("a");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\tagent=mv-fixer-a\tbranch=main\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();

        let mut agents = FakeFleetAgents {
            live: vec![FakeFleetAgents::idle("w1:p1", "mv-fixer-a")],
            closed: Vec::new(),
            labels: HashMap::new(),
            visible: HashMap::new(),
        }
        .with_label("w1:p1", "fixer · 20260101-fixer-aaaaaa");
        let config = load::load_config_str("", &dir.path().join("config.toml")).unwrap();
        reclaim_stale_panes(&config, &root, &mut agents);
        assert_eq!(agents.closed, vec!["w1:p1".to_string()]);
    }

    /// Card `20261225-b-e067c8`: the pass runs without `dispatch.lock`, so
    /// another dispatch can close a candidate's pane, and a new agent take
    /// its id, after this pass listed it. Revert: drop the listing right
    /// before the close and the new agent's pane is closed.
    #[test]
    fn reclaim_stale_panes_keeps_a_pane_reused_since_its_first_listing() {
        struct ReusedAgents {
            listings: usize,
        }
        impl mv_state::tasks::AgentPanes for ReusedAgents {
            fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
                panic!("checked listing only")
            }
            fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
                self.listings += 1;
                let name = if self.listings <= 2 {
                    "mv-builder-a"
                } else {
                    "mv-builder-b"
                };
                Some(vec![FakeFleetAgents::idle("w1:p1", name)])
            }
            fn close(&mut self, _: &str) -> bool {
                panic!("closed another agent's pane")
            }
            fn pane_label(&mut self, _: &str) -> Option<String> {
                Some("builder · 20260101-builder-aaaaaa".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_routing_log(
            &root,
            "2026-01-01T00:00:00Z\tevent=dispatch\ttask=20260101-builder-aaaaaa\tagent=mv-builder-a\tbranch=main\trole=builder\n\
             2026-01-01T00:01:00Z\tevent=result\ttask=20260101-builder-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );
        let config = load::load_config_str("", &root.join("config.toml")).unwrap();
        let mut agents = ReusedAgents { listings: 0 };
        assert_eq!(reclaim_stale_panes(&config, &root, &mut agents), (0, 0));
        assert_eq!(agents.listings, 3);
    }

    /// Card `20261122-b-4ad223`: a recorded, otherwise reclaimable Claude
    /// lane whose pane footer still shows a running background shell, or an
    /// Antigravity lane with a running task, is kept open by pre-dispatch reclaim
    /// and reported as kept
    /// waiting-on-shell; the same pane with the footer gone is closed, and
    /// a Claude pane whose text cannot be read is kept (fail closed).
    /// Revert check: drop the [`reclaim_shell_check`] match in
    /// [`reclaim_stale_panes`] and the first case closes `w1:p1`.
    #[test]
    fn reclaim_stale_panes_keeps_panes_still_waiting_on_background_work() {
        let shell_footer = include_str!(
            "../../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt"
        );
        for (kind, running, finished) in [
            (
                "claude",
                shell_footer,
                shell_footer.replace(" · 1 shell", ""),
            ),
            (
                "antigravity",
                include_str!(
                    "../../../../tests/fixtures/stall-cause/agy-background-task-running.txt"
                ),
                include_str!("../../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt")
                    .to_string(),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("a");
            std::fs::create_dir_all(root.join(".multiverse")).unwrap();
            std::fs::write(
            root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-builder-aaaaaa\tagent=a-buil-cl\taccount=claude-a\tbranch=main\trole=builder\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask=20260101-builder-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();
            let toml = format!(
            "[accounts.claude-a]\nkind = \"claude\"\nshort = \"cl\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"/tmp\"\npool = \"claude:a\"\n\
             [projects.a]\npath = \"{}\"\n",
            root.display()
        );
            let toml = toml.replace("kind = \"claude\"", &format!("kind = {kind:?}"));
            let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
            let agents_with = |text: Option<&str>| {
                let mut agents = FakeFleetAgents {
                    live: vec![FakeFleetAgents::idle("w1:p1", "a-buil-cl")],
                    closed: Vec::new(),
                    labels: HashMap::new(),
                    visible: HashMap::new(),
                }
                .with_label("w1:p1", "builder · 20260101-builder-aaaaaa");
                if let Some(text) = text {
                    agents.visible.insert("w1:p1".into(), text.into());
                }
                agents
            };

            let mut agents = agents_with(Some(running));
            assert_eq!(reclaim_stale_panes(&config, &root, &mut agents), (0, 1));
            assert!(agents.closed.is_empty(), "{:?}", agents.closed);
            let notes = reconcile_and_reclaim_fleet(&config, "a", &root, &mut agents);
            assert!(
                notes
                    .iter()
                    .any(|note| note.contains("kept 1 waiting-on-shell pane(s) in a")),
                "{notes:?}"
            );
            assert!(agents.closed.is_empty(), "{:?}", agents.closed);

            let mut agents = agents_with(None);
            assert_eq!(reclaim_stale_panes(&config, &root, &mut agents), (0, 0));
            assert!(
                agents.closed.is_empty(),
                "an unreadable {kind} pane stays open"
            );

            let mut agents = agents_with(Some(&finished));
            assert_eq!(reclaim_stale_panes(&config, &root, &mut agents), (1, 0));
            assert_eq!(agents.closed, vec!["w1:p1".to_string()]);
        }
    }

    /// Card `20261105-b-6c2b34` / fuzz seed 40003: Python's own pre-dispatch
    /// pass (`cli.py:3452-3543`) also runs `converge_stale` — auto-supersede
    /// then lease-expire — for the dispatching project, not just
    /// `tasklog.reconcile`. A stranded AWAITING task (dispatched long before
    /// `awaiting_lease_minutes`, no live pane, no status file) must be
    /// recorded `failed`/abandoned here, before the new dispatch is ever
    /// admitted — mirroring the `event=result ... lease expired after 60m`
    /// line the Python oracle writes in that seed.
    #[test]
    fn reconcile_and_reclaim_fleet_lease_expires_a_stranded_awaiting_task() {
        let dir = tempfile::tempdir().unwrap();
        let root_a = dir.path().join("a");
        std::fs::create_dir_all(root_a.join(".multiverse")).unwrap();
        std::fs::write(
            root_a.join(".multiverse/routing.log"),
            "2000-01-01T00:00:00+00:00\tevent=dispatch\ttask=20000101-fixer-aaaaaa\tproject=a\trole=fixer\taccount=author\tpool=codex:test\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();

        let config_toml = format!(
            "[accounts.author]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\nshort = \"cx\"\n\
             [projects.a]\npath = \"{}\"\n[projects.a.chains]\nbuilder = [\"author\"]\n\
             [roles.builder]\nwrite_scope = \"declared\"\nskills = []\n[roles.builder.models]\ncodex = \"gpt-test\"\n",
            dir.path().join("account").display(),
            root_a.display(),
        );
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();

        let mut agents = FakeFleetAgents {
            live: Vec::new(),
            closed: Vec::new(),
            labels: HashMap::new(),
            visible: HashMap::new(),
        };
        reconcile_and_reclaim_fleet(&config, "a", &root_a, &mut agents);

        let log = std::fs::read_to_string(root_a.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("state=abandoned: pane gone, no status file, lease expired after 60m"),
            "the dispatching project's own stranded AWAITING task must be lease-expired \
             before the new dispatch is admitted: {log}"
        );
    }

    #[test]
    fn read_only_inputs_reach_preview_and_launch_as_absolute_pointers_without_copies() {
        let _state_dir = StateDirEnvGuard::new();
        for role in ["scout", "seer", "archivist", "critic"] {
            let (dir, mut request) = parity_fixture("scout");
            let config = Path::new(request.config_override.as_deref().unwrap());
            let text = std::fs::read_to_string(config).unwrap();
            if role != "critic" {
                std::fs::write(config, text.replace("scout", role)).unwrap();
            }
            request.role = Some(role.into());
            if role == "critic" {
                request.exclude_vendor = vec!["grok".into()];
            }
            let input = dir.path().join("notes with spaces.md");
            std::fs::write(&input, "input content must not enter the brief").unwrap();
            let input = input.canonicalize().unwrap();
            request.inputs.push(input.display().to_string());
            let report = RealEngine.plan(&request).unwrap().dry_run_report;
            assert!(report.contains("## Read these inputs:"), "{report}");
            assert!(report.contains(&input.display().to_string()), "{report}");
            assert!(!report.contains("copied from"));
            let root = Path::new(&request.project_path);
            assert!(!root.join(".multiverse").exists());
            let resolved = RealEngine.resolve(&request).unwrap();
            let mut store = RealDispatchStore::new(resolved, &request);
            let launch = store.prepare().unwrap();
            assert!(launch
                .brief
                .contains(&format!("## Read these inputs:\n- {}", input.display())));
            assert!(!launch
                .brief
                .contains("input content must not enter the brief"));
            assert!(!root.join(".multiverse/inputs").exists());
            assert!(!root.join(".multiverse/worktrees").exists());
            assert_eq!(
                std::fs::read_to_string(input).unwrap(),
                "input content must not enter the brief"
            );
        }
    }

    #[test]
    fn read_only_inputs_must_be_files() {
        let _state_dir = StateDirEnvGuard::new();
        let (dir, mut request) = parity_fixture("scout");
        for input in [dir.path().join("missing.md"), dir.path().to_path_buf()] {
            request.inputs = vec![input.display().to_string()];
            assert!(
                matches!(RealEngine.plan(&request), Err(EngineError::Refused(m)) if m.contains("--input"))
            );
            assert!(!Path::new(&request.project_path)
                .join(".multiverse")
                .exists());
        }
    }

    #[test]
    fn resolve_refuses_a_cited_input_nothing_stages() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, mut request) = parity_fixture("builder");
        request.task = "read `.multiverse/input/spec.md` and follow it".into();
        let Err(error) = RealEngine.resolve(&request) else {
            panic!("expected a refusal");
        };
        assert!(matches!(
            error,
            EngineError::Refused(m) if m.contains("the brief cites `.multiverse/input/spec.md`")
        ));
        let named = _dir.path().join("spec.md");
        std::fs::write(&named, "spec").unwrap();
        request.inputs.push(named.display().to_string());
        RealEngine.resolve(&request).unwrap();
    }

    #[test]
    fn resolve_allows_a_scope_warning_through_for_a_read_only_role() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, mut request) = parity_fixture("scout");
        request.scope = vec!["src".into()];
        let resolved = RealEngine.resolve(&request).unwrap();
        assert_eq!(
            resolved.scope_warning.as_deref(),
            Some(
                "warning: --scope is for a writing role; Scout is read-only, so its brief never renders a Write scope section and this path will not reach the agent. Drop --scope, or dispatch a writing role."
            )
        );
    }

    fn parity_fixture(role: &str) -> (tempfile::TempDir, Request) {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let config_dir = dir.path().join("account");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"
[accounts.author]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "{}"
pool = "codex:test"
short = "cx"
[accounts.other]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "{}"
pool = "grok:test"
short = "gr"
[projects.sandbox]
path = "{}"
short = "sb"
[projects.sandbox.chains]
scout = ["author", "other"]
builder = ["author", "other"]
critic = ["author", "other"]
[roles.scout]
write_scope = "none"
skills = []
[roles.scout.models]
codex = "gpt-test"
grok = "grok-test"
[roles.builder]
write_scope = "declared"
effort = "high"
skills = []
[roles.builder.models]
codex = "gpt-test"
grok = "grok-test"
[roles.critic]
write_scope = "none"
skills = []
[roles.critic.models]
codex = "gpt-test"
grok = "grok-test"
[review_policy]
review_scope = "repo"
"#,
                config_dir.display(),
                config_dir.display(),
                project.display()
            ),
        )
        .unwrap();
        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "map the repo",
            "--role",
            role,
            "--dry-run",
            "--config",
            config.to_str().unwrap(),
        ]);
        (dir, request_from(&args))
    }

    #[test]
    fn reviewing_reads_only_the_projects_log_and_excludes_all_author_vendors() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, mut request) = parity_fixture("critic");
        let state = Path::new(&request.project_path).join(".multiverse");
        std::fs::create_dir_all(&state).unwrap();
        let log = state.join("routing.log");
        let contents = "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20200101-fixer-aaaaaa\taccount=author\trole=fixer\n";
        std::fs::write(&log, contents).unwrap();
        request.reviewing = vec!["20200101-fixer-aaaaaa".into()];
        let resolved = RealEngine.resolve(&request).unwrap();
        assert_eq!(resolved.selection.seat.name, "other");
        assert_eq!(resolved.selection.skipped.len(), 1);
        assert!(resolved.exclusion_notes[0].contains("--reviewing"));
        request.exclude_vendor = vec!["codex".into()];
        let composed = RealEngine.resolve(&request).unwrap();
        assert_eq!(composed.exclusion_notes.len(), 1);
        assert_eq!(composed.selection.seat.name, "other");
        let report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert!(report.contains("  excluded    "));
        assert!(report.contains("### Lane 20200101-fixer-aaaaaa"));
        assert!(report.contains("## Lane 20200101-fixer-aaaaaa"));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), contents);
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1);
        request.reviewing.push("20200101-fixer-bbbbbb".into());
        let error = RealEngine.plan(&request).unwrap_err();
        assert!(format!("{error:?}").contains("20200101-fixer-bbbbbb"));
        request.reviewing.clear();
        request.exclude_vendor.clear();
        assert!(RealEngine.plan(&request).is_err());
    }

    /// Card `20261107-b-5a12e7`: `ZeroReviewBudget` always returned 0, so a
    /// spent `review_budget_per_window` never refused. Revert-check: this
    /// fails if the live ReviewBudget is stubbed back to a constant 0.
    #[test]
    fn critic_dispatch_is_refused_once_the_review_budget_is_spent() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, mut request) = parity_fixture("critic");
        let config_path = Path::new(request.config_override.as_deref().unwrap());
        let mut toml = std::fs::read_to_string(config_path).unwrap();
        toml.push_str("review_budget_per_window = 2\n");
        std::fs::write(config_path, toml).unwrap();
        request.exclude_vendor = vec!["codex".into()];

        let now = mv_core::time::now_utc();
        let stamp = |ago: time::Duration| mv_core::time::format_seconds_utc(now - ago);
        let project = Path::new(&request.project_path);
        write_routing_log(
            project,
            &format!(
                "{a}\tevent=dispatch\ttask=20261107-critic-aaaaaa\trole=critic\n\
                 {b}\tevent=dispatch\ttask=20261107-critic-bbbbbb\trole=critic\n",
                a = stamp(time::Duration::hours(1)),
                b = stamp(time::Duration::minutes(5)),
            ),
        );
        let error = RealEngine.plan(&request).unwrap_err();
        match error {
            EngineError::NeedsConfig(message) => {
                assert!(
                    message.contains("2/2") && message.contains("last 24h"),
                    "{message}"
                );
                assert!(message.contains("sandbox"), "{message}");
            }
            other => panic!("expected NeedsConfig naming the limit, got {other:?}"),
        }

        write_routing_log(
            project,
            &format!(
                "{old}\tevent=dispatch\ttask=20261107-critic-oldold\trole=critic\n\
                 {recent}\tevent=dispatch\ttask=20261107-critic-cccccc\trole=critic\n",
                old = stamp(time::Duration::hours(25)),
                recent = stamp(time::Duration::minutes(5)),
            ),
        );
        assert!(
            RealEngine.plan(&request).is_ok(),
            "a Critic event older than 24h must not count against the window"
        );
    }

    /// scout2-gaps.md row #30 / Python `dispatch.py:1677-1684`
    /// (`AnsweredItemsUnclosedError`, armed by `backlog answer`'s own
    /// `by="human"` annotation): a project with an answered-but-unclosed
    /// backlog item refuses every dispatch of it, dry-run included, since
    /// both `plan` and `dispatch` resolve through the same `resolve`.
    #[test]
    fn an_answered_unclosed_backlog_item_refuses_both_the_dry_run_and_the_real_dispatch() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("scout");
        let project_root = Path::new(&request.project_path);
        let item = mv_state::backlog::ask(
            project_root,
            "ship it?",
            &["yes".to_string(), "no".to_string()],
            1,
            "sandbox",
            "",
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        mv_state::backlog::append_annotation_if_absent(
            project_root,
            &item.item,
            "human",
            "go ahead",
            None,
        )
        .unwrap();

        let error = RealEngine.plan(&request).unwrap_err();
        match error {
            EngineError::NeedsConfig(message) => {
                assert!(message.contains(&item.item), "{message}");
                assert!(message.contains("answered and never closed"), "{message}");
                assert!(message.contains("backlog done"), "{message}");
            }
            other => panic!("expected NeedsConfig, got {other:?}"),
        }
        assert_eq!(to_failure(RealEngine.plan(&request).unwrap_err()).code(), 3);

        let error = RealEngine.dispatch(&request, plan()).unwrap_err();
        assert!(matches!(error, EngineError::NeedsConfig(_)));

        // An item merely `asked`, with no human reply yet, must not gate —
        // that one is waiting on the human's own response time, not the
        // project's (`_unclosed_answered_items`'s own docstring).
        let unanswered = mv_state::backlog::ask(
            project_root,
            "still pending?",
            &["yes".to_string(), "no".to_string()],
            1,
            "sandbox",
            "",
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        let _ = unanswered;
        mv_state::backlog::done(project_root, &item.item, "closed in review", None).unwrap();
        assert!(RealEngine.plan(&request).is_ok());
    }

    #[test]
    fn quota_pacing_dry_run_explains_hard_ceiling_and_logs_reason_without_writes() {
        let state = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("builder");
        let now = mv_core::time::now_utc();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "codex:test".into(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(7.0),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(
                    now + time::Duration::hours(2),
                )),
                window_minutes: Some(300),
                ..Default::default()
            },
        );
        mv_state::gauge::save(state._dir.path(), &gauges).unwrap();
        let before = std::fs::read(mv_state::gauge::store_path(state._dir.path())).unwrap();
        let report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert!(report.contains("ACCOUNT SELECTION"));
        assert!(report.contains("  selected    other"), "{report}");
        assert!(report.contains("quota hard ceiling 93% used"), "{report}");
        assert!(report.contains("r=-0."), "{report}");
        assert!(report.contains("hard ceiling 93%: skipped"), "{report}");
        assert!(report.contains("WOULD LOG"));
        assert_eq!(
            std::fs::read(mv_state::gauge::store_path(state._dir.path())).unwrap(),
            before
        );
        assert!(!Path::new(&request.project_path)
            .join(".multiverse")
            .exists());
    }

    #[test]
    fn quota_pacing_dry_run_orders_by_pace_and_can_be_disabled() {
        let state = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("builder");
        let now = mv_core::time::now_utc();
        let gauges = [("codex:test", 55.0, 300), ("grok:test", 28.0, 30)]
            .into_iter()
            .map(|(pool, left, minutes)| {
                (
                    pool.to_owned(),
                    mv_state::gauge::GaugeEntry {
                        percent_left: Some(left),
                        observed_at: Some(mv_core::time::format_seconds_utc(now)),
                        resets_at: Some(mv_core::time::format_seconds_utc(
                            now + time::Duration::minutes(minutes),
                        )),
                        window_minutes: Some(300),
                        ..Default::default()
                    },
                )
            })
            .collect();
        mv_state::gauge::save(state._dir.path(), &gauges).unwrap();
        let plan = RealEngine.plan(&request).unwrap();
        assert_eq!(plan.seat, "other");
        assert!(plan.dry_run_report.contains("selected by quota headroom"));
        // The countdown advances during planning; exact ratios use the selector's fixed clock tests.
        assert!(plan.dry_run_report.contains("author: quota 45.0% used; r="));
        assert!(plan.dry_run_report.contains("(deprioritized)"));
        assert!(plan.dry_run_report.contains("other: quota 72.0% used; r="));
        assert!(plan.dry_run_report.contains("(on pace)"));
        let path = Path::new(request.config_override.as_deref().unwrap());
        let config = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, format!("[dispatch_quota]\nenabled = false\n{config}")).unwrap();
        assert_eq!(RealEngine.plan(&request).unwrap().seat, "author");
    }

    #[test]
    fn dry_run_renders_all_plan_sections_and_creates_nothing() {
        let _state_dir = StateDirEnvGuard::new();
        let (dir, mut request) = parity_fixture("builder");
        request.scope = vec!["src/**".into(), "README.md".into()];
        request.title = Some("Plan title".into());
        let input = dir.path().join("evidence.txt");
        std::fs::write(&input, "evidence").unwrap();
        request.inputs.push(input.display().to_string());
        let plan = RealEngine.plan(&request).unwrap();
        let report = &plan.dry_run_report;
        let cwd = std::fs::canonicalize(&request.project_path)
            .unwrap()
            .join(".multiverse/worktrees")
            .join(&plan.task_id);
        assert!(report.starts_with(&format!("DRY RUN — nothing was created. No pane, no agent, no files, no log entry.\n\nCARD  {}\n{CARD_RULE}\n  role        Builder\n  column      Execute  (stage, not a role — spec §12)\n", plan.task_id)));
        assert!(report.contains("  agent       sb-buil-cx\n  write scope declared\n  scope       src/**\n  scope       README.md\n"));
        assert!(report.contains(&format!("  cwd         {}\n", cwd.display())));
        let mut prior = 0;
        for heading in [
            "ACCOUNT SELECTION  (",
            "WOULD LOG  (",
            "PROMPT  (",
            "WOULD CREATE  (",
            "BRIEF  (",
            "WOULD RUN\n",
            "READY\n",
        ] {
            let position = report
                .find(heading)
                .unwrap_or_else(|| panic!("missing {heading}"));
            assert!(position > prior);
            prior = position;
        }
        for expected in [
            "title=\"Plan title\"",
            "brief.md",
            "result.md      (written by the agent)",
            "status         (written by the agent)",
            "evidence.txt   (copied from",
            "# Task ",
            "## Goal",
            "map the repo",
            "role-builder.md",
            "column-execute.md",
            "pane split",
            "--env CODEX_HOME=",
            "agent start sb-buil-cx",
            "agent prompt sb-buil-cx",
            "model_reasoning_effort",
            "Re-run with --full",
        ] {
            assert!(report.contains(expected), "missing {expected}");
        }
        request.full = true;
        let full = RealEngine.plan(&request).unwrap().dry_run_report;
        assert!(!full.contains("Plus, appended to brief.md"));
        assert!(full.len() > report.len());
        assert!(!Path::new(&request.project_path)
            .join(".multiverse")
            .exists());
        assert_eq!(std::fs::read_to_string(input).unwrap(), "evidence");
    }

    /// Card `20261124-b-258fad`: a command-routed seat's preview shows the
    /// launch line written to the task's `launch.sh`, and a short `pane
    /// run` line sourcing it — the same shape the runner issues.
    #[test]
    fn dry_run_command_route_sources_a_launch_script() {
        let _state_dir = StateDirEnvGuard::new();
        let (dir, request) = parity_fixture("builder");
        let config = dir.path().join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            text.replacen(
                "short = \"cx\"",
                "short = \"cx\"\ncommand = \"CACHE=1 wrap\"",
                1,
            ),
        )
        .unwrap();
        let plan = RealEngine.plan(&request).unwrap();
        let report = &plan.dry_run_report;
        let script = std::fs::canonicalize(&request.project_path)
            .unwrap()
            .join(".multiverse/worktrees")
            .join(&plan.task_id)
            .join(".multiverse/tasks")
            .join(&plan.task_id)
            .join("launch.sh");
        assert!(
            report.contains(&format!("  # write {} (mode 0700)", script.display())),
            "{report}"
        );
        assert!(report.contains("&& CACHE='1' 'wrap' "), "{report}");
        let run = report
            .lines()
            .find(|line| line.contains(" pane run "))
            .unwrap_or_else(|| panic!("no pane run in {report}"));
        assert!(run.contains("&& . "), "{run}");
        assert!(!run.contains("'wrap'"), "{run}");
        assert!(run.len() < argv::PANE_RUN_LINE_LIMIT, "{run}");
    }

    /// Writes `command` into the selected `author` seat of a
    /// [`parity_fixture`] config.
    fn set_author_command(dir: &Path, command: &str) {
        let config = dir.join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            text.replacen(
                "short = \"cx\"",
                &format!("short = \"cx\"\ncommand = \"{command}\""),
                1,
            ),
        )
        .unwrap();
    }

    /// Card `20261207-b-942d0e`: a quoted wrapper argument previews through
    /// the runner's shell-aware quoting — byte-for-byte the line the runner
    /// writes to `launch.sh` — not as whitespace-split quote fragments.
    #[test]
    fn dry_run_launch_line_byte_equals_the_runner_launch_script_line() {
        let _state_dir = StateDirEnvGuard::new();
        let (dir, request) = parity_fixture("builder");
        let command = "WRAPPER='a b' tool --flag 'x y'";
        set_author_command(dir.path(), command);
        let plan = RealEngine.plan(&request).unwrap();
        let report = &plan.dry_run_report;
        let cwd = std::fs::canonicalize(&request.project_path)
            .unwrap()
            .join(".multiverse/worktrees")
            .join(&plan.task_id);
        let native = argv::native_args("gpt-test", "codex", Some("high"), &cwd);
        let expected = runner::command_launch_line(&cwd, command, &native).unwrap();
        assert!(
            expected.starts_with(&format!(
                "cd {} && unset MULTIVERSE_NEXUS_TOKEN && WRAPPER='a b' 'tool' '--flag' 'x y' ",
                shell_quote(&cwd.to_string_lossy())
            )),
            "{expected}"
        );
        let shown = report
            .lines()
            .skip_while(|line| !line.contains("(mode 0700) for `pane run` to source"))
            .nth(1)
            .unwrap_or_else(|| panic!("no launch line in {report}"));
        assert_eq!(shown, format!("  {expected}"));
        assert!(report.contains("\nREADY\n"), "{report}");
    }

    /// Card `20261207-b-942d0e`: malformed quoting the runner refuses is
    /// a refusal in the preview too, never READY.
    #[test]
    fn dry_run_reports_the_runner_refusal_for_malformed_command_quoting() {
        let _state_dir = StateDirEnvGuard::new();
        let (dir, request) = parity_fixture("builder");
        set_author_command(dir.path(), "wrapper 'two words");
        let plan = RealEngine.plan(&request).unwrap();
        let report = &plan.dry_run_report;
        assert!(
            report.contains("\nREFUSED  (the runner would not launch this card)\n"),
            "{report}"
        );
        assert!(
            report.contains("  config error: invalid launch command: unbalanced single quote\n"),
            "{report}"
        );
        assert_eq!(
            plan.dry_run_refusal.as_deref(),
            Some(
                "dispatch: Builder on author: config error: invalid launch command: unbalanced single quote"
            )
        );
        assert!(!report.contains("\nREADY\n"), "{report}");
        assert!(!report.contains("(mode 0700)"), "{report}");
        assert!(!Path::new(&request.project_path)
            .join(".multiverse")
            .exists());
    }

    /// Card `20261226-b-60cb37`: the project's switch, and nothing else,
    /// makes a real dispatch ask for the sandbox. The preview of a reader
    /// the runner would refuse (Codex, on any host) is not READY.
    #[test]
    fn reader_sandbox_switch_reaches_the_runner_and_the_dry_run() {
        let _state_dir = StateDirEnvGuard::new();
        let (dir, request) = parity_fixture("scout");
        let store = RealDispatchStore::new(RealEngine.resolve(&request).unwrap(), &request);
        assert_eq!(store.reader_sandbox(), None);
        assert_eq!(RealEngine.plan(&request).unwrap().dry_run_refusal, None);

        let config = dir.path().join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            text.replacen("short = \"sb\"", "short = \"sb\"\nreader_sandbox = true", 1),
        )
        .unwrap();
        let store = RealDispatchStore::new(RealEngine.resolve(&request).unwrap(), &request);
        assert_eq!(
            store.reader_sandbox(),
            Some(Path::new("/usr/bin/sandbox-exec"))
        );
        let plan = RealEngine.plan(&request).unwrap();
        let refusal = plan.dry_run_refusal.unwrap();
        assert!(refusal.contains("Codex seat cannot run in it"), "{refusal}");
        let report = &plan.dry_run_report;
        assert!(
            report.contains("  Pick another seat, or remove projects.sandbox.reader_sandbox.\n"),
            "{report}"
        );
        assert!(!report.contains("\nREADY\n"), "{report}");
    }

    /// Dry-run pane-rename line and `runner::pane_label` of the real
    /// [`PreparedLaunch`] for a scout seat whose `command` is `command`.
    fn dry_run_and_real_pane_label(command: &str) -> (String, String) {
        let (dir, request) = parity_fixture("scout");
        set_author_command(dir.path(), command);
        let plan = RealEngine.plan(&request).unwrap();
        let resolved = RealEngine.resolve(&request).unwrap();
        let mut store = RealDispatchStore::new(resolved, &request);
        let launch = store.prepare().unwrap();
        let label = runner::pane_label(&launch);
        let rename = plan
            .dry_run_report
            .lines()
            .find(|line| line.contains(" pane rename "))
            .unwrap_or_else(|| panic!("no pane rename in {}", plan.dry_run_report))
            .to_string();
        (rename, label)
    }

    /// Card `20261208-b-5f847a`: a seat with `command` set names the program
    /// on the dry-run pane rename line, matching `runner::pane_label` of the
    /// real `PreparedLaunch`.
    // Revert-mutation: set the preview command back to None -> fails.
    #[test]
    fn dry_run_pane_rename_label_matches_real_launch_for_a_command_seat() {
        let _state_dir = StateDirEnvGuard::new();
        for (command, program) in [
            ("'/opt/my tool/bin' --x", "/opt/my tool/bin"),
            ("ENV=1 tool --y", "tool"),
        ] {
            let (rename, label) = dry_run_and_real_pane_label(command);
            assert!(
                rename.contains(&label),
                "command={command:?}\nrename={rename}\nlabel={label}"
            );
            assert!(
                label.contains(&format!(" · {program} · ")),
                "command={command:?} label={label}"
            );
            assert!(
                rename.contains(&format!(" · {program} · ")),
                "command={command:?} rename={rename}"
            );
        }
    }

    /// Empty or whitespace-only commands select the native route; real
    /// commands retain their exact bytes for the command route.
    // Revert-mutation: return Some(account.command.clone()) unconditionally
    // from launch_command -> the blank-command assertions fail.
    #[test]
    fn launch_command_preserves_real_commands_and_skips_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let mut account = seat_account(dir.path());
        for (command, expected) in [
            ("", None),
            ("   ", None),
            ("\t", None),
            ("\n", None),
            (" \t\r\n ", None),
            ("ENV=1 tool --y", Some("ENV=1 tool --y")),
            (
                " \t'/opt/my tool/bin' --x \n",
                Some(" \t'/opt/my tool/bin' --x \n"),
            ),
        ] {
            account.command = command.to_string();
            assert_eq!(launch_command(&account).as_deref(), expected, "{command:?}");
        }
    }

    /// Real preparation of a blank command must select the native route,
    /// including clearing inherited auth and keeping the resolved environment.
    // Revert-mutation: return Some(account.command.clone()) unconditionally
    // from launch_command -> command is Some and clear_auth is empty.
    #[test]
    fn prepare_uses_native_route_when_command_is_empty() {
        let _state_dir = StateDirEnvGuard::new();
        for command in ["", "   "] {
            let (dir, request) = parity_fixture("scout");
            set_author_command(dir.path(), command);
            let resolved = RealEngine.resolve(&request).unwrap();
            let mut store = RealDispatchStore::new(resolved, &request);
            let environment = vec![
                (
                    "CODEX_HOME".to_string(),
                    store.account.config_dir.as_raw().to_string(),
                ),
                (
                    "MULTIVERSE_CONFIG".to_string(),
                    store.config.source_path.display().to_string(),
                ),
                (
                    "MULTIVERSE_STATE_DIR".to_string(),
                    store.config_dir.display().to_string(),
                ),
            ];
            let launch = store.prepare().unwrap();
            assert_eq!(launch.command, None, "{command:?}");
            assert_eq!(
                launch.clear_auth,
                [
                    "CLAUDE_CODE_AUTH_TOKEN",
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_AUTH_TOKEN",
                ],
                "{command:?}"
            );
            assert_eq!(launch.environment, environment, "{command:?}");
        }
    }

    /// Card `20261208-b-5f847a`: empty or whitespace-only command still
    /// names the harness kind on the dry-run pane rename line.
    #[test]
    fn dry_run_pane_rename_falls_back_to_kind_when_command_is_empty() {
        let _state_dir = StateDirEnvGuard::new();
        for command in ["", "   "] {
            let (rename, label) = dry_run_and_real_pane_label(command);
            assert!(
                rename.contains(&label),
                "command={command:?}\nrename={rename}\nlabel={label}"
            );
            assert!(
                label.contains(" · codex · "),
                "command={command:?} label={label}"
            );
            assert!(
                rename.contains(" · codex · "),
                "command={command:?} rename={rename}"
            );
        }
    }

    /// Card `20261207-b-942d0e`: `dispatch::run` prints the refusal preview
    /// and returns `Failure::Operation` (exit 1) when `dry_run_refusal` is
    /// set, while a READY preview (`dry_run_refusal: None`) still exits 0.
    // Revert-mutation: drop the dry_run_refusal check in dispatch::run so every dry-run returns Ok(()) and the refused preview fails to return Err(Failure::Operation(_)).
    #[test]
    fn dry_run_returns_operation_failure_when_preview_is_refused() {
        let mut refused_plan = plan();
        refused_plan.dry_run_refusal = Some(
            "dispatch: Builder on author: config error: invalid launch command: unbalanced single quote"
                .into(),
        );
        let fake = Fake {
            plan: Ok(refused_plan.clone()),
            dispatch: Err(EngineError::Refused("dispatch must not run".into())),
        };
        let args = matches(&["dispatch", "proj", "task", "--dry-run"]);
        let mut out = Vec::new();
        let err = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(err.code(), crate::exit::ERROR);
        assert!(
            matches!(
                &err,
                Failure::Operation(message)
                    if message
                        == "dispatch: Builder on author: config error: invalid launch command: unbalanced single quote"
            ),
            "{err:?}"
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains(&refused_plan.dry_run_report));

        let ready_fake = Fake {
            plan: Ok(plan()),
            dispatch: Err(EngineError::Refused("dispatch must not run".into())),
        };
        let mut ready_out = Vec::new();
        run(&args, &ready_fake, &mut ready_out).unwrap();
        assert!(String::from_utf8(ready_out)
            .unwrap()
            .contains(&plan().dry_run_report));
    }

    // --- card 20261110-b-f29855: worker panes must get the dispatcher's
    // resolved config path and state dir, not just the seat's auth-dir var -

    #[test]
    fn dry_run_card_shows_the_resolved_config_path_and_state_dir() {
        let state_dir_env = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("scout");
        let resolved = RealEngine.resolve(&request).unwrap();
        let report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert!(
            report.contains(&format!(
                "  env         MULTIVERSE_CONFIG={}\n",
                resolved.config.source_path.display()
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "  env         MULTIVERSE_STATE_DIR={}\n",
                state_dir_env._dir.path().display()
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "--env CODEX_HOME={} --env MULTIVERSE_CONFIG={} --env MULTIVERSE_STATE_DIR={}",
                resolved.config.accounts["author"].config_dir.as_raw(),
                resolved.config.source_path.display(),
                state_dir_env._dir.path().display(),
            )),
            "{report}"
        );
    }

    #[test]
    fn prepared_launch_carries_the_resolved_config_path_and_state_dir_alongside_the_auth_dir_var() {
        // The failure this guards: before this fix, a dispatched pane got
        // only the seat's own auth-dir var (`CODEX_HOME` here), so a
        // worker's own `multiverse` fell back to the default
        // `~/.config/multiverse/config.toml`/state dir instead of the
        // fleet the dispatching process actually resolved (card
        // `20261110-b-f29855`).
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("scout");
        let resolved = RealEngine.resolve(&request).unwrap();
        let config_path = resolved.config.source_path.clone();
        let state_dir = resolved.config_dir.clone();
        let auth_dir = resolved.config.accounts["author"]
            .config_dir
            .as_raw()
            .to_string();
        let mut store = RealDispatchStore::new(resolved, &request);
        let launch = store.prepare().unwrap();
        assert_eq!(
            launch.environment,
            vec![
                ("CODEX_HOME".to_string(), auth_dir),
                (
                    "MULTIVERSE_CONFIG".to_string(),
                    config_path.display().to_string()
                ),
                (
                    "MULTIVERSE_STATE_DIR".to_string(),
                    state_dir.display().to_string()
                ),
            ]
        );
    }

    #[test]
    fn live_agent_naming_honors_the_project_short_and_rebudgets_collisions() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("builder");
        let resolved = RealEngine.resolve(&request).unwrap();
        let store = RealDispatchStore::new(resolved, &request);
        let taken = HashSet::from(["sb-buil-cx".into(), "sb-buil-cx-2".into()]);
        assert_eq!(
            store.unique_agent_name("sb-buil-cx", &taken).unwrap(),
            "sb-buil-cx-3"
        );
    }

    /// Card `20261103-b-a5c59f`: `DispatchStore::trip_breaker` used to fall
    /// through to the trait's own no-op default on `RealDispatchStore`, so a
    /// vendor-exhaustion verdict was correctly classified but never actually
    /// fenced the seat's pool. This drives the real adapter's own
    /// `trip_breaker` (not a parallel harness) and checks the two durable
    /// side effects `mv_engine::breaker::trip` owns: a tripped
    /// `BreakerStatus` for the seat's pool, and a redacted evidence file
    /// under the project's `.multiverse/evidence/`.
    #[test]
    fn trip_breaker_fences_the_seats_pool_and_writes_evidence_through_the_real_store() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("builder");
        let resolved = RealEngine.resolve(&request).unwrap();
        let config_dir = resolved.config_dir.clone();
        let project_root = resolved.project_root.clone();
        let pool = resolved.selection.seat.pool.clone();
        let mut store = RealDispatchStore::new(resolved, &request);
        let launch = PreparedLaunch {
            project_root: project_root.clone(),
            cwd: project_root.clone(),
            task_id: "task".into(),
            agent_name: "agent".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "gpt-test".into(),
            seat: "author".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };
        let verdict = limits::Verdict {
            vendor: "codex".into(),
            rule: "codex_usage_limit_reached".into(),
            kind: breaker::BreakerKind::Rolling,
            reset_at: None,
            interactive: true,
        };
        let now = time::OffsetDateTime::now_utc();
        let tripped = store
            .trip_breaker(&launch, &verdict, "usage limit reached banner", now)
            .unwrap();
        assert!(tripped);

        let status = breaker::pool_status(&config_dir, &pool).unwrap();
        assert!(status.open);
        assert_eq!(status.rule.as_deref(), Some("codex_usage_limit_reached"));
        assert_eq!(status.vendor.as_deref(), Some("codex"));
        assert_eq!(status.caller.as_deref(), Some("dispatch"));

        let evidence_dir = project_root.join(".multiverse/evidence");
        let mut entries: Vec<_> = std::fs::read_dir(&evidence_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(
            entries[0].to_string_lossy().ends_with("+task+1.txt"),
            "{entries:?}"
        );
        assert_eq!(
            std::fs::read_to_string(entries.remove(0)).unwrap(),
            "usage limit reached banner"
        );
    }

    // Revert: drop `verdict.reset_at` from trip_breaker's TripRequest and the
    // pool is fenced for the five-hour rolling default instead.
    #[test]
    fn trip_breaker_passes_the_vendors_stated_reset_to_the_breaker() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("builder");
        let resolved = RealEngine.resolve(&request).unwrap();
        let config_dir = resolved.config_dir.clone();
        let project_root = resolved.project_root.clone();
        let pool = resolved.selection.seat.pool.clone();
        let mut store = RealDispatchStore::new(resolved, &request);
        let launch = PreparedLaunch {
            project_root: project_root.clone(),
            cwd: project_root,
            task_id: "task".into(),
            agent_name: "agent".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "gpt-test".into(),
            seat: "author".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };
        let now = time::OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .unwrap();
        let stated = now + time::Duration::minutes(20);
        let verdict = limits::Verdict {
            vendor: "claude".into(),
            rule: "claude_rate_limit_error".into(),
            kind: breaker::BreakerKind::Rolling,
            reset_at: Some(stated),
            interactive: false,
        };
        assert!(store
            .trip_breaker(&launch, &verdict, "Retry in 1200s.", now)
            .unwrap());
        let status = breaker::pool_status(&config_dir, &pool).unwrap();
        assert_eq!(status.reset_at, Some(stated));
    }

    #[test]
    fn routing_lookup_uses_the_latest_dispatch_and_rejects_another_project() {
        use engine_dispatch::RoutingLookup;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".multiverse")).unwrap();
        std::fs::write(dir.path().join(".multiverse/routing.log"), "old\tevent=dispatch\ttask=lane\taccount=old\nnew\tevent=dispatch\ttask=lane\taccount=new\nnew\tevent=dispatch\ttask=missing-account\n").unwrap();
        let routing = ProjectRouting {
            project: "sandbox",
            root: dir.path(),
        };
        assert_eq!(
            routing
                .dispatch_for_task("sandbox", "lane")
                .unwrap()
                .unwrap()
                .account
                .as_deref(),
            Some("new")
        );
        assert_eq!(routing.dispatch_for_task("elsewhere", "lane"), Ok(None));
        assert_eq!(routing.dispatch_for_task("sandbox", "unknown"), Ok(None));
        assert!(routing
            .dispatch_for_task("sandbox", "missing-account")
            .unwrap()
            .unwrap()
            .account
            .is_none());
        assert_eq!(
            std::fs::read_dir(dir.path().join(".multiverse"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn review_budget_counts_recent_critic_dispatches_from_this_projects_log() {
        use engine_dispatch::ReviewBudget;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".multiverse")).unwrap();
        let now = mv_core::time::now_utc();
        let stamp = |ago: time::Duration| mv_core::time::format_seconds_utc(now - ago);
        std::fs::write(
            dir.path().join(".multiverse/routing.log"),
            format!(
                "{recent_a}\tevent=dispatch\trole=critic\ttask=t-a\n\
                 {recent_b}\tevent=dispatch\trole=reviewer\ttask=t-b\n\
                 {old}\tevent=dispatch\trole=critic\ttask=t-old\n\
                 {builder}\tevent=dispatch\trole=builder\ttask=t-buil\n",
                recent_a = stamp(time::Duration::hours(1)),
                recent_b = stamp(time::Duration::minutes(5)),
                old = stamp(time::Duration::hours(25)),
                builder = stamp(time::Duration::minutes(1)),
            ),
        )
        .unwrap();
        let routing = ProjectRouting {
            project: "sandbox",
            root: dir.path(),
        };
        assert_eq!(
            routing.reviewer_dispatch_count("sandbox", Instant::now()),
            2
        );
        assert_eq!(
            routing.reviewer_dispatch_count("elsewhere", Instant::now()),
            0
        );
        let empty = tempfile::tempdir().unwrap();
        let missing = ProjectRouting {
            project: "sandbox",
            root: empty.path(),
        };
        assert_eq!(
            missing.reviewer_dispatch_count("sandbox", Instant::now()),
            0
        );
    }

    #[test]
    fn unresolved_dry_run_names_only_the_selected_seats_placeholders() {
        // An ambient state-dir override could skip `author` and select
        // `other`'s resolved model.
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, request) = parity_fixture("scout");
        let path = Path::new(request.config_override.as_deref().unwrap());
        let config = std::fs::read_to_string(path)
            .unwrap()
            .replace("gpt-test", "<<PLACEHOLDER: model>>");
        std::fs::write(path, config).unwrap();
        let report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert!(report.contains("UNRESOLVED  (config values still to fill in)"));
        assert!(report.contains("roles.scout.models.codex = <<PLACEHOLDER: model>>"));
        assert!(!report.contains("\nREADY\n"));
        assert!(!Path::new(&request.project_path)
            .join(".multiverse")
            .exists());
    }

    #[test]
    fn dry_run_plans_but_never_starts_the_agent() {
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["dispatch", "proj", "task", "--dry-run"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Would dispatch builder on claude (20261102-builder-abc123).\n\n"
        );
    }

    #[test]
    fn a_real_dispatch_prints_the_dispatched_line() {
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(plan()),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Dispatched builder on claude (claude/claude-test) in /repo\n\
             \x20 agent repo-buil-cl in pane w1:p1\n\
             \x20 task 20261102-builder-abc123\n\
             \x20 status file /repo/.multiverse/tasks/20261102-builder-abc123/status\n"
        );
    }

    /// Card `20261212-b-b29dde`: an empty or whitespace-only positional
    /// brief is a usage error. The engine must not be reached — no plan,
    /// seat claim, enqueue, worktree, or pane.
    struct PanicEngine;

    impl Engine for PanicEngine {
        fn plan(&self, _request: &Request) -> Result<Plan, EngineError> {
            panic!("empty brief must not reach plan");
        }

        fn dispatch(&self, _request: &Request, _plan: Plan) -> Result<Plan, EngineError> {
            panic!("empty brief must not reach dispatch");
        }

        fn enqueue(&self, _request: &Request) -> Result<Option<Queued>, EngineError> {
            panic!("empty brief must not reach enqueue");
        }
    }

    fn assert_empty_brief_usage(args: &clap::ArgMatches) {
        let mut out = Vec::new();
        let error = run(args, &PanicEngine, &mut out).unwrap_err();
        assert!(matches!(error, Failure::Reported(UNKNOWN)), "{error:?}");
        assert_eq!(error.code(), 2);
        assert_eq!(error.to_string(), "");
        assert!(out.is_empty(), "usage refusal must not print to stdout");
        assert_eq!(
            EMPTY_BRIEF,
            "dispatch: the brief is empty; nothing was dispatched"
        );
    }

    #[test]
    fn an_empty_brief_is_a_usage_error_and_never_reaches_the_engine() {
        assert_empty_brief_usage(&matches(&[
            "dispatch", "proj", "", "--role", "builder", "--yes",
        ]));
    }

    #[test]
    fn a_whitespace_only_brief_is_a_usage_error_and_never_reaches_the_engine() {
        assert_empty_brief_usage(&matches(&[
            "dispatch", "proj", "  \n\t", "--role", "builder", "--yes",
        ]));
    }

    #[test]
    fn into_with_an_empty_brief_is_refused_before_the_engine() {
        assert_empty_brief_usage(&matches(&[
            "dispatch",
            "proj",
            "",
            "--role",
            "builder",
            "--into",
            "20250101-builder-abcdef",
            "--yes",
        ]));
    }

    #[test]
    fn from_revise_with_no_positional_task_still_reaches_the_engine() {
        let fake = Fake {
            plan: Err(EngineError::Refused("reached plan".into())),
            dispatch: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&[
            "dispatch",
            "proj",
            "--from-revise",
            "20250101-builder-abcdef",
            "--yes",
        ]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.to_string(), "reached plan");
        assert_eq!(error.code(), 1);
    }

    #[test]
    fn a_real_dispatch_prints_backlog_links_and_the_lane_unconditionally() {
        let mut dispatched = plan();
        dispatched.worktree = Some("/repo/.multiverse/worktrees/20261102-builder-abc123".into());
        dispatched.branch = Some("multiverse/20261102-builder-abc123".into());
        dispatched.linked_backlog = vec!["20261102-b-aaaaaa".into()];
        dispatched.backlog_link_failures =
            vec![("20261102-b-bbbbbb".into(), "item is terminal".into())];
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Dispatched builder on claude (claude/claude-test) in /repo\n\
             \x20 agent repo-buil-cl in pane w1:p1\n\
             \x20 backlog 20261102-b-aaaaaa linked to task 20261102-builder-abc123\n\
             \x20 backlog 20261102-b-bbbbbb link failed (item is terminal); follow-up remains\n\
             \x20 worktree /repo/.multiverse/worktrees/20261102-builder-abc123\n\
             \x20 branch   multiverse/20261102-builder-abc123\n\
             \x20 task 20261102-builder-abc123\n\
             \x20 status file /repo/.multiverse/tasks/20261102-builder-abc123/status\n"
        );
    }

    #[test]
    fn wait_prints_the_result_path_and_exits_zero_on_done() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Ok(mv_state::tasks::TaskStatus::Done),
            settled_state: None,
            result_path: "/repo/.multiverse/tasks/20261102-builder-abc123/result.md".into(),
            status_path: "/repo/.multiverse/tasks/20261102-builder-abc123/status".into(),
            scope_violations: Vec::new(),
            revisions: Vec::new(),
            lane_handback: None,
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("  status done\n"));
        assert!(printed
            .ends_with("  result /repo/.multiverse/tasks/20261102-builder-abc123/result.md\n"));
    }

    /// Python `cli.py:3792`: `--wait` prints `settled as {live.settled.state}`
    /// — the raw Herdr `agent_status` at settle — before the status-file
    /// line. Both can disagree: Herdr's label is not the agent's own
    /// status file.
    #[test]
    fn wait_prints_settled_as_the_raw_herdr_agent_status() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Ok(mv_state::tasks::TaskStatus::Done),
            settled_state: Some(AgentState::Done),
            result_path: "/repo/.multiverse/tasks/20261102-builder-abc123/result.md".into(),
            status_path: "/repo/.multiverse/tasks/20261102-builder-abc123/status".into(),
            scope_violations: Vec::new(),
            revisions: Vec::new(),
            lane_handback: None,
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("  settled as done\n"),
            "missing settled-as line: {printed:?}"
        );
        let settled_at = printed.find("  settled as done\n").unwrap();
        let status_at = printed.find("  status done\n").unwrap();
        assert!(
            settled_at < status_at,
            "Python prints settled as before the status-file line"
        );
    }

    #[test]
    fn wait_exits_nonzero_on_a_blocked_or_failed_settle_with_no_extra_stderr() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Ok(mv_state::tasks::TaskStatus::Blocked),
            settled_state: None,
            result_path: "/repo/result.md".into(),
            status_path: "/repo/status".into(),
            scope_violations: Vec::new(),
            revisions: Vec::new(),
            lane_handback: None,
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 1);
        // `Failure::Reported` prints nothing of its own — Python's "no
        // status"/non-done cases are reported entirely on stdout.
        assert_eq!(error.to_string(), "");
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("  status blocked\n"));
    }

    #[test]
    fn wait_reports_an_ambiguous_settle_with_no_status_file() {
        let mut dispatched = plan();
        dispatched.wait_outcome = Some(WaitOutcome {
            status: Err(runner::NoStatusReason::Missing),
            settled_state: Some(AgentState::Done),
            result_path: "/repo/result.md".into(),
            status_path: "/repo/.multiverse/tasks/20261102-builder-abc123/status".into(),
            scope_violations: Vec::new(),
            revisions: Vec::new(),
            lane_handback: None,
        });
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Ok(dispatched),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 1);
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("  settled as done\n"),
            "Python cli.py:3792 prints live.settled.state before the missing-status line: {printed:?}"
        );
        let settled_at = printed.find("  settled as done\n").unwrap();
        let missing_at = printed
            .find("  no status file at /repo/.multiverse/tasks/20261102-builder-abc123/status")
            .expect("missing-status line");
        assert!(
            settled_at < missing_at,
            "settled as must precede the no-status-file line"
        );
        assert!(printed.contains("settled without recording an outcome"));
    }

    #[test]
    fn wait_names_why_an_existing_status_file_was_not_used() {
        use runner::NoStatusReason;
        for (reason, expected) in [
            (
                NoStatusReason::Stale,
                "  status file at /repo/status is older than this run's start, so it was ignored\n",
            ),
            (
                NoStatusReason::Unrecognized,
                "  status file at /repo/status does not hold a readable done, blocked or failed\n",
            ),
            (
                NoStatusReason::NoResult,
                "  status file at /repo/status says done, but /repo/result.md is missing or empty\n",
            ),
            (
                NoStatusReason::NotAccepted,
                "  status file at /repo/status was not accepted before the wait ended\n",
            ),
        ] {
            let mut dispatched = plan();
            dispatched.wait_outcome = Some(WaitOutcome {
                status: Err(reason),
                settled_state: Some(AgentState::Done),
                result_path: "/repo/result.md".into(),
                status_path: "/repo/status".into(),
                scope_violations: Vec::new(),
                revisions: Vec::new(),
                lane_handback: None,
            });
            let fake = Fake {
                plan: Ok(plan()),
                dispatch: Ok(dispatched),
            };
            let args = matches(&["dispatch", "proj", "task", "--yes", "--wait"]);
            let mut out = Vec::new();
            let error = run(&args, &fake, &mut out).unwrap_err();
            assert_eq!(error.code(), 1);
            let printed = String::from_utf8(out).unwrap();
            assert!(printed.contains(expected), "{reason:?}: {printed:?}");
            assert!(!printed.contains("no status file"), "{reason:?}: {printed:?}");
        }
    }

    /// Critic finding 2 / the smoke finding's exit-code bug: a trust dialog
    /// (or any other needs-attention pane) is a failed start of *this*
    /// CLI invocation, not a successful dispatch — the prompt was never
    /// sent, so the CLI must not print `Dispatched …` and exit 0 for it.
    /// A pane still at a trust dialog is not recorded `failed-to-start`
    /// (the task stays AWAITING on that live pane; card
    /// `20261122-b-1961a6`); every other needs-attention pane is. This
    /// test used to pin the wrong behavior (`Plan::trust_pane`, now
    /// removed); a real `Engine::dispatch` now reports a needs-attention
    /// pane the same way it reports any other failed start: `Err`,
    /// non-zero exit, pane named in the message.
    #[test]
    fn a_trust_dialog_refuses_with_a_nonzero_exit_and_names_the_pane() {
        let fake = Fake {
            plan: Ok(plan()),
            dispatch: Err(EngineError::Refused(
                "dispatch: Builder on claude: agent example-builder in pane w1:p2 needs \
                 attention: trust dialog"
                    .into(),
            )),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(error.to_string().contains("needs attention"));
        assert!(error.to_string().contains("w1:p2"));
        assert!(String::from_utf8(out).unwrap().is_empty());
    }

    #[test]
    fn a_fleet_halt_refuses_with_the_exact_line_and_exit_one() {
        let fake = Fake {
            plan: Err(EngineError::FleetHalted(
                "dispatch refused: fleet halt is active; use --force".into(),
            )),
            dispatch: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(
            error.to_string(),
            "dispatch refused: fleet halt is active; use --force"
        );
        assert_eq!(error.code(), 1);
    }

    #[test]
    fn a_quota_park_refuses_with_the_named_reason_and_exit_one() {
        let fake = Fake {
            plan: Err(EngineError::QuotaParked(
                "dispatch refused: project sandbox is quota-parked (quota-wrapped); \
                 use --force to override."
                    .into(),
            )),
            dispatch: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(
            error.to_string().contains("quota-parked (quota-wrapped)"),
            "{}",
            error
        );
        assert!(String::from_utf8(out).unwrap().is_empty());
    }

    #[test]
    fn an_unresolved_project_needs_configuration_not_a_refusal() {
        let fake = Fake {
            plan: Err(EngineError::ProjectResolution("no such project".into())),
            dispatch: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 3);
    }

    #[test]
    fn needs_config_also_maps_to_exit_three_with_no_added_prefix() {
        let fake = Fake {
            plan: Err(EngineError::NeedsConfig(
                "no configured project contains /x".into(),
            )),
            dispatch: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["dispatch", "proj", "task", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 3);
        assert_eq!(error.to_string(), "no configured project contains /x");
    }

    #[test]
    fn json_quote_escapes_quotes_backslashes_and_control_characters() {
        assert_eq!(json_quote("plain"), "\"plain\"");
        assert_eq!(json_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(json_quote("line\nbreak\ttab"), "\"line\\nbreak\\ttab\"");
        assert_eq!(json_quote("\u{01}"), "\"\\u0001\"");
    }

    /// Critic finding 9: `--title` must be refused outright (before any
    /// config is even loaded, let alone a worktree or task dir created) if
    /// it carries a tab or newline, since `record_dispatch`'s routing-log
    /// line is tab-delimited.
    #[test]
    fn a_title_with_an_embedded_tab_or_newline_is_refused_before_resolving_config() {
        for bad in ["bad\ttitle", "bad\ntitle", "bad\rtitle"] {
            let request = Request {
                project_path: "proj".into(),
                task: "task".into(),
                role: None,
                into: None,
                from_revise: None,
                inputs: Vec::new(),
                scope: Vec::new(),
                exclude_vendor: Vec::new(),
                prefer: Vec::new(),
                reviewing: Vec::new(),
                commits: Vec::new(),
                full: false,
                column: None,
                timeout_seconds: 900.0,
                force: false,
                title: Some(bad.into()),
                wait_for_seat: false,
                wait_for_seat_seconds: None,
                wait: false,
                dry_run: false,
                no_reconcile: false,
                config_override: None,
                no_queue: false,
            };
            let error = RealEngine.dispatch(&request, plan()).unwrap_err();
            assert!(matches!(error, EngineError::Refused(_)), "{bad:?}");
        }
    }

    #[test]
    fn capitalize_title_cases_the_first_letter_only() {
        assert_eq!(capitalize("execute"), "Execute");
        assert_eq!(capitalize("review"), "Review");
        assert_eq!(capitalize(""), "");
    }

    #[test]
    fn task_id_matches_the_conformance_harness_id_shape() {
        let id = task_id_for(Path::new("/tmp/project"), "explorer", "map the repo");
        // `conformance/normalize.py`'s `_ID_RE`.
        let re = regex_lite(&id);
        assert!(re, "{id:?} does not match the <ID> shape");
    }

    /// A tiny hand check standing in for the Python regex
    /// `\b\d{8}-[a-z][a-z0-9]*(?:-[a-z0-9]+)?-[0-9a-f]{6}\b`, so this test
    /// does not need a regex dependency this crate does not otherwise use.
    fn regex_lite(id: &str) -> bool {
        let parts: Vec<&str> = id.splitn(3, '-').collect();
        let [date, role, hex] = parts.as_slice() else {
            return false;
        };
        date.len() == 8
            && date.chars().all(|c| c.is_ascii_digit())
            && !role.is_empty()
            && role
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && hex.len() == 6
            && hex.chars().all(|c| c.is_ascii_hexdigit())
    }

    #[test]
    fn resolve_project_picks_the_deepest_matching_root() {
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let toml = format!(
            "[projects.outer]\npath = \"{}\"\n[projects.inner]\npath = \"{}\"\n",
            outer.path().display(),
            inner.display()
        );
        let config_path = outer.path().join("config.toml");
        let config = load::load_config_str(&toml, &config_path).unwrap();

        let target = inner.join("dir");
        std::fs::create_dir_all(&target).unwrap();
        let (name, root) = resolve_project(&config, &std::fs::canonicalize(&target).unwrap())
            .expect("inner should match");
        assert_eq!(name, "inner");
        assert_eq!(root, std::fs::canonicalize(&inner).unwrap());
    }

    #[test]
    fn resolve_project_returns_none_outside_every_configured_root() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let toml = format!("[projects.p]\npath = \"{}\"\n", project.display());
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        assert!(resolve_project(&config, &std::fs::canonicalize(&outside).unwrap()).is_none());
    }

    #[test]
    fn reorder_chain_by_preference_floats_a_preferred_seat_within_its_own_kind() {
        let toml = "\
[accounts.codex-a]\nkind = \"codex\"\nshort = \"ca\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"<<PLACEHOLDER: a>>\"\npool = \"codex:a\"\n\
[accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"<<PLACEHOLDER: b>>\"\npool = \"codex:b\"\n\
[accounts.claude-a]\nkind = \"claude\"\nshort = \"cl\"\ncommand = \"wrap\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"<<PLACEHOLDER: c>>\"\npool = \"claude:a\"\n";
        let dir = tempfile::tempdir().unwrap();
        let config = load::load_config_str(toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let config_dir = config_dir.path();
        let mut seats = mv_state::seatstate_store::SeatMap::new();
        seats.insert(
            "codex-b".to_string(),
            mv_state::seatstate_store::SeatEntry {
                prefer: Some(true),
                ..Default::default()
            },
        );
        mv_state::seatstate_store::save(config_dir, &seats).unwrap();

        let chain = vec![
            "codex-a".to_string(),
            "claude-a".to_string(),
            "codex-b".to_string(),
        ];
        let reordered = reorder_chain_by_preference(&chain, &config.accounts, config_dir).unwrap();
        assert_eq!(reordered, vec!["codex-b", "claude-a", "codex-a"]);
    }

    #[test]
    fn reorder_chain_by_preference_leaves_an_unpreferred_chain_untouched() {
        let toml = "\
[accounts.codex-a]\nkind = \"codex\"\nshort = \"ca\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"<<PLACEHOLDER: a>>\"\npool = \"codex:a\"\n\
[accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"<<PLACEHOLDER: b>>\"\npool = \"codex:b\"\n";
        let dir = tempfile::tempdir().unwrap();
        let config = load::load_config_str(toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = dir.path().join("state");

        let chain = vec!["codex-a".to_string(), "codex-b".to_string()];
        let reordered = reorder_chain_by_preference(&chain, &config.accounts, &config_dir).unwrap();
        assert_eq!(reordered, chain);
    }

    #[test]
    fn open_task_count_reads_an_unrecorded_dispatch_as_open_and_a_result_as_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\tproject=sandbox\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        let toml = format!("[projects.sandbox]\npath = \"{}\"\n", root.display());
        let config = load::load_config_str(&toml, &root.join("config.toml")).unwrap();
        assert_eq!(live_project_open(root, &config, None).unwrap(), 1);

        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\tproject=sandbox\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-builder-aaaaaa\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        )
        .unwrap();
        assert_eq!(live_project_open(root, &config, None).unwrap(), 0);
    }

    #[test]
    fn open_task_count_excludes_a_terminal_status_file_nobody_recorded_yet() {
        // Card 20261110-b-fa4365: a lane whose own status file already
        // reads `done` has finished even though nothing has reconciled it
        // into `routing.log` yet (no `event=result` line) — it must not
        // keep holding a `max_concurrent` slot until a Nexus gets to it.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\tproject=sandbox\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20250101-builder-aaaaaa/status"),
            "done",
        )
        .unwrap();
        let toml = format!("[projects.sandbox]\npath = \"{}\"\n", root.display());
        let config = load::load_config_str(&toml, &root.join("config.toml")).unwrap();
        assert_eq!(live_project_open(root, &config, None).unwrap(), 0);

        // Without a live listing, the fleet count remains conservative
        // even with a terminal status file. A live reading can exclude a
        // settled lane without recording its outcome.
        assert_eq!(
            fleet_open_counts(&config, "", None).unwrap().0,
            1,
            "without a live listing a terminal status must not free a slot"
        );
    }

    /// Card `20261210-b-c2904d`: the project ceiling uses the same live
    /// listing lag correction as the fleet count. A 2020 unrecorded
    /// dispatch stays occupied when the listing was never asked (`None`);
    /// an empty listing frees it; a listed pane still holds the slot.
    #[test]
    fn live_project_open_frees_a_stranded_task_only_when_the_listing_is_real() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-dddddd")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-dddddd\t\
             project=sandbox\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\t\
             reason=\tbranch=main\tagent=sandbox-buil-st\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.sandbox]\npath = '{}'\n\
             [accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{}'\npool = \"codex:test\"\n",
            root.display(),
            root.display(),
        );
        let config = load::load_config_str(&toml, &root.join("config.toml")).unwrap();
        assert_eq!(
            live_project_open(root, &config, None).unwrap(),
            1,
            "a missing listing must count a stranded task"
        );
        assert_eq!(
            live_project_open(root, &config, Some(&HashMap::new())).unwrap(),
            0,
            "an empty listing must free a stranded task past grace"
        );
        let live = HashMap::from([("sandbox-buil-st".into(), "done".into())]);
        assert_eq!(
            live_project_open(root, &config, Some(&live)).unwrap(),
            1,
            "a listed pane still holds the project slot, whatever its status"
        );
    }

    /// Card `20261225-b-7005f3`: a lane that wrote a terminal status but is
    /// still working, or whose `done` tree is not known clean, holds its
    /// project's slot as it holds a fleet slot. Revert: count only tasks
    /// with no status file and the first two listed readings are 0.
    #[test]
    fn live_project_open_holds_a_terminal_lane_until_it_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let task = "20250101-builder-eeeeee";
        let task_dir = root.join(".multiverse/tasks").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done").unwrap();
        let log_path = root.join(".multiverse/routing.log");
        let log = format!(
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=sandbox\t\
             role=builder\taccount=seat\tagent=sandbox-buil-st\tbranch=multiverse/{task}\n"
        );
        std::fs::write(&log_path, &log).unwrap();
        let config = |placement: &str| {
            let toml = format!(
                "[projects.sandbox]\npath = '{}'\n{placement}\n\
                 [accounts.seat]\nkind = \"codex\"\nshort = \"st\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:test\"\n",
                root.display(),
                root.display(),
            );
            load::load_config_str(&toml, &root.join("config.toml")).unwrap()
        };
        let fleet = config("");
        let listed = |status: &str| -> HashMap<String, String> {
            HashMap::from([("sandbox-buil-st".into(), status.into())])
        };
        let open = |config: &Config, live: Option<&HashMap<String, String>>| {
            live_project_open(root, config, live).unwrap()
        };

        assert_eq!(open(&fleet, Some(&listed("working"))), 1, "still working");
        // An existing lane directory git cannot read is never known clean.
        let lane = root.join(".multiverse/worktrees").join(task);
        std::fs::create_dir_all(&lane).unwrap();
        assert_eq!(open(&fleet, Some(&listed("done"))), 1, "not known clean");
        std::fs::remove_dir_all(&lane).unwrap();
        assert_eq!(open(&fleet, Some(&listed("done"))), 0, "settled");
        assert_eq!(open(&fleet, Some(&HashMap::new())), 0, "pane gone");
        assert_eq!(open(&fleet, None), 0, "no listing");
        // An own queue's lanes are those with no status file.
        assert_eq!(
            open(&config("queue = \"own\""), Some(&listed("working"))),
            0,
            "own queue"
        );

        // The name was reissued: the working pane is the new dispatch's.
        std::fs::write(
            &log_path,
            format!("{log}{}", log.replace("eeeeee", "ffffff")),
        )
        .unwrap();
        assert_eq!(open(&fleet, Some(&listed("working"))), 1, "reissued name");
    }

    /// Card `20261225-b-d9cf34`: a lane recorded failed-to-start whose agent
    /// is working costs no slot until reconcile adopts it, then costs one.
    #[test]
    fn a_running_lane_recorded_failed_to_start_counts_again_once_adopted() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        let task = "20261220-builder-aaaaaa";
        let launch_id = "0123456789abcdef0123456789abcdef";
        let task_dir = root.join(".multiverse/tasks").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join(mv_state::tasks::LAUNCH_ID_FILE), launch_id).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-12-20T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=sandbox\t\
                 role=builder\taccount=seat\tagent=sandbox-buil-st\t\
                 branch=multiverse/{task}\tlaunch_id={launch_id}\n\
                 2026-12-20T00:06:00+00:00\tevent=result\ttask={task}\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\tpane=w1:p1\treason=not-ready-timeout\n"
            ),
        )
        .unwrap();
        let toml = format!(
            "[projects.sandbox]\npath = '{}'\n\
             [accounts.seat]\nkind = \"codex\"\nshort = \"st\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:test\"\n",
            root.display(),
            root.display(),
        );
        let config = load::load_config_str(&toml, &root.join("config.toml")).unwrap();
        let statuses = HashMap::from([("sandbox-buil-st".to_string(), "working".to_string())]);
        assert_eq!(
            live_project_open(root, &config, Some(&statuses)).unwrap(),
            0
        );

        let mut agents = FakeFleetAgents {
            live: vec![mv_state::tasks::LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("sandbox-buil-st".to_string()),
                status: Some(mv_engine::mv_herdr::envelope::AgentState::Working),
            }],
            closed: Vec::new(),
            labels: HashMap::new(),
            visible: HashMap::new(),
        }
        .with_label("w1:p1", &format!("builder seat {task}"));
        let outcome = mv_state::tasks::reconcile_project(
            root,
            mv_state::tasks::ReconcileRequest {
                only_task: None,
                close_panes: false,
                expire_stale: true,
                lease_minutes: 60,
                lease_overrides: &HashMap::new(),
                now: mv_core::time::now_utc(),
                require_live: true,
            },
            &mut agents,
        );
        assert_eq!(outcome.adopted, [task]);
        assert_eq!(
            live_project_open(root, &config, Some(&statuses)).unwrap(),
            1
        );
    }

    #[test]
    fn a_terminal_file_frees_startup_grace_only_with_a_live_non_working_reading() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let task_dir = root.join(".multiverse/tasks/20250101-builder-a00001");
        std::fs::create_dir_all(&task_dir).unwrap();
        // Stamp dispatch 5s in the past: well inside the 600s default
        // startup grace, and older than coarse Linux filesystem mtimes so
        // the freshly written status files below never predate dispatch.
        let dispatched_at = mv_core::time::format_seconds_utc(
            mv_core::time::now_utc() - time::Duration::seconds(5),
        );
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!("{dispatched_at}\tevent=dispatch\ttask=20250101-builder-a00001\trole=builder\taccount=seat\tagent=project-buil-ts\n"),
        )
        .unwrap();
        let toml = format!(
            "[projects.project]\npath = '{}'\n\
             [accounts.seat]\nkind = \"codex\"\nshort = \"ts\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:test\"\n",
            root.display(), root.display(),
        );
        let config = load::load_config_str(&toml, &root.join("config.toml")).unwrap();
        let mut live = HashMap::from([("project-buil-ts".into(), "done".into())]);
        assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 1);
        for status in ["done", "blocked", "failed"] {
            std::fs::write(task_dir.join("status"), status).unwrap();
            assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 0);
            assert_eq!(
                fleet_open_counts(&config, "", Some(&HashMap::new()))
                    .unwrap()
                    .0,
                0
            );
            assert_eq!(fleet_open_counts(&config, "", None).unwrap().0, 1);
            live.insert("project-buil-ts".into(), "working".into());
            assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 1);
            live.insert("project-buil-ts".into(), "done".into());
        }
        std::fs::write(task_dir.join("status"), "unrecognized").unwrap();
        assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 1);
        assert_eq!(
            fleet_open_counts(&config, "", Some(&HashMap::new()))
                .unwrap()
                .0,
            1
        );
    }

    #[test]
    fn fleet_open_counts_sums_every_resolvable_project_and_flags_other_floor_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let there = dir.path().join("there");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        std::fs::create_dir_all(there.join(".multiverse/tasks/20250101-builder-bbbbbb")).unwrap();
        std::fs::write(
            there.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-bbbbbb\tproject=there\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.here]\npath = \"{}\"\n[projects.there]\npath = \"{}\"\nmin_slots = 2\n",
            here.display(),
            there.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        let (fleet_open, other_floor_gaps) = fleet_open_counts(&config, "here", None).unwrap();
        assert_eq!(fleet_open, 1);
        assert_eq!(other_floor_gaps, vec![("there".to_string(), 1)]);

        let (_, no_gaps) = fleet_open_counts(&config, "there", None).unwrap();
        assert!(
            no_gaps.is_empty(),
            "the dispatched project's own floor is never listed as an 'other' gap"
        );
    }

    /// Card `20261207-b-245feb` slice C: one snapshot must walk
    /// `fleet_histories` once. The occupancy-then-`fleet_open_counts`
    /// pair this replaced walked it twice.
    #[test]
    fn fleet_capacity_snapshot_reads_histories_once() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let there = dir.path().join("there");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        std::fs::create_dir_all(there.join(".multiverse/tasks/20250101-builder-bbbbbb")).unwrap();
        std::fs::write(
            there.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-bbbbbb\tproject=there\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.here]\npath = \"{}\"\n[projects.there]\npath = \"{}\"\nmin_slots = 2\n",
            here.display(),
            there.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        reset_fleet_histories_reads();
        let _ = fleet_capacity_snapshot(&config, "here", None).unwrap();
        assert_eq!(
            fleet_histories_reads(),
            1,
            "fleet_capacity_snapshot must walk fleet histories once"
        );
    }

    /// Same two-project fixture as
    /// [`fleet_open_counts_sums_every_resolvable_project_and_flags_other_floor_gaps`]:
    /// the snapshot's occupancy and gaps equal the occupancy-then-open-counts
    /// pair, including the floor gap on `there`.
    #[test]
    fn fleet_capacity_snapshot_matches_two_call_occupancy_and_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let there = dir.path().join("there");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        std::fs::create_dir_all(there.join(".multiverse/tasks/20250101-builder-bbbbbb")).unwrap();
        std::fs::write(
            there.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-bbbbbb\tproject=there\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.here]\npath = \"{}\"\n[projects.there]\npath = \"{}\"\nmin_slots = 2\n",
            here.display(),
            there.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        let snapshot = fleet_capacity_snapshot(&config, "here", None).unwrap();
        let occupied = fleet_worker_occupancy(&config, None).unwrap();
        let (fleet_open, other_floor_gaps) = fleet_open_counts(&config, "here", None).unwrap();
        assert_eq!(snapshot.occupied, occupied);
        assert_eq!(snapshot.occupied.total(), fleet_open);
        assert_eq!(snapshot.other_floor_gaps, other_floor_gaps);
        assert_eq!(snapshot.other_floor_gaps, vec![("there".to_string(), 1)]);
    }

    /// Card `20261115-b-65fe80`, proof (a): with `max_concurrent = 2`, two
    /// worker panes plus one busy Nexus pane must refuse a third dispatch
    /// on the workers alone — swap one worker for the Nexus pane (one
    /// worker, one Nexus) and the same dispatch is allowed, because the
    /// fleet cap no longer counts the Nexus pane at all.
    #[test]
    fn fleet_open_counts_excludes_a_busy_nexus_pane_from_the_fleet_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-aaaaaa")).unwrap();
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-nexus-bbbbbb")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\tproject=here\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:01+00:00\tevent=dispatch\ttask=20250101-nexus-bbbbbb\tproject=here\trole=nexus\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        let toml = format!("[projects.here]\npath = \"{}\"\n", root.display());
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        // One worker pane, one busy Nexus pane: allowed under a cap of 2.
        let (fleet_open, _) = fleet_open_counts(&config, "here", None).unwrap();
        assert_eq!(
            fleet_open, 1,
            "the busy Nexus pane must not count toward the fleet cap"
        );
        let mut inputs = engine_dispatch::FleetCapacityInputs {
            max_concurrent: 2,
            fleet_open,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: Vec::new(),
            occupied: engine_dispatch::OccupiedList::default(),
            batch_count: 1,
        };
        assert!(engine_dispatch::check_fleet_capacity(&inputs).is_ok());

        // Two worker panes, no Nexus pane: refused on the workers alone.
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-cccccc")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\tproject=here\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:01+00:00\tevent=dispatch\ttask=20250101-builder-cccccc\tproject=here\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n",
        )
        .unwrap();
        let (fleet_open, _) = fleet_open_counts(&config, "here", None).unwrap();
        assert_eq!(fleet_open, 2);
        inputs.fleet_open = fleet_open;
        assert!(engine_dispatch::check_fleet_capacity(&inputs).is_err());
    }

    /// Card `20261116-b-8b5b22`: a failed live listing (Herdr unreachable,
    /// or never asked at all — `live_statuses: None`) must keep today's
    /// conservative count rather than ever read a dead pane's absence as
    /// "free". An unrecorded, still-status-file-less task counts toward
    /// the fleet cap regardless of whether its agent would actually still
    /// be found live — the whole point being that this is the one case
    /// `fleet_open_counts` cannot tell "stranded" from "still running" at
    /// all, so it must fail closed exactly as it always has.
    #[test]
    fn fleet_open_counts_counts_an_unrecorded_task_conservatively_when_the_live_listing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-dddddd\tproject=here\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\tagent=here-buil-st\n",
        )
        .unwrap();
        let toml = format!("[projects.here]\npath = \"{}\"\n", root.display());
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        // No live listing at all (Herdr unreachable): the task still
        // counts, even though its agent is absent from every (nonexistent)
        // listing, because an unknown must never free a slot.
        let (fleet_open, _) = fleet_open_counts(&config, "here", None).unwrap();
        assert_eq!(
            fleet_open, 1,
            "a failed live listing must count an unrecorded task conservatively, not free its slot"
        );
    }

    fn counting_fake_herdr(dir: &Path, first_body: &str, later_body: &str) -> PathBuf {
        let counter = dir.join("count");
        let script = dir.join("fake-herdr.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 n=0\n\
                 if [ -f '{counter}' ]; then n=$(cat '{counter}'); fi\n\
                 n=$((n + 1))\n\
                 printf '%s\\n' \"$n\" > '{counter}'\n\
                 if [ \"$n\" -eq 1 ]; then\n\
                 {first_body}\n\
                 else\n\
                 {later_body}\n\
                 fi\n",
                counter = counter.display(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    fn listing_config(dir: &Path) -> Config {
        let root = dir.join("here");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-dddddd\tproject=here\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\tagent=here-buil-st\n",
        )
        .unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:a\"\n[projects.here]\npath = \"{}\"\n",
            root.display()
        );
        load::load_config_str(&toml, &dir.join("config.toml")).unwrap()
    }

    /// Card `20261209-b-648fa2`: one transient non-zero `agent list` is
    /// retried; per-seat counts come back and the unreachable warning is
    /// not the success path.
    #[test]
    fn live_open_counts_recovers_after_one_failed_agent_list() {
        let dir = tempfile::tempdir().unwrap();
        let script = counting_fake_herdr(
            dir.path(),
            "exit 1",
            r#"printf '%s' '{"result":{"agents":[{"name":"here-buil-st","agent_status":"working"}]}}'"#,
        );
        let _guard = HerdrEnvGuard::set(&script);
        let config = listing_config(dir.path());

        let counts = live_open_counts(&config).unwrap();
        assert!(
            counts.is_some(),
            "retry success must yield counts, not unknown"
        );
        let calls: u32 = std::fs::read_to_string(dir.path().join("count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(calls, 2);
    }

    #[test]
    fn live_open_counts_names_nonzero_exit_when_both_attempts_fail() {
        let dir = tempfile::tempdir().unwrap();
        let script = counting_fake_herdr(dir.path(), "exit 1", "exit 1");
        let _guard = HerdrEnvGuard::set(&script);
        let config = listing_config(dir.path());

        assert!(live_open_counts(&config).unwrap().is_none());
        assert_eq!(
            unknown_seat_count_warning(Some(AgentListError::NonZeroExit)),
            "warning: open-agent count unreadable (Herdr unreachable: non-zero exit); \
             per-seat caps unchecked, fleet-wide max_concurrent still enforced"
        );
        let calls: u32 = std::fs::read_to_string(dir.path().join("count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(calls, 2);
    }

    /// A missing `agents` array on both attempts is a listing failure, not
    /// an empty roster: the fleet count stays conservative.
    #[test]
    fn missing_agents_array_on_both_attempts_fails_closed_for_the_fleet_count() {
        let dir = tempfile::tempdir().unwrap();
        let script = counting_fake_herdr(
            dir.path(),
            r#"printf '%s' '{"result":{}}'"#,
            r#"printf '%s' '{"result":{}}'"#,
        );
        let _guard = HerdrEnvGuard::set(&script);
        let config = listing_config(dir.path());

        let listing = live_agent_listing();
        assert_eq!(
            listing.as_ref().err().copied(),
            Some(AgentListError::MissingAgents)
        );
        let live_statuses = listing.ok().as_ref().and_then(checked_agent_statuses);
        assert!(live_statuses.is_none());
        let (fleet_open, _) = fleet_open_counts(&config, "here", live_statuses.as_ref()).unwrap();
        assert_eq!(
            fleet_open, 1,
            "a missing agents array must not free the unrecorded task's slot"
        );
    }

    /// Admission under the fleet lock must not retry `agent list`. A failed
    /// first attempt fails closed (the 2020 unrecorded task still occupies
    /// the only slot). A retry that then saw an empty roster would free
    /// that slot and admit — the concurrent-drain race on card
    /// `20261209-b-648fa2`.
    #[test]
    fn recheck_admission_does_not_retry_agent_list_under_the_fleet_lock() {
        let herdr_dir = tempfile::tempdir().unwrap();
        let script = counting_fake_herdr(
            herdr_dir.path(),
            "exit 1",
            r#"printf '%s' '{"result":{"agents":[]}}'"#,
        );
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();

        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        write_routing_log(
            &project,
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-dddddd\t\
             project=demo\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
             reason=\tagent=demo-scou-sa\tbranch=main\n",
        );

        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            1,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            state_dir.to_path_buf(),
            "demo".into(),
            project,
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261210-scout-eeeeee".into(),
            "work".into(),
            "test".into(),
            false,
        );
        store.no_reconcile = true;
        let _lock = store.lock_fleet().unwrap();
        let err = store.recheck_admission().unwrap_err();
        assert!(
            store.admission_fleet_full.is_some(),
            "a failed listing must fail closed on the occupied slot, got {err}"
        );
        let calls: u32 = std::fs::read_to_string(herdr_dir.path().join("count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(calls, 1, "admission must not retry agent list");
    }

    /// An agent starts outside the fleet lock, so Herdr may not list it yet
    /// when the next dispatch mints a name. Revert: return an empty set and
    /// both dispatches get the same agent name.
    #[test]
    fn unfinished_agent_names_reserves_a_dispatch_whose_agent_is_still_starting() {
        let guard = StateDirEnvGuard::new();
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("demo");
        init_git_project(&project);
        let dispatched = |task: &str, agent: &str| {
            format!(
                "2026-12-24T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=demo\t\
                 role=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
                 reason=\tagent={agent}\tbranch=main\n"
            )
        };
        write_routing_log(
            &project,
            &format!(
                "{}{}{}\
                 2026-12-24T00:01:00+00:00\tevent=started\ttask=20261224-scout-bbbbbb\tpane=w1:p2\n\
                 2026-12-24T00:01:00+00:00\tevent=result\ttask=20261224-scout-cccccc\tstatus=failed\n",
                dispatched("20261224-scout-aaaaaa", "demo-scou-sa"),
                dispatched("20261224-scout-bbbbbb", "demo-scou-running"),
                dispatched("20261224-scout-cccccc", "demo-scou-over"),
            ),
        );
        let config_path = write_grant_test_config(
            &root,
            3,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            guard._dir.path().to_path_buf(),
            "demo".into(),
            project,
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261224-scout-dddddd".into(),
            "work".into(),
            "test".into(),
            false,
        );
        let taken = store.unfinished_agent_names().unwrap();
        assert_eq!(taken, HashSet::from(["demo-scou-sa".to_string()]));
        assert_eq!(
            store.unique_agent_name("demo-scou-sa", &taken).unwrap(),
            "demo-scou-sa-2"
        );
    }

    const EMPTY_AGENT_LIST: &str = r#"printf '%s' '{"result":{"agents":[]}}'"#;

    fn agent_list_calls(herdr_dir: &Path) -> u32 {
        std::fs::read_to_string(herdr_dir.join("count"))
            .unwrap_or_else(|_| "0".into())
            .trim()
            .parse()
            .unwrap_or(0)
    }

    fn enqueue_fleet_scout(
        store: &mv_state::queue_store::QueueStore,
        task_id: &str,
        project_path: &Path,
        config_path: &Path,
    ) {
        let ticket = mv_state::queue_store::Ticket {
            schema_version: mv_state::queue_store::SCHEMA_VERSION,
            task_id: task_id.to_string(),
            project: "demo".to_string(),
            card: String::new(),
            role: "scout".to_string(),
            priority: 0,
            enqueued_at: "2026-12-10T00:00:00Z".to_string(),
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
            title: Some("Inspect".to_string()),
            column: None,
            full: false,
            from_revise: None,
        };
        let frozen = mv_engine::queue::FrozenRequest {
            schema_version: mv_engine::queue::REQUEST_SCHEMA_VERSION,
            project_path: project_path.display().to_string(),
            config_path: config_path.display().to_string(),
            task: "Inspect the local project".to_string(),
            role: "scout".to_string(),
            into: None,
            from_revise: None,
            inputs: Vec::new(),
            scope: Vec::new(),
            exclude_vendor: Vec::new(),
            prefer: Vec::new(),
            reviewing: Vec::new(),
            commits: Vec::new(),
            full: false,
            column: None,
            timeout_seconds: 60.0,
            force: false,
            title: None,
            wait: false,
            no_reconcile: true,
        };
        mv_engine::queue::enqueue(store, &ticket, "# brief\n", &frozen).unwrap();
    }

    /// Exercise the real drain against isolated history and a fake Herdr.
    /// `None` installs a directory where the routing log should be.
    fn with_drain_history(
        history: Option<&[u8]>,
        check: impl FnOnce(&mut RealDrainHost, &mv_state::queue_store::QueueStore, &Path),
    ) {
        let repo = tempfile::tempdir().unwrap();
        let project = repo.path().canonicalize().unwrap();
        init_git_project(&project);
        let herdr_dir = tempfile::tempdir().unwrap();
        let herdr_root = herdr_dir.path().canonicalize().unwrap();
        let agents_dir = herdr_root.join("herdr-agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(agents_dir.join("demo-nexu-sa.pane"), "w1:p1").unwrap();
        std::fs::write(
            agents_dir.join("demo-nexu-sa.cwd"),
            project.to_str().unwrap(),
        )
        .unwrap();
        let script = write_live_fake_herdr(&herdr_root);
        let script_path = script.canonicalize().unwrap();
        let guard = StateDirEnvGuard::with_herdr(&script_path);
        let state_dir = guard._dir.path().canonicalize().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let config_dir = cfg.path().canonicalize().unwrap();
        std::fs::create_dir_all(config_dir.join("account-a")).unwrap();
        let config_path = write_grant_test_config(
            &config_dir,
            10,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let store = mv_state::queue_store::QueueStore::new(&state_dir);
        enqueue_fleet_scout(&store, "20261222-scout-aaaaaa", &project, &config_path);
        let log = project.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        match history {
            Some(bytes) => std::fs::write(&log, bytes).unwrap(),
            None => std::fs::create_dir(&log).unwrap(),
        }
        for dir in [
            project.clone(),
            project.join(".multiverse"),
            herdr_root.clone(),
            agents_dir,
            state_dir.clone(),
            config_dir.clone(),
            config_dir.join("account-a"),
        ] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        for file in [
            config_path.clone(),
            herdr_root.join("herdr-agents/demo-nexu-sa.pane"),
            herdr_root.join("herdr-agents/demo-nexu-sa.cwd"),
        ] {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if history.is_some() {
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut host = RealDrainHost {
            check_history: true,
            config,
            config_path,
            state_dir,
            started_this_drain: Vec::new(),
            round_listing: None,
            round_histories: None,
            history_warnings: BTreeSet::new(),
        };
        check(&mut host, &store, &project);
    }

    #[test]
    fn drain_keeps_unconfigured_ticket_across_two_drains_with_visible_reason() {
        with_drain_history(Some(b""), |host, store, project| {
            host.config.projects.remove("demo").unwrap();
            let task = "20261222-scout-aaaaaa";
            let reason = "project demo is not configured; restore it in the config or run `multiverse queue cancel <task-id>` to remove a ticket";
            let frozen = mv_engine::queue::read_frozen(&host.state_dir, task).unwrap();
            for _ in 1..=2 {
                let report = mv_engine::queue::drain(
                    store,
                    mv_engine::queue::DrainSettings {
                        max_per_project: 1,
                        round_robin: true,
                    },
                    host,
                )
                .unwrap();
                assert_eq!(report.blocked, None, "{report:?}");
                assert!(report.started.is_empty(), "{report:?}");
                assert!(report.dropped.is_empty(), "{report:?}");
                assert_eq!(report.skipped.len(), 1, "{report:?}");
                assert_eq!(report.skipped[0].task_id, task);
                assert_eq!(report.skipped[0].reason, reason);
                assert!(report.warnings.is_empty(), "{report:?}");
                assert!(drain_lines(&report, None)
                    .iter()
                    .any(|line| line.contains(reason)));
                let snapshot = store.snapshot().unwrap();
                assert_eq!(snapshot.waiting.len(), 1);
                assert_eq!(snapshot.waiting[0].ticket.task_id, task);
                let telemetry = store.read_telemetry_checked().unwrap();
                let skips: Vec<_> = telemetry
                    .events
                    .iter()
                    .filter(|event| event.event == mv_state::queue_store::TelemetryKind::Skip)
                    .collect();
                assert_eq!(skips.len(), 1);
                assert!(skips
                    .iter()
                    .all(|event| event.reason.as_deref() == Some(reason)));
                let view = mv_engine::queue::list_view(mv_engine::queue::ListInputs {
                    snapshot: &snapshot,
                    telemetry: &telemetry.events,
                    now: mv_core::time::now_utc(),
                    free_slots: None,
                });
                assert_eq!(view.waiting[0].skip_reason.as_deref(), Some(reason));
                assert_eq!(
                    mv_engine::queue::read_frozen(&host.state_dir, task).unwrap(),
                    frozen
                );
                assert!(!routing_log_records_start(project, task, &mut BTreeSet::new()).unwrap());
            }
        });
    }

    /// Card e4415c: repeated ticks keep visibility without repeating telemetry.
    #[test]
    fn drain_deduplicates_five_removed_project_skips_across_three_drains() {
        with_drain_history(Some(b""), |host, store, project| {
            let tasks = [
                "20261222-scout-aaaaaa",
                "20261222-scout-bbbbbb",
                "20261222-scout-cccccc",
                "20261222-scout-dddddd",
                "20261222-scout-eeeeee",
            ];
            for task in &tasks[1..] {
                enqueue_fleet_scout(store, task, project, &host.config_path);
            }
            let configured = host.config.projects.remove("demo").unwrap();
            let reason = "project demo is not configured; restore it in the config or run `multiverse queue cancel <task-id>` to remove a ticket";
            let settings = mv_engine::queue::DrainSettings {
                max_per_project: 1,
                round_robin: true,
            };
            for _ in 0..3 {
                let report = mv_engine::queue::drain(store, settings, host).unwrap();
                assert_eq!(report.blocked, None, "{report:?}");
                assert!(report.started.is_empty(), "{report:?}");
                assert!(report.dropped.is_empty(), "{report:?}");
                assert!(report.warnings.is_empty(), "{report:?}");
                assert_eq!(report.skipped.len(), 5);
                assert!(report.skipped.iter().all(|ticket| ticket.reason == reason));
                assert_eq!(
                    drain_lines(&report, None),
                    vec![format!(
                        "queue: 5 ticket(s) still queued for demo ({reason})"
                    )]
                );
                let events = store.read_telemetry().unwrap();
                let skips: Vec<_> = events
                    .iter()
                    .filter(|event| event.event == mv_state::queue_store::TelemetryKind::Skip)
                    .collect();
                assert_eq!(skips.len(), 5);
                for task in tasks {
                    assert_eq!(
                        skips.iter().filter(|event| event.task_id == task).count(),
                        1
                    );
                }
                let snapshot = store.snapshot().unwrap();
                let view = mv_engine::queue::list_view(mv_engine::queue::ListInputs {
                    snapshot: &snapshot,
                    telemetry: &events,
                    now: mv_core::time::now_utc(),
                    free_slots: None,
                });
                assert_eq!(view.waiting.len(), 5);
                assert!(view
                    .waiting
                    .iter()
                    .all(|ticket| ticket.skip_reason.as_deref() == Some(reason)));
            }

            // A restored project can still be blocked by a different reason.
            host.config.projects.insert("demo".to_string(), configured);
            host.config.max_concurrent = 0;
            for _ in 0..2 {
                let report = mv_engine::queue::drain(store, settings, host).unwrap();
                assert_eq!(report.blocked, None, "{report:?}");
                assert!(report.started.is_empty(), "{report:?}");
                assert!(report.dropped.is_empty(), "{report:?}");
                assert!(report.warnings.is_empty(), "{report:?}");
                assert_eq!(report.skipped.len(), 5);
                let events = store.read_telemetry().unwrap();
                let skips: Vec<_> = events
                    .iter()
                    .filter(|event| event.event == mv_state::queue_store::TelemetryKind::Skip)
                    .collect();
                assert_eq!(skips.len(), 10);
                for skipped in &report.skipped {
                    assert_ne!(skipped.reason, reason);
                    assert_eq!(
                        mv_engine::queue::last_skip_reason(&events, &skipped.task_id).as_deref(),
                        Some(skipped.reason.as_str())
                    );
                    assert_eq!(
                        skips
                            .iter()
                            .filter(|event| event.task_id == skipped.task_id)
                            .count(),
                        2
                    );
                }
                assert_eq!(store.snapshot().unwrap().waiting.len(), 5);
            }
            for task in tasks {
                assert!(!routing_log_records_start(project, task, &mut BTreeSet::new()).unwrap());
            }
        });
    }

    #[test]
    fn drain_starts_waiting_ticket_after_project_is_restored() {
        with_drain_history(Some(b""), |host, store, project| {
            let configured = std::fs::read_to_string(&host.config_path).unwrap();
            write_grant_test_config(host.config_path.parent().unwrap(), 10, "", "");
            let skipped = drain_queue_checked(&host.config_path, None, true);
            assert!(
                skipped
                    .iter()
                    .any(|line| line.contains("project demo is not configured")),
                "{skipped:?}"
            );
            assert_eq!(store.snapshot().unwrap().waiting.len(), 1);
            std::fs::write(&host.config_path, configured).unwrap();
            let started = drain_queue_checked(&host.config_path, None, true);
            assert!(
                started.iter().any(|line| line
                    .starts_with("queue: started 20261222-scout-aaaaaa for demo")
                    && !line.contains("failed to start")),
                "{started:?}"
            );
            assert!(store.snapshot().unwrap().waiting.is_empty());
            assert!(routing_log_records_start(
                project,
                "20261222-scout-aaaaaa",
                &mut BTreeSet::new()
            )
            .unwrap());
        });
    }

    #[test]
    fn queue_cancel_removes_ticket_after_unconfigured_project_drain() {
        with_drain_history(Some(b""), |host, store, _| {
            write_grant_test_config(host.config_path.parent().unwrap(), 10, "", "");
            let skipped = drain_queue_checked(&host.config_path, None, true);
            assert!(
                skipped
                    .iter()
                    .any(|line| line.contains("project demo is not configured")),
                "{skipped:?}"
            );
            assert_eq!(store.snapshot().unwrap().waiting.len(), 1);
            let matches = crate::args::command()
                .try_get_matches_from([
                    "multiverse",
                    "--config",
                    host.config_path.to_str().unwrap(),
                    "queue",
                    "cancel",
                    "20261222-scout-aaaaaa",
                ])
                .unwrap();
            let result = crate::commands::run(&matches);
            assert_eq!(
                result
                    .as_ref()
                    .map_or_else(|error| error.code(), |_| crate::exit::OK),
                0
            );
            assert!(store.snapshot().unwrap().waiting.is_empty());
            let events = store.read_telemetry_checked().unwrap().events;
            assert_eq!(
                events.last().unwrap().event,
                mv_state::queue_store::TelemetryKind::Cancel
            );
        });
    }

    #[test]
    fn drain_start_skips_unconfigured_project() {
        use mv_engine::queue::{DrainHost, StartOutcome};
        with_drain_history(Some(b""), |host, store, _| {
            host.config.projects.remove("demo").unwrap();
            let ticket = &store.snapshot().unwrap().waiting[0].ticket;
            let reason = match host.start(ticket) {
                StartOutcome::Skip(reason) => reason,
                _ => panic!("an unconfigured project must skip final admission"),
            };
            assert_eq!(reason, "project demo is not configured; restore it in the config or run `multiverse queue cancel <task-id>` to remove a ticket");
            assert_eq!(host.drop_reason(ticket), None);
            assert_eq!(store.snapshot().unwrap().waiting.len(), 1);
        });
    }

    #[test]
    fn drain_still_drops_tickets_for_closed_cards() {
        use mv_engine::queue::{DrainHost, Probe, StartOutcome};
        with_drain_history(Some(b""), |host, store, project| {
            let item = mv_state::backlog::add(
                project,
                "closed card",
                "demo",
                "",
                None,
                None,
                None,
                "P2",
                None,
            )
            .unwrap();
            mv_state::backlog::done(project, &item.item, "closed in fixture", None).unwrap();
            let mut ticket = store.snapshot().unwrap().waiting.remove(0).ticket;
            ticket.card = item.item;
            let reason = format!("card {} is closed", ticket.card);
            assert_eq!(host.probe(&ticket), Probe::Drop(reason.clone()));
            match host.start(&ticket) {
                StartOutcome::Drop(actual) => assert_eq!(actual, reason),
                _ => panic!("closed cards must still drop at final admission"),
            }
        });
    }

    #[test]
    fn drain_drops_started_ticket_despite_non_utf8_history_line() {
        for event in ["dispatch", "started"] {
            let mut log = b"damaged\xff\n".to_vec();
            log.extend_from_slice(
                format!("2026-12-22T00:00:00Z\tevent={event}\ttask=20261222-scout-aaaaaa\n")
                    .as_bytes(),
            );
            with_drain_history(Some(&log), |host, store, project| {
                assert_eq!(
                    routing_log_names_task_checked(project, "20261222-scout-aaaaaa"),
                    Some(true)
                );
                let settings = mv_engine::queue::DrainSettings {
                    max_per_project: 1,
                    round_robin: true,
                };
                let report = mv_engine::queue::drain(store, settings, host).unwrap();
                assert!(report.started.is_empty(), "{report:?}");
                assert!(report.skipped.is_empty(), "{report:?}");
                assert_eq!(report.dropped.len(), 1, "{report:?}");
                assert_eq!(report.dropped[0].reason, mv_engine::queue::ALREADY_STARTED);
                assert!(store.snapshot().unwrap().waiting.is_empty());
            });
        }
    }

    #[test]
    fn drain_starts_unrecorded_ticket_despite_non_utf8_history_line() {
        let log = b"damaged\xff\n";
        with_drain_history(Some(log), |host, store, project| {
            assert_eq!(
                routing_log_names_task_checked(project, "20261222-scout-aaaaaa"),
                Some(false)
            );
            let settings = mv_engine::queue::DrainSettings {
                max_per_project: 1,
                round_robin: true,
            };
            let report = mv_engine::queue::drain(store, settings, host).unwrap();
            assert_eq!(report.started.len(), 1, "{report:?}");
            assert_eq!(report.started[0].task_id, "20261222-scout-aaaaaa");
            assert!(report.started[0].outcome.is_ok(), "{report:?}");
            assert!(report.dropped.is_empty(), "{report:?}");
            assert!(report.skipped.is_empty(), "{report:?}");
            assert!(store.snapshot().unwrap().waiting.is_empty());
            assert!(routing_log_records_start(
                project,
                "20261222-scout-aaaaaa",
                &mut BTreeSet::new()
            )
            .unwrap());
            assert!(std::fs::read(project.join(".multiverse/routing.log"))
                .unwrap()
                .starts_with(log));
        });
    }

    #[test]
    fn drain_prints_each_history_warning_once_across_tickets_and_rounds() {
        with_drain_history(Some(b"damaged\xff\n"), |host, store, project| {
            for task in ["20261222-scout-bbbbbb", "20261222-scout-cccccc"] {
                enqueue_fleet_scout(store, task, project, &host.config_path);
            }
            assert_eq!(store.snapshot().unwrap().waiting.len(), 3);
            let expected = mv_state::log::check_history(project).unwrap();
            assert_eq!(expected.len(), 1);
            let mut printed = Vec::new();
            let lines = drain_queue_checked_with_history_warnings(
                &host.config_path,
                None,
                true,
                |warning| printed.push(warning.to_owned()),
            );
            // All three tickets start in separate rounds that read damaged history.
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with("queue: started ")
                        && !line.contains("failed to start"))
                    .count(),
                3,
                "{lines:?}"
            );
            assert!(store.snapshot().unwrap().waiting.is_empty());
            assert_eq!(printed, expected);

            // A new drain must still warn, once, even for the same damage.
            enqueue_fleet_scout(store, "20261222-scout-dddddd", project, &host.config_path);
            printed.clear();
            drain_queue_checked_with_history_warnings(&host.config_path, None, true, |warning| {
                printed.push(warning.to_owned())
            });
            assert_eq!(printed, expected);
            assert!(store.snapshot().unwrap().waiting.is_empty());
        });
    }

    #[test]
    fn drain_keeps_ticket_with_visible_note_when_history_is_directory() {
        with_drain_history(None, |host, store, project| {
            let settings = mv_engine::queue::DrainSettings {
                max_per_project: 1,
                round_robin: true,
            };
            let report = mv_engine::queue::drain(store, settings, host).unwrap();
            assert!(report.started.is_empty(), "{report:?}");
            assert!(report.dropped.is_empty(), "{report:?}");
            assert_eq!(report.skipped.len(), 1, "{report:?}");
            let reason = &report.skipped[0].reason;
            assert!(reason.contains("routing history unreadable"), "{reason}");
            assert!(reason.contains("is a directory"), "{reason}");
            assert!(
                reason.contains(
                    &project
                        .join(".multiverse/routing.log")
                        .display()
                        .to_string()
                ),
                "{reason}"
            );
            let lines = drain_lines(&report, None);
            assert!(lines.iter().any(|line| line.contains(reason)), "{lines:?}");
            let waiting = store.snapshot().unwrap().waiting;
            assert_eq!(waiting.len(), 1);
            assert_eq!(waiting[0].ticket.task_id, "20261222-scout-aaaaaa");
        });
    }

    #[test]
    fn drain_start_reader_matches_exact_task_and_start_event() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let task = "20261222-scout-aaaaaa";
        assert!(!routing_log_records_start(&root, task, &mut BTreeSet::new()).unwrap());
        for (event, recorded_task, expected) in [
            ("dispatch", task.to_string(), true),
            ("started", task.to_string(), true),
            ("dispatch", format!("{task}-2"), false),
            ("result", task.to_string(), false),
        ] {
            write_routing_log(
                &root,
                &format!("2026-12-22T00:00:00Z\tevent={event}\ttask={recorded_task}\n"),
            );
            assert_eq!(
                routing_log_records_start(&root, task, &mut BTreeSet::new()).unwrap(),
                expected
            );
        }
    }

    /// Card `20261210-b-c2904d` / `20261210-b-44e471`: three fleet tickets,
    /// one stranded recorded task (conservative occupancy full, live listing
    /// empty so a fleet *and* project-ceiling slot is free), and one free
    /// slot take one `list_agents_fresh` for the round's occupancy —
    /// including probe `plan()`'s capacity recount — plus admission's own
    /// fresh read. Revert: list per Ready ticket from `capacity_source`,
    /// ignore the memo, or count the stranded task against the project
    /// ceiling, and either the counter exceeds 2 or probe returns Skip.
    #[test]
    fn drain_round_lists_agents_once_plus_admission_recheck() {
        let herdr_dir = tempfile::tempdir().unwrap();
        let script = counting_fake_herdr(herdr_dir.path(), EMPTY_AGENT_LIST, EMPTY_AGENT_LIST);
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path().to_path_buf();

        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        write_routing_log(
            &project,
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-dddddd\t\
             project=demo\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
             reason=\tagent=demo-scou-sa\tbranch=main\n",
        );

        let cfg = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cfg.path().join("account-a")).unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            1,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let store = mv_state::queue_store::QueueStore::new(&state_dir);
        let ids = [
            "20261210-scout-aaaaaa",
            "20261210-scout-bbbbbb",
            "20261210-scout-cccccc",
        ];
        for id in ids {
            enqueue_fleet_scout(&store, id, &project, &config_path);
        }

        let mut host = RealDrainHost {
            check_history: false,
            config: config.clone(),
            config_path: config_path.clone(),
            state_dir: state_dir.clone(),
            started_this_drain: Vec::new(),
            round_listing: None,
            round_histories: None,
            history_warnings: BTreeSet::new(),
        };
        assert!(
            host.blocked().is_none(),
            "pre-lock reachability must succeed"
        );
        std::fs::write(herdr_dir.path().join("count"), "0\n").unwrap();

        assert!(host.begin_round().is_none(), "round listing must succeed");
        let tickets: Vec<_> = store
            .snapshot()
            .unwrap()
            .waiting
            .into_iter()
            .map(|entry| entry.ticket)
            .collect();
        assert_eq!(tickets.len(), 3);
        for ticket in &tickets {
            assert_eq!(
                host.probe(ticket),
                mv_engine::queue::Probe::Ready,
                "{}",
                ticket.task_id
            );
        }
        assert!(!host.at_fleet_capacity());
        assert_eq!(
            agent_list_calls(herdr_dir.path()),
            1,
            "probe/capacity must reuse the round listing"
        );

        let account = config.accounts["seat-a"].clone();
        let mut admitted = RealDispatchStore::for_seat(
            config,
            state_dir,
            "demo".into(),
            project,
            Role::Scout,
            account,
            "gpt-test".into(),
            tickets[0].task_id.clone(),
            "Inspect the local project".into(),
            "test".into(),
            false,
        );
        // Production `RealDrainHost::start` sets this before admission so
        // collision rebind keeps the ticket id and does not
        // `supersede_collision_predecessor` (another `agent list`).
        admitted.queued_task = Some(tickets[0].task_id.clone());
        admitted.no_reconcile = true;
        let _lock = admitted.lock_fleet().unwrap();
        admitted.recheck_admission().unwrap();
        assert_eq!(
            agent_list_calls(herdr_dir.path()),
            2,
            "admission adds one fresh listing, not one per ticket"
        );
    }

    /// Card `20261210-b-c2904d`: a listing that fails after the pre-lock
    /// reachability check ends the round as blocked, names the kind,
    /// starts nothing, and keeps the tickets. Revert: retry per ticket
    /// (or skip them as fleet-full) and something starts or the reason
    /// loses its kind.
    #[test]
    fn drain_round_listing_failure_blocks_without_starting() {
        let herdr_dir = tempfile::tempdir().unwrap();
        let script = counting_fake_herdr(herdr_dir.path(), EMPTY_AGENT_LIST, "exit 1");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path().to_path_buf();

        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);

        let cfg = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cfg.path().join("account-a")).unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            1,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let store = mv_state::queue_store::QueueStore::new(&state_dir);
        let ids = [
            "20261210-scout-aaaaaa",
            "20261210-scout-bbbbbb",
            "20261210-scout-cccccc",
        ];
        for id in ids {
            enqueue_fleet_scout(&store, id, &project, &config_path);
        }

        let mut host = RealDrainHost {
            check_history: false,
            config,
            config_path,
            state_dir,
            started_this_drain: Vec::new(),
            round_listing: None,
            round_histories: None,
            history_warnings: BTreeSet::new(),
        };
        let settings = mv_engine::queue::DrainSettings {
            max_per_project: 1,
            round_robin: true,
        };
        let report = mv_engine::queue::drain(&store, settings, &mut host).unwrap();
        assert_eq!(
            report.blocked.as_deref(),
            Some("herdr unreachable: non-zero exit"),
            "{report:?}"
        );
        assert!(report.started.is_empty(), "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        let waiting: Vec<String> = store
            .snapshot()
            .unwrap()
            .waiting
            .into_iter()
            .map(|entry| entry.ticket.task_id)
            .collect();
        assert_eq!(
            waiting,
            ids.iter().map(|id| (*id).to_string()).collect::<Vec<_>>()
        );
        assert_eq!(
            agent_list_calls(herdr_dir.path()),
            2,
            "blocked() plus one failed fresh listing, no per-ticket retry"
        );
    }

    /// Card `20261225-b-6f856c`: `tasks --reconcile`'s drain waits on a slow
    /// Herdr for its round listing without `dispatch.lock`, so a dispatch
    /// can take it. Revert: list inside the drain's locks and the acquire
    /// finds it held.
    #[test]
    fn a_slow_reconcile_drain_listing_does_not_hold_the_fleet_lock() {
        let herdr_dir = mv_core::test_support::private_tempdir();
        let started = herdr_dir.path().join("started");
        let release = herdr_dir.path().join("release");
        // The first listing is the drain's reachability check. The round's
        // own waits for `release`, for at most 8 seconds.
        let script = counting_fake_herdr(
            herdr_dir.path(),
            EMPTY_AGENT_LIST,
            &format!(
                ": > '{}'\n\
                 tries=0\n\
                 while [ ! -f '{}' ] && [ \"$tries\" -lt 160 ]; do\n\
                 sleep 0.05\n\
                 tries=$((tries + 1))\n\
                 done\n\
                 {EMPTY_AGENT_LIST}",
                started.display(),
                release.display(),
            ),
        );
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = mv_core::test_support::private_tempdir();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        // One running lane fills the fleet, so the drain starts nothing.
        write_routing_log(
            &project,
            &format!(
                "{}\tevent=dispatch\ttask=20261225-scout-aaaaaa\tproject=demo\trole=scout\t\
                 account=seat-a\tpool=codex:a\tagent=demo-scou-aaaaaa-sa\n",
                mv_core::time::now_stamp()
            ),
        );
        let cfg = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(cfg.path().join("account-a")).unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            1,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let store = mv_state::queue_store::QueueStore::new(guard._dir.path());
        let task = "20261225-scout-bbbbbb";
        enqueue_fleet_scout(&store, task, &project, &config_path);

        let draining = std::thread::spawn(move || drain_queue_for_reconcile(&config_path, None));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !started.exists() && !draining.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let listing_began = started.exists();
        let lock_was_free = mv_core::lock::acquire(
            &guard._dir.path().join(FLEET_LOCK_FILENAME),
            "fleet",
            Duration::ZERO,
        )
        .is_ok();
        std::fs::write(&release, "").unwrap();
        let lines = draining.join().unwrap();

        assert!(listing_began, "the round never listed agents: {lines:?}");
        assert!(lock_was_free, "the drain held dispatch.lock");
        assert!(
            lines.len() == 1 && lines[0].contains(&format!("queue: still queued {task} for demo")),
            "{lines:?}"
        );
    }

    /// A round blocked after this drain already started a ticket says the
    /// drain stopped, not that it started nothing. Revert: print
    /// "nothing started" whenever `blocked` is set and the first line lies.
    #[test]
    fn drain_lines_say_stopped_when_a_later_round_blocks() {
        let mut report = mv_engine::queue::DrainReport {
            blocked: Some("herdr unreachable: non-zero exit".to_string()),
            ..Default::default()
        };
        assert_eq!(
            drain_lines(&report, None),
            vec!["queue: nothing started (herdr unreachable: non-zero exit)".to_string()]
        );
        report.started.push(mv_engine::queue::DrainedStart {
            task_id: "20261210-scout-aaaaaa".to_string(),
            project: "demo".to_string(),
            outcome: Ok("Scout on seat-a in pane w1:p1".to_string()),
        });
        assert_eq!(
            drain_lines(&report, None),
            vec![
                "queue: stopped (herdr unreachable: non-zero exit)".to_string(),
                "queue: started 20261210-scout-aaaaaa for demo: Scout on seat-a in pane w1:p1"
                    .to_string(),
            ]
        );
    }

    /// Card 20261219-b-fffec3: a drain run for project `alpha` walked the
    /// whole fleet's queue, and `beta`'s ceiling skip printed with no
    /// project, reading as alpha's. Revert the project from the still-queued
    /// or dropped line (or the scope filter) and the first assertion fails;
    /// drop the fold and beta's ceiling reason prints in alpha's run.
    #[test]
    fn drain_lines_name_each_project_and_fold_other_projects_skips() {
        let ticket = |task: &str, project: &str, reason: &str| mv_engine::queue::DrainedTicket {
            task_id: task.to_string(),
            project: project.to_string(),
            reason: reason.to_string(),
        };
        let ceiling = "project already has 2 agent(s) running and its ceiling is 2; \
                       nothing was started";
        let report = mv_engine::queue::DrainReport {
            started: vec![mv_engine::queue::DrainedStart {
                task_id: "20261219-scout-cccccc".to_string(),
                project: "beta".to_string(),
                outcome: Ok("Scout on seat-a in pane w1:p1".to_string()),
            }],
            dropped: vec![ticket("20261219-builder-dddddd", "beta", "card closed")],
            skipped: vec![
                ticket("20261219-builder-aaaaaa", "alpha", "fairness"),
                ticket("20261219-builder-871366", "beta", ceiling),
                ticket("20261219-critic-eeeeee", "beta", "critic-quota-floor"),
            ],
            ..Default::default()
        };
        let alpha = ["alpha".to_string()];
        let scoped = drain_lines(&report, Some(&alpha));
        assert_eq!(
            scoped,
            vec![
                "queue: started 20261219-scout-cccccc for beta: Scout on seat-a in pane w1:p1"
                    .to_string(),
                "queue: dropped 20261219-builder-dddddd for beta (card closed)".to_string(),
                "queue: still queued 20261219-builder-aaaaaa for alpha (fairness)".to_string(),
                "queue: 2 tickets for other projects still queued (see `multiverse queue`)"
                    .to_string(),
            ]
        );
        assert!(
            !scoped.iter().any(|line| line.contains("ceiling")),
            "beta's ceiling must not print in alpha's run: {scoped:?}"
        );

        // The whole fleet (sweep, the hub): every line, each with its project.
        let fleet = drain_lines(&report, None);
        assert_eq!(
            fleet[2..],
            [
                "queue: still queued 20261219-builder-aaaaaa for alpha (fairness)".to_string(),
                format!("queue: still queued 20261219-builder-871366 for beta ({ceiling})"),
                "queue: still queued 20261219-critic-eeeeee for beta (critic-quota-floor)"
                    .to_string(),
            ]
        );

        // One out-of-scope ticket reads in the singular.
        let beta_only = mv_engine::queue::DrainReport {
            skipped: vec![ticket("20261219-builder-871366", "beta", ceiling)],
            ..Default::default()
        };
        assert_eq!(
            drain_lines(&beta_only, Some(&alpha)),
            vec![
                "queue: 1 ticket for another project still queued (see `multiverse queue`)"
                    .to_string()
            ]
        );
    }

    /// Group by the final reason per ticket, preserving project and scope.
    #[test]
    fn drain_lines_group_skips_by_project_and_reason_after_ticket_deduplication() {
        let ticket = |task: &str, project: &str, reason: &str| mv_engine::queue::DrainedTicket {
            task_id: task.to_string(),
            project: project.to_string(),
            reason: reason.to_string(),
        };
        let report = mv_engine::queue::DrainReport {
            started: vec![mv_engine::queue::DrainedStart {
                task_id: "started".into(),
                project: "alpha".into(),
                outcome: Ok("prompted".into()),
            }],
            skipped: vec![
                ticket("a", "alpha", "workers full"),
                ticket("b", "alpha", "workers full"),
                ticket("c", "beta", "workers full"),
                ticket("d", "alpha", "critic-quota-floor"),
                ticket("e", "alpha", "fairness"),
                ticket("e", "alpha", "workers full"),
                ticket("b", "alpha", "workers full"),
                ticket("started", "alpha", "workers full"),
            ],
            ..Default::default()
        };
        assert_eq!(
            drain_lines(&report, None),
            vec![
                "queue: started started for alpha: prompted",
                "queue: 3 ticket(s) still queued for alpha (workers full)",
                "queue: still queued c for beta (workers full)",
                "queue: still queued d for alpha (critic-quota-floor)",
            ]
        );
        assert_eq!(
            drain_lines(&report, Some(&["alpha".to_string()])),
            vec![
                "queue: started started for alpha: prompted",
                "queue: 3 ticket(s) still queued for alpha (workers full)",
                "queue: still queued d for alpha (critic-quota-floor)",
                "queue: 1 ticket for another project still queued (see `multiverse queue`)",
            ]
        );
    }

    #[test]
    fn unknown_seat_count_warning_inserts_the_kind_after_unreachable() {
        assert_eq!(
            unknown_seat_count_warning(None),
            "warning: open-agent count unreadable (Herdr unreachable); \
             per-seat caps unchecked, fleet-wide max_concurrent still enforced"
        );
        assert_eq!(
            unknown_seat_count_warning(Some(AgentListError::Timeout { timeout_secs: 10.0 })),
            "warning: open-agent count unreadable (Herdr unreachable: timeout after 10s); \
             per-seat caps unchecked, fleet-wide max_concurrent still enforced"
        );
    }

    /// The card `20261122-b-4ad223` fleet: three working Claude lanes, two
    /// parked at their prompt on a background shell (Herdr says `done`),
    /// and one that wrote `done` nobody has recorded yet — all dispatched
    /// long past any startup grace, at `max_concurrent = 5`. Returns the
    /// config and Herdr's listing (agent name to `agent_status`).
    fn waiting_on_shell_fleet(dir: &Path) -> (Config, HashMap<String, String>) {
        let root = dir.join("delta");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let mut log = String::new();
        let mut live = HashMap::new();
        let statuses = ["working", "working", "working", "done", "done", "done"];
        for (index, status) in statuses.into_iter().enumerate() {
            let n = index + 1;
            let id = format!("20261122-builder-d0000{n}");
            let name = if n == 1 {
                "delta-buil-cl".to_string()
            } else {
                format!("delta-buil-cl-{n}")
            };
            log.push_str(&format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={id}\tproject=delta\trole=builder\taccount=claude-a\tagent={name}\tbranch=main\n\
                 2020-01-01T00:00:00+00:00\tevent=started\ttask={id}\tpane=w1:p{n}\n"
            ));
            live.insert(name, status.to_string());
        }
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();
        let status_dir = root.join(".multiverse/tasks/20261122-builder-d00006");
        std::fs::create_dir_all(&status_dir).unwrap();
        std::fs::write(status_dir.join("status"), "done\n").unwrap();
        let toml = format!(
            "max_concurrent = 5\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"cl\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"/tmp\"\npool = \"claude:a\"\n\
             [projects.delta]\npath = \"{}\"\n",
            root.display()
        );
        let config = load::load_config_str(&toml, &dir.join("config.toml")).unwrap();
        (config, live)
    }

    /// Three working and two waiting-on-shell lanes hold capacity. The
    /// terminal, non-working sixth lane does not, even before reconcile.
    /// A failed listing remains conservative and counts all six.
    #[test]
    fn a_full_waiting_on_shell_fleet_refuses_and_names_the_workers_count() {
        let dir = tempfile::tempdir().unwrap();
        let (config, live) = waiting_on_shell_fleet(dir.path());

        let (live_open, _) = fleet_open_counts(&config, "", Some(&live)).unwrap();
        assert_eq!(
            live_open, 5,
            "only unsettled lanes hold capacity on a live listing"
        );
        let (conservative_open, _) = fleet_open_counts(&config, "", None).unwrap();
        assert_eq!(conservative_open, 6);

        let occupied = fleet_worker_occupancy(&config, Some(&live)).unwrap();
        assert_eq!(
            occupied,
            engine_dispatch::OccupiedList {
                task_ids: vec![
                    "20261122-builder-d00001".into(),
                    "20261122-builder-d00002".into(),
                    "20261122-builder-d00003".into(),
                    "20261122-builder-d00004".into(),
                    "20261122-builder-d00005".into(),
                ],
                untagged: 0,
            }
        );
        let inputs = engine_dispatch::FleetCapacityInputs {
            max_concurrent: config.max_concurrent,
            fleet_open: live_open,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: Vec::new(),
            occupied: occupied.clone(),
            batch_count: 1,
        };
        let refusal = engine_dispatch::check_fleet_capacity(&inputs).unwrap_err();
        let expected = format!(
            "workers 5/5: 5 agent(s) already running and max_concurrent is 5; nothing was started\n\
             counted: {}",
            occupied.task_ids.join(", ")
        );
        assert_eq!(refusal.to_string(), expected);
        assert_eq!(
            refusal.to_string().lines().next(),
            Some(
                "workers 5/5: 5 agent(s) already running and max_concurrent is 5; nothing was started"
            )
        );
        match to_engine_error(refusal, "Builder", "delta") {
            // Exactly one `workers N/CAP` prefix (card `20261122-b-8a6be8`).
            EngineError::NeedsConfig(text) => assert_eq!(text, expected),
            other => panic!("expected a NeedsConfig refusal, got {other:?}"),
        }

        // Removing the already-settled lane changes nothing. A parked
        // lane disappearing past startup grace frees one more slot.
        let mut gone = live.clone();
        gone.remove("delta-buil-cl-6");
        assert_eq!(fleet_open_counts(&config, "", Some(&gone)).unwrap().0, 5);
        gone.remove("delta-buil-cl-5");
        assert_eq!(fleet_open_counts(&config, "", Some(&gone)).unwrap().0, 4);
        // Herdr's done/idle status alone never establishes completion.
        // A terminal file on a still-working lane cannot free capacity.
        let mut working = live.clone();
        working.insert("delta-buil-cl-6".into(), "working".into());
        assert_eq!(fleet_open_counts(&config, "", Some(&working)).unwrap().0, 6);
    }

    /// A reissued agent name: an older done-unrecorded dispatch and the
    /// newer working one share `delta-buil-cl`. Herdr lists that name
    /// once, so it holds one slot — the newest dispatch answers for it,
    /// the same join `workers` makes — never two.
    #[test]
    fn fleet_open_counts_counts_a_reissued_agent_name_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\tproject=here\trole=builder\taccount=seat\tagent=here-buil-st\tbranch=main\n\
             2020-01-01T01:00:00+00:00\tevent=dispatch\ttask=20250101-builder-bbbbbb\tproject=here\trole=builder\taccount=seat\tagent=here-buil-st\tbranch=main\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20250101-builder-aaaaaa/status"),
            "done",
        )
        .unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:test\"\n\
             [projects.here]\npath = \"{}\"\n",
            root.display()
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let live = HashMap::from([("here-buil-st".to_string(), "working".to_string())]);

        assert_eq!(fleet_open_counts(&config, "", None).unwrap().0, 1);
        assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 1);
    }

    /// Card `20261207-b-4cee5a`: occupancy labels (and therefore the
    /// fleet-cap refusal) count the same rows `workers N/CAP` does — idle
    /// and done-unrecorded live panes hold a slot; a Nexus pane, a
    /// recorded pane, and an own-queue lane do not; an untracked
    /// dispatched name does.
    #[test]
    fn fleet_occupancy_matches_workers_count_across_nexus_idle_and_own_queue() {
        let dir = tempfile::tempdir().unwrap();
        let fleet = dir.path().join("fleet");
        let own = dir.path().join("own");
        std::fs::create_dir_all(fleet.join(".multiverse")).unwrap();
        std::fs::create_dir_all(own.join(".multiverse")).unwrap();
        std::fs::write(
            fleet.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-aaaaaa\tproject=fleet\trole=builder\taccount=seat-b\tagent=fleet-buil-sb\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-aaaaaa\tpane=w1:p1\n\
             2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-bbbbbb\tproject=fleet\trole=builder\taccount=seat-b\tagent=fleet-buil-sb-2\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-bbbbbb\tpane=w1:p2\n\
             2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-cccccc\tproject=fleet\trole=builder\taccount=seat-b\tagent=fleet-buil-sb-3\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-cccccc\tpane=w1:p3\n\
             2020-01-01T00:00:01+00:00\tevent=result\ttask=20261207-builder-cccccc\tstatus=done\tstate=done\tpane=w1:p3\n\
             2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-nexus-dddddd\tproject=fleet\trole=nexus\taccount=seat-b\tagent=fleet-nexu-sb\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-nexus-dddddd\tpane=w1:p4\n",
        )
        .unwrap();
        std::fs::write(
            own.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-scout-eeeeee\tproject=own\trole=scout\taccount=seat-a\tagent=own-scou-sa\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-scout-eeeeee\tpane=w1:p5\n",
        )
        .unwrap();
        let toml = format!(
            "max_concurrent = 2\n\
             [accounts.seat-a]\nkind = \"codex\"\nshort = \"sa\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:a\"\n\
             [accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\
             [projects.fleet]\npath = \"{}\"\n\
             [projects.fleet.chains]\nbuilder = [\"seat-b\"]\nscout = [\"seat-b\"]\n\
             [projects.own]\npath = \"{}\"\nqueue = \"own\"\nmax_lanes = 2\nseat = \"seat-a\"\n\
             [projects.own.chains]\nscout = [\"seat-a\"]\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n\
             [roles.scout]\nwrite_scope = \"none\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\
             [roles.scout.models]\ncodex = \"gpt-test\"\n",
            fleet.display(),
            own.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let live = HashMap::from([
            ("fleet-buil-sb".into(), "working".into()),
            ("fleet-buil-sb-2".into(), "idle".into()),
            ("fleet-buil-sb-3".into(), "done".into()),
            ("fleet-nexu-sb".into(), "working".into()),
            ("own-scou-sa".into(), "working".into()),
            ("fleet-scou-sb".into(), "working".into()),
        ]);
        let occupied = fleet_worker_occupancy(&config, Some(&live)).unwrap();
        assert_eq!(
            occupied,
            engine_dispatch::OccupiedList {
                task_ids: vec![
                    "20261207-builder-aaaaaa".to_string(),
                    "20261207-builder-bbbbbb".to_string(),
                ],
                untagged: 1,
            },
            "{occupied:?}"
        );
        assert_eq!(
            fleet_open_counts(&config, "", Some(&live)).unwrap().0,
            occupied.total()
        );
        let refusal =
            engine_dispatch::check_fleet_capacity(&engine_dispatch::FleetCapacityInputs {
                max_concurrent: config.max_concurrent,
                fleet_open: occupied.total(),
                project_open: 0,
                project_min_slots: 0,
                project_max_slots: None,
                other_floor_gaps: Vec::new(),
                occupied,
                batch_count: 1,
            })
            .unwrap_err()
            .to_string();
        assert_eq!(
            refusal,
            "workers 3/2: 3 agent(s) already running and max_concurrent is 2; nothing was started\n\
             counted: 20261207-builder-aaaaaa, 20261207-builder-bbbbbb (+1 untagged)"
        );
        assert!(!refusal.contains("fleet-scou-sb"), "{refusal}");
    }

    /// Card 20261221-b-9df998: both name indexes are built before any
    /// task or live-status iteration, independently of fleet size. Keep
    /// the scanning helpers out of this shared count/cap path.
    #[test]
    fn fleet_worker_count_builds_name_indexes_once_before_iteration() {
        let source = include_str!("dispatch.rs");
        let occupancy = source
            .split_once("pub(super) fn fleet_worker_occupancy_from_tagged<'a>(")
            .unwrap()
            .1
            .split_once("/// Live `agent_status` for `task`.")
            .unwrap()
            .0;
        let body = occupancy
            .split_once(") -> engine_dispatch::OccupiedList {")
            .unwrap()
            .1
            .trim_start();
        assert!(body.starts_with(concat!(
            "let worker_names = super::workers::WorkerNames::new(config);\n",
            "    let nexus_names = super::workers::NexusNames::new(config);\n",
        )));
        for constructor in ["WorkerNames::new(", "NexusNames::new("] {
            assert_eq!(occupancy.matches(constructor).count(), 1, "{constructor}");
        }
        for scan in [
            "super::workers::recognize(",
            "super::workers::is_dispatched_name(",
            "super::workers::is_nexus_session_name(",
        ] {
            assert!(!occupancy.contains(scan), "per-name config scan: {scan}");
        }
    }

    /// Critic `20261207-critic-6d67cb` / card `20261207-b-4cee5a`: an empty
    /// task id carrying pane/agent values and a live untracked dispatched pane
    /// both count as `untagged` and never leak pane text or agent names into
    /// the refusal message.
    #[test]
    fn fleet_occupancy_counts_empty_task_id_and_untracked_panes_as_untagged_without_pane_or_agent_names(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let fleet = dir.path().join("fleet");
        std::fs::create_dir_all(fleet.join(".multiverse")).unwrap();
        let toml = format!(
            "max_concurrent = 2\n\
             [accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\
             [projects.fleet]\npath = \"{}\"\n\
             [projects.fleet.chains]\nbuilder = [\"seat-b\"]\nscout = [\"seat-b\"]\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n\
             [roles.scout]\nwrite_scope = \"none\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\
             [roles.scout.models]\ncodex = \"gpt-test\"\n",
            fleet.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let old = time::macros::datetime!(2020-01-01 00:00:00 UTC);
        let tracked = mv_state::tasks::SweepTask {
            task_id: "20261207-builder-aaaaaa".into(),
            branch: "main".into(),
            role: "builder".into(),
            pane: Some("w1:p1".into()),
            file_status: None,
            unrecognized_status: None,
            recorded: false,
            agent: Some("fleet-buil-sb".into()),
            account: Some("seat-b".into()),
            launch_id: None,
            dispatched_at: Some(old),
            started_at: Some(old),
            dispatch_ordinal: 1,
            status: None,
            outcome_state: None,
            outcome_ordinal: None,
            revisions: 0,
        };
        let empty_id = mv_state::tasks::SweepTask {
            task_id: String::new(),
            branch: "main".into(),
            role: "builder".into(),
            pane: Some("w9:p99-private-pane".into()),
            file_status: None,
            unrecognized_status: None,
            recorded: false,
            agent: Some("fleet-buil-sb-2".into()),
            account: Some("seat-b".into()),
            launch_id: None,
            dispatched_at: Some(old),
            started_at: Some(old),
            dispatch_ordinal: 2,
            status: None,
            outcome_state: None,
            outcome_ordinal: None,
            revisions: 0,
        };
        let live = HashMap::from([
            ("fleet-buil-sb".into(), "working".into()),
            ("fleet-buil-sb-2".into(), "working".into()),
            ("fleet-scou-sb-9".into(), "working".into()),
        ]);
        let tagged = [
            (fleet.as_path(), &tracked, true),
            (fleet.as_path(), &empty_id, true),
        ];
        let occupied = fleet_worker_occupancy_from_tagged(&config, tagged, Some(&live));
        assert_eq!(
            occupied,
            engine_dispatch::OccupiedList {
                task_ids: vec!["20261207-builder-aaaaaa".to_string()],
                untagged: 2,
            }
        );
        assert_eq!(
            fleet_worker_count_from_tagged(&config, tagged, Some(&live)),
            3
        );
        let refusal =
            engine_dispatch::check_fleet_capacity(&engine_dispatch::FleetCapacityInputs {
                max_concurrent: config.max_concurrent,
                fleet_open: occupied.total(),
                project_open: 0,
                project_min_slots: 0,
                project_max_slots: None,
                other_floor_gaps: Vec::new(),
                occupied,
                batch_count: 1,
            })
            .unwrap_err()
            .to_string();
        assert_eq!(
            refusal,
            "workers 3/2: 3 agent(s) already running and max_concurrent is 2; nothing was started\n\
             counted: 20261207-builder-aaaaaa (+2 untagged)"
        );
        for forbidden in [
            "w9:p99-private-pane",
            "fleet-buil-sb",
            "fleet-buil-sb-2",
            "fleet-scou-sb-9",
            "pane ",
            "agent ",
            "untracked",
        ] {
            assert!(
                !refusal.contains(forbidden),
                "refusal leaked {forbidden:?}: {refusal}"
            );
        }
    }

    fn occupancy_task(
        task_id: &str,
        agent: Option<&str>,
        pane: Option<&str>,
        file_status: Option<mv_state::tasks::TaskStatus>,
    ) -> mv_state::tasks::SweepTask {
        let old = time::macros::datetime!(2020-01-01 00:00:00 UTC);
        mv_state::tasks::SweepTask {
            task_id: task_id.into(),
            branch: "main".into(),
            role: "builder".into(),
            pane: pane.map(str::to_string),
            file_status,
            unrecognized_status: None,
            recorded: false,
            agent: agent.map(str::to_string),
            account: Some("seat-b".into()),
            launch_id: None,
            dispatched_at: Some(old),
            started_at: Some(old),
            dispatch_ordinal: 1,
            status: None,
            outcome_state: None,
            outcome_ordinal: None,
            revisions: 0,
        }
    }

    /// Critic 97b294: occupancy keys working-state by agent name while
    /// reconcile keys by pane. A pane-only task (`agent` missing) must
    /// still hold a slot when its pane is live.
    #[test]
    fn fleet_occupancy_counts_a_pane_only_task_by_pane() {
        let dir = tempfile::tempdir().unwrap();
        let fleet = dir.path().join("fleet");
        std::fs::create_dir_all(fleet.join(".multiverse")).unwrap();
        let toml = format!(
            "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\
             [projects.fleet]\npath = \"{}\"\n\
             [projects.fleet.chains]\nbuilder = [\"seat-b\"]\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n",
            fleet.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let pane_only = occupancy_task("20261207-builder-pane01", None, Some("w1:p9"), None);
        let live = HashMap::from([("w1:p9".into(), "working".into())]);
        let tagged = [(fleet.as_path(), &pane_only, true)];
        assert_eq!(
            fleet_worker_occupancy_from_tagged(&config, tagged, Some(&live)).total(),
            1,
            "a live pane-only task must hold a fleet slot"
        );
        assert_eq!(
            fleet_worker_count_from_tagged(&config, tagged, Some(&HashMap::new())),
            0,
            "a pane-only task whose pane is gone (past grace) must not hold a slot"
        );
    }

    /// Same join through `sweep_tasks` / `fleet_open_counts` / `fleet_working_count`:
    /// a dispatch with no `agent=` and a `started` pane is counted by pane.
    #[test]
    fn fleet_open_counts_and_working_count_a_pane_only_routing_log_task() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-pane01\tproject=here\trole=builder\taccount=seat\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-pane01\tpane=w1:p9\n",
        )
        .unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:test\"\n\
             [projects.here]\npath = \"{}\"\n",
            root.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let live = HashMap::from([("w1:p9".into(), "working".into())]);
        assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 1);
        assert_eq!(fleet_working_count(&config, &live).unwrap(), 1);
        assert_eq!(
            fleet_open_counts(&config, "", Some(&HashMap::new()))
                .unwrap()
                .0,
            0
        );
        assert_eq!(fleet_working_count(&config, &HashMap::new()).unwrap(), 0);
    }

    #[test]
    fn fleet_open_counts_ignores_done_lane_state_but_holds_untracked_work() {
        let _herdr = HerdrEnvGuard::set(Path::new("/usr/bin/false"));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        let task = "20261219-builder-aaaaaa";
        let lane = root.join(".multiverse/worktrees").join(task);
        std::fs::create_dir_all(&lane).unwrap();
        git(&lane, &["init", "-q", "-b", "main"]);
        git(&lane, &["commit", "-q", "--allow-empty", "-m", "init"]);
        for task_dir in [
            root.join(".multiverse/tasks").join(task),
            lane.join(".multiverse/tasks").join(task),
        ] {
            std::fs::create_dir_all(&task_dir).unwrap();
            std::fs::write(task_dir.join("status"), "done").unwrap();
        }
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=here\trole=builder\taccount=seat\tagent=here-buil-st\tbranch=multiverse/{task}\n"
            ),
        )
        .unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n\
             [projects.here]\npath = \"{}\"\n",
            dir.path().display(),
            root.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        assert_eq!(
            super::super::board_data::cached_lane_porcelain(
                &root,
                task,
                &mut super::super::board_data::LaneProbeCache::new(),
            )
            .as_deref(),
            Some("?? .multiverse/\n"),
        );
        let live = HashMap::from([("here-buil-st".into(), "done".into())]);
        assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 0);

        std::fs::write(lane.join("untracked.rs"), "// unfinished\n").unwrap();
        assert_eq!(fleet_open_counts(&config, "", Some(&live)).unwrap().0, 1);
    }

    /// Critic 97b294: `cached_lane_porcelain` returning None for an
    /// existing lane (git unreadable) must hold the slot. A missing
    /// worktree is still not dirty by omission and may free it.
    #[test]
    fn fleet_open_counts_holds_a_slot_when_lane_porcelain_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        let task = "20250101-builder-aaaaaa";
        std::fs::create_dir_all(root.join(".multiverse/tasks").join(task)).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks").join(task).join("status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=here\trole=builder\taccount=seat\tagent=here-buil-st\tbranch=main\n"
            ),
        )
        .unwrap();
        // Directory exists but is not a git worktree, so `git status
        // --porcelain` fails and `cached_lane_porcelain` returns None.
        std::fs::create_dir_all(root.join(".multiverse/worktrees").join(task)).unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:test\"\n\
             [projects.here]\npath = \"{}\"\n",
            root.display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let live = HashMap::from([("here-buil-st".into(), "done".into())]);
        assert_eq!(
            fleet_open_counts(&config, "", Some(&live)).unwrap().0,
            1,
            "unreadable porcelain on an existing lane must not free a slot"
        );

        std::fs::remove_dir_all(root.join(".multiverse/worktrees").join(task)).unwrap();
        assert_eq!(
            fleet_open_counts(&config, "", Some(&live)).unwrap().0,
            0,
            "a gone worktree is never dirty by omission"
        );
    }

    /// Card `20261225-b-a60e0f`: admission recounts under `dispatch.lock`,
    /// so a `git status` that never answers must be cut off, and its `done`
    /// lane must keep its slot. The same bound covers the two gits a drain
    /// runs under that lock to clear an unrecorded start. Runs in a child
    /// copy of this test binary: `PATH` is process-wide, and every parallel
    /// test that runs git would otherwise find the fake. Revert: go back to
    /// `Command::output()` and each call waits out the fake's sleep.
    #[test]
    fn a_hung_git_cannot_hold_the_admission_recount() {
        const CHILD: &str = "MV_CLI_HUNG_GIT_CHILD";
        let Some(fake) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let dir = mv_core::test_support::private_tempdir();
            let git = dir.path().join("git");
            // Answers "clean" at once until `git.hang` exists beside it.
            std::fs::write(
                &git,
                "#!/bin/sh\nif [ -e \"$0.hang\" ]; then exec sleep 120; fi\nexit 0\n",
            )
            .unwrap();
            std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
            let path = module_path!();
            let name = format!(
                "{}::a_hung_git_cannot_hold_the_admission_recount",
                path.split_once("::").map_or(path, |(_, rest)| rest)
            );
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, dir.path())
                .env("HERDR_BIN_PATH", "/usr/bin/false")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        dir.path().display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "child failed\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let root = fake.join("here");
        let task = "20250101-builder-aaaaaa";
        let task_dir = root.join(".multiverse/tasks").join(task);
        let lane = root.join(".multiverse/worktrees").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(task_dir.join("status"), "done").unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=here\trole=builder\taccount=seat\tagent=here-buil-st\tbranch=multiverse/{task}\n"
            ),
        )
        .unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"st\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n\
             [projects.here]\npath = \"{}\"\n",
            fake.display(),
            root.display(),
        );
        let config = load::load_config_str(&toml, &fake.join("config.toml")).unwrap();
        let live = HashMap::from([("here-buil-st".into(), "done".into())]);
        let recount = || {
            fleet_capacity_snapshot(&config, "", Some(&live))
                .unwrap()
                .occupied
                .total()
        };
        // The fake is the git being asked, and its clean answer frees the
        // slot, so only the hang below can be what holds it.
        assert_eq!(recount(), 0);

        std::fs::write(fake.join("git.hang"), "").unwrap();
        super::super::board_data::set_lane_git_timeout(Duration::from_millis(200));
        let started = Instant::now();
        assert_eq!(recount(), 1, "an unanswered lane must keep its slot");
        let status = lane_has_uncommitted_changes(&lane, &BTreeMap::new()).unwrap_err();
        assert!(status.contains("no answer within"), "{status}");
        let remove = lane_git(&root, &["worktree", "remove", "--force", "gone"]).unwrap_err();
        assert!(remove.contains("no answer within"), "{remove}");
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "three hung gits took {:?}",
            started.elapsed()
        );
    }

    fn ok_result(payload: serde_json::Value) -> CommandResult {
        CommandResult {
            argv: Vec::new(),
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
            payload: Some(payload),
            protocol_error: None,
        }
    }

    /// Card `20261117-b-d49eb3`: an exit-0 reply with a `result` object but
    /// no usable `agents` array is a listing failure, not an empty roster —
    /// [`checked_agent_statuses`] must read it as `None`, the same as the
    /// unreachable-Herdr case [`fleet_open_counts_counts_an_unrecorded_task_conservatively_when_the_live_listing_fails`]
    /// above already proves `fleet_open_counts` fails closed on.
    #[test]
    fn checked_agent_statuses_fails_closed_on_a_missing_or_non_array_agents_field() {
        assert!(
            checked_agent_statuses(&ok_result(serde_json::json!({"result": {}}))).is_none(),
            "no agents field at all must read as a listing failure"
        );
        assert!(
            checked_agent_statuses(&ok_result(serde_json::json!({"result": {"agents": {}}})))
                .is_none(),
            "a non-array agents field must read as a listing failure"
        );
    }

    /// An `agents` array that is present but empty is a real "nobody live"
    /// answer, not a listing failure — it must still fold to `Some(empty)`.
    #[test]
    fn checked_agent_statuses_accepts_a_genuinely_empty_agents_array() {
        assert_eq!(
            checked_agent_statuses(&ok_result(serde_json::json!({"result": {"agents": []}}))),
            Some(HashMap::new())
        );
    }

    #[test]
    fn agent_status_by_name_indexes_pane_id_so_pane_only_tasks_can_join() {
        let statuses = agent_status_by_name(&ok_result(serde_json::json!({
            "result": {
                "agents": [
                    {
                        "name": "here-buil-st",
                        "pane_id": "w1:p9",
                        "agent_status": "working"
                    }
                ]
            }
        })));
        assert_eq!(
            statuses.get("here-buil-st").map(String::as_str),
            Some("working")
        );
        assert_eq!(statuses.get("w1:p9").map(String::as_str), Some("working"));
    }

    /// Card `20261105-fixer-9d070c`: before this task, a seat's open count
    /// came only from Herdr's own `agent list` reply (`live_seat_counts`),
    /// with no fallback for a pane Herdr has not caught up on yet — exactly
    /// the race `accounts.py`'s own `_started_recently` grace window exists
    /// to close (two dispatches landing seconds apart on a cap-1 seat, both
    /// reading it as free). A task whose `event=started` line is recent and
    /// whose agent is entirely absent from Herdr's listing must still count
    /// as open; the same task well past its grace window must not.
    #[test]
    fn grace_open_counts_credits_an_unrecorded_task_herdr_has_not_caught_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-se\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let statuses = HashMap::new();
        let latest = latest_tasks_by_agent(&config);

        let just_after_started = time::macros::datetime!(2020-01-01 00:05:30 UTC);
        let counts = grace_open_counts(&config, &statuses, &latest, just_after_started);
        assert_eq!(counts.get("se"), Some(&1), "within the grace window");

        let long_after_started = time::macros::datetime!(2020-01-01 01:00:00 UTC);
        let counts = grace_open_counts(&config, &statuses, &latest, long_after_started);
        assert_eq!(
            counts.get("se"),
            None,
            "past the grace window, this is back to whatever Herdr's listing says"
        );

        // Already counted by `live_seat_counts` (Herdr lists it `working`):
        // the grace window must not double-count it.
        let mut listed = HashMap::new();
        listed.insert("mv-fixer-1-se".to_string(), "working".to_string());
        let counts = grace_open_counts(&config, &listed, &latest, just_after_started);
        assert_eq!(
            counts.get("se"),
            None,
            "already open per Herdr's own listing — grace adds nothing more"
        );
    }

    /// Critic finding 3, card `20261105-b-5e4d10`: Python's
    /// `_OPEN_AGENT_STATES` is `(WORKING, BLOCKED)` only — `UNKNOWN` is
    /// deliberately excluded, "not evidence of anything, open or
    /// otherwise". A pane Herdr reports `unknown` (a flaky/just-restarted
    /// Herdr) must not hold a seat's cap hostage.
    #[test]
    fn is_open_agent_status_excludes_unknown() {
        assert!(is_open_agent_status("working"));
        assert!(is_open_agent_status("blocked"));
        assert!(!is_open_agent_status("unknown"));
        assert!(!is_open_agent_status("idle"));
        assert!(!is_open_agent_status("done"));
    }

    /// Critic finding 4, card `20261105-b-5e4d10`: a reissued agent name
    /// (the previous occupant is no longer live, so `naming.py`'s scheme
    /// reissues it) can leave two unrecorded routing-log records — one
    /// stale, one current — sharing one `agent=` name. `grace_open_counts`
    /// must credit the seat once per *name*, not once per record, matching
    /// Python's own `latest` dict (`accounts.py:769-781`).
    #[test]
    fn grace_open_counts_dedups_latest_task_per_reissued_agent_name() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-fixer-bbbbbb")).unwrap();
        // Two unrecorded dispatches reuse the same agent name
        // (`mv-fixer-1-se`) — the second (`bbbbbb`) is the live one; the
        // first (`aaaaaa`)'s pane already died without ever being recorded.
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-se\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T00:10:00+00:00\tevent=dispatch\ttask=20250101-fixer-bbbbbb\tproject=p\trole=fixer\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-se\tbranch=main\n\
             2020-01-01T00:11:00+00:00\tevent=started\ttask=20250101-fixer-bbbbbb\tpane=w2:p1\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let statuses = HashMap::new();
        let latest = latest_tasks_by_agent(&config);
        assert_eq!(
            latest.get("mv-fixer-1-se").map(|t| t.task_id.as_str()),
            Some("20250101-fixer-bbbbbb"),
            "the newer dispatch (higher dispatch_ordinal) wins the name"
        );

        let within_grace = time::macros::datetime!(2020-01-01 00:11:30 UTC);
        let counts = grace_open_counts(&config, &statuses, &latest, within_grace);
        assert_eq!(
            counts.get("se"),
            Some(&1),
            "one reissued name must credit the seat once, not once per stale record"
        );
    }

    /// Critic finding 5, card `20261105-b-5e4d10`: an agent's account is
    /// attributed from the dispatch record that started it (`task.account`
    /// off the routing log), never guessed from a trailing `-<short>`
    /// segment of its live name — Python's `open_agent_counts`
    /// (`accounts.py:769-800`). A pane whose name happens to end in a
    /// configured short code, but was never dispatched by this lane (a
    /// human's own interactive seat, a hand-started pane), must not count
    /// against that seat.
    #[test]
    fn live_seat_counts_attributes_by_dispatch_record_not_name_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            // Dispatched under account "seat" (short "se"), but its own
            // agent name ends in "-zz" — a short this config does not
            // define at all, so a name-suffix guess would find nothing.
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-zz\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let latest = latest_tasks_by_agent(&config);

        let mut statuses = HashMap::new();
        statuses.insert("mv-fixer-1-zz".to_string(), "working".to_string());
        let counts = live_seat_counts(&statuses, &latest, &config);
        assert_eq!(
            counts.get("se"),
            Some(&1),
            "attributed via the dispatch record's account, not the name's own -zz suffix"
        );

        // A pane whose name ends in a *real* configured short, but that
        // this lane never dispatched (so it has no routing-log record at
        // all), must contribute to no seat's count.
        let mut unrecorded = HashMap::new();
        unrecorded.insert("a-human-pane-se".to_string(), "working".to_string());
        let counts = live_seat_counts(&unrecorded, &latest, &config);
        assert_eq!(
            counts.get("se"),
            None,
            "a name not found in any project's log must not be guessed from its own suffix"
        );
    }

    /// Card `20261115-b-65fe80`, proof (b): a seat's open-agent cap counts
    /// worker panes only — a busy Nexus pane dispatched to this same
    /// account must not occupy any of its cap, so a cap-1 seat hosting one
    /// Nexus pane still has room for one worker.
    #[test]
    fn live_seat_counts_excludes_a_busy_nexus_pane() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-nexus-aaaaaa")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-nexus-aaaaaa\tproject=p\trole=nexus\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-nexus-1-se\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let latest = latest_tasks_by_agent(&config);

        let mut statuses = HashMap::new();
        statuses.insert("mv-nexus-1-se".to_string(), "working".to_string());
        let counts = live_seat_counts(&statuses, &latest, &config);
        assert_eq!(
            counts.get("se"),
            None,
            "a busy Nexus pane must not occupy the seat's worker cap"
        );
    }

    /// Python `open_agent_counts` (`accounts.py:798-804`): when the
    /// dispatch record's `account=` is no longer a config key (the seat
    /// was renamed), recover it from the agent name's trailing short
    /// after `strip_instance_suffix`, via `account_by_short`. A recorded
    /// task under the old name must still hold the live seat's cap.
    #[test]
    fn live_seat_counts_recovers_a_renamed_account_from_the_agent_name_short() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-se\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let latest = latest_tasks_by_agent(&config);

        let mut statuses = HashMap::new();
        statuses.insert("mv-fixer-1-se".to_string(), "working".to_string());
        let counts = live_seat_counts(&statuses, &latest, &config);
        assert_eq!(
            counts.get("se"),
            Some(&1),
            "a task recorded under a since-renamed account name must still count via the agent-name short"
        );

        // Instance suffix (`-2`) is stripped before the short is read,
        // matching `naming.strip_instance_suffix`.
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-se-2\tbranch=main\n",
        )
        .unwrap();
        let latest = latest_tasks_by_agent(&config);
        let mut suffixed = HashMap::new();
        suffixed.insert("mv-fixer-se-2".to_string(), "working".to_string());
        let counts = live_seat_counts(&suffixed, &latest, &config);
        assert_eq!(
            counts.get("se"),
            Some(&1),
            "the instance suffix is not the short; strip it first"
        );

        // A trailing token that is not a configured short still contributes
        // nothing — the fallback is a lookup, not a guess.
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-zz\tbranch=main\n",
        )
        .unwrap();
        let latest = latest_tasks_by_agent(&config);
        let mut unknown_short = HashMap::new();
        unknown_short.insert("mv-fixer-1-zz".to_string(), "working".to_string());
        let counts = live_seat_counts(&unknown_short, &latest, &config);
        assert_eq!(
            counts.get("se"),
            None,
            "an unknown name-suffix must not be attributed to a live seat"
        );
    }

    /// Same rename fallback as [`mv_engine::seatstate::working_cap_counts`], applied to the
    /// startup-grace window (`grace_open_counts`): an unrecorded task
    /// whose `account=` is gone from config still credits the live short
    /// while Herdr has not caught up.
    #[test]
    fn grace_open_counts_recovers_a_renamed_account_from_the_agent_name_short() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20250101-fixer-aaaaaa")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\tproject=p\trole=fixer\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=mv-fixer-1-se\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let statuses = HashMap::new();
        let latest = latest_tasks_by_agent(&config);
        let just_after_started = time::macros::datetime!(2020-01-01 00:05:30 UTC);
        let counts = grace_open_counts(&config, &statuses, &latest, just_after_started);
        assert_eq!(
            counts.get("se"),
            Some(&1),
            "grace must credit the live short when the recorded account name is gone"
        );
    }

    fn pane_only_seat_config(project: &Path, dir: &Path) -> Config {
        let toml = format!(
            "[projects.p]\npath = \"{}\"\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            project.display(),
            dir.display(),
        );
        load::load_config_str(&toml, &dir.join("config.toml")).unwrap()
    }

    fn write_pane_only_routing_log(project: &Path) {
        std::fs::create_dir_all(project.join(".multiverse/tasks/20261207-builder-pane01")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-pane01\tproject=p\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-pane01\tpane=w1:p9\n",
        )
        .unwrap();
    }

    fn write_named_seat_routing_log(project: &Path) {
        std::fs::create_dir_all(project.join(".multiverse/tasks/20261207-builder-named1")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-named1\tproject=p\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tagent=here-buil-se\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-named1\tpane=w1:p9\n",
        )
        .unwrap();
    }

    /// Card `20261211-b-9cfbb4`: a pane-only routing-log task (no `agent=`)
    /// whose pane is listed `working` occupies the dispatch account's seat
    /// cap, the same count a named task produces. Revert check: restore
    /// `latest_tasks_by_agent` to insert only `task.agent` and this count
    /// is missing while the named control below still returns 1.
    #[test]
    fn live_seat_counts_counts_a_pane_only_working_task_against_its_dispatch_account() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        write_pane_only_routing_log(&project);
        let config = pane_only_seat_config(&project, dir.path());
        let latest = latest_tasks_by_agent(&config);
        assert!(
            latest.contains_key("w1:p9"),
            "a pane-only task must be keyed by its pane"
        );

        let mut statuses = HashMap::new();
        statuses.insert("w1:p9".to_string(), "working".to_string());
        let pane_only = live_seat_counts(&statuses, &latest, &config);

        write_named_seat_routing_log(&project);
        let named_latest = latest_tasks_by_agent(&config);
        let mut named_statuses = HashMap::new();
        named_statuses.insert("here-buil-se".to_string(), "working".to_string());
        let named = live_seat_counts(&named_statuses, &named_latest, &config);
        assert_eq!(
            pane_only.get("se"),
            Some(&1),
            "a live pane-only worker must occupy the routing-log account's cap"
        );
        assert_eq!(
            pane_only.get("se"),
            named.get("se"),
            "pane-only and named occupancy of the same seat must match"
        );
    }

    /// Card `20261211-b-9cfbb4`: the same pane-only task with its pane
    /// absent and past startup grace does not occupy the seat — matching
    /// [`is_task_pane_still_open`]. Revert check: credit every unrecorded
    /// pane-only row in `grace_open_counts` without the grace window and
    /// this returns 1.
    #[test]
    fn live_seat_counts_frees_a_pane_only_task_whose_pane_is_gone_past_grace() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        write_pane_only_routing_log(&project);
        let config = pane_only_seat_config(&project, dir.path());
        let latest = latest_tasks_by_agent(&config);
        let statuses = HashMap::new();
        let counts = live_seat_counts(&statuses, &latest, &config);
        assert_eq!(
            counts.get("se"),
            None,
            "an unlisted pane-only task is not live-open"
        );
        let past_grace = time::macros::datetime!(2020-01-01 01:00:00 UTC);
        let grace = grace_open_counts(&config, &statuses, &latest, past_grace);
        assert_eq!(
            grace.get("se"),
            None,
            "past grace, a gone pane-only pane must free the seat"
        );
        let pane_only = latest.get("w1:p9").expect("pane-only keyed by pane");
        assert!(
            !is_task_pane_still_open(&config, pane_only, Some(&statuses)),
            "is_task_pane_still_open's past-grace rule must match the seat-cap fold"
        );
    }

    /// Card `20261211-b-9cfbb4`: a listing that cannot be asked must still
    /// count the pane-only task, the same fail-closed rule
    /// [`is_task_pane_still_open`] applies to a named task. Revert check:
    /// drop the `live_statuses` `None => true` arm in
    /// `is_task_pane_still_open` and this is false.
    #[test]
    fn is_task_pane_still_open_fails_closed_for_a_pane_only_task_when_the_listing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        write_pane_only_routing_log(&project);
        let config = pane_only_seat_config(&project, dir.path());
        let latest = latest_tasks_by_agent(&config);
        let pane_only = latest.get("w1:p9").expect("pane-only keyed by pane");
        assert!(
            is_task_pane_still_open(&config, pane_only, None),
            "a failed listing must not free a pane-only task"
        );
        assert_eq!(
            fleet_open_counts(&config, "", None).unwrap().0,
            1,
            "fleet occupancy must keep the pane-only slot when the listing fails"
        );
        write_named_seat_routing_log(&project);
        let named_latest = latest_tasks_by_agent(&config);
        let named = named_latest
            .get("here-buil-se")
            .expect("named task keyed by agent");
        assert_eq!(
            is_task_pane_still_open(&config, pane_only, None),
            is_task_pane_still_open(&config, named, None),
            "fail-closed must apply identically to pane-only and named tasks"
        );
    }

    /// Card `20261211-b-9cfbb4`: grace must not double-count a pane-only
    /// task Herdr already lists as working. Revert check: restore
    /// `already_open` to a name-only `statuses.get(agent)` lookup and this
    /// credits the seat a second time.
    #[test]
    fn grace_open_counts_does_not_double_count_a_listed_pane_only_task() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        write_pane_only_routing_log(&project);
        let config = pane_only_seat_config(&project, dir.path());
        let latest = latest_tasks_by_agent(&config);
        let mut listed = HashMap::new();
        listed.insert("w1:p9".to_string(), "working".to_string());
        let just_after_started = time::macros::datetime!(2020-01-01 00:00:30 UTC);
        let counts = grace_open_counts(&config, &listed, &latest, just_after_started);
        assert_eq!(
            counts.get("se"),
            None,
            "already open per Herdr's listing — grace adds nothing more"
        );
        let unlisted = HashMap::new();
        let counts = grace_open_counts(&config, &unlisted, &latest, just_after_started);
        assert_eq!(
            counts.get("se"),
            Some(&1),
            "within grace and unlisted, a pane-only task still credits the seat"
        );
    }

    /// Card `20261211-b-9cfbb4`: a cap-1 seat holding a pane-only working
    /// pane refuses the next dispatch with the same `at cap: 1/1 open
    /// agents` text a named task produces. Revert check: restore
    /// `latest_tasks_by_agent` to insert only `task.agent` and the
    /// pane-only plan selects the seat instead of refusing.
    #[test]
    fn a_cap1_seat_refuses_the_next_dispatch_for_a_pane_only_working_task() {
        let pane_only_agents =
            r#"[{"name":"here-buil-se","pane_id":"w1:p9","agent_status":"working"}]"#;
        let named_agents =
            r#"[{"name":"demo-scou-sa","pane_id":"w1:p9","agent_status":"working"}]"#;
        let pane_only_log =
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-scout-pane01\tproject=demo\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-scout-pane01\tpane=w1:p9\n";
        let named_log =
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-scout-named1\tproject=demo\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\treason=\tagent=demo-scou-sa\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-scout-named1\tpane=w1:p9\n";

        let pane_only_text = cap1_plan_refusal(pane_only_agents, pane_only_log);
        let named_text = cap1_plan_refusal(named_agents, named_log);
        assert!(
            pane_only_text.contains("at cap: 1/1 open agents"),
            "pane-only working pane must refuse a cap-1 seat: {pane_only_text}"
        );
        assert!(
            named_text.contains("at cap: 1/1 open agents"),
            "named working pane is the control refusal: {named_text}"
        );
        let pane_line = pane_only_text
            .lines()
            .find(|line| line.contains("at cap: 1/1 open agents"))
            .expect("pane-only refusal names the cap");
        let named_line = named_text
            .lines()
            .find(|line| line.contains("at cap: 1/1 open agents"))
            .expect("named refusal names the cap");
        assert_eq!(
            pane_line, named_line,
            "pane-only and named cap refusals must use the same text"
        );
    }

    /// Card `20261211-b-9cfbb4`: the same pane-only task with an empty
    /// listing, past grace, frees the cap-1 seat so the next dispatch is
    /// selected. Revert check: count every unrecorded pane-only row as
    /// open regardless of listing/grace and this plan refuses.
    #[test]
    fn a_cap1_seat_admits_when_a_pane_only_task_is_gone_past_grace() {
        let script = write_fake_herdr_agents("[]");
        let _guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            10,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n\
                 [seats.seat-a]\nmax_lanes = 1\n",
                project.display()
            ),
            "",
        );
        write_routing_log(
            &project,
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-scout-pane01\tproject=demo\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-scout-pane01\tpane=w1:p9\n",
        );
        let request = grant_dispatch_request(&project, &config_path, "scout", true);
        let plan = RealEngine
            .plan(&request)
            .expect("past-grace gone pane must free the seat");
        assert!(
            plan.dry_run_report.contains("seat-a"),
            "cap-1 seat must be selected once the pane-only occupant is gone: {}",
            plan.dry_run_report
        );
    }

    fn cap1_plan_refusal(agents_json: &str, routing_log: &str) -> String {
        let script = write_fake_herdr_agents(agents_json);
        let _guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            10,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n\
                 [seats.seat-a]\nmax_lanes = 1\n",
                project.display()
            ),
            "",
        );
        write_routing_log(&project, routing_log);
        let request = grant_dispatch_request(&project, &config_path, "scout", true);
        match RealEngine.plan(&request) {
            Ok(plan) => panic!("expected a cap refusal, got plan:\n{}", plan.dry_run_report),
            Err(err) => super::engine_error_text(err),
        }
    }

    /// Critic finding 3 / card `20261102-b-47a7b3`: `--role` is new input
    /// (`mv_config::roles::Role::from_config_key`'s own doc comment), so a
    /// retired name must be refused by `RealEngine` itself, not only by the
    /// `commands::mod::validate` `WORKER_ROLES` check upstream of it —
    /// `conformance/role_translate.py` already rewrites every recorded
    /// scenario's `--role fixer`-style argv to the current name before it
    /// reaches Rust, so this file's own parsing was the one place still
    /// using `::from_any_config_key` (a history-reader, not a write-surface,
    /// parse) for a CLI flag.
    #[test]
    fn dispatch_role_flag_refuses_a_retired_name() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[projects.p]\npath = \"{}\"\n", project.display()),
        )
        .unwrap();
        let request = Request {
            project_path: project.display().to_string(),
            task: "task text".into(),
            role: Some("fixer".into()),
            into: None,
            from_revise: None,
            inputs: Vec::new(),
            scope: Vec::new(),
            exclude_vendor: Vec::new(),
            prefer: Vec::new(),
            reviewing: Vec::new(),
            commits: Vec::new(),
            full: false,
            column: None,
            timeout_seconds: 900.0,
            force: false,
            title: None,
            wait_for_seat: false,
            wait_for_seat_seconds: None,
            wait: false,
            dry_run: true,
            no_reconcile: false,
            config_override: Some(config_path.display().to_string()),
            no_queue: false,
        };
        let error = RealEngine.plan(&request).unwrap_err();
        match error {
            EngineError::NeedsConfig(message) => assert!(message.contains("fixer")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn real_halt_reads_the_shared_halt_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let halt = RealHalt {
            state_dir: dir.path(),
        };
        assert_eq!(halt.read(), Ok(None));

        std::fs::write(
            dir.path().join("halt.state"),
            "true\nmaintenance\n2026-11-02T00:00:00+00:00\n",
        )
        .unwrap();
        let active = halt.read().unwrap().expect("halt is active");
        assert_eq!(active.reason, "maintenance");
        assert_eq!(
            active.since.as_deref(),
            Some("2026-11-02T00:00:00+00:00"),
            "the recorded wall-clock timestamp must reach DispatchError::FleetHaltActive's \
             Display, not an Instant with no on-disk representation"
        );
    }

    /// Conformance seed 50003: Python's `DispatchRunner.dispatch` (the
    /// runner both `dispatch` and `council` share) never reads the fleet
    /// halt at all — only `cli.py`'s `dispatch`-specific `cmd_dispatch`/
    /// `_run_dispatch` do, and `council.py` calls the shared runner
    /// directly, bypassing both. A council seat refusing on halt here
    /// applies a dispatch-only rule to a command Python exempts entirely.
    #[test]
    fn a_halted_fleet_refuses_a_dispatch_seat_before_pane_creation_but_exempts_a_council_seat() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            config_dir.path().join("halt.state"),
            "true\nfuzz maintenance\n2026-11-02T00:00:00+00:00\n",
        )
        .unwrap();

        let mut dispatch_store = store_for(
            &project,
            config_dir.path(),
            Role::Scout,
            "20261102-scout-ffffff",
        );
        let error = dispatch_store
            .check_halt_before_pane_creation()
            .unwrap_err();
        assert!(error.to_string().contains("fleet halted since"), "{error}");

        let mut council_store = store_for(
            &project,
            config_dir.path(),
            Role::Council,
            "20261102-council-ffffff",
        );
        assert!(council_store.check_halt_before_pane_creation().is_ok());
    }

    // --- --into lane adoption (critic finding 1, card 20261102-b-0a4062) --

    fn git(dir: &Path, args: &[&str]) {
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
    }

    fn seat_account(config_dir: &Path) -> Account {
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n",
            config_dir.display()
        );
        let dir = tempfile::tempdir().unwrap();
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        config.accounts["seat"].clone()
    }

    #[test]
    fn dispatch_admission_errors_name_each_store_and_exit_one() {
        let _guard = HerdrEnvGuard::unreachable();
        for filename in ["breaker-state.json", "seat-state.json"] {
            for directory in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().canonicalize().unwrap();
                let account = seat_account(&root);
                let quota = selector::QuotaSnapshot::load(Default::default(), &root).unwrap();
                let path = root.join(filename);
                if directory {
                    std::fs::create_dir(&path).unwrap();
                } else {
                    std::fs::write(&path, b"{not json").unwrap();
                }
                let error = if filename == "breaker-state.json" {
                    selector::QuotaSnapshot::load(Default::default(), &root).unwrap_err()
                } else {
                    seat_from_account(&account, &root, &None, &quota, None).unwrap_err()
                };
                let failure = to_failure(to_engine_error(error.into(), "Scout", "demo"));
                assert_eq!(failure.code(), 1);
                assert!(
                    failure.to_string().contains(&path.display().to_string()),
                    "{failure}"
                );
                assert!(failure.to_string().contains("aside to reset"), "{failure}");
                if directory {
                    assert!(path.is_dir());
                } else {
                    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
                }
            }
        }
    }

    #[test]
    fn dispatch_missing_admission_stores_keep_uncapped_lent_defaults() {
        let _guard = HerdrEnvGuard::unreachable();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let quota = selector::QuotaSnapshot::load(Default::default(), &root).unwrap();
        let seat = seat_from_account(&seat_account(&root), &root, &None, &quota, None).unwrap();
        assert_eq!(seat.cap, None);
        assert!(seat.lent);
        assert!(quota.breakers.is_empty());
    }

    /// Card `20261219-b-888291`: an `--into` round resolves citations at
    /// its own launch, finding the adopted lane's earlier result there.
    #[test]
    fn into_round_copies_a_result_cited_from_the_adopted_lane() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let _herdr = HerdrEnvGuard::unreachable();
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        let existing = worktrees.create("20261101-builder-aaaaaa", "HEAD").unwrap();
        let earlier = existing
            .path
            .join(".multiverse/tasks/20261101-builder-aaaaaa");
        std::fs::create_dir_all(&earlier).unwrap();
        std::fs::write(earlier.join("result.md"), "earlier result\n").unwrap();
        std::fs::write(earlier.join("status"), "done\n").unwrap();

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261102-builder-bbbbbb",
        );
        store.task_text = "finish what 20261101-builder-aaaaaa started".into();
        store.write_scope = "declared".into();
        store.into = Some("20261101-builder-aaaaaa".into());
        let launch = store.prepare().unwrap();
        let relative =
            ".multiverse/tasks/20261102-builder-bbbbbb/cited/20261101-builder-aaaaaa.result.md";
        assert!(launch.brief.contains(&format!(
            "- `{relative}` — 20261101-builder-aaaaaa's result.md, from lane `20261101-builder-aaaaaa`\n"
        )));
        // `runner::write_brief` creates the task directory before this hook.
        std::fs::create_dir_all(launch.cwd.join(".multiverse/tasks/20261102-builder-bbbbbb"))
            .unwrap();
        store.record_dispatch(&launch).unwrap();
        let copy = existing.path.join(relative);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "earlier result\n");
        assert_eq!(
            std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }

    #[test]
    fn into_adopts_the_existing_lanes_worktree_instead_of_creating_a_fresh_one() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let _herdr = HerdrEnvGuard::unreachable();
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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

        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        let existing = worktrees.create("20261101-builder-aaaaaa", "HEAD").unwrap();
        std::fs::write(existing.path.join("earlier-work.txt"), "earlier work\n").unwrap();

        let config_dir = tempfile::tempdir().unwrap();
        let account = seat_account(config_dir.path());
        let empty_config_dir = tempfile::tempdir().unwrap();
        let empty_config =
            load::load_config_str("", &empty_config_dir.path().join("config.toml")).unwrap();
        let mut store = RealDispatchStore::for_seat(
            empty_config,
            config_dir.path().to_path_buf(),
            "p".into(),
            project.clone(),
            Role::Builder,
            account,
            "test-model".into(),
            "20261102-builder-bbbbbb".into(),
            "continue the earlier work".into(),
            "test".into(),
            false,
        );
        store.write_scope = "declared".into();
        store.into = Some("20261101-builder-aaaaaa".into());

        let launch = store.prepare().unwrap();
        assert_eq!(launch.cwd, existing.path);
        assert!(launch.cwd.join("earlier-work.txt").exists());
        assert_eq!(launch.task_id, "20261102-builder-bbbbbb");
    }

    /// Card `20261205-b-7bc954`: `--into` used to skip collision rebind, so
    /// a leftover failed-to-start of the same derived id made `write_brief`
    /// die with `File exists (os error 17)`. Leftovers in the adopted lane,
    /// a routing-log failed-to-start, or an evidence capture all mint `-2`.
    #[test]
    fn into_rebinding_skips_a_failed_to_start_id_and_mints_a_suffix() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let _herdr = HerdrEnvGuard::unreachable();
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        let existing = worktrees.create("20261101-builder-aaaaaa", "HEAD").unwrap();
        let colliding = "20261102-builder-bbbbbb";

        let leftover = existing.path.join(".multiverse/tasks").join(colliding);
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("brief.md"), "previous attempt\n").unwrap();
        std::fs::write(leftover.join("failed-start-pane.txt"), "agy not ready\n").unwrap();
        // Adopt still requires a terminal occupant outcome. Failed-to-start
        // writes the leftover dir *and* a routing-log `status=failed` result
        // (`has_terminal_outcome_in`); without the log line, adopt refuses
        // `missing terminal status` before rebind can mint `-2`.
        std::fs::create_dir_all(project.join(".multiverse")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T00:00:00Z\tevent=result\ttask={colliding}\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\treason=not-ready-timeout\n"
            ),
        )
        .unwrap();

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(&project, config_dir.path(), Role::Builder, colliding);
        store.write_scope = "declared".into();
        store.into = Some("20261101-builder-aaaaaa".into());
        assert_eq!(
            store.collision_rebind(colliding).unwrap(),
            format!("{colliding}-2")
        );
        let launch = store.prepare().unwrap();
        assert_eq!(launch.cwd, existing.path);
        assert_eq!(launch.task_id, format!("{colliding}-2"));
    }

    #[test]
    fn into_rebinding_skips_a_routing_log_or_evidence_failed_to_start() {
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let colliding = "20261102-builder-bbbbbb";
        std::fs::create_dir_all(project.join(".multiverse")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            format!(
                "2026-12-06T00:00:00Z\tevent=result\ttask={colliding}\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\treason=not-ready-timeout\n"
            ),
        )
        .unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(&project, config_dir.path(), Role::Builder, colliding);
        store.write_scope = "declared".into();
        store.into = Some("20261101-builder-aaaaaa".into());
        assert_eq!(
            store.collision_rebind(colliding).unwrap(),
            format!("{colliding}-2")
        );

        std::fs::remove_file(project.join(".multiverse/routing.log")).unwrap();
        let evidence = project.join(".multiverse/evidence");
        std::fs::create_dir_all(&evidence).unwrap();
        std::fs::write(
            evidence.join(format!("{colliding}-failed-start-pane.txt")),
            "pane\n",
        )
        .unwrap();
        assert_eq!(
            store.collision_rebind(colliding).unwrap(),
            format!("{colliding}-2")
        );
        assert_eq!(
            store.collision_rebind(&format!("{colliding}-2")).unwrap(),
            format!("{colliding}-2")
        );
    }

    // --- card 20261105-b-50b425: a claude seat's trust args, from `prepare` -

    #[test]
    fn prepare_gives_a_claude_seat_the_same_trust_args_whether_dispatch_or_council_built_it() {
        // `for_seat` is `RealDispatchStore`'s own council constructor, but
        // `prepare` is the one method both it and `new`'s ordinary dispatch
        // share — so a claude seat built either way must come out of this
        // same `prepare` call with Python's `Card.agent_args` claude-branch
        // shape (`--permission-mode bypassPermissions` plus
        // `--disallowedTools` and its rules), not just the bare
        // `--model`/`--effort` native args.
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"claude\"\nshort = \"cl\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"{}\"\n\
             pool = \"claude:test\"\ncommand = \"fake-claude\"\n",
            config_dir.path().join("claude-home").display(),
        );
        let account_config_dir = tempfile::tempdir().unwrap();
        let config =
            load::load_config_str(&toml, &account_config_dir.path().join("config.toml")).unwrap();
        let account = config.accounts["seat"].clone();

        let empty_config_dir = tempfile::tempdir().unwrap();
        let empty_config =
            load::load_config_str("", &empty_config_dir.path().join("config.toml")).unwrap();
        let mut store = RealDispatchStore::for_seat(
            empty_config,
            config_dir.path().to_path_buf(),
            "p".into(),
            project.clone(),
            Role::Council,
            account,
            "claude-test".into(),
            "20261106-council-aaaaaa".into(),
            "question text".into(),
            "test".into(),
            false,
        );

        let launch = store.prepare().unwrap();
        assert_eq!(launch.command.as_deref(), Some("fake-claude"));
        assert!(launch
            .native_args
            .windows(2)
            .any(|w| w == ["--permission-mode", "bypassPermissions"]));
        let disallowed = launch
            .native_args
            .iter()
            .position(|a| a == "--disallowedTools")
            .expect("--disallowedTools must be carried");
        let rules = &launch.native_args[disallowed + 1..];
        assert!(rules.iter().any(|r| r == "Bash(git push *)"));
        assert!(rules.iter().any(|r| r == "Bash(herdr)"));
        // `for_seat` with no `[roles.council]` entry in `empty_config`
        // defaults `write_scope` to `"none"` — a reader, which carries the
        // extra `Bash(rm *)` and worktrees-deny rules `trust::
        // claude_specialist_launch_args` only adds for `write_scope ==
        // "none"`.
        assert!(rules.iter().any(|r| r == "Bash(rm *)"));
        assert!(rules.iter().any(|r| r.contains(".multiverse/worktrees")));
    }

    /// Sets `HERDR_PANE_ID` for one test and restores it on drop. A live
    /// dispatch refuses without a current pane; CI runs outside Herdr.
    struct PaneIdEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl PaneIdEnvGuard {
        fn set(pane: &str) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("HERDR_PANE_ID");
            std::env::set_var("HERDR_PANE_ID", pane);
            Self {
                previous,
                _lock: held,
            }
        }
    }

    impl Drop for PaneIdEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HERDR_PANE_ID", value),
                None => std::env::remove_var("HERDR_PANE_ID"),
            }
        }
    }

    /// Guards `HOME` the same way `worktrees::herdr_env::HerdrEnvGuard`
    /// guards `HERDR_BIN_PATH` (a lock plus restore-on-drop), kept local
    /// to this test since no other test in this file touches `HOME`.
    struct HomeEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl HomeEnvGuard {
        fn lock() -> std::sync::MutexGuard<'static, ()> {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            LOCK.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn unset() -> Self {
            let held = Self::lock();
            let previous = std::env::var_os("HOME");
            std::env::remove_var("HOME");
            Self {
                previous,
                _lock: held,
            }
        }

        fn set(home: &Path) -> Self {
            let held = Self::lock();
            let previous = std::env::var_os("HOME");
            std::env::set_var("HOME", home);
            Self {
                previous,
                _lock: held,
            }
        }
    }

    impl Drop for HomeEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    // --- card 20261106-reviewer-abf805: HOME-unset must anchor a claude
    // seat's deny-list rules at the passwd home, not `/` --------------

    #[test]
    fn prepare_with_home_unset_anchors_claude_deny_rules_at_the_passwd_home_not_root() {
        let _home = HomeEnvGuard::unset();
        let passwd_home = mv_config::load::resolve_home_dir()
            .expect("the test process must have a resolvable passwd home");
        assert_ne!(
            passwd_home,
            PathBuf::from("/"),
            "test environment has no real passwd home to distinguish from the bug's \
             `/` fallback"
        );

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"claude\"\nshort = \"cl\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"{}\"\n\
             pool = \"claude:test\"\ncommand = \"fake-claude\"\n",
            config_dir.path().join("claude-home").display(),
        );
        let account_config_dir = tempfile::tempdir().unwrap();
        let config =
            load::load_config_str(&toml, &account_config_dir.path().join("config.toml")).unwrap();
        let account = config.accounts["seat"].clone();

        let empty_config_dir = tempfile::tempdir().unwrap();
        let empty_config =
            load::load_config_str("", &empty_config_dir.path().join("config.toml")).unwrap();
        let mut store = RealDispatchStore::for_seat(
            empty_config,
            config_dir.path().to_path_buf(),
            "p".into(),
            project.clone(),
            Role::Council,
            account,
            "claude-test".into(),
            "20261106-council-bbbbbb".into(),
            "question text".into(),
            "test".into(),
            false,
        );

        let launch = store.prepare().unwrap();
        let disallowed = launch
            .native_args
            .iter()
            .position(|a| a == "--disallowedTools")
            .expect("--disallowedTools must be carried");
        let rules = &launch.native_args[disallowed + 1..];
        let expected_ssh = format!("Edit(/{})", passwd_home.join(".ssh").join("**").display());
        let expected_gitconfig = format!("Edit(/{})", passwd_home.join(".gitconfig").display());
        assert!(rules.contains(&expected_ssh), "{rules:?}");
        assert!(rules.contains(&expected_gitconfig), "{rules:?}");
        // The bug this guards against: a root-anchored rule instead of
        // the real passwd home's.
        assert!(!rules.iter().any(|r| r == "Edit(//.ssh/**)"), "{rules:?}");
        assert!(
            !rules.iter().any(|r| r == "Edit(//.gitconfig)"),
            "{rules:?}"
        );
    }

    // --- card 20261220-b-cad1b8: a grok seat's deny rules, from `prepare` -

    /// A grok account whose `GROK_HOME` lives under `config_dir`. `command`
    /// selects the `launch.sh` route; empty selects `agent start`.
    fn grok_seat_account(config_dir: &Path, command: &str) -> Account {
        let toml = format!(
            "[accounts.seat]\nkind = \"grok\"\nshort = \"gk\"\n\
             config_dir_var = \"GROK_HOME\"\nconfig_dir = \"{}\"\n\
             pool = \"grok:test\"\ncommand = \"{command}\"\n",
            config_dir.join("grok-home").display(),
        );
        let dir = tempfile::tempdir().unwrap();
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        config.accounts["seat"].clone()
    }

    /// The rule after every `--deny` in `args`, asserting none is
    /// dangling.
    fn grok_denies(args: &[String]) -> Vec<String> {
        let first = args
            .iter()
            .position(|a| a == "--deny")
            .expect("--deny must be carried");
        args[first..]
            .chunks(2)
            .map(|pair| {
                assert_eq!(pair[0], "--deny", "{args:?}");
                pair[1].clone()
            })
            .collect()
    }

    /// Falsifier: drop the `kind == "grok"` branch in `prepare` and no
    /// `--deny` is carried; drop the reader cut and `Bash(rm *)` vanishes.
    #[test]
    fn prepare_gives_a_grok_reader_the_never_list_and_reader_denies() {
        let home = tempfile::tempdir().unwrap();
        let _home = HomeEnvGuard::set(home.path());
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let account = grok_seat_account(config_dir.path(), "");
        let empty_config_dir = tempfile::tempdir().unwrap();
        let empty_config =
            load::load_config_str("", &empty_config_dir.path().join("config.toml")).unwrap();
        // No `[roles.council]` entry: `write_scope` defaults to "none".
        let mut store = RealDispatchStore::for_seat(
            empty_config,
            config_dir.path().to_path_buf(),
            "p".into(),
            project.clone(),
            Role::Council,
            account,
            "grok-test".into(),
            "20261220-council-aaaaaa".into(),
            "question text".into(),
            "test".into(),
            false,
        );

        let launch = store.prepare().unwrap();
        assert_eq!(launch.kind, "grok");
        assert_eq!(launch.command, None);
        assert_eq!(&launch.native_args[..2], ["--model", "grok-test"]);
        let rules = grok_denies(&launch.native_args);
        let mut expected = mv_engine::trust::grok_never_list(home.path());
        expected.push("Bash(rm *)".into());
        expected.push(mv_engine::trust::grok_reader_worktrees_deny(&project));
        assert_eq!(rules, expected);
        for rule in [
            "Bash(git push)",
            "Bash(sudo *)",
            "Bash(herdr *)",
            "Bash(launchctl bootout *)",
            "Bash(systemctl stop *)",
            "Bash(/bin/launchctl)",
        ] {
            assert!(rules.iter().any(|r| r == rule), "{rule}: {rules:?}");
        }
        let ssh = format!("Read({})", home.path().join(".ssh").join("**").display());
        assert!(rules.contains(&ssh), "{rules:?}");
        assert!(!launch.native_args.iter().any(|a| a == "--disallowedTools"));
    }

    /// A grok writer gets the fleet list without the reader denies, and
    /// the `launch.sh` line quotes each rule as its own word, exactly as
    /// it does the claude `--disallowedTools` rules.
    #[test]
    fn prepare_gives_a_grok_writer_the_never_list_quoted_into_launch_sh() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let _herdr = HerdrEnvGuard::unreachable();
        let home = tempfile::tempdir().unwrap();
        let _home = HomeEnvGuard::set(home.path());
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261220-builder-aaaaaa",
        );
        store.account = grok_seat_account(config_dir.path(), "fake-grok");
        store.write_scope = "declared".into();

        let launch = store.prepare().unwrap();
        assert_ne!(launch.cwd, project);
        let rules = grok_denies(&launch.native_args);
        assert_eq!(rules, mv_engine::trust::grok_never_list(home.path()));
        assert!(rules.iter().any(|r| r == "Bash(launchctl bootout *)"));
        assert!(!rules.iter().any(|r| r == "Bash(rm *)"), "{rules:?}");
        assert!(
            !rules.iter().any(|r| r.contains(".multiverse/worktrees")),
            "{rules:?}"
        );

        let line = runner::command_launch_line(
            &launch.cwd,
            launch.command.as_deref().unwrap(),
            &launch.native_args,
        )
        .unwrap();
        assert!(line.contains(" 'fake-grok' '--model' "), "{line}");
        assert!(
            line.contains(" '--deny' 'Bash(launchctl bootout *)' "),
            "{line}"
        );
        assert!(line.contains(" '--deny' 'Bash(sudo *)' "), "{line}");
    }

    // --- task 20261225-builder-ee8c65: the read-only rules, from `prepare`

    /// Every vendor's whole prepared launch, for the two roles that get the
    /// read-only rules and two that must not: `council` is a reader too, and
    /// `builder` must stay byte-identical to the launch before this task
    /// (the vendor args plus the deny args, and nothing after them).
    /// Falsifier: drop the `read_only_launch_args` call in `prepare`,
    /// or cut it on `write_scope`.
    #[test]
    fn prepare_adds_read_only_rules_for_critics_and_scouts_only() {
        use mv_core::test_support::private_tempdir;
        use mv_engine::trust;

        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let _herdr = HerdrEnvGuard::unreachable();
        let home = private_tempdir();
        let _home = HomeEnvGuard::set(home.path());
        let code = private_tempdir();
        let project = code.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("README.md"), "main\n").unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let config_dir = private_tempdir();
        let seat_home = config_dir.path().join("seat-home");
        let directives_root = mv_engine::directives::directives_root(config_dir.path());

        for (index, (kind, var)) in [
            ("claude", "CLAUDE_CONFIG_DIR"),
            ("codex", "CODEX_HOME"),
            ("grok", "GROK_HOME"),
        ]
        .into_iter()
        .enumerate()
        {
            for role in [Role::Critic, Role::Scout, Role::Council, Role::Builder] {
                let write_scope = if role == Role::Builder {
                    "declared"
                } else {
                    "none"
                };
                let task = format!("20261225-{}-aaaaa{index}", role.config_key());
                let mut store = store_for(&project, config_dir.path(), role, &task);
                let toml = format!(
                    "[accounts.seat]\nkind = \"{kind}\"\nshort = \"se\"\n\
                     config_dir_var = \"{var}\"\nconfig_dir = \"{}\"\npool = \"{kind}:test\"\n",
                    seat_home.display()
                );
                let account_dir = private_tempdir();
                let accounts =
                    load::load_config_str(&toml, &account_dir.path().join("config.toml")).unwrap();
                store.account = accounts.accounts["seat"].clone();
                store.write_scope = write_scope.into();
                let effort = store.effort.clone();
                let launch = store.prepare().unwrap();

                // The launch before this task: vendor args, then denies.
                let mut expected =
                    argv::native_args("test-model", kind, effort.as_deref(), &launch.cwd);
                expected.extend(match kind {
                    "claude" => trust::claude_specialist_launch_args(
                        &seat_home,
                        home.path(),
                        &directives_root,
                        write_scope,
                        &project,
                    ),
                    "grok" => {
                        trust::grok_specialist_launch_args(home.path(), write_scope, &project)
                    }
                    _ => Vec::new(),
                });
                let (before, rules) = launch
                    .native_args
                    .split_at(expected.len().min(launch.native_args.len()));
                assert_eq!(before, expected.as_slice(), "{kind} {role:?}");

                let reads = matches!(role, Role::Critic | Role::Scout);
                let has =
                    |flag: &str, rule: &str| rules.windows(2).any(|pair| pair == [flag, rule]);
                match kind {
                    "claude" if reads => {
                        assert_eq!(rules[0], "--disallowedTools", "{role:?}");
                        assert_eq!(rules.len(), 66, "{rules:?}");
                        let redirect = format!("Edit(/{}/????????????*)", project.display());
                        for rule in [
                            "Bash(git diff *--output*)",
                            "Bash(git grep* -*nO*)",
                            "Bash(tee *)",
                            &redirect,
                        ] {
                            assert!(rules.iter().any(|a| a == rule), "{rule}: {rules:?}");
                        }
                    }
                    "grok" if reads => {
                        assert_eq!(rules.len(), 170, "{rules:?}");
                        for rule in ["Bash(git grep *)", "Bash(head *)", "Bash([l]s)"] {
                            assert!(has("--allow", rule), "{rule}: {rules:?}");
                        }
                        let redirect = format!("Edit({}/????????????*/**)", project.display());
                        for rule in ["Bash(git diff *--output*)", "Bash(tee *)", &redirect] {
                            assert!(has("--deny", rule), "{rule}: {rules:?}");
                        }
                    }
                    _ => assert!(rules.is_empty(), "{kind} {role:?}: {rules:?}"),
                }

                // Codex has no command rule: a critic or scout reads the
                // checkout unprompted because the `fleet` profile grants it.
                if kind == "codex" && reads {
                    assert!(before
                        .windows(2)
                        .any(|w| w == ["-c", "default_permissions=\"fleet\""]));
                    let table = mv_engine::codex_worktree_permissions::codex_worktree_permissions(
                        &launch.cwd,
                        &launch.project_root,
                        &launch.task_id,
                        None,
                        None,
                    )
                    .unwrap()
                    .unwrap();
                    let readme = format!("\"{}\"=\"read\"", project.join("README.md").display());
                    assert!(table.contains(&readme), "{role:?}: {table}");
                }
            }
        }
    }

    // --- lane_setup redaction and distinct failure state (critic finding 8) -

    #[test]
    fn lane_setup_redacts_secrets_before_writing_the_log_and_marks_lane_setup_failed() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261102-builder-eeeeee",
        );
        store.isolated = true;
        store.lane_setup = Some("echo 'Bearer sometesttoken123' >&2; exit 7".into());
        let task_dir = project.join(".multiverse/tasks/20261102-builder-eeeeee");
        std::fs::create_dir_all(&task_dir).unwrap();

        let launch = PreparedLaunch {
            project_root: project.clone(),
            cwd: project.clone(),
            task_id: "20261102-builder-eeeeee".into(),
            agent_name: "a".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "m".into(),
            seat: "s".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };

        let error = store.setup_lane(&launch).unwrap_err();
        assert!(error.to_string().contains("lane_setup exited"));
        assert!(store.lane_setup_failed);

        let log = std::fs::read_to_string(task_dir.join("lane-setup.log")).unwrap();
        assert!(!log.contains("sometesttoken123"), "{log:?}");
        assert!(log.contains("[redacted]"), "{log:?}");

        // The distinct state `record_failed_to_start_reason` would log.
        let state = if store.lane_setup_failed {
            "lane-setup-failed"
        } else {
            "failed-to-start"
        };
        assert_eq!(state, "lane-setup-failed");
    }

    /// A `lane_setup` that succeeds but leaves a process holding its output
    /// pipes must not hold the dispatch, and that process is left running.
    /// It polls for `release` for at most 30 s, so it ends on its own even
    /// when an assertion here fails first.
    #[test]
    fn lane_setup_returns_while_a_backgrounded_child_still_holds_its_pipes() {
        let dir = mv_core::test_support::private_tempdir();
        let project = dir.path().join("project");
        let config_dir = mv_core::test_support::private_tempdir();
        let task_id = "20261102-builder-abcdef";
        let task_dir = project.join(".multiverse/tasks").join(task_id);
        std::fs::create_dir_all(&task_dir).unwrap();
        let mut store = store_for(&project, config_dir.path(), Role::Builder, task_id);
        store.isolated = true;
        store.lane_setup = Some(
            "echo ready; \
             (i=0; while [ ! -e release ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; \
             [ -e release ] && : > finished) &"
                .into(),
        );
        let launch = PreparedLaunch {
            project_root: project.clone(),
            cwd: project.clone(),
            task_id: task_id.into(),
            agent_name: "a".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "m".into(),
            seat: "s".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };

        let start = Instant::now();
        store.setup_lane(&launch).unwrap();
        let elapsed = start.elapsed();
        std::fs::write(project.join("release"), "").unwrap();

        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
        assert!(!store.lane_setup_failed);
        let log = std::fs::read_to_string(task_dir.join("lane-setup.log")).unwrap();
        assert!(log.contains("ready"), "{log:?}");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !project.join("finished").exists() {
            assert!(
                Instant::now() < deadline,
                "the backgrounded child was killed"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The grandchild ignores TERM and holds both pipes, so only a KILL of
    /// the whole group ends it. It stops on its own after about 30 s.
    #[test]
    fn lane_setup_timeout_kills_a_grandchild_that_outlives_the_shell() {
        let dir = mv_core::test_support::private_tempdir();
        let ticks = dir.path().join("ticks");
        let start = Instant::now();
        let run = run_lane_setup(
            "echo started; \
             (trap '' TERM; i=0; while [ $i -lt 300 ]; do \
             echo tick >> ticks; sleep 0.1; i=$((i+1)); done) & wait",
            dir.path(),
            Duration::from_secs(2),
        )
        .unwrap();
        let elapsed = start.elapsed();

        assert!(run.status.is_none());
        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
        assert_eq!(String::from_utf8_lossy(&run.stdout), "started\n");
        thread::sleep(Duration::from_millis(200));
        let after_kill = std::fs::metadata(&ticks).unwrap().len();
        thread::sleep(Duration::from_secs(1));
        assert_eq!(std::fs::metadata(&ticks).unwrap().len(), after_kill);
    }

    #[test]
    fn lane_setup_timeout_sends_term_before_kill() {
        let dir = mv_core::test_support::private_tempdir();
        let run = run_lane_setup(
            "trap 'echo cleaned; exit 0' TERM; echo started; sleep 30 & wait",
            dir.path(),
            Duration::from_secs(2),
        )
        .unwrap();

        assert!(run.status.is_none());
        assert_eq!(String::from_utf8_lossy(&run.stdout), "started\ncleaned\n");
    }

    /// Card `20261115-b-dbfd1d`: the reason a `failed-to-start`
    /// classified — `not-ready-timeout`, `needs-attention`, etc — must
    /// reach the real routing.log, not just the in-process `RunnerError`,
    /// or a human grepping for it finds nothing. Field order before
    /// `reason=` is unchanged from the no-reason line this store already
    /// wrote (`event=result`...`pane=`); `reason=` is strictly appended.
    #[test]
    fn record_failed_to_start_reason_appends_reason_after_the_existing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261102-builder-dddddd",
        );
        let launch = PreparedLaunch {
            project_root: project.clone(),
            cwd: project.clone(),
            task_id: "20261102-builder-dddddd".into(),
            agent_name: "a".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "m".into(),
            seat: "s".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };

        store
            .record_failed_to_start_reason(&launch, "w1:p1", "not-ready-timeout")
            .unwrap();

        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        let line = log.lines().next().unwrap();
        assert!(line.ends_with("\treason=not-ready-timeout"), "{line:?}");
        assert!(
            line.contains(
                "\tevent=result\ttask=20261102-builder-dddddd\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\tpane=w1:p1\treason=not-ready-timeout"
            ),
            "{line:?}"
        );
    }

    #[test]
    fn record_pane_appends_event_pane_with_the_task_and_pane() {
        // Scout 67a619 finding 1: this append is what makes the pane
        // durable the instant it exists, before rename/start/prompt.
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261102-builder-eeeeee",
        );
        let launch = PreparedLaunch {
            project_root: project.clone(),
            cwd: project.clone(),
            task_id: "20261102-builder-eeeeee".into(),
            agent_name: "a".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "m".into(),
            seat: "s".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };

        store.record_pane(&launch, "w1:p1").unwrap();

        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        let line = log.lines().next().unwrap();
        assert!(
            line.ends_with("\tevent=pane\ttask=20261102-builder-eeeeee\tpane=w1:p1"),
            "{line:?}"
        );
    }

    #[test]
    fn record_dispatch_logs_the_launch_id_and_claims_its_file() {
        // Revert mutation: drop launch_id= from the dispatch line, or leave
        // the file out of unrecorded_scaffold.
        let dir = mv_core::test_support::private_tempdir();
        let project = dir.path().join("project");
        let task = "20261102-builder-eeeeee";
        let task_dir = project.join(".multiverse/tasks").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        let config_dir = mv_core::test_support::private_tempdir();
        let mut store = store_for(&project, config_dir.path(), Role::Builder, task);
        let launch = PreparedLaunch {
            project_root: project.clone(),
            cwd: project.clone(),
            task_id: task.into(),
            agent_name: "a".into(),
            role: "builder".into(),
            kind: "codex".into(),
            model: "m".into(),
            seat: "s".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };
        // `runner::write_brief` writes the id before this hook.
        mv_state::tasks::write_launch_id(&task_dir).unwrap();
        let id = mv_state::tasks::read_launch_id(&task_dir).unwrap();
        let relative = Path::new(".multiverse/tasks")
            .join(task)
            .join(mv_state::tasks::LAUNCH_ID_FILE);

        store.record_dispatch(&launch).unwrap();

        let tasks = mv_state::tasks::sweep_tasks_checked(&project).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].launch_id.as_deref(), Some(id.as_str()));
        assert_eq!(
            store.unrecorded_scaffold.get(&relative).map(Vec::as_slice),
            Some(id.as_bytes())
        );

        std::fs::remove_file(project.join(&relative)).unwrap();
        store.record_dispatch(&launch).unwrap();
        let tasks = mv_state::tasks::sweep_tasks_checked(&project).unwrap();
        assert_eq!(tasks[0].launch_id, None);
    }

    #[test]
    fn lane_setup_is_skipped_entirely_for_a_reader() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Scout,
            "20261102-scout-ffffff",
        );
        store.isolated = false;
        store.lane_setup = Some("exit 1".into());
        let launch = PreparedLaunch {
            project_root: project.clone(),
            cwd: project.clone(),
            task_id: "20261102-scout-ffffff".into(),
            agent_name: "a".into(),
            role: "scout".into(),
            kind: "codex".into(),
            model: "m".into(),
            seat: "s".into(),
            brief: String::new(),
            native_args: Vec::new(),
            environment: Vec::new(),
            clear_auth: Vec::new(),
            command: None,
        };
        store.setup_lane(&launch).unwrap();
        assert!(!store.lane_setup_failed);
    }

    // --- task-id rebind on collision (critic finding 5) --------------------

    fn store_for(
        project: &Path,
        config_dir: &Path,
        role: Role,
        task_id: &str,
    ) -> RealDispatchStore {
        let account = seat_account(config_dir);
        let empty_config_dir = tempfile::tempdir().unwrap();
        let empty_config =
            load::load_config_str("", &empty_config_dir.path().join("config.toml")).unwrap();
        RealDispatchStore::for_seat(
            empty_config,
            config_dir.to_path_buf(),
            "p".into(),
            project.to_path_buf(),
            role,
            account,
            "test-model".into(),
            task_id.into(),
            "same task text".into(),
            "test".into(),
            false,
        )
    }

    #[test]
    fn unrecorded_attempt_cleanup_keeps_artifacts_for_symlink_and_fifo_history() {
        use std::io::{Read, Write};
        for replacement in ["symlink", "fifo"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("project");
            let task = "20261221-builder-aaaaaa";
            let task_dir = root.join(".multiverse/tasks").join(task);
            std::fs::create_dir_all(&task_dir).unwrap();
            std::fs::write(task_dir.join("brief.md"), "keep this brief").unwrap();
            let log = root.join(".multiverse/routing.log");
            let mut fifo = if replacement == "fifo" {
                assert!(std::process::Command::new("mkfifo")
                    .arg(&log)
                    .status()
                    .unwrap()
                    .success());
                let fd = rustix::fs::open(
                    &log,
                    rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                )
                .unwrap();
                let mut file = std::fs::File::from(fd);
                file.write_all(b"still unread\n").unwrap();
                Some(file)
            } else {
                let other = dir.path().join("other.log");
                std::fs::write(&other, "no task here\n").unwrap();
                std::os::unix::fs::symlink(other, &log).unwrap();
                None
            };
            let mut store = store_for(&root, dir.path(), Role::Builder, task);
            store.claimed_task = Some(task.into());
            assert_eq!(routing_log_names_task_checked(&root, task), None);
            store.discard_unrecorded_attempt();
            assert_eq!(
                std::fs::read_to_string(task_dir.join("brief.md")).unwrap(),
                "keep this brief"
            );
            if let Some(file) = fifo.as_mut() {
                let mut bytes = [0; 64];
                let read = file.read(&mut bytes).unwrap();
                assert_eq!(&bytes[..read], b"still unread\n");
            }
        }
    }

    // -- card 20261102-b-82436e: reviewer-diff metadata and risk questions --

    #[test]
    fn review_scope_renders_lane_diff_metadata_and_risk_questions_matching_python() {
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let task = "20261101-fixer-abcdef";
        git(
            &project,
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                "HEAD",
            ],
        );
        git(
            &project,
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        std::fs::write(project.join("src.rs"), "fn login() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "work",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261102-critic-cccccc",
        );
        store.reviewing = vec![task.into()];
        let out = store.review_scope().unwrap();

        // py-dispatch.py:1030-1034 — `Diffed {diff_note}, from \`{diff.base}\`.`
        // then the touched-files list.
        assert!(out.contains(
            "### Lane 20261101-fixer-abcdef\nDiffed against this lane's own cut point, from `"
        ));
        assert!(out.contains("`.\n\nTouched files:\n- src.rs\n"));
        // py-dispatch.py:1034-1037 — `Diff stat:` fenced block from
        // `LaneDiff.stat_text`.
        assert!(
            out.contains("\nDiff stat:\n```\nsrc.rs | 1 +\n 1 file changed, 1 insertion(+)\n```\n")
        );
        // py-dispatch.py:1038-1047 — untruncated diff gets no truncation
        // note, and the redacted unified diff.
        assert!(out.contains("\nUnified diff:\n```diff\ndiff --git a/src.rs b/src.rs\n"));
        assert!(!out.contains("truncated at"));
        // py-dispatch.py:1065-1068 / config.py's `render_risk_questions` —
        // one question per the default `require_cross_vendor_for` area, in
        // that list's own order.
        assert!(out.contains(
            "\nRisk questions this policy calls out:\n\
             - Does this change how input is validated, sanitized, or trusted?\n\
             - Does this change who is allowed to do what, or how identity is checked?\n\
             - Does this change data already on disk or in a database, and is that change reversible?\n\
             - Can this delete or discard something a human cannot get back?\n\
             - Does this touch a credential, token, or key — reading, writing, or logging one?\n\
             - Does this change what gets shipped, published, or rolled out, and to whom?"
        ));
    }

    #[test]
    fn review_scope_notes_truncation_at_the_configured_max_diff_lines() {
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let task = "20261101-fixer-abcdef";
        git(
            &project,
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                "HEAD",
            ],
        );
        git(
            &project,
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        std::fs::write(project.join("many.txt"), "a\nb\nc\nd\ne\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "work",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261102-critic-dddddd",
        );
        store.reviewing = vec![task.into()];
        store.config.review_policy.max_diff_lines = 2;
        let out = store.review_scope().unwrap();

        assert!(out.contains(
            "\nUnified diff (truncated at 2 lines — read the rest from the lane's own branch if you need it):\n"
        ));
    }

    // -- task 20261106-fixer-fbf55c: `--commits`/`rereview` re-diffing -----

    #[test]
    fn review_scope_with_explicit_commits_diffs_only_the_named_commits() {
        // Python `dispatch.py:1001-1014` / `worktrees.commit_set_diff`: an
        // explicit `--commits` list restricts the diff to exactly those
        // commits' own touched paths, not the whole lane since its cut
        // point — so a lane with two commits, told to diff only the
        // second, must show that commit's file and not the first's.
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let task = "20261101-fixer-abcdef";
        git(
            &project,
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                "HEAD",
            ],
        );
        git(
            &project,
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        std::fs::write(project.join("a.rs"), "fn a() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "commit A",
            ],
        );
        let commit_a = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(&project)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let commit_a = commit_a.trim().to_string();
        std::fs::write(project.join("b.rs"), "fn b() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "commit B",
            ],
        );
        let commit_b = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(&project)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let commit_b = commit_b.trim().to_string();
        git(&project, &["checkout", "-q", "main"]);

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261102-critic-cccccc",
        );
        store.reviewing = vec![task.into()];
        store.commits = vec![commit_b];
        let out = store.review_scope().unwrap();

        let expected_base = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(&project)
                .args(["rev-parse", "--short", &commit_a])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(out.contains(&format!(
            "### Lane 20261101-fixer-abcdef\nDiffed against `--commits`'s own explicit list, from `{}`.",
            expected_base.trim()
        )));
        assert!(out.contains("\nTouched files:\n- b.rs\n"));
        assert!(!out.contains("a.rs"));
        assert!(out.contains("+fn b() {}"));
        assert!(!out.contains("+fn a() {}"));

        // Finding B12: a mistyped sha refuses the review instead of handing
        // the Critic an empty diff to approve.
        store.commits = vec!["deadbeef".into()];
        let refused = store.review_scope().unwrap_err().to_string();
        assert!(
            refused.contains("\"deadbeef\" does not name a commit"),
            "{refused}"
        );
    }

    #[test]
    fn review_scope_ignores_commits_when_more_than_one_lane_is_reviewing() {
        // Python `dispatch.py:1001`: `explicit_commits = commits if
        // len(reviewing) == 1 else ()` — an explicit `--commits` list has
        // no way to say which of several lanes it names, so with more than
        // one lane in `--reviewing` it is ignored for every lane, which
        // still falls back to each lane's own full `lane_diff`.
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        for task in ["20261101-fixer-aaaaaa", "20261101-fixer-bbbbbb"] {
            git(
                &project,
                &[
                    "update-ref",
                    &format!("refs/multiverse/base/{task}"),
                    "HEAD",
                ],
            );
            git(
                &project,
                &["checkout", "-q", "-b", &format!("multiverse/{task}")],
            );
            std::fs::write(project.join(format!("{task}.rs")), "fn work() {}\n").unwrap();
            git(&project, &["add", "."]);
            git(
                &project,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t.invalid",
                    "commit",
                    "-qm",
                    "work",
                ],
            );
            git(&project, &["checkout", "-q", "main"]);
        }

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261102-critic-cccccc",
        );
        store.reviewing = vec![
            "20261101-fixer-aaaaaa".into(),
            "20261101-fixer-bbbbbb".into(),
        ];
        store.commits = vec!["deadbeef".into()];
        let out = store.review_scope().unwrap();

        assert!(out.contains("Diffed against this lane's own cut point, from `"));
        assert!(!out.contains("--commits"));
    }

    #[test]
    fn review_scope_falls_back_to_fix_round_commits_when_rereview_is_diff_and_lane_was_already_reviewed(
    ) {
        // Python `dispatch.py:1016-1025`: absent `--commits`, a lane
        // `last_reviewed_commit` already has a mark for gets only its
        // fix-round commits since that mark, not the whole lane again.
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let task = "20261101-fixer-abcdef";
        git(
            &project,
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                "HEAD",
            ],
        );
        let branch = format!("multiverse/{task}");
        git(&project, &["checkout", "-q", "-b", &branch]);
        std::fs::write(project.join("a.rs"), "fn a() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "commit A",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);
        mv_state::worktrees::record_reviewed(&project, task, None);
        git(&project, &["checkout", "-q", &branch]);
        std::fs::write(project.join("b.rs"), "fn b() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "commit B (fix round)",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261102-critic-dddddd",
        );
        store.reviewing = vec![task.into()];
        assert_eq!(store.config.review_policy.rereview, "diff");
        let out = store.review_scope().unwrap();

        assert!(out.contains(
            "### Lane 20261101-fixer-abcdef\nDiffed against this lane's own fix-round commits \
             since its last review — not the whole lane again, from `"
        ));
        assert!(out.contains("\nTouched files:\n- b.rs\n"));
        assert!(!out.contains("a.rs"));
        assert!(out.contains("+fn b() {}"));
        assert!(!out.contains("+fn a() {}"));
    }

    #[test]
    fn review_scope_uses_the_full_lane_diff_when_rereview_is_full_even_after_a_previous_review() {
        // Python `dispatch.py:1026-1028`: `rereview = "full"` always gets
        // the whole lane_diff against the cut point, even once
        // `last_reviewed_commit` has a mark.
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let task = "20261101-fixer-abcdef";
        git(
            &project,
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                "HEAD",
            ],
        );
        let branch = format!("multiverse/{task}");
        git(&project, &["checkout", "-q", "-b", &branch]);
        std::fs::write(project.join("a.rs"), "fn a() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "commit A",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);
        mv_state::worktrees::record_reviewed(&project, task, None);
        git(&project, &["checkout", "-q", &branch]);
        std::fs::write(project.join("b.rs"), "fn b() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "commit B (fix round)",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261102-critic-eeeeee",
        );
        store.reviewing = vec![task.into()];
        store.config.review_policy.rereview = "full".into();
        let out = store.review_scope().unwrap();

        assert!(out.contains(
            "### Lane 20261101-fixer-abcdef\nDiffed against this lane's own cut point, from `"
        ));
        assert!(out.contains("\nTouched files:\n- a.rs\n- b.rs\n"));
        assert!(out.contains("+fn a() {}"));
        assert!(out.contains("+fn b() {}"));
    }

    #[test]
    fn a_colliding_writer_task_id_rebinds_to_the_next_free_suffix() {
        let _herdr = HerdrEnvGuard::unreachable();
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let config_dir = tempfile::tempdir().unwrap();

        let mut first = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261102-builder-cccccc",
        );
        first.write_scope = "declared".into();
        let first_launch = first.prepare().unwrap();
        assert_eq!(first_launch.task_id, "20261102-builder-cccccc");

        let mut second = store_for(
            &project,
            config_dir.path(),
            Role::Builder,
            "20261102-builder-cccccc",
        );
        second.write_scope = "declared".into();
        let second_launch = second.prepare().unwrap();
        assert_eq!(second_launch.task_id, "20261102-builder-cccccc-2");
        assert_ne!(second_launch.cwd, first_launch.cwd);
    }

    #[test]
    fn a_colliding_reader_task_id_rebinds_to_the_next_free_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = tempfile::tempdir().unwrap();

        let mut first = store_for(
            &project,
            config_dir.path(),
            Role::Scout,
            "20261102-scout-dddddd",
        );
        first.write_scope = "none".into();
        let first_launch = first.prepare().unwrap();
        assert_eq!(first_launch.task_id, "20261102-scout-dddddd");
        std::fs::create_dir_all(
            project
                .join(".multiverse/tasks")
                .join(&first_launch.task_id),
        )
        .unwrap();

        let mut second = store_for(
            &project,
            config_dir.path(),
            Role::Scout,
            "20261102-scout-dddddd",
        );
        second.write_scope = "none".into();
        let second_launch = second.prepare().unwrap();
        assert_eq!(second_launch.task_id, "20261102-scout-dddddd-2");
    }

    #[test]
    fn into_is_refused_for_a_read_only_role_with_an_otherwise_valid_chain() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = dir.path().join("codex-home");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n\n\
                 [projects.p]\npath = \"{}\"\n\n\
                 [projects.p.chains]\nscout = [\"seat\"]\n\n\
                 [roles.scout]\nwrite_scope = \"none\"\non_exhausted = \"degrade\"\n\n\
                 [roles.scout.models]\ncodex = \"gpt-test\"\n",
                config_dir.display(),
                project.display(),
            ),
        )
        .unwrap();
        let request = Request {
            project_path: project.display().to_string(),
            task: "task".into(),
            role: Some("scout".into()),
            into: Some("20261101-scout-aaaaaa".into()),
            from_revise: None,
            inputs: Vec::new(),
            scope: Vec::new(),
            exclude_vendor: Vec::new(),
            prefer: Vec::new(),
            reviewing: Vec::new(),
            commits: Vec::new(),
            full: false,
            column: None,
            timeout_seconds: 900.0,
            force: false,
            title: None,
            wait_for_seat: false,
            wait_for_seat_seconds: None,
            wait: false,
            dry_run: false,
            no_reconcile: false,
            config_override: Some(config_path.display().to_string()),
            no_queue: false,
        };
        // A fully resolvable chain proves this is the `--into`/write-scope
        // refusal specifically, not a side effect of some other failure
        // (e.g. no chain configured) masking it.
        let error = RealEngine.dispatch(&request, plan()).unwrap_err();
        match error {
            EngineError::Refused(message) => assert!(message.contains("--into")),
            other => panic!("{other:?}"),
        }
    }

    fn account_without_model(dir: &std::path::Path) -> (Account, std::path::PathBuf) {
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            dir.display()
        );
        let config = load::load_config_str(&toml, &dir.join("config.toml")).unwrap();
        (config.accounts["seat"].clone(), dir.join("config.toml"))
    }

    #[test]
    fn model_for_account_prefers_the_account_model() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\n\
             model = \"from-account\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n",
            dir.path().display()
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        assert_eq!(
            model_for_account(&config.accounts["seat"], None, "Scout").unwrap(),
            "from-account"
        );
    }

    #[test]
    fn model_for_account_falls_back_to_the_role_table() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}/codex\"\npool = \"codex:test\"\n\n\
             [roles.scout]\nwrite_scope = \"none\"\n[roles.scout.models]\ncodex = \"from-role\"\n",
            dir.path().display()
        );
        let config = load::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        assert_eq!(
            model_for_account(
                &config.accounts["seat"],
                config.roles.get(&Role::Scout),
                "Scout"
            )
            .unwrap(),
            "from-role"
        );
    }

    #[test]
    fn model_for_account_without_either_source_is_needs_config() {
        let dir = tempfile::tempdir().unwrap();
        let (account, _) = account_without_model(dir.path());
        let error = model_for_account(&account, None, "Scout").unwrap_err();
        match error {
            EngineError::NeedsConfig(message) => {
                assert!(message.contains("no model for kind"), "{message}");
                assert!(message.contains("codex"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_chain_account_without_a_role_model_table_is_needs_config() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config_dir = dir.path().join("codex-home");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n\n\
                 [projects.p]\npath = \"{}\"\n\n\
                 [projects.p.chains]\nscout = [\"seat\"]\n",
                config_dir.display(),
                project.display(),
            ),
        )
        .unwrap();
        let request = Request {
            project_path: project.display().to_string(),
            task: "task".into(),
            role: Some("scout".into()),
            into: None,
            from_revise: None,
            inputs: Vec::new(),
            scope: Vec::new(),
            exclude_vendor: Vec::new(),
            prefer: Vec::new(),
            reviewing: Vec::new(),
            commits: Vec::new(),
            full: false,
            column: None,
            timeout_seconds: 900.0,
            force: false,
            title: None,
            wait_for_seat: false,
            wait_for_seat_seconds: None,
            wait: false,
            dry_run: true,
            no_reconcile: false,
            config_override: Some(config_path.display().to_string()),
            no_queue: false,
        };
        let error = RealEngine.plan(&request).unwrap_err();
        match &error {
            EngineError::NeedsConfig(message) => {
                assert!(message.contains("no model for kind"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(to_failure(error).code(), 3);
    }

    // --- collision-suffix predecessor supersede (card 20261105-b-28cb36) --
    //
    // SAFETY FIRST, per this task's brief: these four tests pin (a) a dirty
    // or unrescued-output predecessor lane is never closed or superseded,
    // (b) a working/blocked predecessor pane is never closed, (c) no lock
    // is taken re-entrantly across `recheck_admission`'s early rebind and
    // `prepare`'s own later one, and (d) the Python-matching supersede
    // actually happens in the clean case — before any of the other three
    // tests are trusted to mean the feature is safe.

    fn write_routing_log(root: &Path, contents: &str) {
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(root.join(".multiverse/routing.log"), contents).unwrap();
    }

    struct FakeLiveAgents {
        agents: Vec<mv_state::tasks::LiveAgentStatus>,
        /// Replaces `agents` from the second `list_checked()` call onward
        /// when set — scripts a state change between the first snapshot and
        /// the re-check immediately before close (finding 2).
        then_agents: Option<Vec<mv_state::tasks::LiveAgentStatus>>,
        /// Replaces `agents` for exactly one 1-indexed `list_checked()` call
        /// number, overriding `then_agents` for that call only — scripts a
        /// change landing between two specific calls rather than from one
        /// call onward (card `20261105-b-bfc75b`: a pane reused, or a
        /// session restarted under the same name, strictly between the
        /// baseline confirmation and the close-time recheck, with the
        /// baseline itself still seeing the original predecessor).
        at_call: HashMap<usize, Vec<mv_state::tasks::LiveAgentStatus>>,
        list_calls: usize,
        closed: Vec<String>,
        /// What `close` reports back — `false` scripts a close that fails
        /// even though the pane was a valid, confirmed target (finding 3).
        close_result: bool,
        /// `pane get`'s own `label`, reported for every pane — card
        /// `20261106-b-9d70c7`'s occupancy gate. Absent (the default)
        /// models a fake that was never told to answer this probe, same
        /// posture as the trait default: `pane_label` returns `None`, not
        /// an empty label.
        label: Option<String>,
        /// `agent get`'s own `cwd`, reported through `confirm_live` for
        /// every matching pane/name — the gate's second witness.
        cwd: Option<std::path::PathBuf>,
        /// Card `20261115-b-078277`: when set, `close` asks — from a
        /// fresh thread, so this thread's own held guard cannot answer —
        /// whether this project's `routing.log.lock` is free at that very
        /// moment, and records the answer in `lock_free_during_close`.
        /// A single non-blocking try (card `20261123-b-c2b3f1`): no timer
        /// a loaded host could run out. `None` (the default) asks nothing.
        close_lock_probe: Option<std::path::PathBuf>,
        lock_free_during_close: Option<bool>,
        /// Open panes with no agent in them, by id and label. `probe_pane`
        /// sees them beside `agents`; `close` removes one like any other.
        empty_panes: Vec<(String, Option<String>)>,
        /// Herdr answers neither listing.
        unreachable: bool,
    }

    impl FakeLiveAgents {
        fn new(agents: Vec<mv_state::tasks::LiveAgentStatus>) -> Self {
            Self {
                agents,
                then_agents: None,
                at_call: HashMap::new(),
                list_calls: 0,
                closed: Vec::new(),
                close_result: true,
                label: None,
                cwd: None,
                close_lock_probe: None,
                lock_free_during_close: None,
                empty_panes: Vec::new(),
                unreachable: false,
            }
        }

        fn then(mut self, agents: Vec<mv_state::tasks::LiveAgentStatus>) -> Self {
            self.then_agents = Some(agents);
            self
        }

        fn at_call(mut self, call: usize, agents: Vec<mv_state::tasks::LiveAgentStatus>) -> Self {
            self.at_call.insert(call, agents);
            self
        }

        fn closing_fails(mut self) -> Self {
            self.close_result = false;
            self
        }

        fn with_label(mut self, label: &str) -> Self {
            self.label = Some(label.to_string());
            self
        }

        fn with_cwd(mut self, cwd: impl Into<std::path::PathBuf>) -> Self {
            self.cwd = Some(cwd.into());
            self
        }

        fn with_empty_pane(mut self, pane: &str, label: Option<&str>) -> Self {
            self.empty_panes
                .push((pane.to_string(), label.map(str::to_string)));
            self
        }

        fn closing_probes_lock(mut self, root: &Path) -> Self {
            self.close_lock_probe = Some(root.to_path_buf());
            self
        }
    }

    impl mv_state::tasks::AgentPanes for FakeLiveAgents {
        fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
            self.agents
                .iter()
                .map(|agent| mv_state::tasks::LiveAgent {
                    pane_id: agent.pane_id.clone(),
                })
                .collect()
        }

        fn close(&mut self, pane_id: &str) -> bool {
            if let Some(root) = self.close_lock_probe.clone() {
                let free = thread::spawn(move || {
                    mv_state::log::ProjectLog::new(&root)
                        .lock_timeout(Duration::ZERO)
                        .is_ok()
                })
                .join()
                .unwrap();
                self.lock_free_during_close = Some(free);
            }
            self.closed.push(pane_id.to_string());
            if self.close_result {
                self.agents.retain(|agent| agent.pane_id != pane_id);
                self.empty_panes.retain(|(pane, _)| pane != pane_id);
            }
            self.close_result
        }

        fn probe_pane(&mut self, pane_id: &str) -> mv_state::tasks::PaneProbe {
            use mv_state::tasks::PaneProbe;
            if self.unreachable {
                return PaneProbe::Unknown;
            }
            if self.agents.iter().any(|agent| agent.pane_id == pane_id) {
                return PaneProbe::Open {
                    label: self.label.clone(),
                };
            }
            self.empty_panes
                .iter()
                .find(|(pane, _)| pane == pane_id)
                .map_or(PaneProbe::Gone, |(_, label)| PaneProbe::Open {
                    label: label.clone(),
                })
        }

        fn pane_label(&mut self, _pane_id: &str) -> Option<String> {
            self.label.clone()
        }

        /// Overrides the trait default only to carry `cwd` along —
        /// otherwise the exact same name/pane_id match.
        fn confirm_live(
            &mut self,
            pane_id: &str,
            name: &str,
        ) -> Option<mv_state::tasks::LiveConfirmation> {
            let agents = self.list_checked()?;
            let agent = agents
                .into_iter()
                .find(|agent| agent.pane_id == pane_id && agent.name.as_deref() == Some(name))?;
            Some(mv_state::tasks::LiveConfirmation {
                ready: agent
                    .status
                    .is_some_and(mv_engine::mv_herdr::envelope::AgentState::is_ready_for_input),
                state_change_seq: None,
                cwd: self.cwd.clone(),
                terminal_id: None,
            })
        }

        fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
            self.list_calls += 1;
            if self.unreachable {
                return None;
            }
            if let Some(agents) = self.at_call.get(&self.list_calls) {
                return Some(agents.clone());
            }
            if self.list_calls > 1 {
                if let Some(then_agents) = &self.then_agents {
                    return Some(then_agents.clone());
                }
            }
            Some(self.agents.clone())
        }
    }

    fn idle_predecessor_log() -> &'static str {
        "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-builder-aaaaaa\t\
         branch=multiverse/20260101-builder-aaaaaa\trole=builder\tagent=a1\n\
         2026-01-01T00:05:00+00:00\tevent=result\ttask=20260101-builder-aaaaaa\t\
         status=done\tstate=done\trevisions=0\tpane=w1:p1\n"
    }

    fn idle_live_agent() -> mv_state::tasks::LiveAgentStatus {
        mv_state::tasks::LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some("a1".into()),
            status: Some(mv_engine::mv_herdr::envelope::AgentState::Idle),
        }
    }

    #[test]
    fn supersede_collision_predecessor_refuses_history_swapped_after_check() {
        struct SwapAgents {
            log: PathBuf,
        }
        impl mv_state::tasks::AgentPanes for SwapAgents {
            fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
                panic!("use checked listing")
            }
            fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
                std::fs::remove_file(&self.log).unwrap();
                std::fs::create_dir(&self.log).unwrap();
                Some(vec![idle_live_agent()])
            }
            fn close(&mut self, _: &str) -> bool {
                panic!("unreadable history must never close a pane")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_routing_log(&root, idle_predecessor_log());
        mv_state::log::check_history(&root).unwrap();
        let log = root.join(".multiverse/routing.log");
        let mut agents = SwapAgents { log: log.clone() };
        let error = supersede_collision_predecessor(
            &root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(matches!(&error, RunnerError::Refused(_)));
        assert!(
            error.to_string().contains(&log.display().to_string()),
            "{error}"
        );
        assert!(log.is_dir());
    }

    /// (d): the clean case — a RECORDED, idle, live predecessor is
    /// superseded and its pane closed, mirroring Python's
    /// `runner.supersede_open_redispatch` in the ordinary case.
    #[test]
    fn supersede_collision_predecessor_closes_a_clean_idle_recorded_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()])
            .with_label("builder · 20260101-builder-aaaaaa");

        supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap();

        assert_eq!(agents.closed, vec!["w1:p1".to_string()]);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=supersede") && log.contains("state=superseded-redispatched"),
            "{log}"
        );
    }

    /// supersede-review.md finding 1: a pane id is reusable. The
    /// predecessor's *recorded* pane being listed live is not evidence that
    /// the predecessor's own dispatched agent is still in it — a bare
    /// pane-id match would close an unrelated occupant instead.
    #[test]
    fn supersede_collision_predecessor_never_closes_a_predecessor_pane_under_an_unrelated_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![mv_state::tasks::LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some("someone-else".into()),
            status: Some(mv_engine::mv_herdr::envelope::AgentState::Idle),
        }]);

        supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap();

        assert!(
            agents.closed.is_empty(),
            "a reused pane under an unrelated agent must never be closed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=supersede"),
            "no outcome may be recorded for an occupant that isn't the predecessor: {log}"
        );
    }

    /// supersede-review.md finding 2: the idle/done confirmation above is
    /// re-run, fresh, immediately before the close — a predecessor that
    /// starts working again between that snapshot and the close must abort
    /// rather than race it.
    #[test]
    fn supersede_collision_predecessor_aborts_when_the_predecessor_stops_being_ready_before_close()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()]).then(vec![
            mv_state::tasks::LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("a1".into()),
                status: Some(mv_engine::mv_herdr::envelope::AgentState::Working),
            },
        ]);

        let error = supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed while it was being checked"),
            "{error}"
        );

        assert!(
            agents.closed.is_empty(),
            "a predecessor that started working again before the close must not be closed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=supersede"),
            "no evidence should be written for a close aborted by the fresh re-check: {log}"
        );
    }

    /// supersede-review.md finding 3: a failed `AgentPanes::close` must
    /// refuse the call rather than silently succeed, since the predecessor
    /// may still be live and the new dispatch must not be admitted
    /// alongside it. Lifecycle evidence is still written first — the close
    /// is the last step, not a precondition for it.
    #[test]
    fn supersede_collision_predecessor_refuses_when_the_pane_close_itself_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()])
            .closing_fails()
            .with_label("builder · 20260101-builder-aaaaaa");

        let error = supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();

        assert!(error.to_string().contains("could not be closed"), "{error}");
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=supersede") && log.contains("state=superseded-redispatched"),
            "evidence must already be written by the time the close is attempted: {log}"
        );
    }

    /// (a): a predecessor whose lane has uncommitted changes is refused,
    /// not closed — the pane stays open and nothing is recorded, so the
    /// old task remains resumable/rescuable exactly as the brief requires.
    #[test]
    fn supersede_collision_predecessor_never_closes_a_dirty_predecessor_lane() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        write_routing_log(&root, idle_predecessor_log());
        let lane_root = root
            .join(".multiverse/worktrees")
            .join("20260101-builder-aaaaaa");
        std::fs::create_dir_all(&lane_root).unwrap();
        git(&lane_root, &["init", "-q", "-b", "main"]);
        std::fs::write(lane_root.join("dirty.txt"), "uncommitted\n").unwrap();
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()]);

        let error = supersede_collision_predecessor(
            &root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();

        assert!(error.to_string().contains("uncommitted changes"), "{error}");
        assert!(
            agents.closed.is_empty(),
            "a dirty predecessor lane's pane must never be closed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=supersede"),
            "a refused dirty predecessor must never be recorded superseded: {log}"
        );
    }

    /// (a), the unrescued-output half: reuses
    /// [`mv_state::tasks::lanes_holding_unrescued_output`] — the exact check
    /// `commands::stop` already refuses to close a pane over — rather than
    /// inventing a second one here.
    #[test]
    fn supersede_collision_predecessor_never_closes_a_lane_holding_unrescued_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(
            &root,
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
        write_routing_log(&root, idle_predecessor_log());
        let worktrees = mv_state::worktrees::Worktrees::new(&root).unwrap();
        let lane = worktrees.create("20260101-builder-aaaaaa", "HEAD").unwrap();
        // Committed, not merely written: a dirty (uncommitted) lane is
        // already refused by the earlier gate this test does not want to
        // exercise — this isolates the unrescued-output gate on its own.
        let relative = Path::new(".multiverse/tasks/20260101-builder-cccccc/result.md");
        std::fs::create_dir_all(lane.path.join(relative).parent().unwrap()).unwrap();
        std::fs::write(lane.path.join(relative), "unrescued output\n").unwrap();
        git(&lane.path, &["add", "-f", relative.to_str().unwrap()]);
        git(
            &lane.path,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "unrescued result",
            ],
        );
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()]);

        let error = supersede_collision_predecessor(
            &root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("unrescued task output"),
            "{error}"
        );
        assert!(
            agents.closed.is_empty(),
            "a lane holding unrescued output must never be closed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=supersede"), "{log}");
    }

    /// (b): a predecessor pane Herdr reports as anything other than ready
    /// for input is left exactly alone — no close, no outcome recorded —
    /// and the new, collision-suffixed dispatch is refused rather than run
    /// beside it.
    #[test]
    fn supersede_collision_predecessor_never_closes_a_working_or_blocked_predecessor_pane() {
        for status in [
            mv_engine::mv_herdr::envelope::AgentState::Working,
            mv_engine::mv_herdr::envelope::AgentState::Blocked,
            mv_engine::mv_herdr::envelope::AgentState::Unknown,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            write_routing_log(root, idle_predecessor_log());
            let mut agents = FakeLiveAgents::new(vec![mv_state::tasks::LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("a1".into()),
                status: Some(status),
            }]);

            let error = supersede_collision_predecessor(
                root,
                "20260101-builder-aaaaaa-2",
                "20260101-builder-aaaaaa",
                &mut agents,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("is still in pane w1:p1"),
                "{error}"
            );

            assert!(
                agents.closed.is_empty(),
                "{status:?} pane must never be closed"
            );
            let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
            assert!(!log.contains("event=supersede"), "{status:?}: {log}");
        }
    }

    // --- durable identity / close-time TOCTOU hardening (card
    // 20261105-b-bfc75b) ----------------------------------------------------
    //
    // The tests above already pin that a stale *first* snapshot never
    // authorizes a close. These pin the narrower, later race the card
    // raises: the pane id being reused by an unrelated occupant, or the
    // predecessor's own session being replaced under the same name,
    // strictly *after* the baseline confirmation already matched — i.e.
    // between the two reads `confirm_live` makes, not before the first one.

    /// A pane id is reusable: if some other occupant has taken over
    /// `live_agent.pane_id` by the time of the close-time recheck — even one
    /// that happens to be ready — the close must still be refused, because
    /// `confirm_live`'s own lookup is keyed by the predecessor's *name*, and
    /// that name is no longer who answers there.
    #[test]
    fn supersede_collision_predecessor_aborts_when_the_pane_is_reused_by_a_different_name_before_close(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        // Call 1: initial discovery. Call 2: the baseline `confirm_live`
        // right after discovery — both still see the real predecessor.
        // Call 3: the close-time `confirm_live`, scripted alone via
        // `at_call` to see an unrelated, unrelated-named occupant that has
        // since taken the same pane.
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()]).at_call(
            3,
            vec![mv_state::tasks::LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("someone-else".into()),
                status: Some(mv_engine::mv_herdr::envelope::AgentState::Idle),
            }],
        );

        let error = supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed while it was being checked"),
            "{error}"
        );

        assert!(
            agents.closed.is_empty(),
            "a pane reused by a different name between the baseline and the close-time \
             recheck must never be closed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=supersede"),
            "no outcome may be recorded once the occupant at close time isn't the \
             predecessor: {log}"
        );
    }

    /// The same race as finding 2's own test, but landing strictly between
    /// the baseline confirmation and the close-time recheck rather than
    /// being visible at the baseline already — proves the *final* read,
    /// not just an earlier one, is what actually gates the close.
    #[test]
    fn supersede_collision_predecessor_aborts_when_readiness_is_lost_strictly_before_the_close() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()]).at_call(
            3,
            vec![mv_state::tasks::LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("a1".into()),
                status: Some(mv_engine::mv_herdr::envelope::AgentState::Working),
            }],
        );

        let error = supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed while it was being checked"),
            "{error}"
        );

        assert!(
            agents.closed.is_empty(),
            "a predecessor that starts working again strictly before the close must not be \
             closed"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=supersede"), "{log}");
    }

    /// A fake whose `confirm_live` is scripted directly (not derived from
    /// `list_checked`) so it can report a `state_change_seq` — something no
    /// [`mv_state::tasks::LiveAgentStatus`]-based fake can produce, since
    /// that type deliberately carries no such field. Models a brand new
    /// Herdr session that has taken over the same pane under the identical
    /// name (same role/seat, a later, unrelated dispatch) strictly between
    /// the baseline confirmation and the close-time recheck: pane id and
    /// name both still match, but the counter resets rather than advancing.
    struct SeqRegressionAgents {
        confirm_calls: usize,
        closed: Vec<String>,
    }

    impl mv_state::tasks::AgentPanes for SeqRegressionAgents {
        fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
            vec![mv_state::tasks::LiveAgent {
                pane_id: "w1:p1".into(),
            }]
        }

        fn close(&mut self, pane_id: &str) -> bool {
            self.closed.push(pane_id.to_string());
            true
        }

        fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
            Some(vec![idle_live_agent()])
        }

        fn confirm_live(
            &mut self,
            pane_id: &str,
            name: &str,
        ) -> Option<mv_state::tasks::LiveConfirmation> {
            assert_eq!(pane_id, "w1:p1");
            assert_eq!(name, "a1");
            self.confirm_calls += 1;
            Some(mv_state::tasks::LiveConfirmation {
                ready: true,
                state_change_seq: Some(if self.confirm_calls == 1 { 5 } else { 3 }),
                cwd: None,
                terminal_id: None,
            })
        }
    }

    /// Card `20261105-b-bfc75b`: a continuing Herdr session's own
    /// `state_change_seq` never goes backwards. A lower value at the
    /// close-time recheck than at the baseline is proof a different session
    /// has taken over the same name in the same pane, even though identity
    /// and readiness both still read as a match — this must refuse the
    /// close exactly like any other occupant change, not treat the matching
    /// name/pane/readiness as sufficient on their own.
    #[test]
    fn supersede_collision_predecessor_aborts_when_state_change_seq_goes_backwards_before_close() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = SeqRegressionAgents {
            confirm_calls: 0,
            closed: Vec::new(),
        };

        let error = supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed while it was being checked"),
            "{error}"
        );

        assert!(
            agents.closed.is_empty(),
            "a state_change_seq regression must refuse the close even though name, pane, \
             and readiness all still matched"
        );
        assert_eq!(
            agents.confirm_calls, 2,
            "both the baseline and close-time reads must run"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=supersede"),
            "no outcome may be recorded for a session that isn't actually the predecessor: {log}"
        );
    }

    // --- label/cwd occupancy gate before every pane-id close (card
    // 20261106-b-9d70c7) ------------------------------------------------
    //
    // Everything above already pins name + pane id + readiness + a
    // forward `state_change_seq`. None of that is durable across a Herdr
    // restart that reissues this exact deterministic name into a recycled
    // pane id — the static race, not a timing gap. These pin the two new
    // witnesses that are.

    /// The static race itself: same pane, same name, not working, seq not
    /// backwards — every gate above this one agrees — but the pane's own
    /// label at close time names a *different* task, the shape a Herdr
    /// restart handing this deterministic name to someone else's pane
    /// would produce. Revert check: with the label gate removed, this
    /// predicted-fails case closes exactly like the clean happy path
    /// above, since every earlier gate already passes it.
    #[test]
    fn supersede_collision_predecessor_never_closes_when_the_close_time_label_names_a_different_task(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()])
            .with_label("builder · 20260101-builder-zzzzzz");

        supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap();

        assert!(
            agents.closed.is_empty(),
            "a pane label naming a different task must never be closed as this predecessor"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=supersede"),
            "no outcome may be recorded for a pane the label disagrees with: {log}"
        );
    }

    /// Missing label at close time (the read failed, or Herdr's reply had
    /// none at all) fails closed exactly like a failed `confirm_live` —
    /// never read as "can't tell, so assume yes".
    #[test]
    fn supersede_collision_predecessor_never_closes_when_the_close_time_label_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_routing_log(root, idle_predecessor_log());
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()]);

        let error = supersede_collision_predecessor(
            root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed while it was being checked"),
            "{error}"
        );

        assert!(
            agents.closed.is_empty(),
            "a missing label must fail closed, never be treated as a match"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=supersede"), "{log}");
    }

    /// The second witness, pinned on its own: a correct label is not
    /// enough once the predecessor has its own worktree — a copied or
    /// stale label must not authorize a close when the live `cwd` is
    /// somewhere else entirely. Revert check: with the cwd gate removed,
    /// this predicted-fails case closes, since the label alone already
    /// satisfies the first gate.
    #[test]
    fn supersede_collision_predecessor_never_closes_when_the_live_cwd_is_outside_the_predecessors_lane(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(
            &root,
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
        write_routing_log(&root, idle_predecessor_log());
        let worktrees = mv_state::worktrees::Worktrees::new(&root).unwrap();
        worktrees.create("20260101-builder-aaaaaa", "HEAD").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()])
            .with_label("builder · 20260101-builder-aaaaaa")
            .with_cwd(elsewhere.path());

        let error = supersede_collision_predecessor(
            &root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed while it was being checked"),
            "{error}"
        );

        assert!(
            agents.closed.is_empty(),
            "a live cwd outside the predecessor's own lane must never be closed, even with a \
             matching label"
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=supersede"), "{log}");
    }

    /// (c): `recheck_admission`'s early rebind-and-supersede must not leave
    /// the project lock held once it returns — `prepare`'s own later
    /// `lock_project()` call (the identical `ProjectLog::new(path).lock()`)
    /// has to find it free, sequential rather than nested. A regression
    /// that moved the supersede write back inside `prepare`'s own
    /// project-lock scope (the self-deadlock risk both prior investigations
    /// of card `20261105-b-28cb36` flagged) would fail the mid-test lock
    /// probe below even though this lock is itself thread-local-reentrant
    /// (`mv_core::lock`) and so would not actually hang.
    #[test]
    fn recheck_admission_settles_a_live_predecessor_and_frees_the_project_lock_before_prepare() {
        let state = mv_core::test_support::private_tempdir();
        let marker = tempfile::NamedTempFile::new().unwrap();
        // `.into_temp_path()` closes the `tempfile()` handle immediately:
        // an open write fd on the script (Linux only; not a race) makes
        // the later `execve` fail with `ETXTBSY` ("text file busy").
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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
        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        let lane = worktrees.create("20261105-builder-aaaaaa", "HEAD").unwrap();
        write_routing_log(
            &project,
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261105-builder-aaaaaa\t\
             branch=multiverse/20261105-builder-aaaaaa\trole=builder\tagent=a1\n\
             2026-01-01T00:05:00+00:00\tevent=result\ttask=20261105-builder-aaaaaa\t\
             status=done\tstate=done\trevisions=0\tpane=w1:p1\n",
        );

        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\ncase \"$1 $2\" in\n  \
                 \"agent list\") printf '%s' '{{\"result\": {{\"agents\": \
                 [{{\"pane_id\": \"w1:p1\", \"agent_status\": \"idle\", \"name\": \"a1\"}}]}}}}' ;;\n  \
                 \"agent get\") printf '%s' '{{\"result\": {{\"agent\": \
                 {{\"pane_id\": \"w1:p1\", \"agent_status\": \"idle\", \"state_change_seq\": 1, \
                 \"foreground_cwd\": \"{}\"}}}}}}' ;;\n  \
                 \"pane get\") printf '%s' '{{\"result\": {{\"pane\": \
                 {{\"pane_id\": \"w1:p1\", \"label\": \"builder - 20261105-builder-aaaaaa\"}}}}}}' ;;\n  \
                 \"pane close\") : > {closed}; printf '%s' '{{\"result\": {{}}}}' ;;\n  \
                 \"pane list\") if [ -e {closed} ]; then \
                 printf '%s' '{{\"result\": {{\"panes\": []}}}}'; else \
                 printf '%s' '{{\"result\": {{\"panes\": [{{\"pane_id\": \"w1:p1\"}}]}}}}'; fi ;;\n  \
                 *) printf '%s' '{{\"result\": {{}}}}' ;;\nesac\n",
                marker.path().display(),
                lane.path.display(),
                closed = state.path().join("closed").display(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let _guard = HerdrEnvGuard::set(&script);

        let config_dir = tempfile::tempdir().unwrap();
        let config_toml = format!(
            "[accounts.author]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"{}\"\npool = \"codex:test\"\nshort = \"cx\"\n\
             [projects.p]\npath = \"{}\"\n[projects.p.chains]\nbuilder = [\"author\"]\n\
             [roles.builder]\nwrite_scope = \"declared\"\nskills = []\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n",
            config_dir.path().join("account").display(),
            project.display(),
        );
        let config_path_dir = tempfile::tempdir().unwrap();
        let config_path = config_path_dir.path().join("config.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["author"].clone();

        let mut store = RealDispatchStore::for_seat(
            config,
            config_dir.path().to_path_buf(),
            "p".into(),
            project.clone(),
            Role::Builder,
            account,
            "test-model".into(),
            "20261105-builder-aaaaaa".into(),
            "same task text".into(),
            "test".into(),
            false,
        );
        store.write_scope = "declared".into();
        store.no_reconcile = true;

        store.recheck_admission().unwrap();
        assert_eq!(store.task_id, "20261105-builder-aaaaaa-2");

        let fresh = mv_state::log::ProjectLog::new(&project)
            .lock_timeout(std::time::Duration::from_millis(200));
        assert!(
            fresh.is_ok(),
            "the project lock must be free between recheck_admission and prepare, not still \
             held by the supersede write"
        );
        drop(fresh);

        let launch = store.prepare().unwrap();
        assert_eq!(launch.task_id, "20261105-builder-aaaaaa-2");

        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=supersede") && log.contains("state=superseded-redispatched"),
            "{log}"
        );
        let calls = std::fs::read_to_string(marker.path()).unwrap();
        assert!(
            calls.lines().any(|line| line == "pane close w1:p1"),
            "{calls:?}"
        );

        // The dispatch line says which run this retries, and why.
        store.record_dispatch(&launch).unwrap();
        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        let line = log.lines().last().unwrap();
        assert!(
            line.contains("\tevent=dispatch\ttask=20261105-builder-aaaaaa-2\t")
                && line.ends_with(
                    "\tretry_of=20261105-builder-aaaaaa\tretry_reason=\"20261105-builder-aaaaaa \
                     was recorded done; its pane w1:p1 was closed first\""
                ),
            "{line}"
        );
    }

    // --- never two lanes on one task (task 20261225-builder-10bfff) ------

    const ORIGINAL: &str = "20260101-builder-aaaaaa";
    const RETRY: &str = "20260101-builder-aaaaaa-2";

    /// [`ORIGINAL`], recorded failed-to-start in `w1:p1` as agent `a1`, with
    /// its launch id in its own task directory under `root`.
    fn write_failed_original(root: &Path) {
        let launch = "0123456789abcdef0123456789abcdef";
        write_routing_log(
            root,
            &format!(
                "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask={ORIGINAL}\trole=builder\t\
                 agent=a1\tbranch=multiverse/{ORIGINAL}\tlaunch_id={launch}\n\
                 2026-01-01T00:00:01+00:00\tevent=pane\ttask={ORIGINAL}\tpane=w1:p1\n\
                 2026-01-01T00:05:00+00:00\tevent=result\ttask={ORIGINAL}\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\tpane=w1:p1\treason=never-started\n"
            ),
        );
        let task_dir = root
            .join(".multiverse/worktrees")
            .join(ORIGINAL)
            .join(".multiverse/tasks")
            .join(ORIGINAL);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join(mv_state::tasks::LAUNCH_ID_FILE), launch).unwrap();
    }

    fn original_agent(status: AgentState) -> mv_state::tasks::LiveAgentStatus {
        mv_state::tasks::LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some("a1".into()),
            status: Some(status),
        }
    }

    fn log_text(root: &Path) -> String {
        std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap()
    }

    /// Revert: drop the `adopt_failed_start` call and the original stays
    /// recorded failed while it runs.
    #[test]
    fn an_original_alive_on_its_brief_is_adopted_and_not_retried() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        write_failed_original(root);
        let mut agents = FakeLiveAgents::new(vec![original_agent(AgentState::Working)])
            .with_label(&format!("a1 · codex · m · s · builder {ORIGINAL}"));

        let error =
            supersede_collision_predecessor(root, RETRY, ORIGINAL, &mut agents).unwrap_err();

        let error = error.to_string();
        assert!(
            error.contains(&format!("no retry {RETRY} was started")) && error.contains("adopted"),
            "{error}"
        );
        assert!(agents.closed.is_empty(), "{:?}", agents.closed);
        let log = log_text(root);
        assert!(
            log.ends_with(&format!("\tevent=started\ttask={ORIGINAL}\tpane=w1:p1\n")),
            "{log}"
        );
        assert!(!mv_state::tasks::sweep_tasks_checked(root).unwrap()[0].recorded);
    }

    /// The same through the store a live dispatch and a queued `-N` ticket
    /// both use, against a scripted Herdr: nothing is dispatched or opened.
    #[test]
    fn admission_starts_no_retry_while_the_original_is_alive() {
        for queued in [false, true] {
            let dir = mv_core::test_support::private_tempdir();
            let project = dir.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            git(&project, &["init", "-q", "-b", "main"]);
            git(
                &project,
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
            write_failed_original(&project);
            let calls = dir.path().join("calls");
            let script = dir.path().join("herdr");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1 $2\" in\n  \
                     \"agent list\") printf '%s' '{{\"result\": {{\"agents\": \
                     [{{\"pane_id\": \"w1:p1\", \"agent_status\": \"working\", \
                     \"name\": \"a1\"}}]}}}}' ;;\n  \
                     \"pane get\") printf '%s' '{{\"result\": {{\"pane\": \
                     {{\"pane_id\": \"w1:p1\", \"label\": \"builder {ORIGINAL}\"}}}}}}' ;;\n  \
                     *) printf '%s' '{{\"result\": {{}}}}' ;;\nesac\n",
                    calls.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _guard = HerdrEnvGuard::set(&script);
            let config_dir = dir.path().join("config");
            std::fs::create_dir_all(&config_dir).unwrap();
            let id = if queued { RETRY } else { ORIGINAL };
            let mut store = store_for(&project, &config_dir, Role::Builder, id);
            store.write_scope = "declared".into();
            store.queued_task = queued.then(|| RETRY.to_string());

            let error = store.recheck_admission().unwrap_err().to_string();

            assert!(error.contains("alive and on its brief"), "{error}");
            assert_eq!(store.task_id, RETRY);
            let log = log_text(&project);
            assert!(!log.contains(RETRY), "{log}");
            assert!(log.contains("\tevent=started\t"), "{log}");
            let calls = std::fs::read_to_string(&calls).unwrap();
            assert!(
                !calls.contains("pane close") && !calls.contains("pane split"),
                "{calls}"
            );
        }
    }

    /// Revert: skip `close_dead_original` and the failed start's kept pane
    /// stays open beside the retry.
    #[test]
    fn a_dead_original_has_its_pane_closed_before_the_retry_and_the_reason_kept() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        write_failed_original(root);
        let before = log_text(root);
        let mut agents = FakeLiveAgents::new(Vec::new())
            .with_empty_pane("w1:p1", Some(&format!("builder {ORIGINAL}")));

        let retry = supersede_collision_predecessor(root, RETRY, ORIGINAL, &mut agents)
            .unwrap()
            .unwrap();

        assert_eq!(agents.closed, ["w1:p1"]);
        assert!(agents.empty_panes.is_empty());
        assert_eq!(retry.of, ORIGINAL);
        assert_eq!(
            retry.reason,
            format!(
                "{ORIGINAL} was recorded failed, failed-to-start (never-started); its pane \
                 w1:p1 was closed first"
            )
        );
        assert_eq!(log_text(root), before, "its failure is already on record");
    }

    /// An original that never got an outcome is recorded before its pane is
    /// closed, as an idle one is.
    #[test]
    fn a_dead_unrecorded_original_is_recorded_superseded_before_its_pane_closes() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        write_routing_log(
            root,
            &format!(
                "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask={ORIGINAL}\trole=scout\t\
                 agent=a1\tbranch=\n\
                 2026-01-01T00:00:01+00:00\tevent=started\ttask={ORIGINAL}\tpane=w1:p1\n"
            ),
        );
        let mut agents = FakeLiveAgents::new(Vec::new()).with_empty_pane("w1:p1", Some(ORIGINAL));

        let retry = supersede_collision_predecessor(root, RETRY, ORIGINAL, &mut agents)
            .unwrap()
            .unwrap();

        assert_eq!(agents.closed, ["w1:p1"]);
        assert!(
            retry.reason.contains("never reported an outcome"),
            "{retry:?}"
        );
        assert!(log_text(root).contains("state=superseded-redispatched"));
    }

    #[test]
    fn a_pane_that_is_gone_or_somebody_elses_is_not_closed_for_a_retry() {
        let retry_label = format!("builder {RETRY}");
        for pane in [None, Some(None), Some(Some(retry_label.as_str()))] {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path();
            write_failed_original(root);
            let mut agents = FakeLiveAgents::new(Vec::new());
            if let Some(label) = pane {
                agents = agents.with_empty_pane("w1:p1", label);
            }

            let retry = supersede_collision_predecessor(root, RETRY, ORIGINAL, &mut agents)
                .unwrap()
                .unwrap();

            assert!(agents.closed.is_empty(), "{pane:?}");
            assert!(retry.reason.contains("was already gone"), "{retry:?}");
        }
    }

    /// No proof that the original is gone, no retry.
    #[test]
    fn a_retry_is_refused_until_the_original_is_known_to_be_gone() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        write_failed_original(root);
        let label = format!("builder {ORIGINAL}");
        let refusal = |agents: &mut FakeLiveAgents| {
            supersede_collision_predecessor(root, RETRY, ORIGINAL, agents)
                .unwrap_err()
                .to_string()
        };

        let mut agents = FakeLiveAgents::new(Vec::new());
        agents.unreachable = true;
        let error = refusal(&mut agents);
        assert!(error.contains("cannot be confirmed gone"), "{error}");

        let mut agents = FakeLiveAgents::new(Vec::new())
            .with_empty_pane("w1:p1", Some(&label))
            .closing_fails();
        let error = refusal(&mut agents);
        assert!(error.contains("could not be closed"), "{error}");

        // The agent comes up between the two listings.
        let mut agents = FakeLiveAgents::new(Vec::new())
            .then(vec![original_agent(AgentState::Working)])
            .with_empty_pane("w1:p1", Some(&label));
        let error = refusal(&mut agents);
        assert!(
            error.contains("changed while it was being checked"),
            "{error}"
        );
        assert!(agents.closed.is_empty());

        // Dispatched moments ago, and Herdr does not list its agent yet.
        let now = mv_core::time::now_stamp();
        write_routing_log(
            root,
            &format!(
                "{now}\tevent=dispatch\ttask={ORIGINAL}\trole=builder\tagent=a1\t\
                 branch=multiverse/{ORIGINAL}\n\
                 {now}\tevent=pane\ttask={ORIGINAL}\tpane=w1:p1\n"
            ),
        );
        let mut agents = FakeLiveAgents::new(Vec::new()).with_empty_pane("w1:p1", Some(&label));
        let error = refusal(&mut agents);
        assert!(error.contains("may still be running"), "{error}");
        assert!(agents.closed.is_empty());
    }

    #[test]
    fn a_queued_tickets_base_id_drops_only_a_retry_suffix() {
        for (ticket, base) in [
            (RETRY, ORIGINAL),
            (ORIGINAL, ORIGINAL),
            ("20260101-builder-123456", "20260101-builder-123456"),
            ("20260101-builder-000012", "20260101-builder-000012"),
            ("20260101-builder-123456-12", "20260101-builder-123456"),
        ] {
            assert_eq!(queued_retry_base(ticket), base);
        }
    }

    // --- card 20261115-b-078277: --into/supersede must not hold
    // routing.log.lock across a Herdr call --------------------------------

    /// `supersede_collision_predecessor`'s own `agents.close` call — the
    /// Herdr round trip that actually closes the predecessor's pane — used
    /// to run under an explicit `_project_lock` wrapping the whole
    /// re-verify-then-close span, so `routing.log.lock` was held for the
    /// close's entire duration. A concurrent `activity send` takes the
    /// identical lock file (`mv_state::activity`'s own bounded wait on
    /// `routing.log.lock`), so that lock being held for as long as the
    /// close call ran is exactly what would have blocked it.
    ///
    /// The fake Herdr's own `close` asks, while it is running, whether
    /// `routing.log.lock` is free — one non-blocking try from a fresh
    /// thread — so this proves the lock is free *during* the close call,
    /// not merely after the whole call returns, which would miss a lock
    /// released partway through and re-taken before return. Card
    /// `20261123-b-c2b3f1`: this used to race a sleeping close against a
    /// 5s start deadline and an elapsed-time bound, both of which a
    /// loaded host could run out with the code correct. Revert check:
    /// re-wrapping the re-verify (`check_dirty`/`check_unrescued`/
    /// `confirm_live`/`pane_label`) and close in an explicit
    /// `ProjectLog::new(root).lock()` guard, as before this fix, makes the
    /// in-close probe find the lock held.
    #[test]
    fn supersede_collision_predecessor_never_holds_the_project_lock_across_the_close_call() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        write_routing_log(&root, idle_predecessor_log());

        let mut agents = FakeLiveAgents::new(vec![idle_live_agent()])
            .with_label("builder · 20260101-builder-aaaaaa")
            .closing_probes_lock(&root);

        supersede_collision_predecessor(
            &root,
            "20260101-builder-aaaaaa-2",
            "20260101-builder-aaaaaa",
            &mut agents,
        )
        .unwrap();

        assert_eq!(agents.closed, vec!["w1:p1".to_string()]);
        assert_eq!(
            agents.lock_free_during_close,
            Some(true),
            "routing.log.lock must be free while the close call runs — \
             supersede_collision_predecessor must not hold it across a Herdr call"
        );
    }

    /// `prepare`'s own `--into` `adopt` call runs under
    /// `runner::start_dispatch`'s project lock (held explicitly here, the
    /// same way that caller does, since this test calls `prepare` directly
    /// rather than through the full runner). It must never make a Herdr
    /// round trip while that lock is held: `recheck_admission` already
    /// makes the one, real `agent list` probe this dispatch needs
    /// (`HerdrLaneObserver::check`, inside `Worktrees::adopt`), before any
    /// project lock exists, and `prepare`'s own later `adopt` call
    /// (`AlreadyCheckedLaneObserver`) must trust that result rather than
    /// asking again.
    ///
    /// The fake Herdr appends every invocation it receives (its whole
    /// argv) to a log file the test owns, rather than sleeping on the
    /// `agent list` call. `prepare` runs with `routing.log.lock` held,
    /// and the test asserts no line was appended to that log between
    /// taking the lock and `prepare` returning — i.e. no Herdr call of
    /// any kind happened while the lock was held, not merely that
    /// `prepare` returned before some fixed delay elapsed. (A sleep-vs-
    /// elapsed version of this proof is flaky under host load: `prepare`
    /// alone can take 2.3-3.1s on a busy host, independent of any extra
    /// Herdr call, so comparing its wall-clock time against a fixed
    /// subprocess sleep fails even when the code is correct.) Card
    /// `20261123-b-c2b3f1`: no wall-clock bound remains — a 30s hang
    /// guard here still failed at 48.5s on a host at load ~60. Revert
    /// check: putting `HerdrLaneObserver::new(...)` back in `prepare`'s
    /// own `adopt` call, as before this fix, makes `prepare` log a fresh
    /// `agent list` call while the lock is held, failing the
    /// no-new-calls assertion below.
    #[test]
    fn into_adopt_never_calls_herdr_while_prepares_project_lock_is_held() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let calls = tempfile::NamedTempFile::new().unwrap();
        let script = tempfile::Builder::new()
            .prefix("mv-cli-logging-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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

        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        worktrees.create("20261101-builder-aaaaaa", "HEAD").unwrap();

        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nprintf '%s' '{{\"result\": \
                 {{\"agents\": []}}}}'\n",
                calls.path().display(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let _guard = HerdrEnvGuard::set(&script);

        let config_dir = tempfile::tempdir().unwrap();
        let config_toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n\
             [projects.p]\npath = \"{}\"\n[roles.builder]\nwrite_scope = \"declared\"\n\
             skills = []\n[roles.builder.models]\ncodex = \"gpt-test\"\n",
            config_dir.path().join("account").display(),
            project.display(),
        );
        let config_path_dir = tempfile::tempdir().unwrap();
        let config_path = config_path_dir.path().join("config.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            config_dir.path().to_path_buf(),
            "p".into(),
            project.clone(),
            Role::Builder,
            account,
            "test-model".into(),
            "20261102-builder-bbbbbb".into(),
            "continue the earlier work".into(),
            "test".into(),
            false,
        );
        store.write_scope = "declared".into();
        store.no_reconcile = true;
        store.into = Some("20261101-builder-aaaaaa".into());

        store.recheck_admission().unwrap();

        let before_lines = std::fs::read_to_string(calls.path())
            .unwrap()
            .lines()
            .count();

        let _project_lock = mv_state::log::ProjectLog::new(&project).lock().unwrap();
        let launch = store.prepare().unwrap();
        let during = std::fs::read_to_string(calls.path()).unwrap();
        drop(_project_lock);

        assert_eq!(launch.task_id, "20261102-builder-bbbbbb");
        let calls_while_locked: Vec<&str> = during.lines().skip(before_lines).collect();
        assert!(
            calls_while_locked.is_empty(),
            "prepare() made Herdr call(s) {calls_while_locked:?} while routing.log.lock was \
             held — prepare's own --into adopt call must not ask Herdr again while that lock \
             is held"
        );
    }

    // --- card 20261204-b-e4cdd6: dispatch --from-revise <task-id> --------

    fn init_git_project(project: &Path) {
        std::fs::create_dir_all(project).unwrap();
        std::fs::write(project.join(".gitignore"), ".multiverse/\n").unwrap();
        git(project, &["init", "-q", "-b", "main"]);
        git(project, &["add", ".gitignore"]);
        git(
            project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "init",
            ],
        );
    }

    fn write_revise_fixture_config(dir: &Path, project: &Path) -> PathBuf {
        let account_dir = dir.path_or_self().join("codex-home");
        std::fs::create_dir_all(&account_dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[accounts.author]\nkind = \"codex\"\nshort = \"cx\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:test\"\n\n\
                 [projects.sandbox]\npath = \"{}\"\nshort = \"sb\"\n\
                 [projects.sandbox.chains]\nscout = [\"author\"]\nbuilder = [\"author\"]\n\n\
                 [roles.scout]\nwrite_scope = \"none\"\nskills = []\n\
                 [roles.scout.models]\ncodex = \"gpt-test\"\n\n\
                 [roles.builder]\nwrite_scope = \"declared\"\nskills = []\n\
                 [roles.builder.models]\ncodex = \"gpt-test\"\n",
                account_dir.display(),
                project.display(),
            ),
        )
        .unwrap();
        config_path
    }

    trait PathSelfExt {
        fn path_or_self(&self) -> &Path;
    }
    impl PathSelfExt for Path {
        fn path_or_self(&self) -> &Path {
            self
        }
    }

    fn write_live_fake_herdr(state_dir: &Path) -> tempfile::TempPath {
        let argv_log = state_dir.join("herdr-argv.log");
        let splits_marker = state_dir.join("herdr-splits");
        let resized_marker = state_dir.join("herdr-resized");
        let agents_dir = state_dir.join("herdr-agents");
        let script = tempfile::Builder::new()
            .prefix("mv-cli-from-revise-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 LOG={log}\n\
                 SPLITS={splits}\n\
                 RESIZED={resized}\n\
                 AGENTS_DIR={agents_dir}\n\
                 mkdir -p \"$AGENTS_DIR\"\n\
                 printf '%s\\n' \"$*\" >> \"$LOG\"\n\
                 COUNT=0\n\
                 if [ -f \"$SPLITS\" ]; then COUNT=$(cat \"$SPLITS\"); fi\n\
                 case \"$1 $2\" in\n\
                   \"agent list\")\n\
                     printf '{{\"ok\":true,\"result\":{{\"agents\":['\n\
                     FIRST=1\n\
                     for f in \"$AGENTS_DIR\"/*.pane; do\n\
                       [ -f \"$f\" ] || continue\n\
                       NAME=$(basename \"$f\" .pane)\n\
                       PANE=$(cat \"$f\")\n\
                       CWD=\n\
                       if [ -f \"$AGENTS_DIR/$NAME.cwd\" ]; then CWD=$(cat \"$AGENTS_DIR/$NAME.cwd\"); fi\n\
                       STATE=idle\n\
                       SEQ=1\n\
                       if [ -f \"$AGENTS_DIR/$NAME.prompted\" ]; then STATE=working; SEQ=2; fi\n\
                       if [ \"$FIRST\" -eq 0 ]; then printf ','; fi\n\
                       FIRST=0\n\
                       printf '{{\"name\":\"%s\",\"pane_id\":\"%s\",\"cwd\":\"%s\",\"agent_status\":\"%s\",\"state_change_seq\":%s}}' \"$NAME\" \"$PANE\" \"$CWD\" \"$STATE\" \"$SEQ\"\n\
                     done\n\
                     printf ']}}}}'\n\
                     ;;\n\
                   \"pane layout\")\n\
                     if [ \"$COUNT\" -eq 0 ]; then\n\
                       printf '%s' '{{\"ok\":true,\"result\":{{\"layout\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"rect\":{{\"x\":0.0,\"y\":0.0,\"width\":160.0,\"height\":48.0}}}}]}}}}}}'\n\
                     elif [ \"$COUNT\" -eq 1 ]; then\n\
                       printf '%s' '{{\"ok\":true,\"result\":{{\"layout\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"rect\":{{\"x\":0.0,\"y\":0.0,\"width\":80.0,\"height\":48.0}}}},{{\"pane_id\":\"w1:p2\",\"rect\":{{\"x\":80.0,\"y\":0.0,\"width\":80.0,\"height\":48.0}}}}]}}}}}}'\n\
                     elif [ ! -f \"$RESIZED\" ]; then\n\
                       printf '%s' '{{\"ok\":true,\"result\":{{\"layout\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"rect\":{{\"x\":0.0,\"y\":0.0,\"width\":80.0,\"height\":48.0}}}},{{\"pane_id\":\"w1:p2\",\"rect\":{{\"x\":80.0,\"y\":0.0,\"width\":80.0,\"height\":30.0}}}},{{\"pane_id\":\"w1:p3\",\"rect\":{{\"x\":80.0,\"y\":30.0,\"width\":80.0,\"height\":18.0}}}}]}}}}}}'\n\
                     else\n\
                       printf '%s' '{{\"ok\":true,\"result\":{{\"layout\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"rect\":{{\"x\":0.0,\"y\":0.0,\"width\":80.0,\"height\":48.0}}}},{{\"pane_id\":\"w1:p2\",\"rect\":{{\"x\":80.0,\"y\":0.0,\"width\":80.0,\"height\":24.0}}}},{{\"pane_id\":\"w1:p3\",\"rect\":{{\"x\":80.0,\"y\":24.0,\"width\":80.0,\"height\":24.0}}}}]}}}}}}'\n\
                     fi\n\
                     ;;\n\
                   \"pane split\")\n\
                     COUNT=$((COUNT + 1))\n\
                     printf '%s' \"$COUNT\" > \"$SPLITS\"\n\
                     PANE=\"w1:p$((COUNT + 1))\"\n\
                     printf '{{\"ok\":true,\"result\":{{\"pane\":{{\"pane_id\":\"%s\"}}}}}}' \"$PANE\"\n\
                     ;;\n\
                   \"pane resize\")\n\
                     touch \"$RESIZED\"\n\
                     printf '%s' '{{\"ok\":true,\"result\":{{\"resize\":{{\"changed\":true,\"layout\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"rect\":{{\"x\":0.0,\"y\":0.0,\"width\":80.0,\"height\":48.0}}}},{{\"pane_id\":\"w1:p2\",\"rect\":{{\"x\":80.0,\"y\":0.0,\"width\":80.0,\"height\":24.0}}}},{{\"pane_id\":\"w1:p3\",\"rect\":{{\"x\":80.0,\"y\":24.0,\"width\":80.0,\"height\":24.0}}}}]}}}}}}}}'\n\
                     ;;\n\
                   \"pane get\") printf '{{\"ok\":true,\"result\":{{\"pane\":{{\"pane_id\":\"%s\",\"workspace_id\":\"w1\"}}}}}}' \"${{3:-w1:p2}}\" ;;\n\
                   \"pane read\") printf '%s\\n' 'ready >' '› ' ;;\n\
                   \"pane run\")\n\
                     case \"$4\" in *launch.sh*) printf '%s' \"$3\" > \"$AGENTS_DIR/$3.pane\" ;; esac\n\
                     printf '%s' '{{\"ok\":true,\"result\":{{}}}}'\n\
                     ;;\n\
                   \"agent rename\")\n\
                     mv \"$AGENTS_DIR/$3.pane\" \"$AGENTS_DIR/$4.pane\"\n\
                     printf '%s' '{{\"ok\":true,\"result\":{{}}}}'\n\
                     ;;\n\
                   \"agent start\")\n\
                     PANE=\"w1:p$((COUNT + 1))\"\n\
                     printf '%s' \"$PANE\" > \"$AGENTS_DIR/$3.pane\"\n\
                     printf '{{\"ok\":true,\"result\":{{\"pane_id\":\"%s\",\"agent_status\":\"idle\"}}}}' \"$PANE\"\n\
                     ;;\n\
                   \"agent prompt\")\n\
                     touch \"$AGENTS_DIR/$3.prompted\"\n\
                     printf '%s' '{{\"ok\":true,\"result\":{{\"state_change_seq\":1}}}}'\n\
                     ;;\n\
                   \"agent get\")\n\
                     PANE=w1:p2\n\
                     if [ -f \"$AGENTS_DIR/$3.pane\" ]; then PANE=$(cat \"$AGENTS_DIR/$3.pane\"); fi\n\
                     if [ -f \"$AGENTS_DIR/$3.prompted\" ]; then\n\
                       printf '{{\"ok\":true,\"result\":{{\"agent\":{{\"name\":\"%s\",\"pane_id\":\"%s\",\"agent_status\":\"working\",\"state_change_seq\":2}}}}}}' \"$3\" \"$PANE\"\n\
                     else\n\
                       printf '{{\"ok\":true,\"result\":{{\"agent\":{{\"name\":\"%s\",\"pane_id\":\"%s\",\"agent_status\":\"idle\",\"state_change_seq\":1}}}}}}' \"$3\" \"$PANE\"\n\
                     fi\n\
                     ;;\n\
                   *) printf '%s' '{{\"ok\":true,\"result\":{{}}}}' ;;\n\
                 esac\n",
                log = shell_quote(&argv_log.to_string_lossy()),
                splits = shell_quote(&splits_marker.to_string_lossy()),
                resized = shell_quote(&resized_marker.to_string_lossy()),
                agents_dir = shell_quote(&agents_dir.to_string_lossy()),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[test]
    fn from_revise_dry_run_includes_sidecar_and_target_lane_and_writes_nothing() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        init_git_project(&project);
        let project = std::fs::canonicalize(&project).unwrap();
        let config_path = write_revise_fixture_config(dir.path(), &project);

        let source_task = "20261204-builder-3bb0f7";
        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        let lane = worktrees.create(source_task, "HEAD").unwrap();
        let source_dir = lane.path.join(".multiverse/tasks").join(source_task);
        std::fs::create_dir_all(&source_dir).unwrap();

        let mut original = mv_engine::brief::Brief::new(
            source_task,
            "Builder",
            "author",
            &lane.path,
            "Implement the parser helper in crates/mv-engine/src/brief.rs.",
        );
        original.write_scope = "declared".into();
        original.result_path = format!(".multiverse/tasks/{source_task}/result.md");
        original.status_path = format!(".multiverse/tasks/{source_task}/status");
        std::fs::write(source_dir.join("brief.md"), original.render()).unwrap();
        std::fs::write(
            source_dir.join("revise"),
            "crates/mv-cli/src/args.rs: add --from-revise flag\n\
             crates/mv-cli/src/commands/dispatch.rs: wire --from-revise into RealEngine\n",
        )
        .unwrap();

        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "--from-revise",
            source_task,
            "--dry-run",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let mut out = Vec::new();
        run(&args, &RealEngine, &mut out).unwrap();
        let report = String::from_utf8(out).unwrap();

        assert!(
            report.contains("DRY RUN — nothing was created."),
            "{report}"
        );
        assert!(report.contains("role        Builder"), "{report}");
        assert!(
            report.contains(&format!("into        {source_task}")),
            "expected existing lane reuse via --into:\n{report}"
        );
        assert!(
            report.contains(&format!("cwd         {}", lane.path.display())),
            "expected target lane cwd:\n{report}"
        );
        assert!(
            report.contains("Implement the parser helper in crates/mv-engine/src/brief.rs."),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "Scope widened from the revise sidecar of {source_task}:"
            )),
            "{report}"
        );
        assert!(
            report.contains("crates/mv-cli/src/args.rs: add --from-revise flag"),
            "{report}"
        );
        assert!(
            report.contains(
                "crates/mv-cli/src/commands/dispatch.rs: wire --from-revise into RealEngine"
            ),
            "{report}"
        );

        // Dry-run writes nothing: no routing.log and no second task directory.
        assert!(!project.join(".multiverse/routing.log").exists());
        let task_dirs: Vec<_> = std::fs::read_dir(lane.path.join(".multiverse/tasks"))
            .unwrap()
            .collect();
        assert_eq!(task_dirs.len(), 1);
    }

    #[test]
    fn from_revise_refuses_missing_task_or_missing_or_empty_sidecar_with_exit_one() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        init_git_project(&project);
        let project = std::fs::canonicalize(&project).unwrap();
        let config_path = write_revise_fixture_config(dir.path(), &project);

        // 1. Missing task altogether.
        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "--from-revise",
            "20261204-builder-nosuch",
            "--dry-run",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let mut out = Vec::new();
        let err = run(&args, &RealEngine, &mut out).unwrap_err();
        assert_eq!(err.code(), 1, "{err}");
        assert!(err.to_string().contains("20261204-builder-nosuch"), "{err}");
        assert!(err.to_string().contains("brief.md"), "{err}");

        // 2. Task exists with brief.md, but no revise sidecar.
        let no_sidecar = "20261204-builder-noside";
        let no_sidecar_dir = project.join(".multiverse/tasks").join(no_sidecar);
        std::fs::create_dir_all(&no_sidecar_dir).unwrap();
        std::fs::write(no_sidecar_dir.join("brief.md"), "Original goal\n").unwrap();
        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "--from-revise",
            no_sidecar,
            "--dry-run",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let err = run(&args, &RealEngine, &mut out).unwrap_err();
        assert_eq!(err.code(), 1, "{err}");
        assert!(
            err.to_string().contains("revise sidecar is missing"),
            "{err}"
        );

        // 3. Task exists with brief.md, but revise sidecar is empty.
        let empty_sidecar = "20261204-builder-empty1";
        let empty_sidecar_dir = project.join(".multiverse/tasks").join(empty_sidecar);
        std::fs::create_dir_all(&empty_sidecar_dir).unwrap();
        std::fs::write(empty_sidecar_dir.join("brief.md"), "Original goal\n").unwrap();
        std::fs::write(empty_sidecar_dir.join("revise"), "   \n\t\n").unwrap();
        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "--from-revise",
            empty_sidecar,
            "--dry-run",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let err = run(&args, &RealEngine, &mut out).unwrap_err();
        assert_eq!(err.code(), 1, "{err}");
        assert!(err.to_string().contains("revise sidecar is empty"), "{err}");
    }

    #[test]
    fn from_revise_falls_back_to_fresh_lane_when_original_worktree_is_gone() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        init_git_project(&project);
        let project = std::fs::canonicalize(&project).unwrap();
        let config_path = write_revise_fixture_config(dir.path(), &project);

        let source_task = "20261204-builder-836fa5";
        let rescued_dir = project.join(".multiverse/tasks").join(source_task);
        std::fs::create_dir_all(&rescued_dir).unwrap();
        let mut original = mv_engine::brief::Brief::new(
            source_task,
            "Builder",
            "author",
            &project,
            "Add the helper and tests.",
        );
        original.write_scope = "declared".into();
        std::fs::write(rescued_dir.join("brief.md"), original.render()).unwrap();
        std::fs::write(
            rescued_dir.join("revise"),
            "docs/cheat-sheet.md: document the new flag\n",
        )
        .unwrap();

        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "--from-revise",
            source_task,
            "--dry-run",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let mut out = Vec::new();
        run(&args, &RealEngine, &mut out).unwrap();
        let report = String::from_utf8(out).unwrap();

        assert!(
            !report.contains("  into        "),
            "pruned lane must dispatch into a fresh lane, not --into:\n{report}"
        );
        assert!(report.contains("role        Builder"), "{report}");
        assert!(
            report.contains("docs/cheat-sheet.md: document the new flag"),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "Scope widened from the revise sidecar of {source_task}:"
            )),
            "{report}"
        );
    }

    #[test]
    fn from_revise_live_dispatch_chooses_into_when_lane_exists_under_fake_herdr() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let dir = tempfile::tempdir().unwrap();
        let fake_herdr = write_live_fake_herdr(dir.path());
        let _state_dir = StateDirEnvGuard::with_herdr(&fake_herdr);
        // A live dispatch refuses without a current pane. CI runs outside
        // Herdr, so supply one here instead of inheriting the developer's.
        let _pane = PaneIdEnvGuard::set("w1:p1");

        let project = dir.path().join("project");
        init_git_project(&project);
        let project = std::fs::canonicalize(&project).unwrap();
        let config_path = write_revise_fixture_config(dir.path(), &project);

        let source_task = "20261204-builder-3bb0f7";
        let worktrees = mv_state::worktrees::Worktrees::new(&project).unwrap();
        let lane = worktrees.create(source_task, "HEAD").unwrap();
        let source_dir = lane.path.join(".multiverse/tasks").join(source_task);
        std::fs::create_dir_all(&source_dir).unwrap();
        let mut original = mv_engine::brief::Brief::new(
            source_task,
            "Builder",
            "author",
            &lane.path,
            "Finish the brief loader.",
        );
        original.write_scope = "declared".into();
        std::fs::write(source_dir.join("brief.md"), original.render()).unwrap();
        std::fs::write(source_dir.join("status"), "blocked\n").unwrap();
        std::fs::write(
            source_dir.join("revise"),
            "crates/mv-cli/src/args.rs: add --from-revise\n",
        )
        .unwrap();

        let args = matches(&[
            "dispatch",
            project.to_str().unwrap(),
            "--from-revise",
            source_task,
            "--yes",
            "--no-reconcile",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let mut out = Vec::new();
        run(&args, &RealEngine, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();

        assert!(
            printed.contains(&format!("  worktree {}", lane.path.display())),
            "expected live dispatch to reuse the existing lane:\n{printed}"
        );
        assert!(
            printed.contains(&format!("  branch   multiverse/{source_task}")),
            "expected live dispatch to reuse the existing lane branch:\n{printed}"
        );
        let worktree_entries: Vec<_> = std::fs::read_dir(project.join(".multiverse/worktrees"))
            .unwrap()
            .collect();
        assert_eq!(
            worktree_entries.len(),
            1,
            "must not carve a fresh worktree when the original lane still exists"
        );

        let new_task_id = printed
            .lines()
            .find_map(|line| line.strip_prefix("  task "))
            .expect("printed new task id");
        assert_ne!(new_task_id, source_task);
        let new_brief = std::fs::read_to_string(
            lane.path
                .join(".multiverse/tasks")
                .join(new_task_id)
                .join("brief.md"),
        )
        .unwrap();
        assert!(
            new_brief.contains("Finish the brief loader."),
            "{new_brief}"
        );
        assert!(
            new_brief.contains(&format!(
                "Scope widened from the revise sidecar of {source_task}:"
            )),
            "{new_brief}"
        );
        assert!(
            new_brief.contains("crates/mv-cli/src/args.rs: add --from-revise"),
            "{new_brief}"
        );
    }

    /// Card `20261206-b-303f9c`: `json_command` only rejects non-JSON or
    /// missing-`result` envelopes, so a wrong-shaped `pane layout` stub
    /// (e.g. `result.panes[]` instead of `result.layout.panes[].rect`) still
    /// silently falls back to `pane split --current --direction right` and
    /// skips column equalization. Running two consecutive dispatches against
    /// `write_live_fake_herdr` proves the second dispatch parsed the nested
    /// rect layout, stacked below `w1:p2` (`--direction down`), and equalized
    /// the column via `pane resize`.
    #[test]
    fn second_live_dispatch_uses_pane_layout_to_stack_and_equalize_right_column() {
        let _cwd = mv_state::worktrees::CwdProbeOverride::none();
        let dir = tempfile::tempdir().unwrap();
        let fake_herdr = write_live_fake_herdr(dir.path());
        let _state_dir = StateDirEnvGuard::with_herdr(&fake_herdr);
        let _pane = PaneIdEnvGuard::set("w1:p1");

        let project = dir.path().join("project");
        init_git_project(&project);
        let project = std::fs::canonicalize(&project).unwrap();
        let config_path = write_revise_fixture_config(dir.path(), &project);

        for task in ["First layout check", "Second layout check"] {
            let args = matches(&[
                "dispatch",
                project.to_str().unwrap(),
                task,
                "--role",
                "scout",
                "--yes",
                "--no-reconcile",
                "--config",
                config_path.to_str().unwrap(),
            ]);
            let mut out = Vec::new();
            run(&args, &RealEngine, &mut out).unwrap();
        }

        let log = std::fs::read_to_string(dir.path().join("herdr-argv.log")).unwrap();
        let split_lines: Vec<&str> = log
            .lines()
            .filter(|line| line.starts_with("pane split "))
            .collect();
        assert_eq!(
            split_lines.len(),
            2,
            "expected two pane split calls in fake log:\n{log}"
        );
        assert!(
            split_lines[0].contains("--pane w1:p1 --direction right")
                && !split_lines[0].contains("--current"),
            "first dispatch fell back instead of using pane layout:\n{log}"
        );
        assert!(
            split_lines[1].contains("--pane w1:p2 --direction down")
                && !split_lines[1].contains("--current"),
            "second dispatch did not stack into the right column from pane layout:\n{log}"
        );
        assert!(
            log.lines().any(|line| {
                line.starts_with("pane resize --pane w1:p3 --direction down --amount 0.125")
            }),
            "expected column equalization via pane resize after the second split:\n{log}"
        );
    }

    #[test]
    fn dry_run_logs_prefer_flag_skips_ineligible_and_overrides_fleet_preference_with_revert() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let claude_home = dir.path().join("claude-home");
        let codex_home = dir.path().join("codex-home");
        let agy_home = dir.path().join("agy-home");
        std::fs::create_dir_all(&claude_home).unwrap();
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::create_dir_all(&agy_home).unwrap();

        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[accounts.claude]\nkind = \"claude\"\nshort = \"cl\"\ncommand = \"claude-wrap\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"{}\"\npool = \"claude:main\"\n\n\
                 [accounts.codex]\nkind = \"codex\"\nshort = \"cx\"\n\
                 config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:main\"\n\n\
                 [accounts.agy]\nkind = \"antigravity\"\nshort = \"ag\"\n\
                 config_dir_var = \"ANTIGRAVITY_HOME\"\nconfig_dir = \"{}\"\npool = \"agy:main\"\n\n\
                 [roles.scout]\nwrite_scope = \"none\"\n\
                 [roles.scout.models]\nclaude = \"opus\"\ncodex = \"gpt\"\nantigravity = \"gemini\"\n\n\
                 [projects.sandbox]\npath = \"{}\"\n\
                 [projects.sandbox.chains]\nscout = [\"claude\", \"codex\", \"agy\"]\n",
                claude_home.display(),
                codex_home.display(),
                agy_home.display(),
                project.display(),
            ),
        )
        .unwrap();

        let dry_run = |extra: &[&str]| -> String {
            let mut argv = vec![
                "dispatch",
                project.to_str().unwrap(),
                "inspect layout",
                "--role",
                "scout",
                "--dry-run",
                "--config",
                config_path.to_str().unwrap(),
            ];
            argv.extend_from_slice(extra);
            let args = matches(&argv);
            let mut out = Vec::new();
            run(&args, &RealEngine, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        // 1. Baseline: no preference -> chain primary (claude).
        let baseline = dry_run(&[]);
        assert!(baseline.contains("  selected    claude\n"), "{baseline}");
        assert!(
            baseline.contains("  outcome     chain-primary\n"),
            "{baseline}"
        );
        assert!(!baseline.contains("  prefer      "), "{baseline}");

        // 2. Fleet preference stored in state_dir moves agy to front.
        let state_dir = super::super::doctor::state_dir_from_config(&config_path);
        selector::save_fleet_prefer(&state_dir, &["agy".into(), "codex".into()]).unwrap();
        let with_fleet = dry_run(&[]);
        assert!(
            with_fleet.contains("  prefer      agy → codex (fleet preference)\n"),
            "{with_fleet}"
        );
        assert!(with_fleet.contains("  selected    agy\n"), "{with_fleet}");
        assert!(
            with_fleet.contains("  outcome     preferred\n"),
            "{with_fleet}"
        );
        assert!(
            with_fleet.contains("  reason      selected via fleet preference (agy → codex)"),
            "{with_fleet}"
        );

        // 3. --prefer overrides the fleet preference (short code works too).
        let with_flag = dry_run(&["--prefer", "cx"]);
        assert!(
            with_flag.contains("  prefer      codex (--prefer)\n"),
            "{with_flag}"
        );
        assert!(with_flag.contains("  selected    codex\n"), "{with_flag}");
        assert!(
            with_flag.contains("  outcome     preferred\n"),
            "{with_flag}"
        );
        assert!(
            with_flag.contains("  reason      selected via --prefer (codex)"),
            "{with_flag}"
        );

        // 4. Ineligible preferred seat (lent off) is skipped with logged reason,
        //    never forced, and falls through to the next preferred seat.
        mv_engine::seatstate::set_lend(&state_dir, "agy", false).unwrap();
        let skipped_fleet = dry_run(&[]);
        assert!(
            skipped_fleet.contains("  selected    codex\n"),
            "{skipped_fleet}"
        );
        assert!(
            skipped_fleet.contains("  outcome     preferred-fallback\n"),
            "{skipped_fleet}"
        );
        assert!(
            skipped_fleet.contains("  skipped     agy: lent off"),
            "{skipped_fleet}"
        );
        assert!(
            skipped_fleet.contains("skipped agy (lent off"),
            "{skipped_fleet}"
        );
        mv_engine::seatstate::set_lend(&state_dir, "agy", true).unwrap();

        // 5. Hard-ceiling preferred seat is skipped and logged.
        let now = mv_core::time::now_utc();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "agy:main".to_owned(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(5.0),
                window_minutes: Some(300),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(
                    now + time::Duration::hours(2),
                )),
                ..Default::default()
            },
        );
        mv_state::gauge::save(&state_dir, &gauges).unwrap();
        let hard_ceiling = dry_run(&["--prefer", "agy"]);
        assert!(
            hard_ceiling.contains("  selected    claude\n"),
            "{hard_ceiling}"
        );
        assert!(
            hard_ceiling.contains("  outcome     chain-fallback\n"),
            "{hard_ceiling}"
        );
        assert!(
            hard_ceiling.contains("  skipped     agy: quota hard ceiling 93% used"),
            "{hard_ceiling}"
        );

        // 6. Revert check: clearing fleet preference restores baseline primary.
        selector::clear_fleet_prefer(&state_dir).unwrap();
        let reverted = dry_run(&[]);
        assert!(reverted.contains("  selected    claude\n"), "{reverted}");
        assert!(
            reverted.contains("  outcome     chain-primary\n"),
            "{reverted}"
        );
        assert!(!reverted.contains("  prefer      "), "{reverted}");
    }

    /// Card `20261204-b-8ac789`: `dispatch --reviewing <task>` resolves a fix
    /// round (`--into` / `--from-revise`) and a two-round chain through
    /// `.multiverse/routing.log` to the owning lane's diff and excluded author
    /// vendor, names the owning task when that lane truly has no branch, and
    /// refuses an unknown task cleanly.
    ///
    /// Revert check: reverting [`engine_dispatch::resolve_reviewing_lane_in_root`]
    /// in `review_scope` causes `RealEngine.plan` for `fix1` and `fix2` below
    /// to fail with `"has no branch to diff against"`.
    #[test]
    fn dispatch_reviewing_resolves_fix_round_and_chain_to_owning_lane_diff_and_vendor() {
        let _state_dir = StateDirEnvGuard::new();
        let (_dir, mut request) = parity_fixture("critic");
        let config_path = Path::new(request.config_override.as_deref().unwrap());
        let config_text = std::fs::read_to_string(config_path)
            .unwrap()
            .replace("review_scope = \"repo\"", "review_scope = \"diff\"");
        std::fs::write(config_path, config_text).unwrap();

        let project = PathBuf::from(&request.project_path);
        git(&project, &["init", "-q", "-b", "main"]);
        git(
            &project,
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

        let orig = "20261204-builder-aaa111";
        let fix1 = "20261204-builder-bbb222";
        let fix2 = "20261204-builder-ccc333";
        let missing_orig = "20261204-builder-ddd444";
        let missing_fix = "20261204-builder-eee555";
        let unknown = "20261204-builder-ffffff";

        git(
            &project,
            &["checkout", "-q", "-b", &format!("multiverse/{orig}")],
        );
        std::fs::write(project.join("feature.rs"), "pub fn v1() {}\n").unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "orig commit",
            ],
        );
        std::fs::write(
            project.join("feature.rs"),
            "pub fn v1() {}\npub fn fix() {}\n",
        )
        .unwrap();
        git(&project, &["add", "."]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "fix round commit",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);

        write_routing_log(
            &project,
            &format!(
                "2026-12-04T00:00:00Z\tevent=dispatch\ttask={orig}\tproject=sandbox\trole=builder\taccount=author\tbranch=multiverse/{orig}\n\
                 2026-12-04T00:30:00Z\tevent=result\ttask={orig}\tstatus=done\tstate=reconciled\trevisions=0\n\
                 2026-12-04T01:00:00Z\tevent=dispatch\ttask={fix1}\tproject=sandbox\trole=builder\taccount=author\tbranch=multiverse/{orig}\n\
                 2026-12-04T01:30:00Z\tevent=result\ttask={fix1}\tstatus=done\tstate=reconciled\trevisions=0\n\
                 2026-12-04T02:00:00Z\tevent=dispatch\ttask={fix2}\tproject=sandbox\trole=builder\taccount=author\tbranch=multiverse/{fix1}\n\
                 2026-12-04T02:30:00Z\tevent=result\ttask={fix2}\tstatus=done\tstate=reconciled\trevisions=0\n\
                 2026-12-04T03:00:00Z\tevent=dispatch\ttask={missing_orig}\tproject=sandbox\trole=builder\taccount=author\tbranch=multiverse/{missing_orig}\n\
                 2026-12-04T03:30:00Z\tevent=result\ttask={missing_orig}\tstatus=done\tstate=reconciled\trevisions=0\n\
                 2026-12-04T04:00:00Z\tevent=dispatch\ttask={missing_fix}\tproject=sandbox\trole=builder\taccount=author\tbranch=multiverse/{missing_orig}\n\
                 2026-12-04T04:30:00Z\tevent=result\ttask={missing_fix}\tstatus=done\tstate=reconciled\trevisions=0\n"
            ),
        );

        // 1. Original writer: baseline diff and excluded author vendor.
        request.reviewing = vec![orig.into()];
        let orig_resolved = RealEngine.resolve(&request).unwrap();
        let orig_report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert_eq!(orig_resolved.selection.seat.name, "other");
        assert!(orig_report.contains(&format!("### Lane {orig}")));
        assert!(orig_report.contains(&format!("## Lane {orig}: verdict")));
        assert!(orig_report.contains("+pub fn fix() {}"));

        // 2. Fix-round task: resolves to the same lane diff and excludes the same author vendor.
        request.reviewing = vec![fix1.into()];
        let fix1_resolved = RealEngine.resolve(&request).unwrap();
        let fix1_report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert_eq!(fix1_resolved.selection.seat.name, "other");
        assert_eq!(
            fix1_resolved.selection.skipped.len(),
            orig_resolved.selection.skipped.len()
        );
        assert!(fix1_report.contains(&format!("### Lane {orig}")));
        assert!(fix1_report.contains(&format!("## Lane {orig}: verdict")));
        assert!(fix1_report.contains("+pub fn fix() {}"));

        // 3. Chain of two fix rounds: also resolves to the owning lane.
        request.reviewing = vec![fix2.into()];
        let fix2_report = RealEngine.plan(&request).unwrap().dry_run_report;
        assert!(fix2_report.contains(&format!("### Lane {orig}")));
        assert!(fix2_report.contains(&format!("## Lane {orig}: verdict")));
        assert!(fix2_report.contains("+pub fn fix() {}"));

        // 4. Fix round whose owning lane truly has no branch: error names the owning task.
        request.reviewing = vec![missing_fix.into()];
        let missing_err = RealEngine.plan(&request).unwrap_err();
        let missing_msg = format!("{missing_err:?}");
        assert!(
            missing_msg.contains(missing_fix)
                && missing_msg.contains(missing_orig)
                && missing_msg.contains("has no branch to diff against"),
            "{missing_msg}"
        );

        // 5. Unknown task: clear error from routing log lookup.
        request.reviewing = vec![unknown.into()];
        let unknown_err = RealEngine.plan(&request).unwrap_err();
        let unknown_msg = format!("{unknown_err:?}");
        assert!(
            unknown_msg.contains(unknown) && unknown_msg.contains("routing log"),
            "{unknown_msg}"
        );

        // 6. Rereview diff scope also follows the resolved lane's review marker.
        mv_state::worktrees::record_reviewed(&project, orig, None);
        git(&project, &["checkout", "-q", &format!("multiverse/{orig}")]);
        std::fs::write(project.join("round2.rs"), "pub fn round2() {}\n").unwrap();
        git(&project, &["add", "round2.rs"]);
        git(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "-qm",
                "round 2 commit",
            ],
        );
        git(&project, &["checkout", "-q", "main"]);

        let config_dir = tempfile::tempdir().unwrap();
        let mut store = store_for(
            &project,
            config_dir.path(),
            Role::Critic,
            "20261205-critic-111111",
        );
        store.reviewing = vec![fix2.into()];
        let rereview_out = store.review_scope().unwrap();
        assert!(
            rereview_out.contains(&format!("### Lane {orig}"))
                && rereview_out.contains("against this lane's own fix-round commits")
                && rereview_out.contains("+pub fn round2() {}")
                && !rereview_out.contains("+pub fn v1() {}"),
            "{rereview_out}"
        );
    }

    // --- operator lane grants (card 20261206-b-3b92a8 slice 3) -----------

    fn write_fake_herdr_agents(agents_json: &str) -> tempfile::TempPath {
        let script = tempfile::Builder::new()
            .prefix("mv-cli-grant-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n  \
                 \"agent list\") printf '%s' '{{\"result\": {{\"agents\": {agents_json}}}}}' ;;\n  \
                 \"pane layout\") printf '%s' '{{\"result\": {{\"layout\": {{\"panes\": [{{\"pane_id\": \"w1:p0\", \"rect\": {{\"x\": 0.0, \"y\": 0.0, \"width\": 80.0, \"height\": 48.0}}}}, {{\"pane_id\": \"w1:p1\", \"rect\": {{\"x\": 80.0, \"y\": 0.0, \"width\": 80.0, \"height\": 48.0}}}}]}}}}}}' ;;\n  \
                 \"pane split\") printf '%s' '{{\"result\": {{\"pane_id\": \"w1:p9\"}}}}' ;;\n  \
                 \"pane new\") printf '%s' '{{\"result\": {{\"pane_id\": \"w1:p9\"}}}}' ;;\n  \
                 \"agent start\") printf '%s' '{{\"result\": {{\"ok\": true}}}}' ;;\n  \
                 \"agent get\") printf '%s' '{{\"result\": {{\"agent\": {{\"pane_id\": \"w1:p9\", \"agent_status\": \"working\", \"state_change_seq\": 2}}}}}}' ;;\n  \
                 \"pane read\") printf '%s\\n' 'ready >' '› ' ;;\n  \
                 \"agent prompt\") printf '%s' '{{\"result\": {{\"ok\": true}}}}' ;;\n  \
                 *) printf '%s' '{{\"result\": {{}}}}' ;;\nesac\n"
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    fn create_test_grant(
        state_dir: &Path,
        id: &str,
        project: &str,
        lanes: u32,
        seat: Option<&str>,
        role: Option<&str>,
    ) {
        let now = unix_now();
        mv_state::grant_store::with_locked(state_dir, |grants| {
            grants.create(
                mv_state::grant_store::NewGrant {
                    id: id.into(),
                    project: project.into(),
                    lanes,
                    expires_at: now + 3600,
                    seat: seat.map(str::to_string),
                    role: role.map(str::to_string),
                    operator: "operator".into(),
                    reason: "slice 3 test".into(),
                    card: None,
                    brief: None,
                },
                now,
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn write_grant_test_config(
        config_dir: &Path,
        max_concurrent: u32,
        projects_toml: &str,
        extra_accounts_toml: &str,
    ) -> PathBuf {
        let config_path = config_dir.join("config.toml");
        let body = format!(
            "max_concurrent = {max_concurrent}\n\
             [accounts.seat-a]\n\
             kind = \"codex\"\n\
             short = \"sa\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"{}\"\n\
             pool = \"codex:a\"\n\
             {extra_accounts_toml}\n\
             {projects_toml}\n\
             [roles.scout]\n\
             write_scope = \"none\"\n\
             skills = []\n\
             [roles.scout.models]\n\
             codex = \"gpt-test\"\n\
             [roles.builder]\n\
             write_scope = \"declared\"\n\
             skills = []\n\
             [roles.builder.models]\n\
             codex = \"gpt-test\"\n",
            config_dir.join("account-a").display(),
        );
        std::fs::write(&config_path, body).unwrap();
        config_path
    }

    fn grant_dispatch_request(
        project_path: &Path,
        config_path: &Path,
        role: &str,
        dry_run: bool,
    ) -> Request {
        Request {
            project_path: project_path.display().to_string(),
            task: "execute slice 3 test task".into(),
            role: Some(role.into()),
            title: None,
            into: None,
            from_revise: None,
            inputs: vec![],
            scope: vec![],
            reviewing: vec![],
            commits: vec![],
            exclude_vendor: vec![],
            prefer: vec![],
            column: None,
            full: false,
            wait: false,
            timeout_seconds: 60.0,
            wait_for_seat: false,
            wait_for_seat_seconds: None,
            no_reconcile: true,
            force: false,
            dry_run,
            config_override: Some(config_path.display().to_string()),
            no_queue: false,
        }
    }

    #[test]
    fn borrowed_critic_records_explicit_exception() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg.path(), 10, &format!(
            "[projects.demo]\npath = '{}'\nseat = \"seat-a\"\nborrow_critic = true\n[projects.demo.chains]\ncritic = [\"seat-b\", \"seat-a\"]\n", project.display()), &format!(
            "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"chatgpt:b\"\n", cfg.path().join("account-b").display()));
        let mut text = std::fs::read_to_string(&config_path).unwrap();
        text.push_str("\n[roles.critic]\nwrite_scope = \"none\"\nskills = []\n[roles.critic.models]\ncodex = \"gpt-test\"\n");
        std::fs::write(&config_path, text).unwrap();
        let mut req = grant_dispatch_request(&project, &config_path, "critic", false);
        req.exclude_vendor = vec!["codex".into()];
        let resolved = RealEngine.resolve(&req).unwrap();
        assert_eq!(resolved.selection.seat.name, "seat-b");
        assert!(resolved.borrowed_critic);
        let mut store = RealDispatchStore::new(resolved, &req);
        let _fleet = store.lock_fleet().unwrap();
        store.recheck_admission().unwrap();
        let launch = {
            let _project = store.lock_project().unwrap();
            store.prepare().unwrap()
        };
        store.record_dispatch(&launch).unwrap();
        let record = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        assert!(record.contains("borrowed_critic=true"), "{record}");
        assert!(!record.contains("single_vendor_review=true"), "{record}");
        drop(guard);
    }

    #[test]
    fn final_admission_refuses_foreign_history_for_off_pin_and_capped_seats() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        for (capped, unavailable) in [(false, false), (true, false), (false, true), (true, true)] {
            let repo = tempfile::tempdir().unwrap();
            let project = std::fs::canonicalize(repo.path()).unwrap();
            init_git_project(&project);
            let foreign = tempfile::tempdir().unwrap();
            let foreign_root = foreign.path().canonicalize().unwrap();
            let foreign_root = if unavailable {
                foreign_root.join("unmounted")
            } else {
                foreign_root
            };
            let cfg = tempfile::tempdir().unwrap();
            let config_path = write_grant_test_config(
                cfg.path(),
                10,
                &format!(
                    "[projects.demo]\npath = '{}'\nseat = \"seat-a\"\nmax_lanes = 2\n\
                     [projects.demo.chains]\nscout = [\"seat-a\"]\n\
                     [projects.shared]\npath = '{}'\n",
                    project.display(),
                    foreign_root.display(),
                ),
                &format!(
                    "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\n\
                     config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"chatgpt:b\"\n{}",
                    cfg.path().join("account-b").display(),
                    if capped {
                        "[seats.seat-a]\nmax_lanes = 2\n"
                    } else {
                        ""
                    },
                ),
            );
            let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
            let account = config.accounts[if capped { "seat-a" } else { "seat-b" }].clone();
            let mut store = RealDispatchStore::for_seat(
                config,
                guard._dir.path().to_path_buf(),
                "demo".into(),
                project,
                Role::Scout,
                account,
                "gpt-test".into(),
                "20261221-scout-bbbbbb".into(),
                "work".into(),
                "test".into(),
                false,
            );
            store.no_reconcile = true;
            let expected = if unavailable {
                foreign_root
            } else {
                let log = foreign_root.join(".multiverse/routing.log");
                std::fs::create_dir_all(&log).unwrap();
                log
            };
            let _lock = store.lock_fleet().unwrap();
            let error = store.recheck_admission().unwrap_err().to_string();
            assert!(
                error.contains("while dispatching to \"demo\": routing history unreadable: "),
                "{error}"
            );
            assert!(error.contains(expected.to_str().unwrap()), "{error}");
        }
    }

    #[test]
    fn drop_reason_keeps_a_ticket_when_its_card_history_is_unreadable() {
        let _guard = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let config_path = root.join("config.toml");
        let config = load::load_config_str(
            &format!("[projects.demo]\npath = {:?}\n", root.to_string_lossy()),
            &config_path,
        )
        .unwrap();
        let state = tempfile::tempdir().unwrap();
        let queue = mv_state::queue_store::QueueStore::new(state.path());
        enqueue_fleet_scout(&queue, "20261221-scout-aaaaaa", &root, &config_path);
        let mut ticket = queue.snapshot().unwrap().waiting.remove(0).ticket;
        ticket.card = "20261221-b-aaaaaa".into();
        let host = RealDrainHost {
            check_history: true,
            config,
            config_path,
            state_dir: state.path().to_path_buf(),
            started_this_drain: vec![],
            round_listing: None,
            round_histories: None,
            history_warnings: BTreeSet::new(),
        };
        assert_eq!(host.drop_reason(&ticket), None);
        assert_eq!(queue.snapshot().unwrap().waiting.len(), 1);
        assert!(host
            .unreadable_history(&ticket)
            .unwrap()
            .contains(&log.display().to_string()));
    }

    #[test]
    fn enqueue_refuses_history_swapped_after_resolution_without_writing_a_ticket() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = repo.path().canonicalize().unwrap();
        init_git_project(&project);
        write_routing_log(&project, "");
        let cfg = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cfg.path().join("account-a")).unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            10,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let log = project.join(".multiverse/routing.log");
        let request = grant_dispatch_request(&project, &config_path, "scout", false);
        ENQUEUE_HISTORY_SWAP.with(|slot| *slot.borrow_mut() = Some(log.clone()));
        let result = RealEngine.enqueue(&request);
        let pending = ENQUEUE_HISTORY_SWAP.with(|slot| slot.borrow_mut().take());
        assert!(
            pending.is_none(),
            "enqueue must reach the later history read: {result:?}"
        );
        let error = match result {
            Err(EngineError::Refused(error)) => error,
            other => panic!("expected history refusal: {other:?}"),
        };
        assert!(error.contains(&log.display().to_string()), "{error}");
        let queue = mv_state::queue_store::QueueStore::new(guard._dir.path());
        assert!(queue.snapshot().unwrap().waiting.is_empty());
    }

    #[test]
    fn on_pin_own_queue_ignores_an_unavailable_foreign_project() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = repo.path().canonicalize().unwrap();
        init_git_project(&project);
        let cfg = tempfile::tempdir().unwrap();
        let foreign = cfg.path().canonicalize().unwrap().join("unmounted");
        let config_path = write_grant_test_config(
            cfg.path(),
            10,
            &format!(
                "[projects.demo]\npath = '{}'\nseat = \"seat-a\"\nmax_lanes = 2\n\
                [projects.demo.chains]\nscout = [\"seat-a\"]\n\
                [projects.shared]\npath = '{}'\n",
                project.display(),
                foreign.display()
            ),
            "",
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            guard._dir.path().to_path_buf(),
            "demo".into(),
            project,
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261221-scout-bbbbbb".into(),
            "work".into(),
            "test".into(),
            false,
        );
        store.no_reconcile = true;
        let _lock = store.lock_fleet().unwrap();
        store.recheck_admission().unwrap();
    }

    #[test]
    fn matching_grant_refuses_full_own_queue_at_plan_and_final_admission() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg.path(), 10, &format!(
            "[projects.demo]\npath = '{}'\nseat = \"seat-a\"\nmax_lanes = 1\n[projects.demo.chains]\nscout = [\"seat-a\"]\n", project.display()), "");
        write_routing_log(&project, &format!(
            "{}\tevent=dispatch\ttask=20261207-scout-aaaaaa\tproject=demo\trole=scout\taccount=seat-a\tpool=codex:a\tagent=demo-scou-aaaaaa-sa\n", mv_core::time::now_stamp()));
        create_test_grant(
            guard._dir.path(),
            "own-grant",
            "demo",
            1,
            None,
            Some("scout"),
        );
        let request = grant_dispatch_request(&project, &config_path, "scout", true);
        assert!(
            format!("{:?}", RealEngine.plan(&request).unwrap_err()).contains("own queue demo 1/1")
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            guard._dir.path().to_path_buf(),
            "demo".into(),
            project,
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261207-scout-bbbbbb".into(),
            "work".into(),
            "test".into(),
            false,
        );
        store.no_reconcile = true;
        let _lock = store.lock_fleet().unwrap();
        assert!(store
            .recheck_admission()
            .unwrap_err()
            .to_string()
            .contains("own queue demo 1/1"));
        assert_eq!(
            mv_state::grant_store::load(guard._dir.path())
                .unwrap()
                .active["own-grant"]
                .remaining_lanes,
            1
        );
    }

    #[test]
    fn concurrent_own_queue_dispatches_recheck_lane_and_project_seat_caps() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        for placement in ["max_lanes = 1", "max_lanes = 2\nseat_caps = { seat-a = 1 }"] {
            let repo = tempfile::tempdir().unwrap();
            let project = std::fs::canonicalize(repo.path()).unwrap();
            init_git_project(&project);
            let cfg = tempfile::tempdir().unwrap();
            let config_path = write_grant_test_config(cfg.path(), 10, &format!(
                "[projects.demo]\npath = '{}'\nseat = \"seat-a\"\n{placement}\n[projects.demo.chains]\nscout = [\"seat-a\"]\n", project.display()), "");
            // Both callers plan successfully against the same empty queue.
            let req = grant_dispatch_request(&project, &config_path, "scout", false);
            let stores: Vec<_> = (0..2)
                .map(|n| {
                    let resolved = RealEngine.resolve(&req).unwrap();
                    let mut store = RealDispatchStore::new(resolved, &req);
                    store.task_id = format!("20261207-scout-{n:06x}");
                    store.task_id_base = store.task_id.clone();
                    store
                })
                .collect();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = stores
                .into_iter()
                .map(|mut store| {
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let _fleet = store.lock_fleet().unwrap();
                        if store.recheck_admission().is_err() {
                            return false;
                        }
                        let launch = {
                            let _project = store.lock_project().unwrap();
                            store.prepare().unwrap()
                        };
                        store.record_dispatch(&launch).unwrap();
                        true
                    })
                })
                .collect();
            let admitted = handles
                .into_iter()
                .map(|h| usize::from(h.join().unwrap()))
                .sum::<usize>();
            assert_eq!(admitted, 1, "{placement}");
            assert_eq!(project_worker_lanes(&project).unwrap(), 1, "{placement}");
        }
        drop(guard);
    }

    /// A store admitting into `project` ("demo"), its reconcile pass on.
    fn reconciling_scout_store(
        config_path: &Path,
        state_dir: &Path,
        project: &Path,
    ) -> RealDispatchStore {
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        RealDispatchStore::for_seat(
            config,
            state_dir.to_path_buf(),
            "demo".into(),
            project.to_path_buf(),
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261225-scout-bbbbbb".into(),
            "work".into(),
            "test".into(),
            false,
        )
    }

    /// Card `20261225-b-e067c8`: another dispatch can take `dispatch.lock`
    /// while this one's reconcile pass waits on a slow Herdr. Revert: run
    /// the pass under the lock and the probe finds it held.
    #[test]
    fn a_slow_reconcile_listing_does_not_hold_the_fleet_lock() {
        let herdr_dir = tempfile::tempdir().unwrap();
        let started = herdr_dir.path().join("started");
        let release = herdr_dir.path().join("release");
        // The first listing waits for `release`, for at most 20 seconds.
        let script = counting_fake_herdr(
            herdr_dir.path(),
            &format!(
                ": > '{}'\n\
                 tries=0\n\
                 while [ ! -f '{}' ] && [ \"$tries\" -lt 400 ]; do\n\
                 sleep 0.05\n\
                 tries=$((tries + 1))\n\
                 done\n\
                 printf '%s' '{{\"result\":{{\"agents\":[]}}}}'",
                started.display(),
                release.display(),
            ),
            r#"printf '%s' '{"result":{"agents":[]}}'"#,
        );
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        // One running lane fills the fleet, so admission refuses before it
        // could open a pane.
        write_routing_log(
            &project,
            &format!(
                "{}\tevent=dispatch\ttask=20261225-scout-aaaaaa\tproject=demo\trole=scout\t\
                 account=seat-a\tpool=codex:a\tagent=demo-scou-aaaaaa-sa\n",
                mv_core::time::now_stamp()
            ),
        );
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            1,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let mut store = reconciling_scout_store(&config_path, guard._dir.path(), &project);

        let dispatching = std::thread::spawn(move || {
            runner::reserve_dispatch_at(
                &mut store,
                &mut runner::ProcessHerdr,
                &runner::PanePlacement::Beside("w1:p0".into()),
                runner::FleetLock::Acquire,
            )
            .err()
            .map(|error| error.to_string())
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while !started.exists() && !dispatching.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let listing_began = started.exists();
        let lock_was_free = mv_core::lock::acquire(
            &guard._dir.path().join(FLEET_LOCK_FILENAME),
            "fleet",
            Duration::ZERO,
        )
        .is_ok();
        std::fs::write(&release, "").unwrap();
        let refusal = dispatching.join().unwrap();

        assert!(listing_began, "the pass never listed agents: {refusal:?}");
        assert!(lock_was_free, "the pass held dispatch.lock");
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("max_concurrent is 1")),
            "admission still counts under the lock: {refusal:?}"
        );
    }

    /// Card `20261225-b-e067c8`: under the lock, admission makes one listing
    /// of its own however many projects are configured. Revert: run the
    /// pass there too and the count grows with them.
    #[test]
    fn admission_under_the_fleet_lock_makes_one_listing_whatever_the_project_count() {
        let herdr_dir = tempfile::tempdir().unwrap();
        let listing = r#"printf '%s' '{"result":{"agents":[]}}'"#;
        let script = counting_fake_herdr(herdr_dir.path(), listing, listing);
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        let others = tempfile::tempdir().unwrap();
        let mut projects = format!("[projects.demo]\npath = '{}'\n", project.display());
        for name in ["other-a", "other-b"] {
            let root = others.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            projects.push_str(&format!("[projects.{name}]\npath = '{}'\n", root.display()));
        }
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg.path(), 10, &projects, "");
        let mut store = reconciling_scout_store(&config_path, guard._dir.path(), &project);
        let calls = || -> u32 {
            std::fs::read_to_string(herdr_dir.path().join("count"))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };

        store.converge_before_admission().unwrap();
        let before_lock = calls();
        assert!(
            before_lock >= 3,
            "the pass lists once per project: {before_lock}"
        );
        let _lock = store.lock_fleet().unwrap();
        store.recheck_admission().unwrap();
        assert_eq!(calls(), before_lock + 1);
    }

    /// Card `20261225-b-e067c8`: two dispatches into different projects both
    /// finish their pass while the fleet's only slot is free; the count
    /// under the lock lets one through. Revert: trust what the pass saw
    /// instead of recounting and both start.
    #[test]
    fn two_dispatchers_past_their_reconcile_pass_cannot_both_take_the_last_seat() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repos = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(repos.path()).unwrap();
        let mut projects = String::new();
        for name in ["one", "two"] {
            init_git_project(&root.join(name));
            projects.push_str(&format!(
                "[projects.{name}]\npath = '{}'\n[projects.{name}.chains]\nscout = [\"seat-a\"]\n",
                root.join(name).display()
            ));
        }
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg.path(), 1, &projects, "");
        let stores: Vec<_> = ["one", "two"]
            .iter()
            .map(|name| {
                let mut request =
                    grant_dispatch_request(&root.join(name), &config_path, "scout", false);
                request.no_reconcile = false;
                RealDispatchStore::new(RealEngine.resolve(&request).unwrap(), &request)
            })
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = stores
            .into_iter()
            .map(|mut store| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let converged = store.converge_before_admission();
                    barrier.wait();
                    converged.unwrap();
                    let _fleet = store.lock_fleet().unwrap();
                    if let Err(error) = store.recheck_admission() {
                        assert!(store.admission_fleet_full.is_some(), "{error}");
                        return 0_u32;
                    }
                    let launch = {
                        let _project = store.lock_project().unwrap();
                        store.prepare().unwrap()
                    };
                    store.record_dispatch(&launch).unwrap();
                    1_u32
                })
            })
            .collect();
        let admitted: u32 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(admitted, 1);
        drop(guard);
    }

    /// Card `20261225-b-fa2b4b`: `plan` waits out the whole
    /// `--wait-for-seat-seconds` budget, then the fleet fills again before
    /// `dispatch`, which must refuse at once. Revert: start `dispatch` from
    /// `0.0` and it waits the same budget a second time.
    #[test]
    fn dispatch_does_not_wait_again_for_seconds_plan_already_waited() {
        const BUDGET: f64 = 5.0;
        let herdr_dir = tempfile::tempdir().unwrap();
        // The first poll's listing and its one retry fail, so the stranded
        // lane below keeps its slot; every later listing frees it.
        let script = counting_fake_herdr(
            herdr_dir.path(),
            "exit 1",
            r#"[ "$n" -eq 2 ] && exit 1
printf '%s' '{"result":{"agents":[]}}'"#,
        );
        let _guard = StateDirEnvGuard::with_herdr(&script);
        let repo = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(repo.path()).unwrap();
        init_git_project(&project);
        let lane = |when: &str, id: &str| {
            format!(
                "{when}\tevent=dispatch\ttask=20250101-scout-{id}\tproject=demo\trole=scout\t\
                 account=seat-a\tpool=codex:a\tagent=demo-scou-{id}-sa\n"
            )
        };
        let stranded = lane("2020-01-01T00:00:00+00:00", "aaaaaa");
        write_routing_log(&project, &stranded);
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            1,
            &format!(
                "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n",
                project.display()
            ),
            "",
        );
        let mut request = grant_dispatch_request(&project, &config_path, "scout", false);
        request.wait_for_seat = true;
        request.wait_for_seat_seconds = Some(BUDGET);

        let plan = RealEngine.plan(&request).unwrap();
        assert!((plan.waited - BUDGET).abs() < 0.01, "{}", plan.waited);
        let running = lane(&mv_core::time::now_stamp(), "bbbbbb");
        write_routing_log(&project, &format!("{stranded}{running}"));
        let started = Instant::now();
        let refusal = engine_error_text(RealEngine.dispatch(&request, plan).unwrap_err());
        let waited_again = started.elapsed();

        assert!(
            refusal.contains("gave up after waiting 5s with --wait-for-seat"),
            "{refusal}"
        );
        assert!(
            waited_again < Duration::from_secs_f64(BUDGET),
            "dispatch waited {waited_again:?} on a spent budget"
        );
    }

    /// Critic `20261207-critic-9972a2` gap 1: a matching grant with a lane
    /// to spare cannot take a seat past the project's `seat_caps` or the
    /// global `[seats.<seat>] max_lanes`, at plan or final admission, and
    /// a refused admission leaves the grant unconsumed.
    #[test]
    fn matching_grant_never_exceeds_project_seat_caps_or_the_global_seat_ceiling() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        for (placement, seats) in [
            ("seat_caps = { seat-a = 1 }", ""),
            ("", "[seats.seat-a]\nmax_lanes = 1\n"),
        ] {
            let repo = tempfile::tempdir().unwrap();
            let project = std::fs::canonicalize(repo.path()).unwrap();
            init_git_project(&project);
            let cfg = tempfile::tempdir().unwrap();
            let config_path = write_grant_test_config(cfg.path(), 10, &format!(
                "[projects.demo]\npath = '{}'\n{placement}\n[projects.demo.chains]\nscout = [\"seat-a\"]\n{seats}", project.display()), "");
            write_routing_log(&project, &format!(
                "{}\tevent=dispatch\ttask=20261207-scout-aaaaaa\tproject=demo\trole=scout\taccount=seat-a\tpool=codex:a\tagent=demo-scou-aaaaaa-sa\n", mv_core::time::now_stamp()));
            let _ = std::fs::remove_file(guard._dir.path().join("grant-state.json"));
            create_test_grant(
                guard._dir.path(),
                "cap-grant",
                "demo",
                1,
                None,
                Some("scout"),
            );
            let request = grant_dispatch_request(&project, &config_path, "scout", true);
            let plan = format!("{:?}", RealEngine.plan(&request).unwrap_err());
            assert!(plan.contains("seat-a"), "{placement}{seats}: {plan}");
            let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
            let account = config.accounts["seat-a"].clone();
            let mut store = RealDispatchStore::for_seat(
                config,
                guard._dir.path().to_path_buf(),
                "demo".into(),
                project.clone(),
                Role::Scout,
                account,
                "gpt-test".into(),
                "20261207-scout-bbbbbb".into(),
                "work".into(),
                "test".into(),
                false,
            );
            store.no_reconcile = true;
            {
                let _lock = store.lock_fleet().unwrap();
                assert!(
                    store.recheck_admission().is_err(),
                    "{placement}{seats}: a matching grant admitted past the cap"
                );
            }
            assert_eq!(
                mv_state::grant_store::load(guard._dir.path())
                    .unwrap()
                    .active["cap-grant"]
                    .remaining_lanes,
                1,
                "{placement}{seats}"
            );
            assert_eq!(
                project_worker_lanes(&project).unwrap(),
                1,
                "{placement}{seats}"
            );
        }
        drop(guard);
    }

    /// Critic `20261207-critic-9972a2` gap 2: two fleet-queue projects race
    /// for a seat whose global `[seats.<seat>] max_lanes = 1`. Both plan
    /// against an empty seat; the fleet lock's recheck admits exactly one.
    #[test]
    fn concurrent_dispatches_from_two_projects_admit_one_under_a_global_seat_ceiling_of_one() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let repos = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let projects: Vec<PathBuf> = repos
            .iter()
            .map(|repo| {
                let project = std::fs::canonicalize(repo.path()).unwrap();
                init_git_project(&project);
                project
            })
            .collect();
        let cfg = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg.path(),
            10,
            &format!(
                "[projects.project-a]\npath = '{}'\n[projects.project-a.chains]\nscout = [\"seat-a\"]\n\
                 [projects.project-b]\npath = '{}'\n[projects.project-b.chains]\nscout = [\"seat-a\"]\n\
                 [seats.seat-a]\nmax_lanes = 1\n",
                projects[0].display(),
                projects[1].display(),
            ),
            "",
        );
        let stores: Vec<_> = projects
            .iter()
            .enumerate()
            .map(|(n, project)| {
                let req = grant_dispatch_request(project, &config_path, "scout", false);
                let resolved = RealEngine.resolve(&req).unwrap();
                let mut store = RealDispatchStore::new(resolved, &req);
                store.task_id = format!("20261207-scout-{n:06x}");
                store.task_id_base = store.task_id.clone();
                store
            })
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = stores
            .into_iter()
            .map(|mut store| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let _fleet = store.lock_fleet().unwrap();
                    if store.recheck_admission().is_err() {
                        return false;
                    }
                    let launch = {
                        let _project = store.lock_project().unwrap();
                        store.prepare().unwrap()
                    };
                    store.record_dispatch(&launch).unwrap();
                    true
                })
            })
            .collect();
        let admitted = handles
            .into_iter()
            .map(|h| usize::from(h.join().unwrap()))
            .sum::<usize>();
        assert_eq!(admitted, 1);
        assert_eq!(
            projects
                .iter()
                .map(|p| project_worker_lanes(p).unwrap())
                .sum::<u32>(),
            1
        );
        drop(guard);
    }

    #[test]
    fn grant_other_project_reservation_blocks_ordinary_dispatch_at_plan_and_admission() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();

        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        let project_b = std::fs::canonicalize(repo_b.path()).unwrap();
        init_git_project(&project_a);
        init_git_project(&project_b);

        let projects = format!(
            "[projects.project-a]\npath = \"{}\"\n[projects.project-a.chains]\nscout = [\"seat-a\"]\n\
             [projects.project-b]\npath = \"{}\"\n[projects.project-b.chains]\nscout = [\"seat-a\"]\n",
            project_a.display(),
            project_b.display(),
        );
        let cfg_dir = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg_dir.path(), 1, &projects, "");
        create_test_grant(state_dir, "grant-b-last", "project-b", 1, None, None);

        // Plan-time ordinary dispatch for project-a is refused because project-b
        // holds the last lane via its active reservation.
        let req = grant_dispatch_request(&project_a, &config_path, "scout", true);
        let err = RealEngine.plan(&req).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("workers 0/1 (+ 1 reserved by active grants)"),
            "expected reservation block, got: {msg}"
        );

        // Direct final-admission recheck also refuses project-a and leaves
        // project-b's reservation intact.
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            state_dir.to_path_buf(),
            "project-a".into(),
            project_a,
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261206-scout-111111".into(),
            "ordinary work".into(),
            "test".into(),
            false,
        );
        store.no_reconcile = true;
        let adm_err = store.recheck_admission().unwrap_err();
        assert!(
            adm_err
                .to_string()
                .contains("workers 0/1 (+ 1 reserved by active grants)"),
            "{adm_err}"
        );
        assert!(store.admission_fleet_full.is_some());
        let after = mv_state::grant_store::load(state_dir).unwrap();
        assert_eq!(after.active["grant-b-last"].remaining_lanes, 1);
    }

    #[test]
    fn grant_allows_overage_and_consumes_atomically_on_launch_but_not_on_dry_run() {
        let script = write_fake_herdr_agents(
            r#"[{"pane_id": "w1:p1", "agent_status": "working", "name": "other-worker"}]"#,
        );
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();

        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        let project_b = std::fs::canonicalize(repo_b.path()).unwrap();
        init_git_project(&project_a);
        init_git_project(&project_b);
        // One live worker in project-b fills max_concurrent = 1.
        write_routing_log(
            &project_b,
            "2026-12-06T00:00:00+00:00\tevent=dispatch\ttask=20261206-scout-aaaaaa\t\
             project=project-b\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
             reason=\tagent=other-worker\tbranch=main\n",
        );

        let projects = format!(
            "[projects.project-a]\npath = \"{}\"\n[projects.project-a.chains]\nscout = [\"seat-a\"]\n\
             [projects.project-b]\npath = \"{}\"\n[projects.project-b.chains]\nscout = [\"seat-a\"]\n",
            project_a.display(),
            project_b.display(),
        );
        let cfg_dir = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg_dir.path(), 1, &projects, "");
        create_test_grant(state_dir, "grant-overage", "project-a", 1, None, None);

        // --dry-run succeeds over max_concurrent=1 and NEVER consumes the lane.
        let dry_req = grant_dispatch_request(&project_a, &config_path, "scout", true);
        let plan = RealEngine.plan(&dry_req).unwrap();
        assert_eq!(plan.seat, "seat-a");
        let after_dry = mv_state::grant_store::load(state_dir).unwrap();
        assert_eq!(after_dry.active["grant-overage"].remaining_lanes, 1);

        // Real admission + prepare + record_dispatch consumes the lane atomically.
        let live_req = grant_dispatch_request(&project_a, &config_path, "scout", false);
        let resolved = RealEngine.resolve(&live_req).unwrap();
        let mut store = RealDispatchStore::new(resolved, &live_req);
        let _fleet = store.lock_fleet().unwrap();
        store.recheck_admission().unwrap();
        assert_eq!(store.admitted_grant_id.as_deref(), Some("grant-overage"));
        let launch = {
            let _proj = store.lock_project().unwrap();
            store.prepare().unwrap()
        };
        store.record_dispatch(&launch).unwrap();
        assert_eq!(store.admitted_grant_id, None);
        drop(_fleet);

        let after_launch = mv_state::grant_store::load(state_dir).unwrap();
        assert!(after_launch.active.is_empty());
        assert_eq!(after_launch.history.len(), 1);
        assert_eq!(after_launch.history[0].id, "grant-overage");
        assert_eq!(
            after_launch.history[0].status,
            mv_state::grant_store::GrantStatus::Exhausted
        );
        assert_eq!(after_launch.history[0].consumed_lanes, 1);
        assert_eq!(after_launch.history[0].remaining_lanes, 0);
    }

    #[test]
    fn grant_floor_gaps_and_project_ceiling_bypass_only_matching_role_and_seat() {
        let script = write_fake_herdr_agents(
            r#"[{"pane_id": "w1:p1", "agent_status": "working", "name": "a-worker"}]"#,
        );
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();

        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        let repo_c = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        let project_b = std::fs::canonicalize(repo_b.path()).unwrap();
        let project_c = std::fs::canonicalize(repo_c.path()).unwrap();
        init_git_project(&project_a);
        init_git_project(&project_b);
        init_git_project(&project_c);
        write_routing_log(
            &project_a,
            "2026-12-06T00:00:00+00:00\tevent=dispatch\ttask=20261206-scout-aaaaaa\t\
             project=project-a\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
             reason=\tagent=a-worker\tbranch=main\n",
        );

        let cfg_dir = tempfile::tempdir().unwrap();
        let extra_accounts = format!(
            "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"{}\"\npool = \"codex:b\"\n",
            cfg_dir.path().join("account-b").display(),
        );
        let projects = format!(
            "[projects.project-a]\npath = \"{}\"\nmax_slots = 1\n\
             [projects.project-a.chains]\nscout = [\"seat-a\", \"seat-b\"]\nbuilder = [\"seat-a\", \"seat-b\"]\n\
             [projects.project-b]\npath = \"{}\"\nmin_slots = 1\n\
             [projects.project-b.chains]\nscout = [\"seat-a\"]\n\
             [projects.project-c]\npath = \"{}\"\nmin_slots = 1\n\
             [projects.project-c.chains]\nscout = [\"seat-a\"]\n",
            project_a.display(),
            project_b.display(),
            project_c.display(),
        );
        let config_path = write_grant_test_config(cfg_dir.path(), 4, &projects, &extra_accounts);
        // project-c has a 2-lane grant, leaving project-b's 1 floor gap intact.
        create_test_grant(state_dir, "grant-c", "project-c", 2, None, None);
        // project-a has a grant specifically for builder on seat-b.
        create_test_grant(
            state_dir,
            "grant-a-builder",
            "project-a",
            1,
            Some("seat-b"),
            Some("builder"),
        );

        // Non-matching scout on project-a does NOT bypass project-a's ceiling (1/1).
        let scout_req = grant_dispatch_request(&project_a, &config_path, "scout", true);
        let scout_err = RealEngine.plan(&scout_req).unwrap_err();
        assert!(
            format!("{scout_err:?}").contains("ceiling is 1"),
            "{scout_err:?}"
        );

        // Matching builder on project-a bypasses project-a's ceiling and targets seat-b.
        let builder_req = grant_dispatch_request(&project_a, &config_path, "builder", true);
        let builder_plan = RealEngine.plan(&builder_req).unwrap();
        assert_eq!(builder_plan.seat, "seat-b");

        // Remove project-a ceiling to test floor-gap preservation for project-b:
        // live_open=1 (project-a) + reserved=2 (project-c) = 3; batch 1 leaves
        // free_after=0 while project-b still needs min_slots=1.
        let projects_no_ceil = projects.replace("max_slots = 1\n", "");
        let config_path2 =
            write_grant_test_config(cfg_dir.path(), 4, &projects_no_ceil, &extra_accounts);
        let floor_req = grant_dispatch_request(&project_a, &config_path2, "scout", true);
        let floor_err = RealEngine.plan(&floor_req).unwrap_err();
        let floor_msg = format!("{floor_err:?}");
        assert!(
            floor_msg.contains("other projects still need 1 slot(s)")
                && floor_msg.contains("project-b"),
            "{floor_msg}"
        );
    }

    #[test]
    fn grant_roles_allowed_bypass_requires_explicit_role_not_wildcard_or_force() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();

        let repo_a = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        init_git_project(&project_a);

        let cfg_dir = tempfile::tempdir().unwrap();
        let config_path = cfg_dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "max_concurrent = 2\n\
                 [accounts.seat-a]\n\
                 kind = \"codex\"\n\
                 short = \"sa\"\n\
                 config_dir_var = \"CODEX_HOME\"\n\
                 config_dir = \"{}\"\n\
                 pool = \"codex:a\"\n\
                 roles_allowed = [\"scout\"]\n\
                 [projects.project-a]\n\
                 path = \"{}\"\n\
                 [projects.project-a.chains]\n\
                 builder = [\"seat-a\"]\n\
                 [roles.builder]\n\
                 write_scope = \"declared\"\n\
                 skills = []\n\
                 [roles.builder.models]\n\
                 codex = \"gpt-test\"\n",
                cfg_dir.path().join("account-a").display(),
                project_a.display(),
            ),
        )
        .unwrap();

        // Wildcard grant (role=None) + --force MUST NOT bypass roles_allowed.
        create_test_grant(state_dir, "grant-wild", "project-a", 1, None, None);
        let mut req = grant_dispatch_request(&project_a, &config_path, "builder", true);
        req.force = true;
        let err = RealEngine.plan(&req).unwrap_err();
        assert!(
            format!("{err:?}").contains("roles_allowed"),
            "wildcard grant must not bypass roles_allowed: {err:?}"
        );
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-wild"].remaining_lanes,
            1
        );

        // Explicit grant naming builder + seat-a DOES bypass roles_allowed.
        create_test_grant(
            state_dir,
            "grant-explicit-builder",
            "project-a",
            1,
            Some("seat-a"),
            Some("builder"),
        );
        let plan = RealEngine.plan(&req).unwrap();
        assert_eq!(plan.seat, "seat-a");
    }

    #[test]
    fn grant_is_not_consumed_on_failed_safety_checks_or_failed_prepare() {
        let script = write_fake_herdr_agents(
            r#"[{"pane_id": "w1:p1", "agent_status": "working", "name": "other-scou-sa"}]"#,
        );
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();

        let repo_a = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        init_git_project(&project_a);
        write_routing_log(
            &project_a,
            "2026-12-06T00:00:00+00:00\tevent=dispatch\ttask=20261206-scout-111111\t\
             project=project-a\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
             reason=\tagent=other-scou-sa\tbranch=main\n",
        );

        let projects = format!(
            "[projects.project-a]\npath = \"{}\"\n[projects.project-a.chains]\nscout = [\"seat-a\"]\n",
            project_a.display(),
        );
        let cfg_dir = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg_dir.path(), 4, &projects, "");
        create_test_grant(
            state_dir,
            "grant-safe",
            "project-a",
            1,
            Some("seat-a"),
            Some("scout"),
        );

        let make_store = |config_path: &Path| {
            let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
            let account = config.accounts["seat-a"].clone();
            let mut store = RealDispatchStore::for_seat(
                config,
                state_dir.to_path_buf(),
                "project-a".into(),
                project_a.clone(),
                Role::Scout,
                account,
                "gpt-test".into(),
                "20261206-scout-222222".into(),
                "safety check".into(),
                "test".into(),
                false,
            );
            store.no_reconcile = true;
            store
        };

        // 1. Per-seat cap reached -> refused, grant untouched.
        mv_engine::seatstate::set_cap(state_dir, "seat-a", Some(1)).unwrap();
        let mut store = make_store(&config_path);
        assert!(store.recheck_admission().is_err());
        assert!(store.admission_seat_full.is_some());
        assert_eq!(store.admitted_grant_id, None);
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-safe"].remaining_lanes,
            1
        );
        mv_engine::seatstate::set_cap(state_dir, "seat-a", None).unwrap();

        // 2. Quota hard ceiling -> refused, grant untouched.
        let now = mv_core::time::now_utc();
        mv_state::gauge::with_locked(state_dir, |gauges| {
            gauges.insert(
                "codex:a".into(),
                mv_state::gauge::GaugeEntry {
                    percent_left: Some(2.0),
                    observed_at: Some(mv_core::time::format_seconds_utc(now)),
                    resets_at: Some(mv_core::time::format_seconds_utc(
                        now + time::Duration::hours(2),
                    )),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let mut store = make_store(&config_path);
        let err = store.recheck_admission().unwrap_err();
        assert!(err.to_string().contains("hard ceiling"), "{err}");
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-safe"].remaining_lanes,
            1
        );
        mv_state::gauge::with_locked(state_dir, |gauges| {
            gauges.remove("codex:a");
        })
        .unwrap();

        // 3. Open pool breaker -> refused, grant untouched.
        breaker::trip(
            state_dir,
            "codex:a",
            now,
            breaker::TripRequest {
                vendor: "codex",
                kind: breaker::BreakerKind::Rolling,
                rule: "test-trip",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: false,
                reset_at: None,
            },
        )
        .unwrap();
        let mut store = make_store(&config_path);
        let err = store.recheck_admission().unwrap_err();
        assert!(err.to_string().contains("breaker open"), "{err}");
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-safe"].remaining_lanes,
            1
        );
        breaker::reset(state_dir, "codex:a", now, "test").unwrap();

        // 4. Active fleet halt -> refused, grant untouched.
        std::fs::write(
            state_dir.join("halt"),
            "{\"reason\": \"maintenance\", \"since\": \"2026-12-06T00:00:00Z\"}\n",
        )
        .unwrap();
        let mut store = make_store(&config_path);
        let err = store.recheck_admission().unwrap_err();
        assert!(err.to_string().contains("fleet halted"), "{err}");
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-safe"].remaining_lanes,
            1
        );
        std::fs::remove_file(state_dir.join("halt")).unwrap();

        // 5. Failed prepare() inside runner::dispatch (after recheck_admission
        // succeeded) MUST NOT burn the grant lane!
        let mut store = make_store(&config_path);
        store.write_scope = "declared".into();
        store.inputs = vec!["nonexistent-file-for-prepare-failure.md".into()];
        let mut herdr = runner::ProcessHerdr;
        let timing = runner::Timing {
            readiness: Duration::from_millis(50),
            prompt: Duration::from_millis(50),
            poll: Duration::from_millis(10),
        };
        let err = runner::dispatch(&mut store, &mut herdr, "w1:p0", &timing).unwrap_err();
        assert!(err.to_string().contains("--input"), "{err}");
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-safe"].remaining_lanes,
            1,
            "a failed launch during prepare must not burn a granted lane"
        );
    }

    #[test]
    fn grant_not_consumed_when_herdr_is_unreachable_or_grant_state_is_corrupt() {
        let guard = StateDirEnvGuard::new();
        let state_dir = guard._dir.path();

        let repo_a = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        init_git_project(&project_a);

        let projects = format!(
            "[projects.project-a]\npath = \"{}\"\n[projects.project-a.chains]\nscout = [\"seat-a\"]\n",
            project_a.display(),
        );
        let cfg_dir = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(cfg_dir.path(), 1, &projects, "");
        create_test_grant(state_dir, "grant-herdr", "project-a", 1, None, None);

        // 1. Herdr connectivity failure refuses before consuming the grant.
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut store = RealDispatchStore::for_seat(
            config,
            state_dir.to_path_buf(),
            "project-a".into(),
            project_a.clone(),
            Role::Scout,
            account,
            "gpt-test".into(),
            "20261206-scout-333333".into(),
            "herdr down".into(),
            "test".into(),
            false,
        );
        store.no_reconcile = true;
        let err = store.recheck_admission().unwrap_err();
        assert!(err.to_string().contains("Herdr could not confirm"), "{err}");
        assert_eq!(
            mv_state::grant_store::load(state_dir).unwrap().active["grant-herdr"].remaining_lanes,
            1
        );

        // 2. Grant CONSUMPTION path still refuses on corrupt grant-state.json
        //    (never burns a lane or appends to routing.log on unreadable state).
        std::fs::write(mv_state::grant_store::store_path(state_dir), "{corrupt").unwrap();
        store.admitted_grant_id = Some("grant-herdr".into());
        let launch = store.prepare().unwrap();
        let consume_err = store.record_dispatch(&launch).unwrap_err();
        assert!(
            consume_err.to_string().contains("grant consumption:"),
            "{consume_err}"
        );
        assert_eq!(
            std::fs::read_to_string(mv_state::grant_store::store_path(state_dir)).unwrap(),
            "{corrupt",
            "corrupt grant-state.json must not be overwritten on consumption refusal"
        );
        assert!(
            !project_a.join(".multiverse/routing.log").exists(),
            "routing.log must not be written when grant consumption fails"
        );

        // 3. When fleet is full under ordinary caps, corrupt grant-state.json
        //    ignores grants (no bypass) and refuses via ordinary fleet cap.
        write_routing_log(
            &project_a,
            "2026-12-06T00:00:00+00:00\tevent=dispatch\ttask=20261206-scout-111111\t\
             project=project-a\trole=scout\taccount=seat-a\tpool=codex:a\toutcome=chain-primary\t\
             reason=\tagent=proj-scou-sa\tbranch=main\n",
        );
        let req = grant_dispatch_request(&project_a, &config_path, "scout", true);
        let plan_err = RealEngine.plan(&req).unwrap_err();
        assert!(
            format!("{plan_err:?}").contains("max_concurrent is 1"),
            "{plan_err:?}"
        );
        let adm_err = store.recheck_admission().unwrap_err();
        assert!(
            adm_err.to_string().contains("max_concurrent is 1"),
            "{adm_err}"
        );
        assert_eq!(store.admitted_grant_id, None);
    }

    #[test]
    fn ordinary_dispatch_proceeds_under_ordinary_caps_with_corrupt_grant_state() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let state_dir = guard._dir.path();
        std::fs::write(mv_state::grant_store::store_path(state_dir), "{corrupt").unwrap();

        // Warning format matches fleet policy and deduplicates to a single warning.
        let warned = std::cell::Cell::new(false);
        let mut warnings = Vec::new();
        let state_first = load_grants_for_plan_with_warn(state_dir, &warned, |msg| {
            warnings.push(msg.to_string());
        });
        let state_second = load_grants_for_plan_with_warn(state_dir, &warned, |msg| {
            warnings.push(msg.to_string());
        });
        assert!(state_first.active.is_empty() && state_second.active.is_empty());
        assert_eq!(warnings.len(), 1, "must warn exactly once: {warnings:?}");
        assert!(
            warnings[0].starts_with("warning: grant state unreadable (")
                && warnings[0].ends_with("); grants ignored, ordinary caps enforced"),
            "unexpected warning format: {}",
            warnings[0]
        );

        let repo_a = tempfile::tempdir().unwrap();
        let project_a = std::fs::canonicalize(repo_a.path()).unwrap();
        init_git_project(&project_a);

        let projects = format!(
            "[projects.project-a]\npath = \"{}\"\n[projects.project-a.chains]\n\
             scout = [\"seat-a\"]\nbuilder = [\"seat-a\"]\n",
            project_a.display(),
        );
        let cfg_dir = tempfile::tempdir().unwrap();
        let config_path = write_grant_test_config(
            cfg_dir.path(),
            2,
            &projects,
            "roles_allowed = [\"scout\"]\n",
        );

        // Ordinary dispatch within ordinary caps proceeds at plan, admission,
        // and launch without touching grant-state.json or consuming any grant.
        let scout_req = grant_dispatch_request(&project_a, &config_path, "scout", true);
        let plan = RealEngine.plan(&scout_req).unwrap();
        assert_eq!(plan.seat, "seat-a");
        assert!(plan.grant_state_warned);

        let live_req = grant_dispatch_request(&project_a, &config_path, "scout", false);
        let resolved = RealEngine.resolve(&live_req).unwrap();
        assert!(resolved.grant_state_warned);
        let mut store = RealDispatchStore::new(resolved, &live_req);
        let _fleet = store.lock_fleet().unwrap();
        store.recheck_admission().unwrap();
        assert_eq!(store.admitted_grant_id, None);
        let launch = {
            let _proj = store.lock_project().unwrap();
            store.prepare().unwrap()
        };
        store.record_dispatch(&launch).unwrap();
        drop(_fleet);
        assert_eq!(
            std::fs::read_to_string(mv_state::grant_store::store_path(state_dir)).unwrap(),
            "{corrupt",
            "ordinary dispatch must leave corrupt grant-state.json untouched"
        );
        assert!(project_a.join(".multiverse/routing.log").exists());

        // roles_allowed is still enforced (no grant bypass on corrupt state).
        let builder_req = grant_dispatch_request(&project_a, &config_path, "builder", true);
        let builder_err = RealEngine.plan(&builder_req).unwrap_err();
        assert!(
            format!("{builder_err:?}").contains("roles_allowed"),
            "{builder_err:?}"
        );
        let config = load_config(Some(config_path.to_str().unwrap())).unwrap();
        let account = config.accounts["seat-a"].clone();
        let mut builder_store = RealDispatchStore::for_seat(
            config,
            state_dir.to_path_buf(),
            "project-a".into(),
            project_a.clone(),
            Role::Builder,
            account,
            "gpt-test".into(),
            "20261206-builder-444444".into(),
            "role restricted".into(),
            "test".into(),
            false,
        );
        builder_store.no_reconcile = true;
        let role_err = builder_store.recheck_admission().unwrap_err();
        assert!(
            role_err.to_string().contains("does not allow this role"),
            "{role_err}"
        );
        assert!(builder_store.grant_state_warned);
    }

    #[test]
    fn grant_fake_herdr_agents_pane_layout_uses_nested_rect_shape() {
        let script = write_fake_herdr_agents("[]");
        let _guard = HerdrEnvGuard::set(&script);
        let result = mv_herdr::run::run(&mv_herdr::argv::pane_layout("w1:p0"), None).unwrap();
        assert!(result.ok(), "pane layout stub must succeed: {result:?}");
        let panes = result.payload.as_ref().unwrap()["result"]["layout"]["panes"]
            .as_array()
            .expect("pane layout stub must return result.layout.panes[]");
        assert_eq!(panes.len(), 2);
        for pane in panes {
            let rect = &pane["rect"];
            assert!(rect["x"].as_f64().is_some(), "missing rect.x: {pane}");
            assert!(rect["y"].as_f64().is_some(), "missing rect.y: {pane}");
            assert!(
                rect["width"].as_f64().is_some_and(|w| w > 0.0),
                "missing positive rect.width: {pane}"
            );
            assert!(
                rect["height"].as_f64().is_some_and(|h| h > 0.0),
                "missing positive rect.height: {pane}"
            );
        }
    }

    /// Card `20261206-b-b0845b`: when two accounts share one quota pool (e.g.
    /// a configured usage provider with a fresh stored 5% gauge and a builtin
    /// sibling reading 90%), `dispatch_quota_snapshot` must keep the most
    /// constraining fresh reading for the pool regardless of account name
    /// order, both when quota pacing is enabled and when it is disabled.
    #[test]
    fn dispatch_quota_snapshot_keeps_most_constraining_gauge_regardless_of_account_order() {
        let now = mv_core::time::now_utc();
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(2));
        let observed = mv_core::time::format_seconds_utc(now - time::Duration::seconds(30));

        for pacing_enabled in [true, false] {
            for (provider_name, builtin_name) in [("seat-a", "seat-b"), ("seat-b", "seat-a")] {
                let dir = tempfile::tempdir().unwrap();
                let state_dir = dir.path();
                let project_a = dir.path().join("project-a");
                std::fs::create_dir_all(&project_a).unwrap();

                let toml = format!(
                    "dispatch_min_quota_percent = 20\n\n\
                     [dispatch_quota]\n\
                     enabled = {pacing_enabled}\n\n\
                     [accounts.{provider_name}]\n\
                     kind = \"antigravity\"\n\
                     short = \"sa\"\n\
                     config_dir_var = \"ANTIGRAVITY_HOME\"\n\
                     config_dir = \"/tmp\"\n\
                     pool = \"pool-a\"\n\n\
                     [accounts.{provider_name}.usage]\n\
                     kind = \"command\"\n\
                     argv = [\"/nonexistent-sentinel-must-not-run\"]\n\n\
                     [accounts.{provider_name}.usage.map]\n\
                     pct_left = \"/left\"\n\
                     scale = \"percent\"\n\n\
                     [accounts.{builtin_name}]\n\
                     kind = \"antigravity\"\n\
                     short = \"sb\"\n\
                     config_dir_var = \"ANTIGRAVITY_HOME\"\n\
                     config_dir = \"/tmp\"\n\
                     pool = \"pool-a\"\n\n\
                     [projects.project-a]\n\
                     path = {:?}\n\n\
                     [projects.project-a.chains]\n\
                     scout = [{provider_name:?}, {builtin_name:?}]\n",
                    project_a.to_str().unwrap(),
                );
                let config =
                    mv_config::load::load_config_str(&toml, Path::new("config.toml")).unwrap();

                let mut stored = mv_state::gauge::GaugeMap::new();
                stored.insert(
                    "pool-a".to_owned(),
                    mv_state::gauge::GaugeEntry {
                        vendor: Some("antigravity".to_owned()),
                        percent_left: Some(5.0),
                        observed_at: Some(observed.clone()),
                        resets_at: Some(reset.clone()),
                        window_minutes: Some(300),
                        ..Default::default()
                    },
                );
                mv_state::gauge::save(state_dir, &stored).unwrap();
                let before_bytes = std::fs::read(mv_state::gauge::store_path(state_dir)).unwrap();

                let ag_path = state_dir.join(mv_engine::usage::ANTIGRAVITY_USAGE_RELATIVE);
                std::fs::create_dir_all(ag_path.parent().unwrap()).unwrap();
                std::fs::write(
                    &ag_path,
                    format!(r#"{{"models":[{{"left_pct":90,"reset_utc":"{reset}"}}]}}"#),
                )
                .unwrap();

                let snapshot = dispatch_quota_snapshot(&config, state_dir).unwrap();
                assert_eq!(
                    snapshot.gauges.get("pool-a").and_then(|e| e.percent_left),
                    Some(5.0),
                    "pool-a must keep 5% reading when provider={provider_name}, builtin={builtin_name}, pacing_enabled={pacing_enabled}"
                );
                if pacing_enabled {
                    assert_eq!(
                        snapshot.headroom("pool-a").map(|h| h.used_percent),
                        Some(95.0),
                        "headroom must reflect 95% used for provider={provider_name}, builtin={builtin_name}"
                    );
                }
                let seat = seat_from_account(
                    &config.accounts[provider_name],
                    state_dir,
                    &None,
                    &snapshot,
                    None,
                )
                .unwrap();
                assert_eq!(
                    seat.quota_primary_percent,
                    Some(5.0),
                    "seat_from_account must see 5% left for provider={provider_name}, builtin={builtin_name}, pacing_enabled={pacing_enabled}"
                );
                assert_eq!(
                    std::fs::read(mv_state::gauge::store_path(state_dir)).unwrap(),
                    before_bytes,
                    "dispatch_quota_snapshot must remain read-only"
                );
            }
        }
    }

    #[test]
    fn dispatch_quota_snapshot_shared_pool_ranking_is_order_independent() {
        let now = mv_core::time::now_utc();
        let policy = mv_config::load::DispatchQuota::default();
        let breakers = mv_state::breaker_store::BreakerMap::new();
        let fmt = mv_core::time::format_seconds_utc;

        let fresh_gauge =
            |left: f64, reset_mins: i64, obs_secs_ago: i64| mv_state::gauge::GaugeEntry {
                percent_left: Some(left),
                observed_at: Some(fmt(now - time::Duration::seconds(obs_secs_ago))),
                resets_at: Some(fmt(now + time::Duration::minutes(reset_mins))),
                window_minutes: Some(300),
                ..Default::default()
            };

        let assert_beats = |winner: &mv_state::gauge::GaugeEntry,
                            loser: &mv_state::gauge::GaugeEntry,
                            pol: mv_config::load::DispatchQuota,
                            br: &mv_state::breaker_store::BreakerMap,
                            label: &str| {
            assert_eq!(
                compare_pool_gauges(winner, loser, "pool-a", pol, br, now),
                std::cmp::Ordering::Greater,
                "{label}: winner must beat loser"
            );
            assert_eq!(
                compare_pool_gauges(loser, winner, "pool-a", pol, br, now),
                std::cmp::Ordering::Less,
                "{label}: reversed order must agree"
            );
        };

        // 1. Fresh reading beats stale reading (even when stale reports 5% left).
        let stale_low = mv_state::gauge::GaugeEntry {
            percent_left: Some(5.0),
            observed_at: Some(fmt(now - time::Duration::hours(8))),
            resets_at: Some(fmt(now + time::Duration::hours(2))),
            window_minutes: Some(300),
            ..Default::default()
        };
        let fresh_high = fresh_gauge(80.0, 120, 30);
        assert_beats(
            &fresh_high,
            &stale_low,
            policy,
            &breakers,
            "fresh beats stale",
        );

        // 2. Post-manual-reset reading beats pre-manual-reset 5% reading.
        let mut reset_breakers = mv_state::breaker_store::BreakerMap::new();
        reset_breakers.insert(
            "pool-a".to_owned(),
            mv_state::breaker_store::BreakerEntry {
                close_reason: Some("manual reset".to_owned()),
                closed_at: Some(fmt(now - time::Duration::minutes(5))),
                ..Default::default()
            },
        );
        let pre_reset_low = fresh_gauge(5.0, 120, 600);
        let post_reset_high = fresh_gauge(40.0, 120, 60);
        assert_beats(
            &post_reset_high,
            &pre_reset_low,
            policy,
            &reset_breakers,
            "post-manual-reset beats pre-manual-reset",
        );

        // 3. Active rate_limited_until beats non-rate-limited, and later expiry wins;
        //    when pacing is disabled, bare rate_limited_until does not hide a fresh 5% floor.
        let mut rl_soon = fresh_gauge(70.0, 120, 30);
        rl_soon.extra.insert(
            selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL.to_owned(),
            serde_json::Value::String(fmt(now + time::Duration::minutes(10))),
        );
        let mut rl_later = fresh_gauge(70.0, 120, 30);
        rl_later.extra.insert(
            selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL.to_owned(),
            serde_json::Value::String(fmt(now + time::Duration::minutes(30))),
        );
        let no_rl_low = fresh_gauge(20.0, 120, 30);
        assert_beats(
            &rl_soon,
            &no_rl_low,
            policy,
            &breakers,
            "active rate limit beats non-rate-limited",
        );
        assert_beats(
            &rl_later,
            &rl_soon,
            policy,
            &breakers,
            "later rate_limited_until beats earlier",
        );
        let mut bare_rl = mv_state::gauge::GaugeEntry {
            observed_at: Some(fmt(now - time::Duration::seconds(30))),
            ..Default::default()
        };
        bare_rl.extra.insert(
            selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL.to_owned(),
            serde_json::Value::String(fmt(now + time::Duration::minutes(15))),
        );
        let mut disabled_policy = policy;
        disabled_policy.enabled = false;
        let floor_low = fresh_gauge(5.0, 120, 30);
        assert_beats(
            &floor_low,
            &bare_rl,
            disabled_policy,
            &breakers,
            "disabled pacing prefers fresh floor percent over bare rate_limited_until",
        );

        // 4. Tighter secondary window beats looser primary-only window.
        let mut tight_secondary = fresh_gauge(80.0, 120, 30);
        tight_secondary.percent_left_secondary = Some(6.0);
        tight_secondary.resets_at_secondary = Some(fmt(now + time::Duration::hours(24)));
        tight_secondary.window_minutes_secondary = Some(10080);
        let looser_primary = fresh_gauge(50.0, 120, 30);
        assert_beats(
            &tight_secondary,
            &looser_primary,
            policy,
            &breakers,
            "tight secondary window beats looser primary",
        );

        // 5. At equal used_percent, earlier projected_threshold_at before reset wins.
        let mut proj_earlier = fresh_gauge(50.0, 180, 30);
        proj_earlier.extra.insert(
            selector::GAUGE_EXTRA_PROJECTED_THRESHOLD_AT.to_owned(),
            serde_json::Value::String(fmt(now + time::Duration::minutes(30))),
        );
        let mut proj_later = fresh_gauge(50.0, 180, 30);
        proj_later.extra.insert(
            selector::GAUGE_EXTRA_PROJECTED_THRESHOLD_AT.to_owned(),
            serde_json::Value::String(fmt(now + time::Duration::minutes(90))),
        );
        let no_proj = fresh_gauge(50.0, 180, 30);
        assert_beats(
            &proj_earlier,
            &proj_later,
            policy,
            &breakers,
            "earlier projected_threshold_at beats later",
        );
        assert_beats(
            &proj_later,
            &no_proj,
            policy,
            &breakers,
            "projected_threshold_at beats none",
        );

        // 6. At equal used_percent, tighter pace (lower r) beats looser pace.
        let tight_pace = fresh_gauge(50.0, 240, 30);
        let loose_pace = fresh_gauge(50.0, 30, 30);
        assert_beats(
            &tight_pace,
            &loose_pace,
            policy,
            &breakers,
            "tighter pace beats looser pace",
        );

        // 7. At equal constraint level, fresher observed_at wins.
        let newer = fresh_gauge(50.0, 120, 10);
        let older = fresh_gauge(50.0, 120, 120);
        assert_beats(
            &newer,
            &older,
            policy,
            &breakers,
            "fresher observation wins ties",
        );
    }

    fn skip(seat: &str, cause: selector::Cause, reason: &str) -> selector::Skip {
        let transient = matches!(
            cause,
            selector::Cause::AtCapacity | selector::Cause::Draining | selector::Cause::LowQuota
        );
        skip_with_transient(seat, cause, reason, transient)
    }

    fn skip_with_transient(
        seat: &str,
        cause: selector::Cause,
        reason: &str,
        transient: bool,
    ) -> selector::Skip {
        selector::Skip {
            seat: seat.to_string(),
            cause,
            reason: reason.to_string(),
            returns_soon: false,
            transient,
        }
    }

    fn chain_exhausted(
        skipped: Vec<selector::Skip>,
        policy: Option<selector::FallbackPolicy>,
    ) -> selector::ChainExhaustedError {
        selector::ChainExhaustedError {
            role: "builder".into(),
            skipped,
            exclude_vendors: Vec::new(),
            policy,
            message: String::new(),
        }
    }

    const BUSY_HINT: &str = "Every seat in the chain is busy or out of quota, not misconfigured: retry later, or add --wait-for-seat.";

    #[test]
    fn chain_exhausted_all_at_cap_adds_busy_hint_before_the_cause_line() {
        let err = chain_exhausted(
            vec![
                skip(
                    "seat-a",
                    selector::Cause::AtCapacity,
                    "at cap: 1/1 open agents",
                ),
                skip(
                    "seat-b",
                    selector::Cause::AtCapacity,
                    "at cap: 1/1 open agents",
                ),
            ],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert!(text.contains(BUSY_HINT), "busy hint missing from {text:?}");
        let hint_at = text.find(BUSY_HINT).expect("hint");
        let causes_at = text.find("No seat was admitted").expect("cause line");
        assert!(
            hint_at < causes_at,
            "hint must precede the cause line: {text:?}"
        );
        assert_eq!(
            text,
            format!(
                "\nevery account in the Builder chain for 'sandbox' is unavailable:\n  \
                 - seat-a: at cap: 1/1 open agents\n  - seat-b: at cap: 1/1 open agents\n\
                 {BUSY_HINT}\nNo seat was admitted: seat-a at its cap 1/1; seat-b at its cap 1/1\n"
            )
        );
    }

    #[test]
    fn chain_exhausted_excluded_vendor_plus_at_cap_gets_no_busy_hint() {
        let err = chain_exhausted(
            vec![
                skip(
                    "seat-a",
                    selector::Cause::VendorExcluded,
                    "vendor 'codex' excluded",
                ),
                skip(
                    "seat-b",
                    selector::Cause::AtCapacity,
                    "at cap: 1/1 open agents",
                ),
            ],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert_eq!(
            text,
            "\nevery account in the Builder chain for 'sandbox' is unavailable:\n  \
             - seat-a: vendor 'codex' excluded\n  - seat-b: at cap: 1/1 open agents\n\
             No seat was admitted: seat-a: vendor 'codex' excluded; seat-b at its cap 1/1\n"
        );
    }

    #[test]
    fn chain_exhausted_degrade_once_text_unaffected() {
        let err = chain_exhausted(
            vec![
                skip("seat-a", selector::Cause::Unavailable, "outage a"),
                skip("seat-b", selector::Cause::Unavailable, "outage b"),
            ],
            Some(selector::FallbackPolicy::DegradeOnce),
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert_eq!(
            text,
            "\nevery account in the Builder chain for 'sandbox' is unavailable:\n  \
             - seat-a: outage a\n  - seat-b: outage b\n\n\
             Builder's fallback policy is degrade_once, which accepts only one \
             step down the chain before refusing. That step is already spent on the seats \
             above, so any seat further down the chain was never tried.\n\
             No seat was admitted: seat-a: outage a; seat-b: outage b\n"
        );
        assert!(
            !text.contains(BUSY_HINT),
            "degrade_once config skips get no busy hint: {text:?}"
        );
    }

    #[test]
    fn chain_exhausted_all_draining_adds_busy_hint() {
        let err = chain_exhausted(
            vec![skip(
                "seat-a",
                selector::Cause::Draining,
                "quota hard ceiling 93% used: skipped until window resets",
            )],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert!(text.contains(BUSY_HINT), "{text:?}");
        assert!(!text.contains(ROUTE_BY_PATH), "{text:?}");
    }

    #[test]
    fn chain_exhausted_all_unavailable_names_each_reason() {
        let err = chain_exhausted(
            vec![
                skip(
                    "seat-a",
                    selector::Cause::Unavailable,
                    "codex quota exhausted",
                ),
                skip("seat-b", selector::Cause::Unavailable, "login expired"),
            ],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert_eq!(
            text,
            "\nevery account in the Builder chain for 'sandbox' is unavailable:\n  \
             - seat-a: codex quota exhausted\n  - seat-b: login expired\n\
             No seat was admitted: seat-a: codex quota exhausted; seat-b: login expired\n"
        );
    }

    #[test]
    fn chain_exhausted_all_open_breakers_adds_busy_hint() {
        let err = chain_exhausted(
            vec![
                skip_with_transient(
                    "seat-a",
                    selector::Cause::Unavailable,
                    "breaker open for pool 'codex:a'",
                    true,
                ),
                skip_with_transient(
                    "seat-b",
                    selector::Cause::Unavailable,
                    "breaker open for pool 'codex:b'",
                    true,
                ),
            ],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert!(text.contains(BUSY_HINT), "busy hint missing from {text:?}");
        let hint_at = text.find(BUSY_HINT).expect("hint");
        let causes_at = text.find("No seat was admitted").expect("cause line");
        assert!(
            hint_at < causes_at,
            "hint must precede the cause line: {text:?}"
        );
        assert_eq!(
            text,
            format!(
                "\nevery account in the Builder chain for 'sandbox' is unavailable:\n  \
                 - seat-a: breaker open for pool 'codex:a'\n  - seat-b: breaker open for pool 'codex:b'\n\
                 {BUSY_HINT}\nNo seat was admitted: seat-a: breaker open for pool 'codex:a'; \
                 seat-b: breaker open for pool 'codex:b'\n"
            )
        );
    }

    #[test]
    fn chain_exhausted_open_breaker_plus_config_unavailable_gets_no_busy_hint() {
        let err = chain_exhausted(
            vec![
                skip_with_transient(
                    "seat-a",
                    selector::Cause::Unavailable,
                    "breaker open for pool 'codex:a'",
                    true,
                ),
                skip(
                    "seat-b",
                    selector::Cause::Unavailable,
                    "marked unavailable in config",
                ),
            ],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert_eq!(
            text,
            "\nevery account in the Builder chain for 'sandbox' is unavailable:\n  \
             - seat-a: breaker open for pool 'codex:a'\n  - seat-b: marked unavailable in config\n\
             No seat was admitted: seat-a: breaker open for pool 'codex:a'; \
             seat-b: marked unavailable in config\n"
        );
    }

    #[test]
    fn chain_exhausted_all_liveness_probe_skips_add_busy_hint() {
        // A failed local liveness probe is a runtime outage of the local
        // service, not a chain or account-config problem; retry later is
        // the right operator action, so the skip is transient.
        let err = chain_exhausted(
            vec![skip_with_transient(
                "local-seat",
                selector::Cause::Unavailable,
                "local seat health check failed at http://127.0.0.1:1234/v1/models (timed out)",
                true,
            )],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert!(text.contains(BUSY_HINT), "{text:?}");
        assert!(!text.contains(ROUTE_BY_PATH), "{text:?}");
    }

    #[test]
    fn chain_exhausted_all_unavailable_until_skips_add_busy_hint() {
        // A future unavailable_until is a timed fence. The chain is fine;
        // retry later or --wait-for-seat is the right advice, so the skip
        // is transient.
        let err = chain_exhausted(
            vec![skip_with_transient(
                "seat-a",
                selector::Cause::Unavailable,
                "unavailable until a future time",
                true,
            )],
            None,
        );
        let text = render_chain_exhausted(&err, "Builder", "sandbox");
        assert!(text.contains(BUSY_HINT), "{text:?}");
        assert!(!text.contains(ROUTE_BY_PATH), "{text:?}");
    }

    #[test]
    fn chain_exhausted_printed_skip_lines_stay_seat_and_reason() {
        // Skip is not serde-serialized anywhere. The operator-visible
        // surface is the chain-exhausted bullet line `{seat}: {reason}`;
        // the new field must not appear there, and two skips that differ
        // only in `transient` must print identical bullets.
        let reason = "breaker open for pool 'codex:solo': no automatic reset — a human has to resolve this and run `accounts reset`";
        let with_flag = skip_with_transient("seat-a", selector::Cause::Unavailable, reason, true);
        let without_flag =
            skip_with_transient("seat-a", selector::Cause::Unavailable, reason, false);
        let hinted = render_chain_exhausted(
            &chain_exhausted(vec![with_flag], None),
            "Builder",
            "sandbox",
        );
        let plain = render_chain_exhausted(
            &chain_exhausted(vec![without_flag], None),
            "Builder",
            "sandbox",
        );
        let bullet = format!("  - seat-a: {reason}\n");
        assert!(hinted.contains(&bullet), "{hinted:?}");
        assert!(plain.contains(&bullet), "{plain:?}");
        assert!(
            !hinted.to_ascii_lowercase().contains("transient"),
            "new field must not appear in printed output: {hinted:?}"
        );
        let hinted_without_hint = hinted.replace(&format!("{BUSY_HINT}\n"), "");
        assert_eq!(hinted_without_hint, plain);
    }

    /// A seat for [`refused_chain`]: usable, on its own pool.
    fn refusal_seat(name: &str, vendor: &str) -> Seat {
        Seat {
            name: name.into(),
            vendor: vendor.into(),
            pool: format!("{vendor}:{name}"),
            kind: "codex".into(),
            available: true,
            unavailable_reason: None,
            unavailable_until: None,
            lent: true,
            has_model: true,
            roles_allowed: None,
            max_brief_chars: None,
            has_command: true,
            cap: None,
            open_count: None,
            quota_primary_percent: None,
            quota_secondary_percent: None,
            local_alive: None,
        }
    }

    /// The selector's own refusal of a grok seat at its cap, a codex seat at
    /// the hard quota ceiling, and an excluded claude seat.
    fn refused_chain(grok_open: u32) -> selector::ChainExhaustedError {
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let mut grok = refusal_seat("grok", "xai");
        grok.cap = Some(6);
        grok.open_count = Some(grok_open);
        let codex = refusal_seat("codex", "openai");
        let claude = refusal_seat("claude", "anthropic");
        let mut quota = selector::QuotaSnapshot {
            policy: mv_config::load::DispatchQuota::default(),
            gauges: Default::default(),
            breakers: Default::default(),
            now,
        };
        quota.policy.enabled = true;
        quota.policy.hard_ceiling_percent = 93;
        quota.gauges.insert(
            codex.pool.clone(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(2.0),
                window_minutes: Some(300),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(
                    now + time::Duration::hours(2),
                )),
                ..Default::default()
            },
        );
        let excluded = ["anthropic".to_string()];
        let params = selector::SelectParams {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            exclude_vendors: &excluded,
            task_len_chars: 10,
            floors: selector::QuotaFloors::default(),
            policy: selector::FallbackPolicy::Degrade,
            task_id: "20261225-builder-aaaaaa",
            trial_token: None,
            project: "sandbox",
        };
        let breaker = real_breaker(state.path());
        selector::select_with_quota(
            &[grok, codex, claude],
            &params,
            &breaker,
            Instant::now(),
            Some(&quota),
        )
        .unwrap_err()
    }

    fn excluded_claude(room_outside_chain: bool) -> RefusalContext {
        RefusalContext {
            excluded_by: BTreeMap::from([("claude".to_string(), "--exclude-vendor")]),
            room_outside_chain,
        }
    }

    /// The skips come from the real selector, so a reworded cap or ceiling
    /// reason fails here instead of silently losing its short form.
    #[test]
    fn a_refusal_names_the_cap_the_ceiling_and_the_flag_per_seat() {
        let causes = "No seat was admitted: grok at its cap 6/6; codex at its quota ceiling 93%; \
                      claude excluded by --exclude-vendor";
        let err = refused_chain(6);
        assert_eq!(refusal_tail(&err.skipped, &excluded_claude(false)), causes);
        assert_eq!(
            refusal_tail(&err.skipped, &excluded_claude(true)),
            format!("{causes}\n{ROUTE_BY_PATH}")
        );
        let over = refusal_tail(&refused_chain(7).skipped, &excluded_claude(false));
        assert!(over.contains("grok over its cap 7/6; "), "{over}");
    }

    /// A `--wait-for-seat` refusal prints the selector's own message. Revert:
    /// leave that message alone and it ends with the route-by-path sentence
    /// whatever the cause was.
    #[test]
    fn the_selectors_own_refusal_loses_an_untrue_route_by_path_sentence() {
        let mut err = refused_chain(6);
        assert!(err.message.ends_with(ROUTE_BY_PATH), "{}", err.message);
        retail_selector_message(&mut err, &excluded_claude(false));
        assert!(!err.message.contains(ROUTE_BY_PATH), "{}", err.message);
        assert!(
            err.message
                .ends_with("\nNo seat was admitted: grok at its cap 6/6; codex at its quota ceiling 93%; claude excluded by --exclude-vendor"),
            "{}",
            err.message
        );

        let mut err = refused_chain(6);
        retail_selector_message(&mut err, &excluded_claude(true));
        assert!(err.message.ends_with(ROUTE_BY_PATH), "{}", err.message);
        assert!(
            err.message.contains("No seat was admitted: "),
            "{}",
            err.message
        );
    }

    /// The route-by-path sentence follows a seat outside the chain that had
    /// room, and only that. Revert: set `room_outside_chain` to a constant
    /// and one of these cases fails.
    #[test]
    fn route_by_path_is_printed_only_when_a_seat_outside_the_chain_had_room() {
        let script = write_fake_herdr_agents("[]");
        let guard = StateDirEnvGuard::with_herdr(&script);
        let ceiling = "[seats.seat-b]\nmax_lanes = 1\n";
        for (seat_b_limit, seat_b_busy, exclude, cause, has_room) in [
            ("", false, None, "seat-a at its cap 1/1", true),
            (ceiling, false, None, "seat-a at its cap 1/1", true),
            (ceiling, true, None, "seat-a at its cap 1/1", false),
            (
                "",
                false,
                Some("seat-a"),
                "seat-a excluded by --exclude-vendor",
                false,
            ),
        ] {
            let repo = mv_core::test_support::private_tempdir();
            let project = std::fs::canonicalize(repo.path()).unwrap();
            init_git_project(&project);
            let cfg = mv_core::test_support::private_tempdir();
            let config_path = write_grant_test_config(
                cfg.path(),
                10,
                &format!(
                    "[projects.demo]\npath = '{}'\n[projects.demo.chains]\nscout = [\"seat-a\"]\n\
                     [seats.seat-a]\nmax_lanes = 1\n{seat_b_limit}",
                    project.display()
                ),
                &format!(
                    "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\n\
                     config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:b\"\n",
                    cfg.path().join("account-b").display()
                ),
            );
            let lane = |id: &str, seat: &str, short: &str| {
                format!(
                    "{}\tevent=dispatch\ttask=20261225-scout-{id}\tproject=demo\trole=scout\t\
                     account={seat}\tpool=codex:{short}\tagent=demo-scou-{id}-{short}\n",
                    mv_core::time::now_stamp()
                )
            };
            let mut log = lane("aaaaaa", "seat-a", "sa");
            if seat_b_busy {
                log.push_str(&lane("bbbbbb", "seat-b", "sb"));
            }
            write_routing_log(&project, &log);
            let mut request = grant_dispatch_request(&project, &config_path, "scout", true);
            request.exclude_vendor = exclude.map(str::to_string).into_iter().collect();

            let error = RealEngine.plan(&request).unwrap_err();
            assert!(matches!(error, EngineError::NeedsConfig(_)), "{error:?}");
            let text = engine_error_text(error);
            assert!(
                text.contains(&format!("\nNo seat was admitted: {cause}\n")),
                "{text}"
            );
            assert_eq!(text.contains(ROUTE_BY_PATH), has_room, "{text}");
        }
        drop(guard);
    }

    #[test]
    fn the_wait_notice_is_one_line_naming_what_is_full() {
        assert_eq!(
            wait_notice(
                "waiting for fleet capacity: workers 6/6: full\ncounted: a, b",
                1800.0
            ),
            "dispatch: nothing started yet (--wait-for-seat, up to 1800s): \
             waiting for fleet capacity: workers 6/6: full"
        );
    }

    // --- card 20261221-b-31fddd: malformed Herdr records never place ---

    /// A fake Herdr answering `agent list` and `pane list` with these
    /// replies, pointed to by `HERDR_BIN_PATH` while the guard lives.
    fn placement_herdr(agents: &str, panes: &str) -> (tempfile::TempDir, HerdrEnvGuard) {
        let (dir, fake) = super::super::board_data::fake_herdr_in_target(&format!(
            "case \"$1 $2\" in\n\
             'agent list') printf '%s\\n' '{agents}' ;;\n\
             'pane list') printf '%s\\n' '{panes}' ;;\n\
             *) exit 1 ;;\n\
             esac"
        ));
        let guard = HerdrEnvGuard::set(&fake);
        (dir, guard)
    }

    /// Each malformed listing shape leaves placement unknown (the drain
    /// keeps the ticket as `placement-unknown`) with the defect named,
    /// rather than reading a record it cannot place as "not this
    /// project's" and opening a new workspace. Revert check: drop the
    /// `NeedsCwd`/`pane_id` checks in `parse_herdr_listing`, or let a
    /// missing array default to `[]`, and the matching shape returns
    /// `NewWorkspace`.
    #[test]
    fn a_malformed_placement_listing_is_reported_not_a_new_workspace() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let cwd = root.display().to_string();
        let empty_agents = r#"{"result":{"agents":[]}}"#;
        let empty_panes = r#"{"result":{"panes":[]}}"#;
        let nexus_no_cwd = r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"demo-nexu-cl"}]}}"#;
        let nexus_numeric_cwd =
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"demo-nexu-cl","cwd":7}]}}"#;
        let nexus_no_pane_id =
            format!(r#"{{"result":{{"agents":[{{"name":"demo-nexu-cl","cwd":"{cwd}"}}]}}}}"#);
        let pane_no_cwd = r#"{"result":{"panes":[{"pane_id":"w1:p2"}]}}"#;
        let pane_numeric_cwd = r#"{"result":{"panes":[{"pane_id":"w1:p2","cwd":false}]}}"#;
        for (shape, agents, panes, reason) in [
            (
                "agent missing cwd",
                nexus_no_cwd,
                empty_panes,
                r#"agents[0] has no string "cwd""#,
            ),
            (
                "agent numeric cwd",
                nexus_numeric_cwd,
                empty_panes,
                r#"agents[0] has no string "cwd""#,
            ),
            (
                "agent missing pane_id",
                nexus_no_pane_id.as_str(),
                empty_panes,
                r#"agents[0] has no string "pane_id""#,
            ),
            (
                "no agents array",
                r#"{"result":{}}"#,
                empty_panes,
                r#"no "agents" array"#,
            ),
            (
                "agents not an array",
                r#"{"result":{"agents":{}}}"#,
                empty_panes,
                r#"no "agents" array"#,
            ),
            (
                "pane missing cwd",
                empty_agents,
                pane_no_cwd,
                r#"panes[0] has no string "cwd""#,
            ),
            (
                "pane wrong-typed cwd",
                empty_agents,
                pane_numeric_cwd,
                r#"panes[0] has no string "cwd""#,
            ),
            (
                "no panes array",
                empty_agents,
                r#"{"result":{}}"#,
                r#"no "panes" array"#,
            ),
        ] {
            let (_dir, _guard) = placement_herdr(agents, panes);
            let placement = drain_pane_placement("demo", &root, None);
            assert!(
                placement
                    .as_ref()
                    .is_err_and(|error| error.contains(reason)),
                "{shape}: {placement:?}"
            );
        }
    }

    /// Well-formed listings still place: beside the project's Nexus, and
    /// only explicit empty arrays open a new workspace.
    #[test]
    fn well_formed_placement_listings_still_place() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let cwd = root.display().to_string();
        {
            let (_dir, _guard) =
                placement_herdr(r#"{"result":{"agents":[]}}"#, r#"{"result":{"panes":[]}}"#);
            assert_eq!(
                drain_pane_placement("demo", &root, None),
                Ok(runner::PanePlacement::NewWorkspace {
                    label: "demo".into()
                })
            );
        }
        let agents = format!(
            r#"{{"result":{{"agents":[{{"pane_id":"w1:p1","name":"demo-nexu-cl","cwd":"{cwd}"}}]}}}}"#
        );
        let (_dir, _guard) = placement_herdr(&agents, r#"{"result":{"panes":[]}}"#);
        assert_eq!(
            drain_pane_placement("demo", &root, None),
            Ok(runner::PanePlacement::Beside("w1:p1".into()))
        );
    }

    /// Card `20261225-b-6f856c`: under `dispatch.lock`, placement reads the
    /// listing admission just made. Revert: list again and the second call,
    /// which fails, leaves placement unknown.
    #[test]
    fn placement_reuses_the_admission_listing() {
        let project = mv_core::test_support::private_tempdir();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let herdr_dir = mv_core::test_support::private_tempdir();
        let script = counting_fake_herdr(
            herdr_dir.path(),
            &format!(
                r#"printf '%s' '{{"result":{{"agents":[{{"pane_id":"w1:p1","name":"demo-nexu-cl","cwd":"{}"}}]}}}}'"#,
                root.display()
            ),
            "exit 1",
        );
        let _guard = HerdrEnvGuard::set(&script);
        let admission = live_agent_listing_fresh().unwrap();
        assert_eq!(
            drain_pane_placement("demo", &root, Some(&admission)),
            Ok(runner::PanePlacement::Beside("w1:p1".into()))
        );
        assert_eq!(agent_list_calls(herdr_dir.path()), 1);
    }
}
