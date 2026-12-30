//! `multiverse council`: ask every seated vendor the same question.
//!
//! The real roster/convene logic lives in `mv-engine::council` — seat/plan/
//! capacity_or_raise/recheck_seat_availability/recheck_seat_caps/convene/
//! quorum_report, a full roster/quorum/convene library over `crate::runner`
//! and `crate::selector`, same as `commands::dispatch` already uses for a
//! single seat. [`RealEngine`] is the glue, in the same shape as
//! `commands::dispatch`'s own `RealEngine`: it reads `mv-config`'s
//! `config.toml`, resolves the project and its `[projects.<name>.chains.
//! council]` pool into `mv-engine::selector::Seat`s, seats a roster through
//! `mv_engine::council::ChainSelector` (the binding from that narrow pool to
//! `selector::select`), and — for a real `--yes` convene — builds one
//! `commands::dispatch::RealDispatchStore` per seated councillor
//! ([`RealDispatchStore::for_seat`], the one addition this task made to
//! that file) and runs every seat at once through `mv_engine::council::
//! convene` against `mv_engine::runner::ProcessHerdr`.
//!
//! [`refuse_without_yes`] is unchanged by this: `commands::mod`'s
//! `authorization` gate calls it in place of the generic "council requires
//! --yes" refusal, so a missing `--yes` seats the real council (reading
//! `mv_config`, same as every other command here) and prints its roster
//! before refusing — "the heaviest path in the system is never a silent
//! default" (conformance scenario `council-refusal-without-yes`). `--yes`
//! and `--dry-run` bypass this gate entirely and reach [`run_default`],
//! which now binds [`RealEngine`] rather than the old `Unimplemented` stub.
//!
//! `accounts prefer` reorders the council chain through dispatch's shared
//! helper, preserving each kind's positions. A capped seat's live open-agent
//! count uses the shared cap snapshot, including startup grace, just as
//! dispatch, accounts, check and board do. Counts are keyed by account name
//! here for council's recheck, and by account short in the shared snapshot.
//!
//! Card `20261207-b-25b1e7`: a council seat is limited exactly as a
//! dispatch's is — `[seats.<seat>] max_lanes` joins the state-file cap and
//! the project's `seat_caps` bind on top ([`limited_seats`]) — and an
//! own-queue project's council is admitted against its own `max_lanes`
//! rather than the fleet's `max_concurrent` ([`check_council_capacity`]).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::ArgMatches;
use sha2::{Digest, Sha256};

use mv_config::load::{
    self, Account, Config, FallbackPolicy as ConfigFallbackPolicy, RoleSettings,
};
use mv_config::roles::Role;
use mv_engine::council;
use mv_engine::dispatch as engine_dispatch;
use mv_engine::mv_herdr::argv;
use mv_engine::runner;
use mv_engine::selector;
use mv_engine::selector::LocalLivenessProbe as _;

use super::dispatch::{LaneListing, RealDispatchStore};
use super::doctor::state_dir_from_config;
use crate::exit::{Failure, UNKNOWN};

/// Everything this command needs from Council's seat/convene logic.
pub trait Engine {
    fn plan(&self, request: &Request) -> Result<Roster, EngineError>;
    fn convene(&self, request: &Request, roster: Roster) -> Result<Convened, EngineError>;
}

/// Everything one `council` invocation needs to run, parsed from argv.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub project_path: String,
    pub question: String,
    pub dry_run: bool,
    pub timeout_seconds: f64,
    /// The global `--config PATH` override, threaded through so
    /// [`load_config`] resolves the same path every other subcommand does
    /// (`commands::mod::config_override`) instead of only ever honoring
    /// `$MULTIVERSE_CONFIG`/the default (card `20261110-b-d73da7`).
    pub config_override: Option<String>,
}

/// One seated vendor, before it has run — scout2-gaps.md #50
/// (`cli.py:8826-8911`'s always-printed roster: account/vendor/model/
/// task_id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterSeat {
    pub account: String,
    pub vendor: String,
    pub model: String,
    pub task_id: String,
}

/// The seated accounts, one per vendor, before any seat has run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    pub seats: Vec<RosterSeat>,
}

/// What became of one seat after a real convene — scout2-gaps.md #50's
/// per-seat line: `FAILED — …`, or a settled status and where its
/// `result.md` landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatOutcome {
    Answered {
        status: String,
        result_path: PathBuf,
    },
    Failed(String),
    /// Seated and printed in the roster, then dropped by the convene-time
    /// recheck (a cap or availability check run again under the fleet lock
    /// immediately before starting) before it ever ran — distinct from
    /// [`Self::Failed`], which is a seat that *ran* and did not answer.
    Skipped(String),
}

/// One seat's outcome, paired with which account held it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatReport {
    pub account: String,
    pub outcome: SeatOutcome,
}

/// The tally after every active seat has settled. Council never votes or
/// synthesizes an answer — this is a count, not a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Convened {
    pub answered: usize,
    pub vendors: usize,
    /// One report per seat that was actually started — in the same order
    /// [`Roster::seats`] listed them.
    pub seats: Vec<SeatReport>,
}

impl Convened {
    /// At least two distinct vendors must have answered.
    fn is_quorate(&self) -> bool {
        self.vendors >= council::MINIMUM_COUNCILLORS
    }
}

/// Every way seating or convening a council can fail, mapped to a process
/// exit code by [`to_failure`].
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// Fewer than two distinct vendors could be seated at all — a
    /// configuration/eligibility problem, not an execution failure.
    TooSmallRoster(String),
    /// `config.toml` itself could not be resolved, read, or parsed —
    /// prefixed "config error:" by [`to_failure`], same as
    /// `commands::dispatch`'s own `EngineError::ProjectResolution`.
    ProjectResolution(String),
    /// The project path does not resolve to a configured project, or that
    /// project has no `council` chain — no prefix added, the message is
    /// already complete on its own.
    NeedsConfig(String),
    /// Over the concurrency cap, or any other plan/convene refusal.
    Refused(String),
}

fn to_failure(error: EngineError) -> Failure {
    match error {
        EngineError::TooSmallRoster(message) | EngineError::NeedsConfig(message) => {
            Failure::AccountSelection(message)
        }
        EngineError::ProjectResolution(message) => Failure::Config(message),
        EngineError::Refused(message) => Failure::Operation(message),
    }
}

const DEFAULT_TIMEOUT_SECONDS: f64 = 900.0;

fn request_from(args: &ArgMatches) -> Request {
    Request {
        project_path: args.get_one::<String>("path").cloned().unwrap_or_default(),
        question: args
            .get_one::<String>("question")
            .cloned()
            .unwrap_or_default(),
        dry_run: args.get_flag("dry-run"),
        timeout_seconds: args
            .get_one::<String>("timeout")
            .and_then(|raw| raw.parse::<f64>().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        config_override: args.get_one::<String>("config").cloned(),
    }
}

/// Usage-error text when the positional question is empty or whitespace-only.
/// Printed to stderr; the process then exits 2 with no council artifacts.
const EMPTY_QUESTION: &str = "council: the question is empty; nothing was convened";

fn refuse_empty_question(request: &Request) -> Result<(), Failure> {
    if request.question.trim().is_empty() {
        eprintln!("{EMPTY_QUESTION}");
        return Err(Failure::Reported(UNKNOWN));
    }
    Ok(())
}

/// The project at `request.project_path` and its council candidate pool —
/// `[projects.<name>.chains.council]`, read whole, "a candidate pool, not
/// a chain" (`migrate.rs`'s own commentary), not a first-available walk —
/// or `None` for anything that keeps this from seating a real council:
/// the path does not resolve to a configured project, or that project has
/// no council pool, or a pool entry names an account that is not
/// configured, or the project is blocked by its own roster. The no-`--yes` gate falls back to the generic refusal for
/// every one of those, rather than surfacing a config error of its own —
/// deciding "needs configuration" is `multiverse doctor`/the real
/// `--yes` path's job, not this preview's.
fn seat_council<'a>(config: &'a Config, request: &Request) -> Option<(PathBuf, Vec<&'a Account>)> {
    let project_path = crate::commands::canonical(&request.project_path).ok()?;
    let project = config.projects.values().find(|p| {
        super::doctor::project_path(p)
            .and_then(|path| crate::commands::canonical(path).ok())
            .as_deref()
            == Some(project_path.as_path())
    })?;
    if config.blocked_projects.contains_key(&project.name) {
        return None;
    }
    let pool_names = project.chains.get(&Role::Council)?;
    if pool_names.is_empty() {
        return None;
    }
    let pool = pool_names
        .iter()
        .map(|name| config.accounts.get(name))
        .collect::<Option<Vec<_>>>()?;
    Some((project_path, pool))
}

/// `commands::mod`'s `authorization` gate calls this for `council` in
/// place of the generic "council requires --yes to execute" refusal. It
/// seats the real council and prints its roster first whenever `config`
/// and `request.project_path` resolve to one; anything short of that
/// falls back to the exact text the generic gate used to print, so a
/// bogus path or missing config still refuses the same way it always has.
pub fn refuse_without_yes(args: &ArgMatches) -> Result<(), Failure> {
    let request = request_from(args);
    let generic = || {
        Err(Failure::Operation(
            "council requires --yes to execute; use --dry-run to preview".to_string(),
        ))
    };

    let Ok((config_path, _source)) =
        super::doctor::resolve_config_path(args.get_one::<String>("config").map(String::as_str))
    else {
        return generic();
    };
    if !config_path.is_file() {
        return generic();
    }
    let Ok(config) = mv_config::load::load_config(&config_path) else {
        return generic();
    };
    let Some((project_path, pool)) = seat_council(&config, &request) else {
        return generic();
    };

    println!(
        "Council for {}: {:?}",
        project_path.display(),
        request.question
    );
    for account in &pool {
        println!("  {} ({})", account.name, account.kind);
    }

    Err(Failure::Operation(format!(
        "refusing to convene {} agents without --yes. This is the heaviest path in the system.",
        pool.len()
    )))
}

/// Run `council` against any [`Engine`]. `commands::run`'s `council` match
/// arm calls [`run_default`], which binds [`RealEngine`].
///
/// The seated roster (account/vendor/model/task_id) prints unconditionally,
/// before anything is convened — scout2-gaps.md #50, Python's
/// `cli.py:8826-8911`: a dry-run and a real `--yes` convene both show what
/// would run before either decides whether to actually run it. A real
/// convene then prints one line per seat afterward — `FAILED — …`, or its
/// settled status and `result.md` path.
pub fn run(args: &ArgMatches, engine: &dyn Engine, out: &mut dyn Write) -> Result<(), Failure> {
    let request = request_from(args);
    refuse_empty_question(&request)?;
    let dry_run = request.dry_run;
    let roster = engine.plan(&request).map_err(to_failure)?;
    for seat in &roster.seats {
        let _ = writeln!(
            out,
            "  {} ({}) model={} task={}",
            seat.account, seat.vendor, seat.model, seat.task_id
        );
    }
    if dry_run {
        let _ = writeln!(
            out,
            "Would ask {} councillors: {}.",
            roster.seats.len(),
            roster
                .seats
                .iter()
                .map(|seat| seat.account.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(());
    }
    let convened = engine.convene(&request, roster).map_err(to_failure)?;
    for seat in &convened.seats {
        match &seat.outcome {
            SeatOutcome::Answered {
                status,
                result_path,
            } => {
                let _ = writeln!(
                    out,
                    "  {}: status {status} {}",
                    seat.account,
                    result_path.display()
                );
            }
            SeatOutcome::Failed(reason) => {
                let _ = writeln!(out, "  FAILED — {}: {reason}", seat.account);
            }
            SeatOutcome::Skipped(reason) => {
                let _ = writeln!(out, "  {}: {reason}", seat.account);
            }
        }
    }
    // A seat skipped at convene time is printed above with its reason.
    // Like a seat skipped while seating, it does not by itself refuse a
    // council the remaining seats still make quorate.
    if convened.is_quorate() {
        let _ = writeln!(
            out,
            "{} councillors answered across {} vendors. Nothing was synthesized.",
            convened.answered, convened.vendors
        );
        Ok(())
    } else {
        Err(Failure::Operation(
            "That is not a council — read the results as individual opinions.".into(),
        ))
    }
}

// ---------------------------------------------------------------------
// RealEngine: config -> council chain -> seated roster -> convene
// ---------------------------------------------------------------------

/// `target`, made absolute against `cwd` and canonicalized — same rule
/// `commands::dispatch`'s own `resolve_user_path` uses, duplicated here
/// rather than reused: a council seat's `Request` has no `role`/`into`/
/// `scope`/`force` of `dispatch::Request`'s shape to share a resolver
/// signature with, and this file's write scope does not extend to
/// widening `dispatch.rs` beyond the one constructor noted on
/// [`RealDispatchStore::for_seat`].
fn resolve_user_path(raw: &str, cwd: &Path) -> Result<PathBuf, String> {
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    crate::commands::canonical(&candidate)
        .map_err(|e| format!("{raw:?} does not resolve to a usable path: {e}"))
}

/// `config.project_for_path` (longest-configured-root-prefix match): every
/// `[projects.<name>]` whose own (canonicalized) `path` is `target` or an
/// ancestor of it is a candidate; the deepest one wins.
fn resolve_project<'c>(config: &'c Config, target: &Path) -> Option<(&'c str, PathBuf)> {
    let mut best: Option<(&str, PathBuf)> = None;
    for (name, project) in &config.projects {
        let Some(raw) = project.path.value() else {
            continue;
        };
        let Ok(root) = crate::commands::canonical(raw) else {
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

/// Read `config.toml` at the path `cli_override`/`$MULTIVERSE_CONFIG`/the
/// default would resolve to — the same precedence `commands::mod::
/// load_config` gives every other subcommand's `--config` flag (card
/// `20261110-b-d73da7`: this function used to hardcode `None` here, so
/// `council --config PATH` silently fell back to the environment/default
/// instead) — tolerating retired `[roles.<old>]` chain keys the same way
/// `commands::dispatch`'s own `load_config` does (migrated in memory only,
/// never written back) — `council`'s own role key was never renamed, but a
/// config.toml using retired names for *other* roles must still load.
fn load_config(cli_override: Option<&str>) -> Result<Config, EngineError> {
    let path = load::resolve_config_path_from_env(cli_override.map(Path::new)).map_err(|e| {
        EngineError::ProjectResolution(format!("could not resolve config path: {e}"))
    })?;
    super::doctor::check_state_dir(&path)
        .map_err(|e| EngineError::ProjectResolution(e.to_string()))?;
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

#[cfg(test)]
fn latest_tasks_by_agent(config: &Config) -> HashMap<String, mv_state::tasks::SweepTask> {
    mv_engine::seatstate::latest_cap_tasks(config).unwrap()
}

#[cfg(test)]
fn live_seat_counts(
    statuses: &HashMap<String, String>,
    latest: &HashMap<String, mv_state::tasks::SweepTask>,
    config: &Config,
) -> HashMap<String, u32> {
    let by_short = mv_engine::seatstate::working_cap_counts(statuses, latest, config);
    config
        .accounts
        .values()
        .filter_map(|account| {
            by_short
                .get(&account.short)
                .map(|count| (account.name.clone(), *count))
        })
        .collect()
}

fn history_error(project: &str, error: mv_state::log::HistoryUnreadable) -> EngineError {
    EngineError::Refused(super::dispatch::routing_history_refusal(project, error))
}

/// One listing, folded through the fleet's shared cap snapshot.
fn live_open_counts(
    config: &Config,
    herdr: &mut impl runner::Herdr,
) -> Result<Option<HashMap<String, u32>>, mv_state::log::HistoryUnreadable> {
    mv_engine::seatstate::latest_cap_tasks(config)?;
    let Ok(result) = herdr.call(&argv::agent_list(), Duration::from_secs(10)) else {
        return Ok(None);
    };
    if !result.ok() {
        return Ok(None);
    }
    let Some(payload) = result.payload.as_ref() else {
        return Ok(None);
    };
    let Some(by_short) = mv_engine::seatstate::cap_counts_from_payload_checked(
        config,
        payload,
        time::OffsetDateTime::now_utc(),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(
        config
            .accounts
            .values()
            .filter_map(|account| {
                by_short
                    .get(&account.short)
                    .map(|count| (account.name.clone(), *count))
            })
            .collect(),
    ))
}

/// One chain entry's config, joined with the live seatstate reads
/// `mv_engine::seatstate` already exposes, and — for a *capped* seat
/// only — the live per-seat open-agent count folded from `live_counts`.
/// `live_counts` is computed once per [`RealEngine::resolve`] call,
/// outside this function, so a chain of several capped seats costs one
/// Herdr round trip rather than one per seat. `None` there (Herdr could
/// not be asked, or was never asked because nothing in this chain is
/// capped) reads as "unreadable" — `selector::availability` already
/// treats that as at-capacity for a capped seat, same as before this fix.
fn seat_from_account(
    account: &Account,
    config_dir: &Path,
    live_counts: &Option<HashMap<String, u32>>,
    seat_max_lanes: Option<u32>,
) -> Result<selector::Seat, EngineError> {
    // Card 20261207-b-25b1e7: the operator's `[seats.<seat>] max_lanes`
    // ceiling joins the state-file cap, the lower of the two applying —
    // `commands::dispatch`'s own `seat_from_account` reads the same pair.
    let cap = engine_dispatch::seat_limit(
        mv_engine::seatstate::get_cap(config_dir, &account.name)
            .map_err(|error| EngineError::Refused(error.to_string()))?,
        seat_max_lanes,
    );
    let open_count = cap.and_then(|_| {
        live_counts
            .as_ref()
            .map(|counts| counts.get(&account.name).copied().unwrap_or(0))
    });
    Ok(selector::Seat {
        name: account.name.clone(),
        vendor: account.vendor.clone(),
        pool: account.pool.clone(),
        kind: account.kind.clone(),
        available: account.available,
        unavailable_reason: account.unavailable_reason.clone(),
        unavailable_until: None,
        lent: mv_engine::seatstate::is_lent(config_dir, &account.name)
            .map_err(|error| EngineError::Refused(error.to_string()))?,
        // Same posture as `commands::dispatch`: chain validation does not
        // require `[roles.council]`, so a miss is [`model_for_account`]'s
        // `NeedsConfig`, not a panic.
        has_model: true,
        roles_allowed: account
            .roles_allowed
            .as_ref()
            .map(|roles| roles.iter().map(|r| r.config_key().to_string()).collect()),
        max_brief_chars: account.max_brief_chars.map(|v| v as usize),
        has_command: !account.command.trim().is_empty(),
        cap,
        open_count,
        quota_primary_percent: if account.kind == "antigravity" {
            mv_engine::usage::antigravity_gauge(config_dir, mv_core::time::now_utc())
                .and_then(|entry| entry.percent_left)
        } else {
            None
        },
        quota_secondary_percent: None,
        local_alive: (account.vendor == "local")
            .then(|| selector::HttpLocalLivenessProbe.probe(&account.name, &account.health_url)),
    })
}

/// Whether any of `names` has a fleet-wide seat limit — the gate on asking
/// Herdr for live open counts, the same one `commands::dispatch`'s own
/// `resolve` uses: at planning a project's `seat_caps` count its own
/// history without a listing, so they alone never pay for an `agent list`.
fn any_seat_limited<'a>(
    config: &Config,
    config_dir: &Path,
    names: impl Iterator<Item = &'a str>,
) -> Result<bool, EngineError> {
    for name in names {
        let cap = mv_engine::seatstate::get_cap(config_dir, name)
            .map_err(|error| EngineError::Refused(error.to_string()))?;
        if engine_dispatch::seat_limit(cap, config.seat_max_lanes(name)).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `names`' seats for a council of `project_name`, each limited the way
/// `commands::dispatch` limits a dispatch's seat (card
/// `20261207-b-25b1e7`): [`seat_from_account`]'s fleet-wide limit against
/// the seat's open lanes across every project, unless this project's own
/// `seat_caps` entry for that seat is already full, in which case that
/// pair binds instead ([`engine_dispatch::bind_project_seat_cap`]). A seat
/// at either limit reads as at capacity, so the selector never seats it.
/// A pinned project's council still seats every vendor in its council
/// chain: the pin restricts dispatch, while a council is cross-vendor by
/// design and only ever convened explicitly — each foreign seat is bound
/// by its own limits here all the same. `listing` is the listing
/// [`super::dispatch::project_seat_lanes`] reads `seat_caps` lanes on.
fn limited_seats(
    config: &Config,
    config_dir: &Path,
    project_name: &str,
    project_root: &Path,
    names: &[String],
    live_counts: &Option<HashMap<String, u32>>,
    listing: LaneListing<'_>,
) -> Result<Vec<selector::Seat>, EngineError> {
    let placement = config.placement(project_name);
    let project_lanes = if placement.seat_caps.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        super::dispatch::project_seat_lanes(
            project_root,
            config,
            &mv_state::tasks::sweep_tasks_checked(project_root)
                .map_err(|error| history_error(project_name, error))?,
            listing,
        )
    };
    names
        .iter()
        .map(|name| {
            let mut seat = seat_from_account(
                &config.accounts[name],
                config_dir,
                live_counts,
                config.seat_max_lanes(name),
            )?;
            (seat.cap, seat.open_count) = engine_dispatch::bind_project_seat_cap(
                seat.cap,
                seat.open_count,
                placement.seat_caps.get(name).copied(),
                project_lanes.get(name).copied().unwrap_or(0),
            );
            Ok(seat)
        })
        .collect()
}

/// Account `model`, else `[roles.council.models.<kind>]`. `[roles.council]`
/// is optional at load — `validate_chain_entry` only checks models when
/// that table exists — so a miss is a config error, never a panic.
fn model_for_account(
    account: &Account,
    role_settings: Option<&RoleSettings>,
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
        "{} has no model for kind {:?}",
        Role::Council.display_name(),
        account.kind
    )))
}

/// `accounts.<name>.config_dir`/`.model`/`.kind` still unfilled
/// `<<PLACEHOLDER: ...>>` sentinels, named the way `commands::dispatch`'s
/// own dry-run preview already names an unresolved value
/// (`dispatch.rs:1658-1677`). Empty when every value this seat needs is
/// real.
fn unresolved_placeholders(account: &Account, model: &str) -> Vec<String> {
    let mut unresolved = Vec::new();
    if account.config_dir.is_placeholder() {
        unresolved.push(format!("accounts.{}.config_dir", account.name));
    }
    if mv_config::placeholder::is_placeholder(model) {
        unresolved.push(format!("accounts.{}.model", account.name));
    }
    if mv_config::placeholder::is_placeholder(&account.kind) {
        unresolved.push(format!("accounts.{}.kind", account.name));
    }
    unresolved
}

/// Every active (not skipped) seat's display roster entry —
/// account/vendor/model/task_id — shared by [`RealEngine::plan`] (so a
/// dry-run shows it) and [`RealEngine::convene`] (so a real run prints the
/// same roster before starting anything). Scout2-gaps.md #50's "Unfilled
/// placeholders → exit 3, nothing convened" lives here too: a seat whose
/// config still names a `<<PLACEHOLDER: ...>>` value refuses the whole
/// roster rather than convening the seats that happen to be ready.
fn roster_seats(
    resolved: &Resolved,
    seated: &council::Council,
) -> Result<Vec<RosterSeat>, EngineError> {
    let role_settings = resolved.config.roles.get(&Role::Council);
    let mut seats = Vec::new();
    let mut unresolved = Vec::new();
    for councillor in seated.councillors.iter().filter(|c| !c.skipped) {
        let account = &resolved.config.accounts[&councillor.seat.account];
        let model = model_for_account(account, role_settings)?;
        let task_id = task_id_for(&resolved.project_root, &seated.question, &account.short);
        unresolved.extend(unresolved_placeholders(account, &model));
        seats.push(RosterSeat {
            account: account.name.clone(),
            vendor: councillor.seat.vendor.clone(),
            model,
            task_id,
        });
    }
    if !unresolved.is_empty() {
        return Err(EngineError::NeedsConfig(format!(
            "council cannot convene — unresolved config values: {}",
            unresolved.join(", ")
        )));
    }
    Ok(seats)
}

/// One councillor's [`SeatOutcome`] — skipped by the convene-time recheck
/// (`admit`, run inside [`council::convene_with_admission`]) takes
/// priority over a dispatch result, since a skipped seat never dispatched
/// at all.
fn councillor_outcome(
    councillor: &council::Councillor,
    roster_seat: &RosterSeat,
    project_root: &Path,
) -> SeatOutcome {
    if councillor.skipped {
        return SeatOutcome::Skipped(councillor.error.clone());
    }
    match &councillor.status {
        Some(status) if councillor.error.is_empty() => {
            // `RealDispatchStore::prepare` can rebind `task_id` on an
            // on-disk collision — this path uses the *requested* id,
            // which is only guaranteed to match what actually landed when
            // no such collision occurred (see this task's result.md).
            let result_path = project_root
                .join(".multiverse/tasks")
                .join(&roster_seat.task_id)
                .join("result.md");
            SeatOutcome::Answered {
                status: status.to_string(),
                result_path,
            }
        }
        _ => SeatOutcome::Failed(if councillor.error.is_empty() {
            "MISSING ANSWER".to_string()
        } else {
            councillor.error.clone()
        }),
    }
}

/// `RealEngine::convene`'s per-seat report, built from the councillors a
/// convene actually settled and the roster printed before it started.
/// Every councillor skipped at convene time — not merely one skipped
/// before the roster was ever printed — must appear here with its
/// reason, so a partial run cannot print as full success
/// (`council-skipped-builder.md`, Scout `e9af11` item 1): only accounts
/// present in `roster` were ever printed, so an already-skipped-at-`seat()`
/// -time councillor (never in `roster`) is still dropped, correctly.
fn seat_reports_from(
    councillors: &[council::Councillor],
    roster: &[RosterSeat],
    project_root: &Path,
) -> Vec<SeatReport> {
    let roster_by_account: HashMap<&str, &RosterSeat> =
        roster.iter().map(|s| (s.account.as_str(), s)).collect();
    councillors
        .iter()
        .filter_map(|councillor| {
            roster_by_account
                .get(councillor.seat.account.as_str())
                .copied()
                .map(|roster_seat| (councillor, roster_seat))
        })
        .map(|(councillor, roster_seat)| SeatReport {
            account: roster_seat.account.clone(),
            outcome: councillor_outcome(councillor, roster_seat, project_root),
        })
        .collect()
}

fn to_selector_policy(policy: ConfigFallbackPolicy) -> selector::FallbackPolicy {
    match policy {
        ConfigFallbackPolicy::Degrade => selector::FallbackPolicy::Degrade,
        ConfigFallbackPolicy::DegradeOnce => selector::FallbackPolicy::DegradeOnce,
        ConfigFallbackPolicy::Queue => selector::FallbackPolicy::Queue,
        ConfigFallbackPolicy::Warn => selector::FallbackPolicy::Warn,
        ConfigFallbackPolicy::Shrink => selector::FallbackPolicy::Degrade,
    }
}

/// A stable `<ID>`-shaped token matching Python `dispatch.task_id_for`
/// (`dispatch.py:410-450`) with `role=council`. When `seat` is the
/// councillor's account short, the id is `{date}-council-{seat}-{digest}`
/// and the seat is folded into the hash (`seat_in_id=True`), so N
/// councillors never share a task directory. Empty `seat` keeps the
/// no-suffix shape the selector uses (Python's default `seat=""`).
fn task_id_for(project_root: &Path, question: &str, seat: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project_root.as_os_str().as_encoded_bytes());
    hasher.update([0u8]);
    hasher.update(b"council");
    hasher.update([0u8]);
    hasher.update(question.as_bytes());
    if !seat.is_empty() {
        hasher.update([0u8]);
        hasher.update(seat.as_bytes());
    }
    let digest = hasher.finalize();
    let hex6 = digest[..3]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let today = time::OffsetDateTime::now_utc().date();
    let suffix = if seat.is_empty() {
        String::new()
    } else {
        format!("-{seat}")
    };
    format!(
        "{:04}{:02}{:02}-council{suffix}-{hex6}",
        today.year(),
        u8::from(today.month()),
        today.day()
    )
}

/// Everything [`RealEngine::plan`] and [`RealEngine::convene`] both need,
/// resolved once from a [`Request`] — config through to the council chain's
/// seats. Each call resolves afresh (never shares one `Resolved` across the
/// two), the same "recheck against now, not against then" reasoning
/// `commands::dispatch::RealEngine::dispatch` already documents for itself.
struct Resolved {
    config: Config,
    config_dir: PathBuf,
    project_name: String,
    project_root: PathBuf,
    seats: Vec<selector::Seat>,
    on_exhausted: ConfigFallbackPolicy,
}

/// Delegates every breaker read to the wrapped query and refuses every
/// half-open trial claim — see [`RealEngine::seat`]'s doc for why a
/// council must never actually claim one. `status` is untouched, so the
/// shared gauge-exhaustion fence `commands::dispatch::real_breaker`
/// resolved stays exactly as fenced for council as for an ordinary
/// dispatch; only the write side is cut off.
struct NonClaimingBreaker<'a>(&'a dyn selector::BreakerQuery);

impl selector::BreakerQuery for NonClaimingBreaker<'_> {
    fn status(
        &self,
        pool: &str,
    ) -> Result<selector::BreakerStatus, mv_state::breaker_store::StoreError> {
        self.0.status(pool)
    }

    fn claim_trial(
        &self,
        _pool: &str,
        _task_id: &str,
        _token: Option<&str>,
    ) -> Result<Option<String>, mv_state::breaker_store::StoreError> {
        Ok(None)
    }
}

/// The real [`Engine`]: reads `config.toml`, resolves the project and its
/// `council` chain, and seats/convenes a roster through `mv_engine::
/// council`. See this file's module doc for the scope this does not reach.
pub struct RealEngine;

impl RealEngine {
    fn resolve(&self, request: &Request) -> Result<Resolved, EngineError> {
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
            return Err(EngineError::NeedsConfig(reason));
        }
        // The same gate `commands::dispatch` applies: this project's chains
        // lack its unread roster overrides, so no council is seated on them.
        if let Some(refusal) = config.blocked_project_refusal(&project_name) {
            return Err(EngineError::ProjectResolution(refusal));
        }

        let project = &config.projects[&project_name];
        let chain_names = project.chains.get(&Role::Council).cloned().ok_or_else(|| {
            EngineError::NeedsConfig(format!(
                "no chain configured for role \"Council\" in project {project_name:?}"
            ))
        })?;
        let chain_names = super::dispatch::reorder_chain_by_preference(
            &chain_names,
            &config.accounts,
            &config_dir,
        )
        .map_err(|error| EngineError::Refused(error.to_string()))?;
        // Only ask Herdr when something in this chain is actually capped —
        // the same gate `commands::dispatch`'s own `resolve` uses, so an
        // uncapped council never pays for a listing it has no use for.
        let live_counts =
            any_seat_limited(&config, &config_dir, chain_names.iter().map(String::as_str))?
                .then(|| live_open_counts(&config, &mut runner::ProcessHerdr))
                .transpose()
                .map_err(|error| history_error(&project_name, error))?
                .flatten();
        let seats = limited_seats(
            &config,
            &config_dir,
            &project_name,
            &project_root,
            &chain_names,
            &live_counts,
            // Like dispatch's plan, no listing just for `seat_caps`: the
            // convene-time recheck re-counts them on a live one.
            LaneListing::NotAsked,
        )?;

        let role_settings = config.roles.get(&Role::Council);
        let on_exhausted = role_settings
            .map(|r| r.on_exhausted)
            .unwrap_or(ConfigFallbackPolicy::Degrade);

        Ok(Resolved {
            config,
            config_dir,
            project_name,
            project_root,
            seats,
            on_exhausted,
        })
    }

    /// Seat a council over `resolved`'s chain — `mv_engine::council::plan`
    /// via a fresh [`council::ChainSelector`] bound to `resolved.seats`.
    ///
    /// The breaker is `commands::dispatch`'s own [`super::dispatch::
    /// real_breaker`] (card `20261105-fixer-9d070c`): a real FENCED/
    /// AVAILABLE decision, shared with an ordinary dispatch rather than
    /// this file keeping its own "any entry on file" stand-in — a council
    /// that seated a rate-limited vendor because its own breaker read was
    /// simpler than dispatch's would be exactly the wrong-direction bug
    /// this sharing rules out. Wrapped in [`NonClaimingBreaker`] before it
    /// reaches the selector (critic finding critic-safety.md#1): Python's
    /// own council seats through `AccountSelector(config)` with no
    /// `trial_task_id`, so `select` never calls `breaker.claim_trial` on
    /// its behalf (`accounts.py:1530-1541`) and its convene-time recheck
    /// instead rejects a still-half-open pool outright
    /// (`council.py:434-436`, "half-open pool requires a trial
    /// dispatch"). Nothing downstream of [`Self::seat`]/[`Self::convene`]
    /// here binds or releases a trial, so letting the real claim through
    /// would leave it claimed — and every other dispatch to that pool
    /// refused — for the full half-open trial timeout.
    fn seat(&self, resolved: &Resolved, question: &str) -> Result<council::Council, EngineError> {
        let real_breaker = super::dispatch::real_breaker(&resolved.config_dir);
        let breaker = NonClaimingBreaker(&real_breaker);
        let floors = selector::QuotaFloors {
            reviewer_min_quota_percent: None,
            fleet_min_quota_percent: Some(resolved.config.dispatch_min_quota_percent as f64),
        };
        let policy = to_selector_policy(resolved.on_exhausted);
        let task_id = task_id_for(&resolved.project_root, question, "");
        let mut chain_selector = council::ChainSelector::new(
            &resolved.seats,
            &resolved.project_name,
            Role::Critic.config_key(),
            Role::Nexus.config_key(),
            floors,
            policy,
            &task_id,
            &breaker,
            Instant::now(),
        );
        // Python `cli.py:8822-8823`: this exact call site's own refusal is
        // the only one of council's three `CouncilTooSmallError` sites
        // wrapped in "cannot seat a council: " — the recheck calls below
        // (seat caps, convene-time availability) have no such prefix of
        // their own.
        let planned = council::plan(&mut chain_selector, question.to_string());
        if let Some(error) = chain_selector.admission_error() {
            return Err(EngineError::Refused(error.to_string()));
        }
        let mut seated = planned
            .map_err(|e| EngineError::TooSmallRoster(format!("cannot seat a council: {e}")))?;
        // Card `<this task>` / Python `accounts.py:1546-1549`: each
        // councillor's own `Selection`, not just its chosen `Seat`, is what
        // says whether seating it skipped an earlier chain entry first —
        // `ChainSelector` retains the full selection by account name
        // exactly so this is readable here, after seating, rather than
        // re-derived. `RealDispatchStore::for_seat` reads this to decide
        // `outcome=chain-primary` vs `chain-fallback` on the routing log.
        for councillor in &mut seated.councillors {
            if let Some(selection) = chain_selector.selection(&councillor.seat.account) {
                councillor.is_fallback = selection.is_fallback();
                councillor.reason = super::dispatch::dispatch_reason(
                    selection,
                    Role::Council.display_name(),
                    &resolved.project_name,
                );
            }
        }
        let rechecked = council::recheck_seat_availability(&mut seated, &mut chain_selector);
        if let Some(error) = chain_selector.admission_error() {
            return Err(EngineError::Refused(error.to_string()));
        }
        rechecked.map_err(|e| EngineError::TooSmallRoster(e.to_string()))?;

        // scout2-gaps.md row #30 / Python `council.plan`, which calls
        // `card_from_selection` (`dispatch.py:1677-1684`) once per seated
        // councillor right after `seat()` returns: a project with a
        // backlog item a human answered and nobody closed refuses the
        // whole roster — seat() still succeeded, but no card is ever built
        // for it, so nothing is seated or convened. The check is
        // account-independent (purely a property of `project_root`), so
        // one check here is equivalent to Python's per-seat repeats of the
        // same answer.
        let unclosed =
            engine_dispatch::unclosed_answered_items(&resolved.project_root).map_err(|error| {
                EngineError::Refused(format!("project {:?}: {error}", resolved.project_name))
            })?;
        if !unclosed.is_empty() {
            return Err(EngineError::NeedsConfig(
                engine_dispatch::answered_items_unclosed_message(&resolved.project_name, &unclosed),
            ));
        }

        Ok(seated)
    }
}

/// Fleet capacity inputs for one convene's admission check, built from
/// the same live count `commands::dispatch`'s own admission recheck
/// (`RealDispatchStore::recheck_admission`) enforces and `workers N/CAP`
/// prints: one [`super::dispatch::live_agent_statuses`] reading
/// (`listing`), asked by the admission closure after the availability
/// recheck (or before it when project seat caps need the listing), fed
/// to [`super::dispatch::fleet_capacity_snapshot`] and
/// [`super::dispatch::live_project_open`] (card `20261210-b-7777ca`). This
/// runs only from `convene`'s admission closure, under the fleet lock, so
/// a dry run never reaches it. Card `20261123-b-6a9e97`: it used to take
/// a conservative, no-Herdr-call count first and ask for the listing only
/// when that count already refused (card `20261116-b-8b5b22`'s posture),
/// so a live dispatched-named worker pane no task history accounts for
/// was invisible and convene seated councillors past `max_concurrent` —
/// the same bug card `20261123-b-a80bc1` fixed for dispatch admission. A
/// stranded worker (no recorded result, no status file, no live pane,
/// outside its account's startup grace) still frees its fleet slot on that
/// listing (card `20261117-b-f2b742`); the project ceiling uses the same
/// listing rather than the conservative history count. A failed listing
/// (Herdr unreachable) keeps the conservative count: an unknown never
/// frees a slot.
fn fleet_capacity_inputs(
    council: &council::Council,
    config: &Config,
    project_name: &str,
    project_root: &Path,
    listing: LaneListing<'_>,
) -> Result<engine_dispatch::FleetCapacityInputs, EngineError> {
    let live_statuses = match listing {
        LaneListing::Listed(statuses) => Some(statuses),
        LaneListing::NotAsked | LaneListing::Unknown => None,
    };
    let snapshot = super::dispatch::fleet_capacity_snapshot(config, project_name, live_statuses)
        .map_err(|error| history_error(project_name, error))?;
    let project = &config.projects[project_name];
    Ok(engine_dispatch::FleetCapacityInputs {
        max_concurrent: config.max_concurrent,
        fleet_open: snapshot.occupied.total(),
        project_open: super::dispatch::live_project_open(project_root, config, listing)
            .map_err(|error| history_error(project_name, error))?,
        project_min_slots: project.min_slots,
        project_max_slots: project.max_slots,
        other_floor_gaps: snapshot.other_floor_gaps,
        occupied: snapshot.occupied,
        batch_count: council.councillors.iter().filter(|c| !c.skipped).count() as u32,
    })
}

/// One convene's capacity admission, under the fleet lock (card
/// `20261207-b-25b1e7`), mirroring `commands::dispatch`'s queue split. A
/// fleet-queue project's whole council is checked against the fleet's
/// `max_concurrent` as before. An own-queue project's council is checked
/// against [`engine_dispatch::own_queue_capacity_inputs`] — its own worker
/// lanes against its own `max_lanes`, never the fleet's count — and a
/// refusal there is renamed by [`engine_dispatch::own_queue_error`]. A
/// pinned own-queue project may still seat other vendors, but those
/// foreign seats are borrowed from the fleet, so they must also fit under
/// `max_concurrent`: only the seats on its pinned seat ride its own queue
/// alone.
fn check_council_capacity(
    council: &council::Council,
    config: &Config,
    project_name: &str,
    project_root: &Path,
    listing: LaneListing<'_>,
) -> Result<(), EngineError> {
    let capacity = fleet_capacity_inputs(council, config, project_name, project_root, listing)?;
    let placement = config.placement(project_name);
    let Some(max_lanes) = placement.max_lanes else {
        return council::capacity_or_raise(council, capacity)
            .map_err(|e| EngineError::Refused(e.to_string()));
    };
    let own = engine_dispatch::own_queue_capacity_inputs(
        &capacity,
        super::dispatch::project_worker_lanes(project_root, config, listing)
            .map_err(|error| history_error(project_name, error))?,
        max_lanes,
    );
    council::capacity_or_raise(council, own).map_err(|e| {
        EngineError::Refused(engine_dispatch::own_queue_error(e, project_name).to_string())
    })?;
    let foreign = council
        .councillors
        .iter()
        .filter(|c| {
            !c.skipped && super::dispatch::seat_is_off_pin(config, project_name, &c.seat.account)
        })
        .count() as u32;
    super::dispatch::check_off_pin_fleet_capacity(&capacity, foreign)
        .map_err(|e| EngineError::Refused(e.to_string()))
}

impl Engine for RealEngine {
    fn plan(&self, request: &Request) -> Result<Roster, EngineError> {
        let resolved = self.resolve(request)?;
        let seated = self.seat(&resolved, &request.question)?;
        Ok(Roster {
            seats: roster_seats(&resolved, &seated)?,
        })
    }

    /// Re-resolves and re-seats fresh (never trusts `plan`'s now-possibly-
    /// stale roster — the same reasoning `commands::dispatch::RealEngine::
    /// dispatch` already documents), rebuilds the same roster `plan` would
    /// (so a real run refuses on an unfilled placeholder exactly like its
    /// own dry-run preview would have), then runs `recheck_seat_caps`,
    /// `recheck_seat_availability`, and `capacity_or_raise` under the
    /// same fleet lock as the reservations. Agent starts run after it is released.
    fn convene(&self, request: &Request, _roster: Roster) -> Result<Convened, EngineError> {
        let resolved = self.resolve(request)?;
        let mut seated = self.seat(&resolved, &request.question)?;
        let roster = roster_seats(&resolved, &seated)?;

        let mut stores = Vec::new();
        let mut herdrs = Vec::new();
        for (councillor, roster_seat) in seated
            .councillors
            .iter()
            .filter(|c| !c.skipped)
            .zip(&roster)
        {
            let account = resolved.config.accounts[&councillor.seat.account].clone();
            let reason = councillor.reason.clone();
            stores.push(RealDispatchStore::for_seat(
                resolved.config.clone(),
                resolved.config_dir.clone(),
                resolved.project_name.clone(),
                resolved.project_root.clone(),
                Role::Council,
                account,
                roster_seat.model.clone(),
                roster_seat.task_id.clone(),
                request.question.clone(),
                reason,
                councillor.is_fallback,
            ));
            herdrs.push(runner::ProcessHerdr);
        }

        let current_pane = std::env::var("HERDR_PANE_ID").unwrap_or_default();
        let timing = runner::Timing::for_host();
        let timeout = Duration::from_secs_f64(request.timeout_seconds.max(0.0));

        let real_breaker = super::dispatch::real_breaker(&resolved.config_dir);
        let breaker = NonClaimingBreaker(&real_breaker);
        let floors = selector::QuotaFloors {
            reviewer_min_quota_percent: None,
            fleet_min_quota_percent: Some(resolved.config.dispatch_min_quota_percent as f64),
        };
        let policy = to_selector_policy(resolved.on_exhausted);
        let task_id = task_id_for(&resolved.project_root, &request.question, "");
        let config = &resolved.config;
        let config_dir = &resolved.config_dir;
        let project_name = &resolved.project_name;
        let project_root = &resolved.project_root;
        council::convene_with_store_admission(
            &mut seated,
            stores,
            herdrs,
            &current_pane,
            &timing,
            timeout,
            |council, stores| {
                if let Some(reason) = mv_state::halt::project_halt_refusal(config_dir, project_name)
                {
                    return Err(EngineError::NeedsConfig(reason));
                }

                let active: Vec<String> = council
                    .councillors
                    .iter()
                    .filter(|c| !c.skipped)
                    .map(|c| c.seat.account.clone())
                    .collect();
                let live_counts =
                    any_seat_limited(config, config_dir, active.iter().map(String::as_str))?
                        .then(|| live_open_counts(config, &mut runner::ProcessHerdr))
                        .transpose()
                        .map_err(|error| history_error(project_name, error))?
                        .flatten();
                council::recheck_seat_caps(council, config_dir, live_counts.as_ref()).map_err(
                    |error| match error {
                        council::SeatCapRecheckError::Store(error) => {
                            EngineError::Refused(error.to_string())
                        }
                        council::SeatCapRecheckError::TooSmall(error) => {
                            EngineError::TooSmallRoster(error.to_string())
                        }
                    },
                )?;
                // Card 20261207-b-25b1e7: the availability recheck reads
                // seats limited under this lock, so a `[seats.<seat>]
                // max_lanes` ceiling or this project's `seat_caps` entry
                // filled since seating skips that seat here. An unreadable
                // listing fails closed for a fleet-wide limit, the same
                // posture `recheck_seat_caps` takes for the state cap.
                // Only project seat caps need this listing before the
                // availability recheck. Otherwise refuse below quorum
                // before asking for the capacity listing. Keep a failed
                // early attempt as Some(None), so capacity never retries
                // it or reads it as a listing we never asked for.
                let live_statuses = (!config.placement(project_name).seat_caps.is_empty())
                    .then(super::dispatch::live_agent_statuses);
                let listing = match &live_statuses {
                    None => LaneListing::NotAsked,
                    Some(statuses) => statuses
                        .as_ref()
                        .map_or(LaneListing::Unknown, LaneListing::Listed),
                };
                let mut seats = limited_seats(
                    config,
                    config_dir,
                    project_name,
                    project_root,
                    &active,
                    &live_counts,
                    listing,
                )?;
                if live_counts.is_none() {
                    for seat in &mut seats {
                        if seat.open_count.is_none() {
                            seat.open_count = seat.cap;
                        }
                    }
                }
                let mut chain_selector = council::ChainSelector::new(
                    &seats,
                    project_name,
                    Role::Critic.config_key(),
                    Role::Nexus.config_key(),
                    floors,
                    policy,
                    &task_id,
                    &breaker,
                    Instant::now(),
                );
                let rechecked = council::recheck_seat_availability(council, &mut chain_selector);
                if let Some(error) = chain_selector.admission_error() {
                    return Err(EngineError::Refused(error.to_string()));
                }
                rechecked.map_err(|e| EngineError::TooSmallRoster(e.to_string()))?;
                let live_statuses =
                    live_statuses.unwrap_or_else(super::dispatch::live_agent_statuses);
                // Admission asked: an unusable roster must not free a
                // terminal, unrecorded lane at any of the project limits.
                let listing = live_statuses
                    .as_ref()
                    .map_or(LaneListing::Unknown, LaneListing::Listed);
                check_council_capacity(council, config, project_name, project_root, listing)?;
                for (store, seat) in stores.iter_mut().zip(&roster) {
                    if council
                        .councillors
                        .iter()
                        .any(|c| !c.skipped && c.seat.account == seat.account)
                    {
                        store
                            .settle_own_lane()
                            .map_err(|error| EngineError::Refused(error.to_string()))?;
                    }
                }
                Ok(())
            },
        )?;

        if let Some(reason) = mv_state::halt::project_halt_refusal(config_dir, project_name) {
            return Err(EngineError::NeedsConfig(reason));
        }
        let answered = seated.answered().count();
        let vendors = seated
            .answered()
            .map(|c| c.seat.vendor.as_str())
            .collect::<HashSet<_>>()
            .len();
        let seat_reports = seat_reports_from(&seated.councillors, &roster, &resolved.project_root);
        Ok(Convened {
            answered,
            vendors,
            seats: seat_reports,
        })
    }
}

/// `commands::run`'s `council` match arm: binds the real [`RealEngine`]
/// and writes to stdout.
pub fn run_default(args: &ArgMatches) -> Result<(), Failure> {
    super::dispatch::refuse_start_on_windows("council", args.get_flag("dry-run"))?;
    run(args, &RealEngine, &mut std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn council_seat_caps_refuse_unreadable_project_history() {
        let root = tempfile::tempdir().unwrap();
        let config = crate::commands::load_config_str(&format!(
            "[projects.demo]\npath = {:?}\n[projects.demo.seat_caps]\nseat = 1\n[accounts.seat]\nkind = 'codex'\nshort = 'se'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = '<<PLACEHOLDER: fixture>>'\n", root.path().to_string_lossy()
        ), &root.path().join("config.toml")).unwrap();
        std::fs::create_dir_all(root.path().join(".multiverse/routing.log")).unwrap();
        let error = limited_seats(
            &config,
            root.path(),
            "demo",
            root.path(),
            &["seat".to_string()],
            &None,
            LaneListing::NotAsked,
        )
        .unwrap_err();
        let message = match error {
            EngineError::Refused(message) => message,
            other => panic!("expected Refused, got {other:?}"),
        };
        assert!(
            message.starts_with("project \"demo\": routing history unreadable: "),
            "{message}"
        );
        assert!(message.contains("demo"), "{message}");
    }

    #[test]
    fn council_foreign_history_refusal_names_dispatch_context() {
        let root = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let config = crate::commands::load_config_str(
            &format!(
                "[projects.local]\npath = {:?}\n[projects.shared]\npath = {:?}\n",
                root.path().to_string_lossy(),
                foreign.path().to_string_lossy(),
            ),
            &root.path().join("config.toml"),
        )
        .unwrap();
        let log = crate::commands::canonical(foreign.path())
            .unwrap()
            .join(".multiverse")
            .join("routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let error =
            super::super::dispatch::fleet_capacity_snapshot(&config, "local", None).unwrap_err();
        let EngineError::Refused(message) = history_error("local", error) else {
            panic!("expected history refusal");
        };
        assert!(
            message.starts_with("while dispatching to \"local\": routing history unreadable: "),
            "{message}"
        );
        assert!(message.contains(log.to_str().unwrap()), "{message}");
        assert!(message.contains("project \"shared\":"), "{message}");
    }

    /// Backlog `20261108-b-49556b`: `RealEngine::resolve` (`council.rs`
    /// line ~730) reads `mv_config::load::config_state_dir_from_env`
    /// exactly like `commands::dispatch`'s own `RealEngine::resolve`
    /// (`dispatch.rs` line ~2075, isolated by that file's own
    /// `StateDirEnvGuard` since card `20261108-b-bdd00b`) — but this test
    /// module had no isolation of its own. Confirmed by running
    /// `real_engine_resolve_is_isolated_from_the_ambient_state_dir` below
    /// with this struct's body replaced by a bare `HerdrEnvGuard::
    /// unreachable()` and `$MULTIVERSE_STATE_DIR` pre-set, outside the
    /// test, to a second tempdir standing in for "the live fleet dir":
    /// `resolved.config_dir` came back equal to that stand-in rather than
    /// anything scoped to the test, proving the ambient value wins
    /// outright with no isolation in the way — on a dispatched lane,
    /// `AGENTS.md`'s own env sets that var to the real fleet's state dir,
    /// so a council test built this way would read and could write the
    /// live `breaker-state.json`/`seat-state.json`.
    ///
    /// No *existing* test in this module reaches `resolve()`: every other
    /// `RealEngine.seat(&resolved, ..)` call here builds its own `Resolved`
    /// by hand with a `config_dir` it already owns, bypassing `resolve`
    /// entirely, so only a test that goes through `resolve`/`plan`/
    /// `convene` can hit this path at all.
    ///
    /// `RealEngine::resolve` honors `--config` through
    /// [`Request::config_override`] (card `20261110-b-d73da7`), same as
    /// `commands::dispatch`. Tests that still want the `$MULTIVERSE_CONFIG`
    /// path leave `config_override` unset; this guard clears that var (as
    /// dispatch's does) rather than pre-choosing a value: a test sets its
    /// own afterward, and `Drop` still restores whatever was ambient
    /// before the guard ran, not what the test set.
    struct StateDirEnvGuard {
        _herdr: HerdrEnvGuard,
        dir: tempfile::TempDir,
        previous_state_dir: Option<std::ffi::OsString>,
        previous_plugin_state_dir: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    impl StateDirEnvGuard {
        fn new() -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let dir = tempfile::tempdir().unwrap();
            let previous_state_dir = std::env::var_os("MULTIVERSE_STATE_DIR");
            let previous_plugin_state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR");
            let previous_config = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_STATE_DIR", dir.path());
            std::env::set_var("HERDR_PLUGIN_STATE_DIR", dir.path());
            std::env::remove_var("MULTIVERSE_CONFIG");
            Self {
                _herdr: herdr,
                dir,
                previous_state_dir,
                previous_plugin_state_dir,
                previous_config,
            }
        }

        /// The tempdir this guard pinned `$MULTIVERSE_STATE_DIR`/
        /// `$HERDR_PLUGIN_STATE_DIR` to — exposed so a test can assert a
        /// resolved state dir actually landed under it, rather than
        /// trusting the guard silently.
        fn path(&self) -> &Path {
            self.dir.path()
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

    /// Proof for backlog `20261108-b-49556b`: see `StateDirEnvGuard`'s own
    /// doc for how this was confirmed to fail without it. A valid
    /// one-account `council` chain is enough to reach `resolve`'s
    /// `config_state_dir_from_env` call — seating (which would need a
    /// second distinct vendor) is never exercised here.
    #[test]
    fn real_engine_resolve_is_isolated_from_the_ambient_state_dir() {
        let state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let account_dir = dir.path().join("account");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&account_dir).unwrap();
        let toml = format!(
            "[projects.p]\npath = {:?}\n[projects.p.chains]\ncouncil = [\"claude-a\"]\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = {:?}\npool = \"claude:a\"\n",
            project.display(),
            account_dir.display(),
        );
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, &toml).unwrap();
        std::env::set_var("MULTIVERSE_CONFIG", &config_path);

        let request = Request {
            project_path: project.display().to_string(),
            question: "should we ship?".into(),
            dry_run: true,
            timeout_seconds: 1.0,
            config_override: None,
        };
        let resolved = RealEngine.resolve(&request).unwrap();
        assert!(
            resolved.config_dir.starts_with(state_dir.path()),
            "resolve() must read its state dir through this test's own \
             isolation, not whatever $MULTIVERSE_STATE_DIR already held in \
             this process: got {:?}, expected under {:?}",
            resolved.config_dir,
            state_dir.path()
        );
    }

    /// Two distinct-vendor accounts with filled models/`config_dir`, so
    /// [`RealEngine::plan`] can seat a roster rather than refusing on a
    /// placeholder or a one-vendor chain.
    fn two_vendor_council_toml(
        project: &Path,
        account_dir: &Path,
        left: &str,
        right: &str,
    ) -> String {
        format!(
            "[projects.p]\npath = {project:?}\n[projects.p.chains]\ncouncil = [\"{left}\", \"{right}\"]\n\
             [accounts.{left}]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             model = \"{left}-model\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = '{account_dir}/claude'\npool = \"claude:a\"\n\
             [accounts.{right}]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             model = \"{right}-model\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{account_dir}/codex'\npool = \"codex:b\"\n",
            project = project.display(),
            account_dir = account_dir.display(),
        )
    }

    /// A failed listing must keep a terminal, unrecorded lane occupied at
    /// admission, even though planning deliberately uses status files alone.
    /// Reading the missing convene-time roster as `NotAsked` at either check
    /// admits the corresponding council past its limit instead of refusing.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn council_convene_keeps_terminal_lanes_when_listing_is_unusable() {
        let state_dir = StateDirEnvGuard::new();
        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (name, previous) in self.0.drain(..) {
                    match previous {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
        let _restore = RestoreEnv(
            ["HOME", "HERDR_PLUGIN_CONFIG_DIR", "HERDR_PANE_ID"]
                .into_iter()
                .map(|name| (name, std::env::var_os(name)))
                .collect(),
        );
        let home = state_dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        std::env::remove_var("HERDR_PANE_ID");

        for reply in ["failed", "malformed"] {
            for (limit, placement, expected) in [
                (
                    "seat_caps",
                    "seat_caps = { claude-a = 1 }",
                    "Seat(s) unavailable by convene time: claude-a",
                ),
                (
                    "max_lanes",
                    "queue = 'own'\nmax_lanes = 2",
                    "own queue p 1/2:",
                ),
                (
                    "max_slots",
                    "max_slots = 2",
                    "project already has 1 agent(s) running and its ceiling is 2",
                ),
                (
                    "own_max_slots",
                    "queue = 'own'\nmax_lanes = 10\nmax_slots = 2",
                    "project already has 1 agent(s) running and its ceiling is 2",
                ),
            ] {
                let dir = state_dir.path().join(format!("{reply}-{limit}"));
                let project = dir.join("project");
                let account_dir = dir.join("accounts");
                let config_dir = dir.join("config");
                std::fs::create_dir_all(&config_dir).unwrap();
                std::fs::create_dir_all(account_dir.join("claude")).unwrap();
                std::fs::create_dir_all(account_dir.join("codex")).unwrap();
                std::env::set_var("HERDR_PLUGIN_CONFIG_DIR", &config_dir);
                let task = "20250101-builder-aaaaaa";
                let task_dir = project.join(".multiverse/tasks").join(task);
                std::fs::create_dir_all(&task_dir).unwrap();
                std::fs::write(task_dir.join("status"), "done").unwrap();
                let log = format!(
                    "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject=p\t\
                     role=builder\taccount=claude-a\tpool=claude:a\tagent=p-buil-ca\t\
                     branch=multiverse/{task}\n"
                );
                std::fs::write(project.join(".multiverse/routing.log"), &log).unwrap();
                let toml = two_vendor_council_toml(&project, &account_dir, "claude-a", "codex-b")
                    .replacen("[projects.p]\n", &format!("[projects.p]\n{placement}\n"), 1);
                let config_path = config_dir.join("config.toml");
                std::fs::write(&config_path, format!("max_concurrent = 10\n{toml}")).unwrap();

                let script = dir.join("herdr");
                let list_calls = dir.join("list-calls");
                let other_calls = dir.join("other-calls");
                let answer = if reply == "failed" {
                    "exit 1"
                } else {
                    "printf '%s' '{\"result\": {}}'; exit 0"
                };
                std::fs::write(
                    &script,
                    format!(
                        "#!/bin/sh\nif [ \"$1 $2\" = 'agent list' ]; then\n\
                         printf 'list\\n' >> '{}'\n{answer}\nfi\n\
                         printf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
                        list_calls.display(),
                        other_calls.display(),
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
                std::env::set_var("HERDR_BIN_PATH", &script);

                let request = Request {
                    project_path: project.display().to_string(),
                    question: "should we ship?".into(),
                    dry_run: false,
                    timeout_seconds: 1.0,
                    config_override: Some(config_path.display().to_string()),
                };
                let roster = RealEngine.plan(&request).unwrap();
                assert_eq!(roster.seats.len(), 2, "{reply}, {limit}: plan");
                assert!(!list_calls.exists(), "planning must not ask Herdr");
                let error = RealEngine.convene(&request, roster).unwrap_err();
                let message = match (limit, error) {
                    ("seat_caps", EngineError::TooSmallRoster(message))
                    | (
                        "max_lanes" | "max_slots" | "own_max_slots",
                        EngineError::Refused(message),
                    ) => message,
                    (_, other) => panic!("{reply}, {limit}: unexpected refusal {other:?}"),
                };
                assert!(message.contains(expected), "{reply}, {limit}: {message}");
                assert!(list_calls.exists(), "admission must ask Herdr");
                assert!(!other_calls.exists(), "no councillor may be started");
                assert_eq!(
                    std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap(),
                    log,
                    "admission must refuse before recording any new dispatch"
                );
            }
        }
    }

    #[cfg(unix)]
    struct CouncilTestEnv {
        _state: StateDirEnvGuard,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    #[cfg(unix)]
    impl CouncilTestEnv {
        fn new(root: &Path, reply: &str) -> Self {
            let state = StateDirEnvGuard::new();
            let mut saved = Vec::new();
            for (key, name) in [("HOME", "home"), ("HERDR_PLUGIN_CONFIG_DIR", "config")] {
                saved.push((key, std::env::var_os(key)));
                let dir = root.join(name);
                std::fs::create_dir_all(&dir).unwrap();
                std::env::set_var(key, dir);
            }
            saved.push(("HERDR_PANE_ID", std::env::var_os("HERDR_PANE_ID")));
            std::env::set_var("HERDR_PANE_ID", "w1:p0");
            let script = root.join("herdr");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{reply}\n",
                    root.join("calls").display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::env::set_var("HERDR_BIN_PATH", script);
            Self {
                _state: state,
                saved,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for CouncilTestEnv {
        fn drop(&mut self) {
            for (key, previous) in self.saved.drain(..) {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[cfg(unix)]
    fn admission_request(root: &Path, placement: &str) -> Request {
        let project = root.join("project");
        let accounts = root.join("accounts");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(accounts.join("claude")).unwrap();
        std::fs::create_dir_all(accounts.join("codex")).unwrap();
        let toml = format!(
            "max_concurrent = 20\n{}",
            two_vendor_council_toml(&project, &accounts, "left", "right")
        )
        .replacen(
            "[projects.p.chains]",
            &format!("{placement}\n[projects.p.chains]"),
            1,
        );
        let config = root.join("config.toml");
        std::fs::write(&config, toml).unwrap();
        Request {
            project_path: project.display().to_string(),
            question: "should we ship?".into(),
            dry_run: false,
            timeout_seconds: 0.0,
            config_override: Some(config.display().to_string()),
        }
    }

    /// A missing or unusable listing must not spend the same project lane
    /// twice, whatever its terminal status, until its outcome is recorded.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn council_convene_keeps_terminal_lanes_when_its_listing_fails() {
        for reply in ["exit 1", "printf '%s' '{\"result\":{}}'"] {
            for status in ["done", "blocked", "failed"] {
                for (placement, cause) in [
                    ("queue = \"own\"\nmax_lanes = 2", "own queue"),
                    ("seat_caps = { left = 1 }", "at capacity"),
                    ("max_slots = 2", "ceiling is 2"),
                ] {
                    let dir = mv_core::test_support::private_tempdir();
                    let _env = CouncilTestEnv::new(dir.path(), reply);
                    let request = admission_request(dir.path(), placement);
                    let roster = RealEngine.plan(&request).unwrap();
                    let project = Path::new(&request.project_path);
                    let old = "20261220-builder-aaaaaa";
                    let task_dir = project.join(".multiverse/tasks").join(old);
                    std::fs::create_dir_all(&task_dir).unwrap();
                    std::fs::write(task_dir.join("status"), status).unwrap();
                    let log = format!(
                        "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask={old}\tproject=p\t\
                         role=builder\taccount=left\tagent=old-worker\n"
                    );
                    let log_path = project.join(".multiverse/routing.log");
                    std::fs::write(&log_path, &log).unwrap();

                    let error = RealEngine.convene(&request, roster).unwrap_err();
                    let message = format!("{error:?}");
                    assert!(
                        message.contains(cause),
                        "{placement}, {status}, {reply}: {message}"
                    );
                    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
                    assert!(!calls.contains("pane split"), "{calls}");
                    assert_eq!(std::fs::read_to_string(&log_path).unwrap(), log);

                    // A recorded result releases it even while Herdr is down.
                    std::fs::write(
                        &log_path,
                        format!(
                            "{log}2026-01-01T00:01:00+00:00\tevent=result\ttask={old}\t\
                         status={status}\tstate={status}\trevisions=0\n"
                        ),
                    )
                    .unwrap();
                    let resolved = RealEngine.resolve(&request).unwrap();
                    let seated = RealEngine.seat(&resolved, &request.question).unwrap();
                    let config = &resolved.config;
                    let unknown = LaneListing::Unknown;
                    let capacity =
                        fleet_capacity_inputs(&seated, config, "p", project, unknown).unwrap();
                    assert_eq!(capacity.project_open, 0);
                    let workers =
                        crate::commands::dispatch::project_worker_lanes(project, config, unknown)
                            .unwrap();
                    assert_eq!(workers, 0);
                    let tasks = mv_state::tasks::sweep_tasks_checked(project).unwrap();
                    let by_seat = crate::commands::dispatch::project_seat_lanes(
                        project, config, &tasks, unknown,
                    );
                    assert!(by_seat.is_empty());
                    check_council_capacity(&seated, config, "p", project, unknown).unwrap();
                }
            }
        }
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn council_reconvene_refuses_a_live_original_before_any_seat_is_reserved() {
        let dir = mv_core::test_support::private_tempdir();
        let _env = CouncilTestEnv::new(dir.path(), "printf '%s' '{\"result\":{\"agents\":[{\"name\":\"original\",\"pane_id\":\"w1:p1\",\"agent_status\":\"working\"}]}}'");
        let request = admission_request(dir.path(), "");
        let roster = RealEngine.plan(&request).unwrap();
        let original = &roster.seats[0].task_id;
        let project = Path::new(&request.project_path);
        std::fs::create_dir_all(project.join(".multiverse/tasks").join(original)).unwrap();
        let log = format!(
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask={original}\tproject=p\t\
             role=council\taccount=left\tagent=original\n\
             2026-01-01T00:00:01+00:00\tevent=started\ttask={original}\tpane=w1:p1\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask={original}\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n"
        );
        std::fs::write(project.join(".multiverse/routing.log"), &log).unwrap();

        let error = RealEngine.convene(&request, roster).unwrap_err();
        let message = format!("{error:?}");
        assert!(
            message.contains("still in pane w1:p1") && message.contains("no retry"),
            "{message}"
        );
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            !calls.contains("pane split") && !calls.contains("pane close"),
            "{calls}"
        );
        assert_eq!(
            std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap(),
            log
        );
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn council_reconvene_closes_a_dead_original_first_and_records_why_it_retries() {
        let dir = mv_core::test_support::private_tempdir();
        let _env = CouncilTestEnv::new(dir.path(), "printf '%s' '{\"result\":{\"agents\":[]}}'");
        let request = admission_request(dir.path(), "");
        let roster = RealEngine.plan(&request).unwrap();
        let original = roster.seats[0].task_id.clone();
        let project = Path::new(&request.project_path);
        std::fs::create_dir_all(project.join(".multiverse/tasks").join(&original)).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            format!(
                "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask={original}\tproject=p\t\
             role=council\taccount=left\tagent=original\n\
             2026-01-01T00:01:00+00:00\tevent=result\ttask={original}\tstatus=failed\t\
             state=failed-to-start\trevisions=0\tpane=w1:p1\treason=never-started\n"
            ),
        )
        .unwrap();
        let closed = dir.path().join("closed");
        std::fs::write(dir.path().join("herdr"), format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\ncase \"$1 $2\" in\n\
             'agent list') printf '%s' '{{\"result\":{{\"agents\":[]}}}}' ;;\n\
             'pane list') if [ -f '{closed}' ]; then printf '%s' '{{\"result\":{{\"panes\":[]}}}}'; \
             else printf '%s' '{{\"result\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"label\":\"council {original}\"}}]}}}}'; fi ;;\n\
             'pane close') : > '{closed}'; printf '%s' '{{\"result\":{{}}}}' ;;\n\
             *) printf '%s' '{{\"result\":{{}}}}' ;;\nesac\n",
            calls = dir.path().join("calls").display(), closed = closed.display(),
        )).unwrap();

        let convened = RealEngine.convene(&request, roster).unwrap();
        assert_eq!(convened.answered, 0, "the fake refuses new pane creation");
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let close = calls.find("pane close w1:p1").expect("closed predecessor");
        let split = calls.find("pane split").expect("tried the new reservation");
        assert!(close < split, "{calls}");
        assert!(closed.exists());
        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        let retry = log
            .lines()
            .find(|line| line.contains(&format!("\tevent=dispatch\ttask={original}-2\t")))
            .unwrap();
        assert!(
            retry.contains(&format!("\tretry_of={original}\t")),
            "{retry}"
        );
        assert!(
            retry.contains("retry_reason=") && retry.contains("was closed first"),
            "{retry}"
        );
    }

    /// Card `20261110-b-d73da7`: `load_config` used to call
    /// `resolve_config_path_from_env(None)`, so `--config` was parsed
    /// (global in `args.rs`) and then ignored. Revert-check: if
    /// `Request::config_override` is dropped or `load_config` goes back
    /// to `None`, this seats the `$MULTIVERSE_CONFIG` roster (`env-claude`,
    /// `env-codex`) instead of the `--config` roster (`flag-claude`,
    /// `flag-codex`).
    #[test]
    fn real_engine_honors_config_over_multiverse_config() {
        let _state_dir = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let account_dir = dir.path().join("account");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(account_dir.join("claude")).unwrap();
        std::fs::create_dir_all(account_dir.join("codex")).unwrap();

        let flag_path = dir.path().join("flag.toml");
        std::fs::write(
            &flag_path,
            two_vendor_council_toml(&project, &account_dir, "flag-claude", "flag-codex"),
        )
        .unwrap();
        let env_path = dir.path().join("env.toml");
        std::fs::write(
            &env_path,
            two_vendor_council_toml(&project, &account_dir, "env-claude", "env-codex"),
        )
        .unwrap();
        std::env::set_var("MULTIVERSE_CONFIG", &env_path);

        let flagged = matches(&[
            "council",
            project.to_str().unwrap(),
            "should we ship?",
            "--dry-run",
            "--config",
            flag_path.to_str().unwrap(),
        ]);
        let flagged_roster = RealEngine.plan(&request_from(&flagged)).unwrap();
        let flagged_accounts: Vec<&str> = flagged_roster
            .seats
            .iter()
            .map(|seat| seat.account.as_str())
            .collect();
        assert_eq!(
            flagged_accounts,
            ["flag-claude", "flag-codex"],
            "council --config must seat that file's roster, not $MULTIVERSE_CONFIG's"
        );

        let from_env = matches(&[
            "council",
            project.to_str().unwrap(),
            "should we ship?",
            "--dry-run",
        ]);
        let env_roster = RealEngine.plan(&request_from(&from_env)).unwrap();
        let env_accounts: Vec<&str> = env_roster
            .seats
            .iter()
            .map(|seat| seat.account.as_str())
            .collect();
        assert_eq!(
            env_accounts,
            ["env-claude", "env-codex"],
            "without --config, council must keep using $MULTIVERSE_CONFIG"
        );
    }

    struct Fake {
        plan: Result<Roster, EngineError>,
        convene: Result<Convened, EngineError>,
    }

    impl Engine for Fake {
        fn plan(&self, _request: &Request) -> Result<Roster, EngineError> {
            self.plan.clone()
        }

        fn convene(&self, _request: &Request, _roster: Roster) -> Result<Convened, EngineError> {
            self.convene.clone()
        }
    }

    fn roster_seat(account: &str, vendor: &str) -> RosterSeat {
        RosterSeat {
            account: account.into(),
            vendor: vendor.into(),
            model: format!("{account}-model"),
            task_id: format!("20261105-council-{account}"),
        }
    }

    fn roster() -> Roster {
        Roster {
            seats: vec![
                roster_seat("claude", "claude"),
                roster_seat("codex", "chatgpt"),
                roster_seat("grok", "grok"),
            ],
        }
    }

    fn roster_lines() -> String {
        [
            "  claude (claude) model=claude-model task=20261105-council-claude",
            "  codex (chatgpt) model=codex-model task=20261105-council-codex",
            "  grok (grok) model=grok-model task=20261105-council-grok",
        ]
        .iter()
        .map(|line| format!("{line}\n"))
        .collect()
    }

    fn matches(argv: &[&str]) -> clap::ArgMatches {
        let m = crate::args::command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .unwrap();
        m.subcommand_matches("council").unwrap().clone()
    }

    /// Fails if Windows gets as far as the config, a seat or a ticket.
    #[cfg(windows)]
    #[test]
    fn windows_refuses_to_start_an_agent() {
        let error = run_default(&matches(&["council", ".", "Which one?", "--yes"])).unwrap_err();
        assert_eq!(error.code(), 1);
        assert_eq!(
            error.to_string(),
            "council: starting an agent is not supported on Windows yet"
        );
    }

    #[test]
    fn request_from_captures_question_and_timeout() {
        let args = matches(&["council", "proj", "what now", "--yes", "--timeout", "60"]);
        let request = request_from(&args);
        assert_eq!(request.project_path, "proj");
        assert_eq!(request.question, "what now");
        assert_eq!(request.timeout_seconds, 60.0);
        assert!(!request.dry_run);
        assert_eq!(request.config_override, None);
    }

    struct PanicEngine;

    impl Engine for PanicEngine {
        fn plan(&self, _request: &Request) -> Result<Roster, EngineError> {
            panic!("empty question must not reach plan");
        }

        fn convene(&self, _request: &Request, _roster: Roster) -> Result<Convened, EngineError> {
            panic!("empty question must not reach convene");
        }
    }

    fn assert_empty_question_usage(args: &clap::ArgMatches) {
        let mut out = Vec::new();
        let error = run(args, &PanicEngine, &mut out).unwrap_err();
        assert!(matches!(error, Failure::Reported(UNKNOWN)), "{error:?}");
        assert_eq!(error.code(), 2);
        assert!(out.is_empty(), "usage refusal must not print to stdout");
        assert_eq!(
            EMPTY_QUESTION,
            "council: the question is empty; nothing was convened"
        );
    }

    #[test]
    fn an_empty_question_is_a_usage_error_and_never_reaches_the_engine() {
        assert_empty_question_usage(&matches(&["council", "proj", "", "--yes"]));
    }

    #[test]
    fn a_whitespace_only_question_is_a_usage_error_and_never_reaches_the_engine() {
        assert_empty_question_usage(&matches(&["council", "proj", "  \n\t", "--yes"]));
    }

    #[test]
    fn request_from_defaults_the_timeout_to_900() {
        let args = matches(&["council", "proj", "question", "--yes"]);
        assert_eq!(request_from(&args).timeout_seconds, 900.0);
    }

    #[test]
    fn request_from_captures_the_global_config_flag() {
        let args = matches(&[
            "council",
            "proj",
            "question",
            "--yes",
            "--config",
            "/tmp/council-alt.toml",
        ]);
        assert_eq!(
            request_from(&args).config_override.as_deref(),
            Some("/tmp/council-alt.toml")
        );
    }

    #[test]
    fn dry_run_prints_the_roster_and_never_convenes() {
        let fake = Fake {
            plan: Ok(roster()),
            convene: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["council", "proj", "question", "--dry-run"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}Would ask 3 councillors: claude, codex, grok.\n",
                roster_lines()
            )
        );
    }

    #[test]
    fn a_quorate_council_prints_the_tally_and_synthesizes_nothing() {
        let fake = Fake {
            plan: Ok(roster()),
            convene: Ok(Convened {
                answered: 3,
                vendors: 3,
                seats: vec![
                    SeatReport {
                        account: "claude".into(),
                        outcome: SeatOutcome::Answered {
                            status: "done".into(),
                            result_path: PathBuf::from(
                                "/proj/.multiverse/tasks/t-claude/result.md",
                            ),
                        },
                    },
                    SeatReport {
                        account: "codex".into(),
                        outcome: SeatOutcome::Answered {
                            status: "blocked".into(),
                            result_path: PathBuf::from("/proj/.multiverse/tasks/t-codex/result.md"),
                        },
                    },
                    SeatReport {
                        account: "grok".into(),
                        outcome: SeatOutcome::Failed("timed out".into()),
                    },
                ],
            }),
        };
        let args = matches(&["council", "proj", "question", "--yes"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}  claude: status done /proj/.multiverse/tasks/t-claude/result.md\n\
                 \x20 codex: status blocked /proj/.multiverse/tasks/t-codex/result.md\n\
                 \x20 FAILED — grok: timed out\n\
                 3 councillors answered across 3 vendors. Nothing was synthesized.\n",
                roster_lines()
            )
        );
    }

    #[test]
    fn below_quorum_refuses_and_exits_one() {
        let fake = Fake {
            plan: Ok(roster()),
            convene: Ok(Convened {
                answered: 1,
                vendors: 1,
                seats: vec![SeatReport {
                    account: "claude".into(),
                    outcome: SeatOutcome::Answered {
                        status: "done".into(),
                        result_path: PathBuf::from("/proj/.multiverse/tasks/t-claude/result.md"),
                    },
                }],
            }),
        };
        let args = matches(&["council", "proj", "question", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(
            error.to_string(),
            "That is not a council — read the results as individual opinions."
        );
        assert_eq!(error.code(), 1);
        // The roster and per-seat lines still print — only the final tally
        // line is replaced by the refusal.
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}  claude: status done /proj/.multiverse/tasks/t-claude/result.md\n",
                roster_lines()
            )
        );
    }

    /// `council-skipped-builder.md` (Scout `e9af11` item 1): a seat the
    /// convene-time recheck newly skips must still be printed, with its
    /// reason. The remaining seats are still quorate, so the council
    /// proceeds, as it does for a seat skipped while seating.
    #[test]
    fn a_seat_skipped_at_convene_time_is_reported_and_a_quorate_council_proceeds() {
        let fake = Fake {
            plan: Ok(roster()),
            convene: Ok(Convened {
                answered: 2,
                vendors: 2,
                seats: vec![
                    SeatReport {
                        account: "claude".into(),
                        outcome: SeatOutcome::Answered {
                            status: "done".into(),
                            result_path: PathBuf::from(
                                "/proj/.multiverse/tasks/t-claude/result.md",
                            ),
                        },
                    },
                    SeatReport {
                        account: "codex".into(),
                        outcome: SeatOutcome::Answered {
                            status: "done".into(),
                            result_path: PathBuf::from("/proj/.multiverse/tasks/t-codex/result.md"),
                        },
                    },
                    SeatReport {
                        account: "grok".into(),
                        outcome: SeatOutcome::Skipped(
                            "SKIPPED at convene time: at its open-agent cap (1/1 open)".into(),
                        ),
                    },
                ],
            }),
        };
        let args = matches(&["council", "proj", "question", "--yes"]);
        let mut out = Vec::new();
        run(&args, &fake, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}  claude: status done /proj/.multiverse/tasks/t-claude/result.md\n\
                 \x20 codex: status done /proj/.multiverse/tasks/t-codex/result.md\n\
                 \x20 grok: SKIPPED at convene time: at its open-agent cap (1/1 open)\n\
                 2 councillors answered across 2 vendors. Nothing was synthesized.\n",
                roster_lines()
            )
        );
    }

    #[test]
    fn a_too_small_roster_needs_configuration_not_a_refusal() {
        let fake = Fake {
            plan: Err(EngineError::TooSmallRoster(
                "only one vendor eligible".into(),
            )),
            convene: Err(EngineError::Refused("must not be called".into())),
        };
        let args = matches(&["council", "proj", "question", "--yes"]);
        let mut out = Vec::new();
        let error = run(&args, &fake, &mut out).unwrap_err();
        assert_eq!(error.code(), 3);
    }

    #[test]
    fn real_engine_refuses_a_project_path_that_does_not_resolve() {
        let args = matches(&["council", "/no/such/path", "question", "--dry-run"]);
        let error = run(&args, &RealEngine, &mut Vec::new()).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(error.to_string().contains("/no/such/path"), "{error}");
        assert!(!error.to_string().contains("not implemented"));
    }

    #[test]
    fn council_breaker_store_errors_refuse_with_exit_one() {
        let _guard = HerdrEnvGuard::unreachable();
        for directory in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::commands::canonical(dir.path()).unwrap();
            let config = crate::commands::load_config_str(
                r#"[accounts.claude-a]
kind = "claude"
short = "ca"
command = "wrap"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: a>>"
pool = "claude:a"
[accounts.codex-b]
kind = "codex"
short = "cb"
command = "wrap"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: b>>"
pool = "codex:b"
"#,
                &root.join("config.toml"),
            )
            .unwrap();
            let resolved = Resolved {
                seats: vec![
                    seat_from_account(&config.accounts["claude-a"], &root, &None, None).unwrap(),
                    seat_from_account(&config.accounts["codex-b"], &root, &None, None).unwrap(),
                ],
                config,
                config_dir: root.clone(),
                project_name: "p".into(),
                project_root: root.clone(),
                on_exhausted: ConfigFallbackPolicy::Degrade,
            };
            let path = mv_state::breaker_store::store_path(&root);
            if directory {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, b"{not json").unwrap();
            }
            let failure = to_failure(RealEngine.seat(&resolved, "should we ship?").unwrap_err());
            assert_eq!(failure.code(), 1);
            assert!(
                failure.to_string().contains(&path.display().to_string()),
                "{failure}"
            );
            assert!(failure.to_string().contains("aside to reset"), "{failure}");
        }
    }

    /// `RealEngine::seat` directly, bypassing `resolve`'s
    /// `--config`/`$MULTIVERSE_CONFIG` `load_config` (real config
    /// resolution is covered by
    /// `real_engine_honors_config_over_multiverse_config` below and
    /// `conformance/scenarios/council-refusal-without-yes.json`): two
    /// accounts sharing one vendor (`pool = "claude:*"` derives
    /// `vendor = "claude"` for both, `mv_config::load`'s own default) can
    /// seat at most one councillor, below `council::MINIMUM_COUNCILLORS`.
    #[test]
    fn real_engine_needs_two_distinct_vendors_to_seat() {
        let toml = "\
[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"<<PLACEHOLDER: a>>\"\npool = \"claude:a\"\n\
[accounts.claude-b]\nkind = \"claude\"\nshort = \"cb\"\ncommand = \"wrap\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"<<PLACEHOLDER: b>>\"\npool = \"claude:b\"\n";
        let dir = tempfile::tempdir().unwrap();
        let config =
            crate::commands::load_config_str(toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["claude-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };

        let message = match RealEngine.seat(&resolved, "should we ship?").unwrap_err() {
            EngineError::TooSmallRoster(message) => message,
            other => panic!("expected TooSmallRoster, got {other:?}"),
        };
        assert!(message.contains("at least 2 distinct vendors"), "{message}");
    }

    /// Card `20261105-fixer-9d070c`: before this task, `seat`'s own
    /// `RealBreaker` only ever read `breaker-state.json` — a pool with *no*
    /// breaker entry at all read as `CLOSED` (available) no matter what its
    /// usage gauge said, because `mv_engine::breaker::trip_from_gauge`'s
    /// "a fresh exhausted gauge reading can open a pool with no prior trip"
    /// step only runs inside the shared `mv_engine::breaker::StoreBreakerQuery`
    /// this task wires `seat` up to. Two distinct-vendor accounts, one
    /// gauge-exhausted and never breaker-tripped: the old reading would
    /// have happily seated it, handing council work to a rate-limited seat;
    /// the shared breaker must fence it on the gauge alone and shrink below
    /// `council::MINIMUM_COUNCILLORS`.
    fn assert_gauge_exhausted_pool_admission(age: time::Duration, should_fence: bool) {
        let toml = "\
[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"<<PLACEHOLDER: a>>\"\npool = \"claude:a\"\n\
[accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"<<PLACEHOLDER: b>>\"\npool = \"codex:b\"\n";
        let dir = tempfile::tempdir().unwrap();
        let config =
            crate::commands::load_config_str(toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();

        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "claude:a".to_string(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(0.0),
                observed_at: Some(mv_core::time::format_seconds_utc(
                    time::OffsetDateTime::now_utc() - age,
                )),
                ..Default::default()
            },
        );
        mv_state::gauge::save(config_dir.path(), &gauges).unwrap();

        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };

        assert!(mv_state::breaker_store::load(config_dir.path())
            .unwrap()
            .is_empty());
        let result = RealEngine.seat(&resolved, "should we ship?");
        if should_fence {
            let message = match result.unwrap_err() {
                EngineError::TooSmallRoster(message) => message,
                other => panic!("expected TooSmallRoster, got {other:?}"),
            };
            assert!(message.contains("at least 2 distinct vendors"), "{message}");
        } else {
            result.expect("an old exhausted reading must not fence either councillor");
        }
        assert!(mv_state::breaker_store::load(config_dir.path())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn seat_fences_a_gauge_exhausted_pool_with_no_breaker_entry_at_all() {
        assert_gauge_exhausted_pool_admission(time::Duration::minutes(5), true);
    }

    // Revert: bypass stale-gauge rejection in both the stored-entry parser
    // and the shared breaker decision, and council loses its second vendor.
    #[test]
    fn seat_ignores_an_old_zero_reading_with_no_breaker_entry_at_all() {
        assert_gauge_exhausted_pool_admission(time::Duration::hours(7), false);
    }

    /// Critic finding critic-safety.md#1: before this task, `seat`'s shared
    /// `real_breaker` would `claim_trial` for real on a half-open pool,
    /// mint `trial_task_id`/`trial_token` into `breaker-state.json`, and
    /// then never release it — council has no `--into` dispatch to bind or
    /// release the claim through. Two distinct-vendor accounts, one with a
    /// manually-tripped, now-half-open pool: the seat must be skipped (too
    /// small, since only one vendor is left) and `breaker-state.json` must
    /// come back with no trial claimed at all, matching Python's own
    /// council — which never passes a `trial_task_id` to its selector in
    /// the first place (`council.py` constructs `AccountSelector(config)`
    /// with none) — rather than racing a real dispatch for the slot.
    #[test]
    fn seat_never_claims_a_half_open_pools_trial() {
        let toml = "\
[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"<<PLACEHOLDER: a>>\"\npool = \"claude:a\"\n\
[accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"<<PLACEHOLDER: b>>\"\npool = \"codex:b\"\n";
        let dir = tempfile::tempdir().unwrap();
        let config =
            crate::commands::load_config_str(toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();

        let now = time::OffsetDateTime::now_utc();
        mv_engine::breaker::trip(
            config_dir.path(),
            "claude:a",
            now,
            mv_engine::breaker::TripRequest {
                vendor: "claude",
                kind: mv_engine::breaker::BreakerKind::Rolling,
                rule: "manual fence",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: true,
                reset_at: None,
            },
        )
        .unwrap();
        // Force the manual fence's reset into the past so the pool reads
        // half-open under the real clock `seat` uses.
        mv_state::breaker_store::with_locked(config_dir.path(), |map| {
            map.get_mut("claude:a").unwrap().reset_at = Some(mv_core::time::format_seconds_utc(
                now - time::Duration::minutes(1),
            ));
        })
        .unwrap();

        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };

        let message = match RealEngine.seat(&resolved, "should we ship?").unwrap_err() {
            EngineError::TooSmallRoster(message) => message,
            other => panic!("expected TooSmallRoster, got {other:?}"),
        };
        assert!(message.contains("at least 2 distinct vendors"), "{message}");

        let map = mv_state::breaker_store::load(config_dir.path()).unwrap();
        let entry = map.get("claude:a").expect("entry still on file");
        assert!(
            entry.trial_task_id.is_none() && entry.trial_token.is_none(),
            "council must never claim a half-open trial: {entry:?}"
        );
    }

    /// Scout2 gap #24: before this fix, `seat_from_account` hard-coded
    /// `open_count: None` for every seat, which `selector::availability`
    /// reads as at-capacity for any *capped* seat — so a capped seat with
    /// real room was always skipped. Live counts are keyed by account
    /// **name** (Python `council.py:508`), so a map entry for `claude-a`
    /// must produce `open_count: Some(1)`, not `None`.
    #[test]
    fn seat_from_account_reads_a_capped_seats_live_open_count_instead_of_hard_coding_none() {
        let dir = tempfile::tempdir().unwrap();
        let toml = "[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
            config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"<<PLACEHOLDER: a>>\"\npool = \"claude:a\"\n";
        let config =
            crate::commands::load_config_str(toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        mv_state::seatstate_store::save(
            config_dir.path(),
            &mv_state::seatstate_store::SeatMap::from([(
                "claude-a".to_string(),
                mv_state::seatstate_store::SeatEntry {
                    cap: Some(2),
                    ..Default::default()
                },
            )]),
        )
        .unwrap();

        let mut live_counts = HashMap::new();
        live_counts.insert("claude-a".to_string(), 1u32);
        let seat = seat_from_account(
            &config.accounts["claude-a"],
            config_dir.path(),
            &Some(live_counts),
            None,
        )
        .unwrap();
        assert_eq!(seat.cap, Some(2));
        assert_eq!(
            seat.open_count,
            Some(1),
            "a capped seat must read its live open count, not a hard-coded None"
        );

        // An uncapped seat never consults the live counts at all — matching
        // `commands::dispatch`'s own `seat_from_account`.
        let uncapped =
            seat_from_account(&config.accounts["claude-a"], dir.path(), &None, None).unwrap();
        assert_eq!(uncapped.cap, None);
        assert_eq!(uncapped.open_count, None);
    }

    /// Critic-grok3 row 2: `live_open_counts` follows Python's
    /// `open_agent_counts` (`accounts.py:623, 686-708`) and
    /// `recheck_seat_caps` (`council.py:508`). Only `working`/`blocked`
    /// count as open; the account comes from the dispatch record, never
    /// the last `-` segment of the agent name; keys are account names.
    #[test]
    fn live_open_counts_attributes_by_dispatch_record_not_name_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-council-aaaaaa\tproject=p\trole=council\taccount=claude-a\tpool=p\toutcome=chain-primary\treason=\tagent=proj-coun-ca-2\tbranch=main\n\
             2020-01-01T00:00:01+00:00\tevent=dispatch\ttask=20250101-council-bbbbbb\tproject=p\trole=council\taccount=claude-a\tpool=p\toutcome=chain-primary\treason=\tagent=proj-coun-ca\tbranch=main\n\
             2020-01-01T00:00:02+00:00\tevent=dispatch\ttask=20250101-council-cccccc\tproject=p\trole=council\taccount=codex-b\tpool=p\toutcome=chain-primary\treason=\tagent=proj-coun-cb\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = {:?}\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = '{}/ca'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/cb'\npool = \"codex:b\"\n",
            project.display(),
            dir.path().display(),
            dir.path().display(),
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        struct FakeList;
        impl runner::Herdr for FakeList {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Ok(mv_engine::mv_herdr::envelope::CommandResult {
                    argv: vec!["herdr".into()],
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": {
                            "agents": [
                                // Collision suffix: last segment is "2", not "ca".
                                {"pane_id": "w1:p1", "name": "proj-coun-ca-2", "agent_status": "working"},
                                // Same account, unknown — must not count.
                                {"pane_id": "w1:p2", "name": "proj-coun-ca", "agent_status": "unknown"},
                                // Name ends in a real short, but this lane never dispatched it.
                                {"pane_id": "w1:p3", "name": "a-human-pane-ca", "agent_status": "working"},
                                {"pane_id": "w1:p4", "name": "proj-coun-cb", "agent_status": "blocked"},
                                {"pane_id": "w1:p5", "name": "proj-coun-cb-idle", "agent_status": "idle"},
                            ]
                        }
                    })),
                    protocol_error: None,
                })
            }
        }

        let counts = live_open_counts(&config, &mut FakeList)
            .unwrap()
            .expect("a successful reply must be Some");
        assert_eq!(
            counts.get("claude-a").copied(),
            Some(1),
            "collision-suffix working pane counts against the dispatch record's account name"
        );
        assert_eq!(
            counts.get("codex-b").copied(),
            Some(1),
            "blocked pane counts against its dispatch record's account name"
        );
        assert_eq!(counts.get("ca"), None, "must not key by short code");
        assert_eq!(
            counts.get("2"),
            None,
            "must not bucket by the last name segment of a collision-suffix agent"
        );
        assert_eq!(counts.get("cb"), None, "must not key by short code");
    }

    /// Python `open_agent_counts` (`accounts.py:798-804`): when the
    /// dispatch record's `account=` is no longer a config key (the seat
    /// was renamed), recover it from the agent name's trailing short via
    /// `account_by_short`. Council keys by account **name**, so a live
    /// pane recorded under `old-seat` must still count against `new-seat`.
    #[test]
    fn live_open_counts_recovers_a_renamed_account_from_the_agent_name_short() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-council-aaaaaa\tproject=p\trole=builder\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=proj-buil-ca\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = {:?}\n\
             [accounts.new-seat]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = '{}/ca'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/cb'\npool = \"codex:b\"\n\
             [accounts.grok-c]\nkind = \"grok\"\nshort = \"gc\"\ncommand = \"wrap\"\n\
             config_dir_var = \"GROK_HOME\"\nconfig_dir = '{}/gc'\npool = \"grok:c\"\n",
            project.display(),
            dir.path().display(),
            dir.path().display(),
            dir.path().display(),
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        struct FakeList;
        impl runner::Herdr for FakeList {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Ok(mv_engine::mv_herdr::envelope::CommandResult {
                    argv: vec!["herdr".into()],
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": {
                            "agents": [
                                {"pane_id": "w1:p6", "name": "proj-buil-ca", "agent_status": "working"},
                            ]
                        }
                    })),
                    protocol_error: None,
                })
            }
        }

        let counts = live_open_counts(&config, &mut FakeList)
            .unwrap()
            .expect("a successful reply must be Some");
        assert_eq!(
            counts.get("new-seat").copied(),
            Some(1),
            "a task recorded under a since-renamed account name must still count via the agent-name short"
        );
        assert_eq!(
            counts.get("old-seat"),
            None,
            "the historical account name is gone from config and is not a count key"
        );
        assert_eq!(counts.get("ca"), None, "must not key by short code");

        let config_dir = tempfile::tempdir().unwrap();
        mv_state::seatstate_store::save(
            config_dir.path(),
            &mv_state::seatstate_store::SeatMap::from([(
                "new-seat".to_string(),
                mv_state::seatstate_store::SeatEntry {
                    cap: Some(1),
                    ..Default::default()
                },
            )]),
        )
        .unwrap();
        let mut seated = council::Council {
            question: "q".into(),
            councillors: vec![
                council::Councillor {
                    seat: council::Seat {
                        vendor: "claude".into(),
                        account: "new-seat".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
                council::Councillor {
                    seat: council::Seat {
                        vendor: "chatgpt".into(),
                        account: "codex-b".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
                council::Councillor {
                    seat: council::Seat {
                        vendor: "grok".into(),
                        account: "grok-c".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
            ],
        };
        council::recheck_seat_caps(&mut seated, config_dir.path(), Some(&counts)).unwrap();
        assert!(
            seated.councillors[0].skipped,
            "cap-1 new-seat with a live renamed-account pane must be skipped"
        );
        assert!(!seated.councillors[1].skipped);
        assert!(!seated.councillors[2].skipped);

        // Instance suffix (`-2`) is stripped before the short is read.
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-council-aaaaaa\tproject=p\trole=builder\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=proj-buil-ca-2\tbranch=main\n",
        )
        .unwrap();
        struct FakeSuffixed;
        impl runner::Herdr for FakeSuffixed {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Ok(mv_engine::mv_herdr::envelope::CommandResult {
                    argv: vec!["herdr".into()],
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": {
                            "agents": [
                                {"pane_id": "w1:p7", "name": "proj-buil-ca-2", "agent_status": "working"},
                            ]
                        }
                    })),
                    protocol_error: None,
                })
            }
        }
        let counts = live_open_counts(&config, &mut FakeSuffixed)
            .unwrap()
            .expect("listing ok");
        assert_eq!(
            counts.get("new-seat").copied(),
            Some(1),
            "the instance suffix is not the short; strip it first"
        );

        // A trailing token that is not a configured short still contributes
        // nothing — the fallback is a lookup, not a guess.
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-council-aaaaaa\tproject=p\trole=builder\taccount=old-seat\tpool=p\toutcome=chain-primary\treason=\tagent=proj-buil-zz\tbranch=main\n",
        )
        .unwrap();
        struct FakeUnknown;
        impl runner::Herdr for FakeUnknown {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Ok(mv_engine::mv_herdr::envelope::CommandResult {
                    argv: vec!["herdr".into()],
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": {
                            "agents": [
                                {"pane_id": "w1:p8", "name": "proj-buil-zz", "agent_status": "working"},
                            ]
                        }
                    })),
                    protocol_error: None,
                })
            }
        }
        let counts = live_open_counts(&config, &mut FakeUnknown)
            .unwrap()
            .expect("listing ok");
        assert_eq!(
            counts.get("new-seat"),
            None,
            "an unknown name-suffix must not be attributed to a live seat"
        );
    }

    #[test]
    fn live_open_counts_is_none_when_herdr_cannot_be_asked() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::commands::load_config_str("", &dir.path().join("config.toml")).unwrap();
        struct FakeFails;
        impl runner::Herdr for FakeFails {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Err(mv_engine::runner::RunnerError::Refused("down".into()))
            }
        }
        assert!(live_open_counts(&config, &mut FakeFails).unwrap().is_none());
    }

    /// Critic-grok3 row 5: `recheck_seat_caps` looks up account **name**.
    /// Wiring it to CLI `live_open_counts` (now also account-name keyed)
    /// must skip a cap-1 seat whose collision-suffix pane is live.
    #[test]
    fn recheck_seat_caps_consumes_live_open_counts_account_name_keys() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-council-aaaaaa\tproject=p\trole=council\taccount=claude-a\tpool=p\toutcome=chain-primary\treason=\tagent=proj-coun-ca-2\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = {:?}\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = '{}/ca'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/cb'\npool = \"codex:b\"\n\
             [accounts.grok-c]\nkind = \"grok\"\nshort = \"gc\"\ncommand = \"wrap\"\n\
             config_dir_var = \"GROK_HOME\"\nconfig_dir = '{}/gc'\npool = \"grok:c\"\n",
            project.display(),
            dir.path().display(),
            dir.path().display(),
            dir.path().display(),
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        mv_state::seatstate_store::save(
            config_dir.path(),
            &mv_state::seatstate_store::SeatMap::from([(
                "claude-a".to_string(),
                mv_state::seatstate_store::SeatEntry {
                    cap: Some(1),
                    ..Default::default()
                },
            )]),
        )
        .unwrap();

        struct FakeList;
        impl runner::Herdr for FakeList {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Ok(mv_engine::mv_herdr::envelope::CommandResult {
                    argv: vec!["herdr".into()],
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": {
                            "agents": [
                                {"pane_id": "w1:p9", "name": "proj-coun-ca-2", "agent_status": "working"},
                            ]
                        }
                    })),
                    protocol_error: None,
                })
            }
        }

        let counts = live_open_counts(&config, &mut FakeList)
            .unwrap()
            .expect("listing ok");
        let mut seated = council::Council {
            question: "q".into(),
            councillors: vec![
                council::Councillor {
                    seat: council::Seat {
                        vendor: "claude".into(),
                        account: "claude-a".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
                council::Councillor {
                    seat: council::Seat {
                        vendor: "chatgpt".into(),
                        account: "codex-b".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
                council::Councillor {
                    seat: council::Seat {
                        vendor: "grok".into(),
                        account: "grok-c".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
            ],
        };
        council::recheck_seat_caps(&mut seated, config_dir.path(), Some(&counts)).unwrap();
        assert!(
            seated.councillors[0].skipped,
            "cap-1 claude-a with a live collision-suffix pane must be skipped"
        );
        assert!(!seated.councillors[1].skipped);
        assert!(!seated.councillors[2].skipped);
    }

    #[test]
    fn model_for_account_prefers_the_account_model() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\n\
             model = \"from-account\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/codex'\npool = \"codex:test\"\n",
            dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        assert_eq!(
            model_for_account(&config.accounts["seat"], None).unwrap(),
            "from-account"
        );
    }

    #[test]
    fn model_for_account_without_either_source_is_needs_config() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/codex'\npool = \"codex:test\"\n",
            dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let error = model_for_account(&config.accounts["seat"], None).unwrap_err();
        match &error {
            EngineError::NeedsConfig(message) => {
                assert!(message.contains("no model for kind"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(to_failure(error).code(), 3);
    }

    /// Scout2-gaps.md #50: "Unfilled placeholders → exit 3, nothing
    /// convened." A seat whose `config_dir` is still a `<<PLACEHOLDER:
    /// ...>>` must refuse the whole roster — before `plan`'s dry-run shows
    /// it, and before `convene` would start anything.
    #[test]
    fn roster_seats_refuses_an_unfilled_placeholder_before_anything_convenes() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = \"<<PLACEHOLDER: a>>\"\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{}/codex'\npool = \"codex:b\"\n",
            dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };
        let seated = RealEngine.seat(&resolved, "should we ship?").unwrap();

        let error = roster_seats(&resolved, &seated).unwrap_err();
        match error {
            EngineError::NeedsConfig(message) => {
                assert!(
                    message.contains("accounts.claude-a.config_dir"),
                    "{message}"
                );
            }
            other => panic!("expected NeedsConfig, got {other:?}"),
        }
    }

    #[test]
    fn roster_seats_is_fine_when_every_value_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = '{dir}/claude'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{dir}/codex'\npool = \"codex:b\"\n",
            dir = dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };
        let seated = RealEngine.seat(&resolved, "should we ship?").unwrap();

        let seats = roster_seats(&resolved, &seated).unwrap();
        assert_eq!(seats.len(), 2);
        assert!(seats.iter().all(|s| !s.task_id.is_empty()));
    }

    /// Python `dispatch.task_id_for` (`dispatch.py:410-450`) with
    /// `seat_in_id=True` mints `{date}-council-{seat}-{digest}` and folds
    /// the seat into the hash. Rust used to append the short *after* a
    /// shared digest (`{date}-council-{digest}-{seat}`), so two
    /// councillors shared a hash and history readers looking for a
    /// trailing 6-hex suffix would miss the id.
    #[test]
    fn roster_seats_mints_python_shaped_per_seat_task_ids() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = '{dir}/claude'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{dir}/codex'\npool = \"codex:b\"\n",
            dir = dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };
        let seated = RealEngine.seat(&resolved, "should we ship?").unwrap();
        let seats = roster_seats(&resolved, &seated).unwrap();
        assert_eq!(seats.len(), 2);

        let mut digests = HashSet::new();
        for seat in &seats {
            let short = resolved.config.accounts[&seat.account].short.as_str();
            let expected_digest =
                python_council_digest(&resolved.project_root, "should we ship?", short);
            let parts: Vec<&str> = seat.task_id.split('-').collect();
            assert_eq!(
                parts.as_slice(),
                [parts[0], "council", short, expected_digest.as_str()],
                "expected Python {{date}}-council-{{seat}}-{{digest}}, got {:?}",
                seat.task_id
            );
            assert_eq!(parts[0].len(), 8);
            assert!(parts[0].chars().all(|c| c.is_ascii_digit()));
            assert!(
                digests.insert(expected_digest),
                "each seat must hash its own short, got {:?}",
                seat.task_id
            );
        }
    }

    /// Python `dispatch.py:444-447`: SHA-256 of
    /// `path + NUL + "council" + NUL + question + NUL + seat`, first six
    /// hex chars. Independent of `task_id_for` so a format-only swap
    /// still fails when the digest omits the seat.
    fn python_council_digest(project_root: &Path, question: &str, seat: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(project_root.as_os_str().as_encoded_bytes());
        hasher.update([0u8]);
        hasher.update(b"council");
        hasher.update([0u8]);
        hasher.update(question.as_bytes());
        hasher.update([0u8]);
        hasher.update(seat.as_bytes());
        let digest = hasher.finalize();
        digest[..3]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    }

    /// scout2-gaps.md row #30's accompanying council divergence: Python's
    /// `Selection.outcome` is `chain-fallback` for every seat after the
    /// first, because each later seat's own chain walk restarts from the
    /// top with every already-seated vendor excluded, and that vendor's own
    /// (now-excluded) chain entry is itself a skip before the next usable
    /// one is reached. `RealDispatchStore::for_seat` used to hardcode
    /// `outcome=chain-primary` for every seat; this checks the roster's own
    /// `is_fallback` flag instead, which is what `convene` now reads.
    #[test]
    fn only_the_first_seated_councillor_is_chain_primary() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = '{dir}/claude'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{dir}/codex'\npool = \"codex:b\"\n\
             [accounts.grok-c]\nkind = \"grok\"\nshort = \"gc\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"GROK_HOME\"\n\
             config_dir = '{dir}/grok'\npool = \"grok:c\"\n",
            dir = dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["grok-c"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };

        let seated = RealEngine.seat(&resolved, "should we ship?").unwrap();
        assert_eq!(seated.councillors.len(), 3);
        assert!(
            !seated.councillors[0].is_fallback,
            "{:?}",
            seated.councillors[0]
        );
        assert!(
            seated.councillors[1].is_fallback,
            "{:?}",
            seated.councillors[1]
        );
        assert!(
            seated.councillors[2].is_fallback,
            "{:?}",
            seated.councillors[2]
        );

        // The routing-log `reason=` text must match Python's own chain-walk
        // wording exactly, single-quoted skip reasons included — not the
        // placeholder "council seat for vendor X" this used to hardcode.
        assert_eq!(
            seated.councillors[0].reason,
            "first entry in Council chain for p"
        );
        assert_eq!(
            seated.councillors[1].reason,
            "entry 2 in Council chain for p; skipped claude-a (vendor 'claude' excluded)"
        );
        assert_eq!(
            seated.councillors[2].reason,
            "entry 3 in Council chain for p; skipped claude-a (vendor 'claude' excluded); codex-b (vendor 'codex' excluded)"
        );
    }

    /// scout2-gaps.md row #30 / Python `council.plan`, which calls
    /// `card_from_selection` once per seated councillor right after
    /// `seat()` returns: an answered-but-unclosed backlog item refuses the
    /// whole roster even though seating two distinct vendors would
    /// otherwise succeed — no partial council, same "nothing starts"
    /// posture `roster_seats_refuses_an_unfilled_placeholder...` already
    /// covers for an unfilled placeholder.
    #[test]
    fn an_answered_unclosed_backlog_item_refuses_the_whole_seated_roster() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "[accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = '{dir}/claude'\npool = \"claude:a\"\n\
             [accounts.codex-b]\nkind = \"codex\"\nshort = \"cb\"\ncommand = \"wrap\"\n\
             model = \"m\"\nconfig_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{dir}/codex'\npool = \"codex:b\"\n",
            dir = dir.path().display()
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let resolved = Resolved {
            seats: vec![
                seat_from_account(&config.accounts["claude-a"], config_dir.path(), &None, None)
                    .unwrap(),
                seat_from_account(&config.accounts["codex-b"], config_dir.path(), &None, None)
                    .unwrap(),
            ],
            config,
            config_dir: config_dir.path().to_path_buf(),
            project_name: "p".into(),
            project_root: dir.path().to_path_buf(),
            on_exhausted: ConfigFallbackPolicy::Degrade,
        };

        let item = mv_state::backlog::ask(
            &resolved.project_root,
            "ship it?",
            &["yes".to_string(), "no".to_string()],
            1,
            false,
            "p",
            "",
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        mv_state::backlog::append_annotation_if_absent(
            &resolved.project_root,
            &item.item,
            "human",
            "go ahead",
            None,
        )
        .unwrap();

        let error = RealEngine.seat(&resolved, "should we ship?").unwrap_err();
        match error {
            EngineError::NeedsConfig(message) => {
                assert!(message.contains(&item.item), "{message}");
                assert!(message.contains("answered and never closed"), "{message}");
            }
            other => panic!("expected NeedsConfig, got {other:?}"),
        }

        mv_state::backlog::done(&resolved.project_root, &item.item, "closed in review", None)
            .unwrap();
        assert_eq!(
            RealEngine
                .seat(&resolved, "should we ship?")
                .unwrap()
                .councillors
                .len(),
            2
        );
    }

    /// Config/account boilerplate shared by the two proofs below: one
    /// project, `max_concurrent = 1`, and one worker task dispatched in
    /// 2020 — unrecorded, no status file, no agent on the routing log —
    /// long outside its account's default 600s startup grace.
    fn stranded_worker_config(root: &Path, config_dir: &Path) -> Config {
        std::fs::create_dir_all(root.join(".multiverse/tasks/20250101-builder-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\t\
             project=here\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\t\
             reason=\tbranch=main\n",
        )
        .unwrap();
        let toml = format!(
            "max_concurrent = 1\n[projects.here]\npath = {:?}\n\
             [accounts.seat]\nkind = \"codex\"\nshort = \"se\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/codex'\npool = \"codex:test\"\n",
            root.display(),
            config_dir.display(),
        );
        crate::commands::load_config_str(&toml, &config_dir.join("config.toml")).unwrap()
    }

    /// A one-seat council batch, matching the shape [`fleet_capacity_inputs`]
    /// actually receives from `convene`'s admission closure.
    fn one_seat_council() -> council::Council {
        council::Council {
            question: "q".into(),
            councillors: vec![council::Councillor {
                seat: council::Seat {
                    vendor: "v".into(),
                    account: "seat".into(),
                },
                status: None,
                error: String::new(),
                skipped: false,
                unanswered: false,
                is_fallback: false,
                reason: String::new(),
            }],
        }
    }

    /// Card `20261117-b-f2b742` / `20261210-b-7777ca`, proof: with
    /// `max_concurrent = 1`, the stranded task above conservatively holds
    /// the fleet's only slot *and* a project-ceiling slot, so a one-seat
    /// council batch refuses on it alone. Once a live `agent list` listing
    /// is actually available and says nothing about that task's account,
    /// [`fleet_capacity_inputs`] must free both slots the same way
    /// `commands::dispatch`'s own `capacity_source` already does. Revert
    /// check: pass `None` instead of the listing for `project_open`, or
    /// council's former private `fleet_open_counts` copy that never made
    /// this live retry, and `project_open` / `fleet_open` still read `1`.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn fleet_capacity_inputs_frees_a_stranded_worker_once_a_live_listing_says_it_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        let config = stranded_worker_config(&root, dir.path());

        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"agent list\") printf '%s' \
             '{\"result\": {\"agents\": []}}' ;;\n  *) printf '%s' '{\"result\": {}}' ;;\nesac\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let _guard = HerdrEnvGuard::set(&script);

        let council = one_seat_council();
        let live = crate::commands::dispatch::live_agent_statuses();
        let inputs =
            fleet_capacity_inputs(&council, &config, "here", &root, live.as_ref().into()).unwrap();
        assert_eq!(
            inputs.fleet_open, 0,
            "a live listing that says nothing about the stranded task's account must free its slot"
        );
        assert_eq!(
            inputs.project_open, 0,
            "the same listing must free the stranded task's project-ceiling slot"
        );
    }

    /// Companion to the proof above: when the live listing cannot be read
    /// at all (Herdr unreachable), the same stranded task must keep
    /// costing its fleet slot and its project-ceiling slot — an unknown
    /// must never free either.
    #[test]
    fn fleet_capacity_inputs_keeps_a_stranded_worker_when_the_live_listing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        let config = stranded_worker_config(&root, dir.path());
        let _guard = HerdrEnvGuard::unreachable();

        let council = one_seat_council();
        let live = crate::commands::dispatch::live_agent_statuses();
        let inputs =
            fleet_capacity_inputs(&council, &config, "here", &root, live.as_ref().into()).unwrap();
        assert_eq!(
            inputs.fleet_open, 1,
            "a failed live listing must keep counting the stranded task conservatively"
        );
        assert_eq!(
            inputs.project_open, 1,
            "a failed live listing must keep counting the stranded task against the project ceiling"
        );
    }

    /// Card `20261207-b-245feb` slice C: one [`fleet_capacity_inputs`]
    /// computation must walk fleet histories once. The occupancy-then-
    /// `fleet_open_counts` pair this replaced walked them twice.
    /// `live_project_open` still sweeps this project on its own.
    #[test]
    fn fleet_capacity_inputs_reads_fleet_histories_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        let config = stranded_worker_config(&root, dir.path());
        let _guard = HerdrEnvGuard::unreachable();

        crate::commands::dispatch::reset_fleet_histories_reads();
        let council = one_seat_council();
        let live = crate::commands::dispatch::live_agent_statuses();
        let _inputs =
            fleet_capacity_inputs(&council, &config, "here", &root, live.as_ref().into()).unwrap();
        assert_eq!(
            crate::commands::dispatch::fleet_histories_reads(),
            1,
            "one fleet_capacity_inputs call must walk fleet histories once"
        );
    }

    /// Card `20261115-b-65fe80`: council's own `live_seat_counts` mirrors
    /// `commands::dispatch`'s — a busy Nexus pane must not occupy a
    /// seat's worker cap during a council recheck either.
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
            "[projects.p]\npath = {:?}\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/codex'\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let latest = latest_tasks_by_agent(&config);

        let mut statuses = HashMap::new();
        statuses.insert("mv-nexus-1-se".to_string(), "working".to_string());
        let counts = live_seat_counts(&statuses, &latest, &config);
        assert_eq!(
            counts.get("seat"),
            None,
            "a busy Nexus pane must not occupy the seat's worker cap"
        );
    }

    /// Card `20261211-b-9cfbb4`: council's seat-cap fold joins a pane-only
    /// task by `task.pane` when `task.agent` is missing, attributed to the
    /// routing-log account name. Revert check: restore `latest_tasks_by_agent`
    /// to insert only `task.agent`, or drop pane_id keys from
    /// `agent_status_by_name`, and this count is missing.
    #[test]
    fn live_seat_counts_counts_a_pane_only_working_task_against_its_dispatch_account() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20261207-builder-pane01")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-pane01\tproject=p\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-pane01\tpane=w1:p9\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = {:?}\n[accounts.seat]\nkind = \"codex\"\nshort = \"se\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}/codex'\npool = \"codex:test\"\n",
            project.display(),
            dir.path().display(),
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();
        let latest = latest_tasks_by_agent(&config);
        assert!(
            latest.contains_key("w1:p9"),
            "a pane-only task must be keyed by its pane"
        );

        let mut statuses = HashMap::new();
        statuses.insert("w1:p9".to_string(), "working".to_string());
        let counts = live_seat_counts(&statuses, &latest, &config);
        assert_eq!(
            counts.get("seat"),
            Some(&1),
            "a live pane-only worker must occupy the routing-log account"
        );
        assert_eq!(
            counts.get("se"),
            None,
            "council keys counts by account name"
        );
    }

    /// Card `20261211-b-9cfbb4`: `live_open_counts` folds a pane-only
    /// listing through the same join. Revert check: drop pane_id indexing
    /// in `agent_status_by_name` and this count is missing even with the
    /// pane listed working.
    #[test]
    fn live_open_counts_counts_a_pane_only_working_task() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".multiverse/tasks/20261207-builder-pane01")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261207-builder-pane01\tproject=p\trole=builder\taccount=claude-a\tpool=p\toutcome=chain-primary\treason=\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20261207-builder-pane01\tpane=w1:p9\n",
        )
        .unwrap();
        let toml = format!(
            "[projects.p]\npath = {:?}\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\ncommand = \"wrap\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = '{}/ca'\npool = \"claude:a\"\n",
            project.display(),
            dir.path().display(),
        );
        let config =
            crate::commands::load_config_str(&toml, &dir.path().join("config.toml")).unwrap();

        struct FakeList;
        impl runner::Herdr for FakeList {
            fn call(
                &mut self,
                _command: &mv_engine::mv_herdr::argv::HerdrCommand,
                _timeout: Duration,
            ) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::runner::RunnerError>
            {
                Ok(mv_engine::mv_herdr::envelope::CommandResult {
                    argv: vec!["herdr".into()],
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": {
                            "agents": [
                                {"name": "here-buil-ca", "pane_id": "w1:p9", "agent_status": "working"},
                            ]
                        }
                    })),
                    protocol_error: None,
                })
            }
        }

        let counts = live_open_counts(&config, &mut FakeList)
            .unwrap()
            .expect("a successful reply must be Some");
        assert_eq!(
            counts.get("claude-a").copied(),
            Some(1),
            "pane-only working pane counts against the dispatch record's account name"
        );
    }

    /// `council-skipped-builder.md` (Scout `e9af11` item 1): a seat that
    /// passes `seat()` fine and is printed in the roster, then fails the
    /// convene-time recheck (here, a real `council::recheck_seat_caps`
    /// call — the same one `RealEngine::convene`'s `admit` closure runs
    /// under the fleet lock), must still appear in `seat_reports_from`'s
    /// output as `SeatOutcome::Skipped` with its reason, not be dropped
    /// from the report entirely. Revert check: put back
    /// `.filter(|c| !c.skipped)` ahead of the `filter_map` in
    /// `seat_reports_from` and this fails — `reports.len()` comes back 2,
    /// not 3, and `grok-c`'s report is simply absent.
    #[test]
    fn seat_reports_from_surfaces_a_seat_skipped_at_convene_time() {
        let roster = vec![
            roster_seat("new-seat", "claude"),
            roster_seat("codex-b", "chatgpt"),
            roster_seat("grok-c", "grok"),
        ];
        let mut seated = council::Council {
            question: "q".into(),
            councillors: vec![
                council::Councillor {
                    seat: council::Seat {
                        vendor: "claude".into(),
                        account: "new-seat".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
                council::Councillor {
                    seat: council::Seat {
                        vendor: "chatgpt".into(),
                        account: "codex-b".into(),
                    },
                    status: Some(mv_engine::gateway::TaskStatus::Done),
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
                council::Councillor {
                    seat: council::Seat {
                        vendor: "grok".into(),
                        account: "grok-c".into(),
                    },
                    status: None,
                    error: String::new(),
                    skipped: false,
                    unanswered: false,
                    is_fallback: false,
                    reason: String::new(),
                },
            ],
        };
        assert!(
            seated.councillors.iter().all(|c| !c.skipped),
            "every seat must still look fine right after seat() — this is \
             the state the roster line prints from"
        );

        // `new-seat` is already at its cap of 1, with one live open agent —
        // exactly what the convene-time recheck (never run during `seat()`
        // itself) exists to catch.
        let config_dir = tempfile::tempdir().unwrap();
        mv_state::seatstate_store::save(
            config_dir.path(),
            &mv_state::seatstate_store::SeatMap::from([(
                "new-seat".to_string(),
                mv_state::seatstate_store::SeatEntry {
                    cap: Some(1),
                    ..Default::default()
                },
            )]),
        )
        .unwrap();
        let counts = HashMap::from([("new-seat".to_string(), 1u32)]);
        council::recheck_seat_caps(&mut seated, config_dir.path(), Some(&counts)).unwrap();
        assert!(
            seated.councillors[0].skipped,
            "setup must actually reproduce a convene-time skip"
        );

        let project_root = PathBuf::from("/proj");
        let reports = seat_reports_from(&seated.councillors, &roster, &project_root);

        assert_eq!(
            reports.len(),
            3,
            "the skipped seat must still appear — it was in the roster"
        );
        let skipped = reports
            .iter()
            .find(|r| r.account == "new-seat")
            .expect("new-seat must be in the report");
        match &skipped.outcome {
            SeatOutcome::Skipped(reason) => {
                assert!(
                    reason.starts_with("SKIPPED at convene time:"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected Skipped, got {other:?}"),
        }
        let answered = reports
            .iter()
            .find(|r| r.account == "codex-b")
            .expect("codex-b must be in the report");
        assert_eq!(
            answered.outcome,
            SeatOutcome::Answered {
                status: "done".into(),
                result_path: PathBuf::from(
                    "/proj/.multiverse/tasks/20261105-council-codex-b/result.md"
                ),
            },
            "a non-skipped seat's outcome must be unaffected"
        );
    }
}
