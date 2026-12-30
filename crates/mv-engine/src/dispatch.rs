//! Dispatch planning: which role runs next, and on which seat.
//!
//! Ported from `multiverse/dispatch.py`'s `DispatchPlanner.plan`
//! (`dispatch.py:1073-1305`), narrowed to exactly the decision this crate's
//! brief names: chain resolution through [`crate::selector`], per-project
//! floors and ceilings, the fleet cap, exclude-vendor resolution, the
//! cross-vendor rule for the reviewer role, `--force` under a fleet halt
//! (checked both before planning and again right before pane creation),
//! and queue/`--wait-for-seat`. Building the brief, predicting a worktree,
//! naming the agent, and writing the routing log are a different lane's
//! files (`brief.rs`, `runner.rs`) — this module only decides. The one
//! extra disk read is [`read_quota_park`], which looks at the project's
//! sidecar / park record / PASSDOWN the same way
//! [`unclosed_answered_items`] already reads the backlog.
//!
//! [`AccountLookup`] stands in for the fleet's account/vendor/kind config
//! (`mv-config::load::Account`/`Config`, landed) and [`RoutingLookup`] for
//! one project's routing log (`mv-state::log::parse`, landed); this
//! module still takes them as narrow traits rather than those concrete
//! types, so a caller wires either in — `mv-cli`'s dispatch command does,
//! with `ConfigAccounts` and `ProjectRouting`. [`ReviewBudget`] and
//! [`HaltQuery`] are the same seam for a project's rolling 24h
//! reviewer-dispatch count and the fleet halt file.

use std::fmt;
use std::path::Path;
use std::time::Instant;

use mv_state::log::HistoryUnreadable;

use crate::selector::{
    self, BreakerQuery, ChainExhaustedError, FallbackPolicy, QuotaFloors, Seat, Selection,
    WaitError,
};

/// Whether a pane is still busy with background work its own agent started.
/// Callers supply the seat's configured kind and gate on live idle/done state;
/// a ready prompt alone does not prove that its shell or task has finished.
pub fn pane_busy_with_background_work(kind: &str, text: &str) -> bool {
    match kind {
        "claude" => crate::sweep_nudges::waiting_on_shell(text),
        "antigravity" => crate::sweep_nudges::waiting_on_agy_task(text),
        _ => false,
    }
}

/// Reclaim only recorded occupants of an adopted lane, through the same
/// candidate discovery used by `tasks --reclaimable --yes`. A terminal
/// status file is required even when the routing log already has an outcome.
/// `before_close` applies the caller's background-work and input-line guards. Call outside
/// the project lock: every live check and close can make a Herdr round trip.
///
/// An occupant whose brief was held back for text in its input line
/// ([`mv_state::tasks::SweepTask::brief_held`]) never ran, so it needs no
/// status file. `before_close` also has to say that its input line is empty.
pub fn reclaim_into_lane<A: mv_state::tasks::AgentPanes>(
    root: &Path,
    lane: &str,
    agents: &mut A,
    mut before_close: impl FnMut(&mv_state::tasks::ReclaimCandidate, &mut A) -> bool,
) -> Result<usize, String> {
    use mv_state::tasks::{self, TaskRef};

    let refused = |reason: String| format!("cannot reclaim lane {lane:?}: {reason}");
    let tasks = tasks::sweep_tasks_checked(root).map_err(|error| refused(error.to_string()))?;
    let live = agents.list_checked().ok_or_else(|| {
        refused("Herdr could not confirm the lane's recorded panes; nothing was closed".into())
    })?;
    let mut reclaimed = 0;
    for task in tasks
        .iter()
        .filter(|task| tasks::lane_task_id(task) == lane)
    {
        let Some(current) = live
            .iter()
            .find(|agent| Some(&agent.pane_id) == task.pane.as_ref())
        else {
            continue;
        };
        let finished = || {
            task.brief_held
                || tasks::read_writer_status(
                    root,
                    TaskRef {
                        task_id: &task.task_id,
                        lane_task_id: lane,
                        launch_id: task.launch_id.as_deref(),
                    },
                    task.started_at.or(task.dispatched_at),
                )
                .is_some()
        };
        if !finished() {
            return Err(refused(format!(
                "{} has no terminal status; its pane was left open",
                task.task_id
            )));
        }
        if !task
            .agent
            .as_deref()
            .is_some_and(|name| !name.is_empty() && current.name.as_deref() == Some(name))
        {
            return Err(refused(format!(
                "{}'s recorded pane now belongs to a different agent; left open",
                task.task_id
            )));
        }
        if !current
            .status
            .is_some_and(mv_herdr::envelope::AgentState::is_ready_for_input)
        {
            return Err(refused(format!(
                "{} still has a live agent pane ({}); only idle/done panes can be reclaimed",
                task.task_id,
                current
                    .status
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "unknown".into())
            )));
        }
        // Record this task alone so a terminal but unrecorded predecessor
        // can enter the existing reclaim predicate, even with --no-reconcile.
        tasks::reconcile_settled(root, Some(&task.task_id), agents);
        let candidate = if task.brief_held {
            // `reclaimable_panes` lists no writer lane without a status file.
            let label = agents.pane_label(&current.pane_id);
            tasks::label_names_task(label.as_deref(), &task.task_id).then(|| {
                tasks::ReclaimCandidate {
                    task_id: task.task_id.clone(),
                    role: task.role.clone(),
                    pane: current.pane_id.clone(),
                    agent: task.agent.clone(),
                }
            })
        } else {
            let (candidates, _) = tasks::reclaimable_panes(root, agents);
            candidates.into_iter().find(|candidate| {
                candidate.task_id == task.task_id
                    && candidate.pane == current.pane_id
                    && candidate.agent == task.agent
            })
        };
        let candidate = candidate.ok_or_else(|| refused(format!("{}'s pane could not be safely reclaimed (lane or pane identity check failed); left open", task.task_id)))?;
        // Reconfirm readiness and identity after the slower lane/shell
        // checks, immediately before closing this one candidate's pane.
        let fresh = agents.list_checked();
        let safe = fresh
            .as_ref()
            .and_then(|live| live.iter().find(|agent| agent.pane_id == candidate.pane))
            .is_some_and(|agent| {
                agent.name == candidate.agent
                    && agent
                        .status
                        .is_some_and(mv_herdr::envelope::AgentState::is_ready_for_input)
            });
        if !finished() || !safe {
            return Err(refused(format!(
                "{}'s pane could not be confirmed idle and closed; dispatch refused",
                task.task_id
            )));
        }
        if !before_close(&candidate, agents) {
            let why = if task.failed_to_start() {
                "may still have text in its input line or running background work; submit or \
                 clear the text there, or dispatch without --into. The pane was left open"
            } else {
                "may still have a running background shell or task, or text in its input line; \
                 submit or clear the text there, or dispatch without --into. The pane was left open"
            };
            return Err(refused(format!("{}'s pane {why}", task.task_id)));
        }
        if !agents.close(&candidate.pane) {
            return Err(refused(format!(
                "{}'s pane could not be confirmed idle and closed; dispatch refused",
                task.task_id
            )));
        }
        reclaimed += 1;
    }
    Ok(reclaimed)
}

/// Every distinct vendor/account-name/account-kind the fleet knows about,
/// narrowed to exactly what `--exclude-vendor` resolution and the
/// cross-vendor rule need (`accounts.py`'s `Account`/`Config`, ported to
/// `mv-config::load::Account`/`Config`).
pub trait AccountLookup {
    /// Every distinct configured vendor, for an `UnknownVendor` error listing.
    fn all_vendors(&self) -> Vec<String>;
    /// Every configured account name, for an `UnknownVendor` error listing.
    fn all_account_names(&self) -> Vec<String>;
    /// Every distinct configured account kind, for an `UnknownVendor` error listing.
    fn all_kinds(&self) -> Vec<String>;
    /// Whether `raw` is itself a configured vendor.
    fn vendor_exists(&self, raw: &str) -> bool;
    /// `raw` as an account name: that account's vendor.
    fn vendor_of_account(&self, raw: &str) -> Option<String>;
    /// `raw` as an account kind: every distinct vendor of that kind.
    fn vendors_of_kind(&self, raw: &str) -> Vec<String>;
    /// Resolve an account name or short code to its canonical configured
    /// account name. Defaults to exact account-name matching.
    fn resolve_account_name(&self, raw: &str) -> Option<String> {
        self.all_account_names()
            .into_iter()
            .find(|name| name == raw)
    }
}

/// Resolve explicit `--prefer <seat>` values against configured accounts
/// (canonical name or short code), refusing unknown seats rather than silently
/// ignoring a typo.
pub fn resolve_preferred_seats(
    raw_seats: &[String],
    accounts: &dyn AccountLookup,
) -> Result<Vec<String>, DispatchError> {
    let mut resolved = Vec::with_capacity(raw_seats.len());
    for raw in raw_seats {
        let Some(name) = accounts.resolve_account_name(raw) else {
            let mut names = accounts.all_account_names();
            names.sort();
            names.dedup();
            return Err(DispatchError::UnknownPreferredSeat {
                raw: raw.clone(),
                accounts: names,
            });
        };
        resolved.push(name);
    }
    Ok(resolved)
}

/// Find the first explicit preferred seat outside the role's effective chain.
/// Callers resolve canonical names first and omit preferences for seat pins.
/// Fleet defaults deliberately do not use this validation.
pub fn preferred_seat_outside_chain<'a>(
    preferred: &'a [String],
    chain: &[String],
) -> Option<&'a str> {
    preferred
        .iter()
        .find(|seat| !chain.contains(seat))
        .map(String::as_str)
}

/// Resolve fleet-wide default preferred seats from runtime state, failing open
/// on stale/removed seats so an old state file never breaks dispatch.
fn resolve_fleet_preferred_seats(
    raw_seats: &[String],
    accounts: &dyn AccountLookup,
) -> Vec<String> {
    raw_seats
        .iter()
        .filter_map(|raw| accounts.resolve_account_name(raw))
        .collect()
}

/// `_resolve_exclude_vendor` (`dispatch.py:1356`): literal vendor, then
/// account name, then account kind — the first that matches wins.
pub fn resolve_exclude_vendor(
    raw: &str,
    accounts: &dyn AccountLookup,
) -> Result<Vec<String>, DispatchError> {
    if accounts.vendor_exists(raw) {
        return Ok(vec![raw.to_string()]);
    }
    if let Some(vendor) = accounts.vendor_of_account(raw) {
        return Ok(vec![vendor]);
    }
    let mut by_kind = accounts.vendors_of_kind(raw);
    if !by_kind.is_empty() {
        by_kind.sort();
        by_kind.dedup();
        return Ok(by_kind);
    }
    let mut vendors = accounts.all_vendors();
    vendors.sort();
    vendors.dedup();
    let mut names = accounts.all_account_names();
    names.sort();
    let mut kinds = accounts.all_kinds();
    kinds.sort();
    kinds.dedup();
    Err(DispatchError::UnknownVendor {
        raw: raw.to_string(),
        vendors,
        accounts: names,
        kinds,
    })
}

/// One project's own routing-log dispatch record, narrowed to the fields
/// `--reviewing` resolution and the cross-vendor rule need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoggedDispatch {
    pub account: Option<String>,
    /// Recorded `branch=` field (e.g. `multiverse/<owner>` for a writer or
    /// `--into` / `--from-revise` fix round; `main` or empty for a reader).
    pub branch: Option<String>,
    /// Explicit `into=` target field, if present in the routing log.
    pub into: Option<String>,
}

impl LoggedDispatch {
    /// The lane task id this dispatch record adopted, if any and valid:
    /// `branch=multiverse/<id>` first, falling back to `into=<id>`.
    /// Non-lane branches (`main`, empty) and invalid task ids return `None`.
    pub fn adopted_lane_target(&self) -> Option<&str> {
        let from_branch = self
            .branch
            .as_deref()
            .and_then(|branch| branch.strip_prefix("multiverse/"))
            .filter(|id| mv_state::paths::is_valid_task_id(id));
        if from_branch.is_some() {
            return from_branch;
        }
        self.into
            .as_deref()
            .filter(|id| mv_state::paths::is_valid_task_id(id))
    }
}

/// A project's own routing log, read-only, narrowed to the one lookup the
/// cross-vendor rule and `--reviewing` lane resolution need (`tasks.read_log`,
/// ported — `mv-state::log` parses the file). A reviewed task is always looked
/// up in *its own* project's log, never another project's.
pub trait RoutingLookup {
    /// `project`'s own routing-log entry for `task_id`, or `Ok(None)` if it
    /// was never dispatched there. A log that exists but cannot be read is
    /// [`HistoryUnreadable`], never "not found".
    fn dispatch_for_task(
        &self,
        project: &str,
        task_id: &str,
    ) -> Result<Option<LoggedDispatch>, HistoryUnreadable>;
}

/// Read-only [`RoutingLookup`] backed directly by one project's
/// `.multiverse/routing.log` (never creates an index or writes to disk).
pub struct ProjectLogRouting<'a> {
    pub project: &'a str,
    pub root: &'a Path,
}

impl RoutingLookup for ProjectLogRouting<'_> {
    fn dispatch_for_task(
        &self,
        project: &str,
        task_id: &str,
    ) -> Result<Option<LoggedDispatch>, HistoryUnreadable> {
        if project != self.project {
            return Ok(None);
        }
        let Some(record) = mv_state::log::latest_dispatch_record(self.root, task_id)? else {
            return Ok(None);
        };
        Ok(Some(LoggedDispatch {
            account: record.fields.get("account").cloned(),
            branch: record.fields.get("branch").cloned(),
            into: record.fields.get("into").cloned(),
        }))
    }
}

/// Result of resolving a `--reviewing <task>` argument through a project's
/// routing log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedReviewTarget {
    /// The task id passed to `--reviewing`.
    pub requested_task_id: String,
    /// The owning lane task id whose branch (`multiverse/<lane_task_id>`)
    /// carries the diff and review markers. Equals `requested_task_id` when
    /// the task owns its own lane or did not adopt another lane.
    pub lane_task_id: String,
    /// Every task id visited from `requested_task_id` to `lane_task_id`, in
    /// order (always begins with `requested_task_id`).
    pub chain: Vec<String>,
}

impl ResolvedReviewTarget {
    /// `true` when `requested_task_id` resolved to a different owning lane
    /// task id (a fix round dispatched with `--into` / `--from-revise`).
    pub fn is_adopted(&self) -> bool {
        self.lane_task_id != self.requested_task_id
    }
}

/// Follow a task's routing-log dispatch record (`branch=multiverse/<id>` or
/// `into=<id>`) to its owning lane task id, resolving multi-round fix chains
/// while guarding against cycles. An unreadable log is an error, never a
/// chain that silently stops at `task_id`.
pub fn resolve_reviewing_lane(
    project: &str,
    task_id: &str,
    routing: &dyn RoutingLookup,
) -> Result<ResolvedReviewTarget, HistoryUnreadable> {
    let mut current = task_id.to_string();
    let mut chain = vec![current.clone()];
    let mut visited = std::collections::HashSet::new();
    visited.insert(current.clone());

    while let Some(logged) = routing.dispatch_for_task(project, &current)? {
        let Some(next) = logged.adopted_lane_target() else {
            break;
        };
        if next == current || !visited.insert(next.to_string()) {
            break;
        }
        current = next.to_string();
        chain.push(current.clone());
    }

    Ok(ResolvedReviewTarget {
        requested_task_id: task_id.to_string(),
        lane_task_id: current,
        chain,
    })
}

/// Resolve `task_id` directly against `project_root/.multiverse/routing.log`.
pub fn resolve_reviewing_lane_in_root(
    project_root: &Path,
    task_id: &str,
) -> Result<ResolvedReviewTarget, HistoryUnreadable> {
    let routing = ProjectLogRouting {
        project: "",
        root: project_root,
    };
    resolve_reviewing_lane("", task_id, &routing)
}

/// Format a [`crate::lane_diff::LaneDiffError`] for `--reviewing <task>`.
/// When `<task>` adopted another lane whose branch is also missing, name both
/// the requested task and the owning lane task id.
pub fn format_reviewing_lane_error(
    target: &ResolvedReviewTarget,
    err: &crate::lane_diff::LaneDiffError,
) -> String {
    if target.is_adopted() {
        format!(
            "--reviewing {:?} (owning lane {:?}): {err}",
            target.requested_task_id, target.lane_task_id
        )
    } else {
        format!("--reviewing {:?}: {err}", target.requested_task_id)
    }
}

/// Resolve `--reviewing <task_id>` to its owning lane via
/// `project_root/.multiverse/routing.log` and diff that lane against its
/// recorded base or merge base.
pub fn reviewing_lane_diff(
    project_root: &Path,
    task_id: &str,
    max_lines: u32,
) -> Result<(ResolvedReviewTarget, crate::lane_diff::LaneDiff), String> {
    let target = resolve_reviewing_lane_in_root(project_root, task_id)
        .map_err(|error| format!("--reviewing {task_id:?}: {error}"))?;
    let diff = crate::lane_diff::lane_diff(project_root, &target.lane_task_id, max_lines)
        .map_err(|err| format_reviewing_lane_error(&target, &err))?;
    Ok((target, diff))
}

/// `_author_vendor` (`dispatch.py:1393`): resolve the vendor that produced
/// `task_id`, by reading `project`'s own routing log for its recorded
/// account, then resolving that account's current vendor. When `task_id` is a
/// fix round whose own dispatch record lacks an account, falls back along its
/// resolved lane adoption chain to the owning lane's author account.
pub fn author_vendor(
    project: &str,
    task_id: &str,
    routing: &dyn RoutingLookup,
    accounts: &dyn AccountLookup,
) -> Result<String, DispatchError> {
    let logged = routing
        .dispatch_for_task(project, task_id)?
        .ok_or_else(|| DispatchError::UnknownReviewedTask {
            task_id: task_id.to_string(),
            project: project.to_string(),
        })?;
    if let Some(account) = logged.account.filter(|a| !a.is_empty()) {
        return accounts.vendor_of_account(&account).ok_or_else(|| {
            DispatchError::ReviewedTaskAccountGone {
                task_id: task_id.to_string(),
                account,
            }
        });
    }
    let target = resolve_reviewing_lane(project, task_id, routing)?;
    for hop in target.chain.iter().skip(1) {
        let Some(hop_logged) = routing.dispatch_for_task(project, hop)? else {
            continue;
        };
        if let Some(account) = hop_logged.account.filter(|a| !a.is_empty()) {
            return accounts.vendor_of_account(&account).ok_or_else(|| {
                DispatchError::ReviewedTaskAccountGone {
                    task_id: hop.clone(),
                    account,
                }
            });
        }
    }
    Err(DispatchError::ReviewedTaskMissingAccount {
        task_id: task_id.to_string(),
    })
}

/// Every vendor excluded for this dispatch, with a human-readable note
/// per vendor explaining why. Mirrors `_author_exclusions`
/// (`dispatch.py:1307-1355`): the union of `--reviewing`'s resolved
/// author vendor(s) and every `--exclude-vendor` value's resolution, each
/// vendor noted once even if named by more than one source.
#[derive(Debug, Clone, Default)]
pub struct ExclusionTrail {
    pub vendors: Vec<String>,
    pub notes: Vec<String>,
}

/// `_author_exclusions` (`dispatch.py:1307-1355`). For a fix-round task
/// dispatched into an existing lane, walks the resolved adoption chain so
/// every author vendor on that lane is excluded (deduplicated to a single
/// vendor when the fix round and owning writer used the same vendor).
pub fn author_exclusions(
    project: &str,
    reviewing: &[String],
    explicit_exclude_vendor: &[String],
    routing: &dyn RoutingLookup,
    accounts: &dyn AccountLookup,
) -> Result<ExclusionTrail, DispatchError> {
    let mut trail = ExclusionTrail::default();
    let mut seen = std::collections::HashSet::new();

    for task_id in reviewing {
        if routing.dispatch_for_task(project, task_id)?.is_none() {
            return Err(DispatchError::UnknownReviewedTask {
                task_id: task_id.to_string(),
                project: project.to_string(),
            });
        }
        let target = resolve_reviewing_lane(project, task_id, routing)?;
        let mut found_any = false;
        for hop in &target.chain {
            let Some(logged) = routing.dispatch_for_task(project, hop)? else {
                continue;
            };
            let Some(account) = logged.account.filter(|a| !a.is_empty()) else {
                continue;
            };
            let vendor = accounts.vendor_of_account(&account).ok_or_else(|| {
                DispatchError::ReviewedTaskAccountGone {
                    task_id: hop.clone(),
                    account,
                }
            })?;
            found_any = true;
            if seen.insert(vendor.clone()) {
                let note = if hop == task_id {
                    format!("{vendor:?} — author of task {task_id:?} (--reviewing)")
                } else {
                    format!(
                        "{vendor:?} — author of lane {hop:?} (adopted by {task_id:?}, --reviewing)"
                    )
                };
                trail.notes.push(note);
                trail.vendors.push(vendor);
            }
        }
        if !found_any {
            return Err(DispatchError::ReviewedTaskMissingAccount {
                task_id: task_id.to_string(),
            });
        }
    }
    for raw in explicit_exclude_vendor {
        for vendor in resolve_exclude_vendor(raw, accounts)? {
            if seen.insert(vendor.clone()) {
                let note = if &vendor == raw {
                    format!("{vendor:?} — --exclude-vendor")
                } else {
                    format!("{vendor:?} — --exclude-vendor {raw:?}")
                };
                trail.notes.push(note);
                trail.vendors.push(vendor);
            }
        }
    }
    Ok(trail)
}

/// The fleet's review policy, narrowed to the fields the reviewer-role
/// preconditions need (`config.review_policy`, landed as
/// `mv-config::load::Config::review_policy`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReviewPolicy {
    /// `review_policy.batch_max_lanes` — the most lanes one `--reviewing`
    /// batch may name at once.
    pub batch_max_lanes: usize,
    /// `review_policy.min_quota_percent` — the reviewer's own quota
    /// floor, stricter than the fleet-wide one.
    pub min_quota_percent: Option<f64>,
    /// `review_policy.budget_per_window` — the most reviewer dispatches
    /// one project may make in a rolling 24h window. `0` means unlimited.
    pub budget_per_window: u32,
}

/// A project's rolling 24h reviewer-dispatch count, narrowed from
/// `accounts.reviewer_dispatch_count` (reads the routing log — landed,
/// see [`recent_reviewer_dispatch_count`] below — though `mv-cli`'s own
/// dispatch command does not wire it into this trait yet).
pub trait ReviewBudget {
    /// How many Critic dispatches `project` has made in the rolling 24h
    /// window ending at `now`.
    fn reviewer_dispatch_count(&self, project: &str, now: Instant) -> u32;
}

/// Critic-only preconditions, checked before anything else is built
/// (`dispatch.py`'s `plan`, around `:1205-1222`): the reviewer-vendor
/// gate, the lane-batch size limit, and the rolling 24h dispatch budget.
/// A no-op for every other role.
#[allow(clippy::too_many_arguments)]
pub fn check_reviewer_preconditions(
    role: &str,
    reviewer_role: &str,
    project: &str,
    reviewing: &[String],
    explicit_exclude_vendor: &[String],
    policy: &ReviewPolicy,
    budget: &dyn ReviewBudget,
    now: Instant,
) -> Result<(), DispatchError> {
    if role != reviewer_role {
        return Ok(());
    }
    if reviewing.is_empty() && explicit_exclude_vendor.is_empty() {
        return Err(DispatchError::ReviewerVendorUnknown);
    }
    if reviewing.len() > policy.batch_max_lanes {
        return Err(DispatchError::TooManyLanes {
            count: reviewing.len(),
            max: policy.batch_max_lanes,
        });
    }
    if policy.budget_per_window > 0 {
        let used = budget.reviewer_dispatch_count(project, now);
        if used >= policy.budget_per_window {
            return Err(DispatchError::ReviewBudgetExceeded {
                project: project.to_string(),
                used,
                budget: policy.budget_per_window,
            });
        }
    }
    Ok(())
}

/// A fleet halt record (`FleetHalt`, `config.py:86`). `since` is the
/// recorded wall-clock timestamp (RFC3339), not a monotonic `Instant` —
/// Python's `_fleet_halt_line` (`cli.py:3241-3246`) renders it verbatim in
/// the refusal message, so a `None` here (an on-disk marker with no
/// timestamp) must still produce a readable line, never a missing field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetHalt {
    pub reason: String,
    pub since: Option<String>,
}

/// `dispatch refused: {this}; use --force to override.` — mirrors
/// `multiverse/cli.py`'s `_fleet_halt_line` exactly (`fleet halted since
/// <at>: <reason>`), falling back to `fleet halted: <reason>` when no
/// wall-clock timestamp was recorded.
fn fleet_halt_line(reason: &str, since: Option<&str>) -> String {
    match since {
        Some(at) => format!("fleet halted since {at}: {reason}"),
        None => format!("fleet halted: {reason}"),
    }
}

/// The fleet halt file, narrowed to a single read. An `Err` is a read
/// failure (corrupt/unreadable store), not "no halt recorded" — that case
/// is `Ok(None)`.
pub trait HaltQuery {
    /// Read the current fleet halt record, if any.
    fn read(&self) -> Result<Option<FleetHalt>, String>;
}

/// Check the fleet halt. Called at two sites, with different `dry_run`
/// behavior (`cli.py:3277-3283`, `:3708-3723`):
///
/// - Before planning: `dry_run` exempts the check entirely — a dry run
///   never spends a real dispatch slot, so it never needs `--force`.
/// - Immediately before pane creation (see
///   [`check_halt_before_pane_creation`]): never exempted, because a dry
///   run never reaches that call site at all.
///
/// An unreadable halt store is itself a refusal at both sites; `--force`
/// overrides only a genuinely active halt, never a read failure.
pub fn check_halt(halt: &dyn HaltQuery, check: HaltCheck) -> Result<(), DispatchError> {
    if check.dry_run {
        return Ok(());
    }
    match halt.read() {
        Ok(None) => Ok(()),
        Ok(Some(h)) => {
            if check.force {
                Ok(())
            } else {
                Err(DispatchError::FleetHaltActive {
                    reason: h.reason,
                    since: h.since,
                })
            }
        }
        Err(detail) => Err(DispatchError::FleetHaltUnreadable { detail }),
    }
}

/// [`check_halt`]'s two flags, named so a call site can't transpose them
/// positionally — unlike two adjacent `bool`s, a swap here means writing
/// the wrong field name, which is visible at the call site rather than a
/// silent behavior flip.
pub struct HaltCheck {
    pub force: bool,
    pub dry_run: bool,
}

/// The second halt check site: called exactly once, after planning
/// finishes and immediately before the runner would create a pane, in
/// case the fleet was halted mid-plan. Never exempted by `dry_run` — a
/// dry run never reaches this call site.
pub fn check_halt_before_pane_creation(
    halt: &dyn HaltQuery,
    force: bool,
) -> Result<(), DispatchError> {
    check_halt(
        halt,
        HaltCheck {
            force,
            dry_run: false,
        },
    )
}

/// Per-project park record `sweep --tick` writes next to the passdown
/// sidecar (card `20261130-b-f39dae` slice 4). Dispatch reads `resets_at`
/// from here when the sidecar itself is only the one-line state.
const QUOTA_PARK_FILE: &str = ".multiverse/quota-park.state";

/// A project whose `.multiverse/passdown.state` is `quota-pending` or
/// `quota-wrapped`. Fleet `pending`/`wrapped`/`up` never produce this
/// value: those keep their current dispatch behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaPark {
    pub project: String,
    pub state: String,
    pub resets_at: Option<String>,
}

/// Named reason a quota-parked dispatch refusal (and its `--force`
/// override) share: the project is quota-parked, the reset clock when
/// the sidecar or PASSDOWN has one, and how to resume.
fn quota_park_reason(project: &str, state: &str, resets_at: Option<&str>) -> String {
    let (clock, resume) = match resets_at {
        Some(at) => (
            format!("; weekly quota resets at {at}"),
            "Resume immediately on a backup seat (`quota_backup_accounts`) or on this seat at that reset",
        ),
        None => (
            String::new(),
            "Resume immediately on a backup seat (`quota_backup_accounts`) or on this seat once the weekly quota resets",
        ),
    };
    format!(
        "project {project} is quota-parked ({state}){clock}. {resume}; \
         `multiverse sweep --tick` drives the resume (`multiverse timer` is the host clock)"
    )
}

/// `--force` override line: the same named reason, printed rather than
/// used as a refusal.
pub fn quota_park_override_line(park: &QuotaPark) -> String {
    format!(
        "dispatch override: {}. Dispatching anyway because --force was given.",
        quota_park_reason(&park.project, &park.state, park.resets_at.as_deref())
    )
}

/// Refuse dispatch into a quota-parked project. Unlike [`check_halt`], a
/// dry run is not exempt — `--dry-run` must report the same named
/// refusal. `--force` overrides and returns the overridden reason for
/// the caller to print. `Ok(None)` when the project is not parked.
pub fn check_quota_park(
    park: Option<&QuotaPark>,
    force: bool,
) -> Result<Option<String>, DispatchError> {
    let Some(park) = park else {
        return Ok(None);
    };
    if force {
        return Ok(Some(quota_park_override_line(park)));
    }
    Err(DispatchError::QuotaParked {
        project: park.project.clone(),
        state: park.state.clone(),
        resets_at: park.resets_at.clone(),
    })
}

/// Read `.multiverse/passdown.state` and, when it is `quota-pending` or
/// `quota-wrapped`, the reset clock from `.multiverse/quota-park.state`
/// (`resets_at=`) or `.multiverse/PASSDOWN.md` (`resets_at:`). Fleet
/// `pending`/`wrapped`/`up` (and a missing sidecar) return `Ok(None)`
/// so they never refuse. A non-regular, unreadable, or unknown sidecar fails
/// closed as [`DispatchError::QuotaParkUnreadable`], naming its path and recovery.
pub fn read_quota_park(
    repository: &Path,
    project: &str,
) -> Result<Option<QuotaPark>, DispatchError> {
    let Some(state) = crate::nexus_seed::read_passdown_state(repository).map_err(|error| {
        DispatchError::QuotaParkUnreadable {
            detail: error.to_string(),
        }
    })?
    else {
        return Ok(None);
    };
    match state.as_str() {
        "quota-pending" | "quota-wrapped" => Ok(Some(QuotaPark {
            project: project.to_string(),
            state,
            resets_at: read_resets_at(repository),
        })),
        _ => Ok(None),
    }
}

/// Prefer the park record's `resets_at=`, then a PASSDOWN `resets_at:`
/// line. An empty value or the stub's `unknown` is no clock.
fn read_resets_at(repository: &Path) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string(mv_core::path::join(repository, QUOTA_PARK_FILE)) {
        for line in text.lines() {
            if let Some(value) = line.trim().strip_prefix("resets_at=") {
                let value = value.trim();
                if !value.is_empty() && value != "unknown" {
                    return Some(value.to_string());
                }
            }
        }
    }
    let text = std::fs::read_to_string(mv_core::path::join(
        repository,
        crate::nexus_seed::PASSDOWN_FILE,
    ))
    .ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(value) = line
            .strip_prefix("resets_at:")
            .or_else(|| line.strip_prefix("resets_at="))
        else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() && value != "unknown" {
            return Some(value.to_string());
        }
    }
    None
}

/// Fleet/project concurrency state a capacity check needs, already
/// resolved by the caller. The live-Herdr-listing and Herdr-lag grace
/// counting behind `open_here`/`fleet_open`/`other_floor_gaps`
/// (`runner.py`'s `_project_slots_grace_counts`) depends on a live Herdr
/// read and the routing log, both outside this crate's narrow scope —
/// this struct is the seam a caller fills in; `mv-cli`'s
/// `fleet_open_counts` does, for the real dispatch command.
#[derive(Debug, Clone)]
pub struct FleetCapacityInputs {
    /// `config.max_concurrent`.
    pub max_concurrent: u32,
    /// Effective fleet-wide running count of **worker** panes only (live
    /// agents plus Herdr-lag grace), *before* this batch. Card
    /// `20261115-b-65fe80`: a busy Nexus pane is excluded entirely, so it
    /// never costs a worker dispatch its last fleet slot — the caller
    /// filling in this struct (`mv-cli`'s `fleet_open_counts`) is where
    /// that exclusion happens, not this comparison.
    pub fleet_open: u32,
    /// This project's own open count, *before* this batch.
    pub project_open: u32,
    /// `project.min_slots`; `0` means no floor.
    pub project_min_slots: u32,
    /// `project.max_slots`; `None` falls back to `max_concurrent`
    /// (`project_ceiling`, `config.py:1650`).
    pub project_max_slots: Option<u32>,
    /// Every other project still short of its own floor, as
    /// `(name, gap)`, where `gap = max(0, min_slots - open_here)`.
    pub other_floor_gaps: Vec<(String, u32)>,
    /// How many seats this dispatch batch wants (usually `1`).
    pub batch_count: u32,
    /// Brief task ids and untagged-slot count that make up
    /// [`Self::fleet_open`]. Empty when the caller did not collect them;
    /// a fleet-cap refusal then omits the detail line.
    pub occupied: OccupiedList,
}

/// `concurrency_or_raise` + `project_slots_or_raise`
/// (`runner.py:1361-1368`, `:1483`, `:1679`): fleet cap, then project
/// ceiling, then (unless this batch stays within its own floor gap) the
/// cross-project floor-borrowing check.
pub fn check_fleet_capacity(inputs: &FleetCapacityInputs) -> Result<(), DispatchError> {
    if inputs.fleet_open + inputs.batch_count > inputs.max_concurrent {
        return Err(DispatchError::FleetCapExceeded {
            running: inputs.fleet_open,
            cap: inputs.max_concurrent,
            occupied: OccupiedList::new(inputs.occupied.task_ids.clone(), inputs.occupied.untagged),
        });
    }

    let ceiling = inputs.project_max_slots.unwrap_or(inputs.max_concurrent);
    if inputs.project_open + inputs.batch_count > ceiling {
        return Err(DispatchError::ProjectCeilingExceeded {
            open: inputs.project_open,
            ceiling,
        });
    }

    // A batch that entirely fills its own floor gap bypasses floor
    // borrowing — it is only catching this project up, not borrowing
    // from anyone else's headroom.
    let floor_gap = inputs.project_min_slots.saturating_sub(inputs.project_open);
    if inputs.batch_count <= floor_gap {
        return Ok(());
    }

    let free_after =
        inputs.max_concurrent as i64 - (inputs.fleet_open as i64 + inputs.batch_count as i64);
    let needed_elsewhere: u32 = inputs.other_floor_gaps.iter().map(|(_, gap)| *gap).sum();
    if free_after >= needed_elsewhere as i64 {
        return Ok(());
    }

    let mut limiting: Vec<(String, u32)> = inputs
        .other_floor_gaps
        .iter()
        .filter(|(_, gap)| *gap > 0)
        .cloned()
        .collect();
    limiting.sort_by_key(|(_, gap)| std::cmp::Reverse(*gap));
    Err(DispatchError::ProjectFloorBorrowRefused {
        free_after: free_after.max(0) as u32,
        max_concurrent: inputs.max_concurrent,
        needed_elsewhere,
        limiting,
    })
}

/// Active reservation summary derived from
/// [`mv_state::grant_store::GrantState`] for one dispatching `(project, role)`
/// at timestamp `now`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantCapacityView {
    /// Own queues use a hard max_lanes ceiling, never fleet capacity grants.
    pub own_queue: bool,
    /// Total remaining lanes reserved by active grants belonging to *other*
    /// projects (`grant.project != project`). Ordinary dispatch adds this to
    /// `live_open` (`effective_open = live_open + other_project_remaining`).
    pub other_project_remaining: u32,
    /// Per-project active remaining lanes for other projects, used to subtract
    /// a granted project's own reservation from its floor gap without
    /// double-counting while preserving every other project's floor gap.
    pub other_project_reserved: std::collections::BTreeMap<String, u32>,
    /// Active grants matching `(project, role)` (project matches and
    /// `grant.role` is either `None` or `Some(role)`), ordered by consumption
    /// priority: highest specificity first, then earliest `expires_at`, then
    /// grant `id`.
    pub matching_grants: Vec<mv_state::grant_store::Grant>,
}

impl GrantCapacityView {
    /// Adjust `inputs` for an ordinary (non-granted) dispatch: treat other
    /// projects' active reservations as occupied capacity and subtract each
    /// granted project's own reservation from its floor gap so granted
    /// projects are not double-counted while all other floor gaps stay intact.
    pub fn adjust_capacity_for_ordinary(
        &self,
        inputs: &FleetCapacityInputs,
    ) -> FleetCapacityInputs {
        let mut adjusted = inputs.clone();
        adjusted.fleet_open = inputs
            .fleet_open
            .saturating_add(self.other_project_remaining);
        adjusted.other_floor_gaps = inputs
            .other_floor_gaps
            .iter()
            .filter_map(|(name, gap)| {
                let reserved = self.other_project_reserved.get(name).copied().unwrap_or(0);
                let remaining_gap = gap.saturating_sub(reserved);
                (remaining_gap > 0).then(|| (name.clone(), remaining_gap))
            })
            .collect();
        adjusted
    }

    /// Pick the highest-priority active grant matching `(project, role, seat)`.
    /// When `requires_role_bypass` is `true`, only a grant that explicitly
    /// names `role` (and `seat`, if specified) is eligible — a wildcard
    /// `role: None` grant never bypasses `roles_allowed`.
    pub fn matching_grant_for_seat(
        &self,
        seat: &str,
        requires_role_bypass: bool,
    ) -> Option<&mv_state::grant_store::Grant> {
        self.matching_grants.iter().find(|grant| {
            grant
                .seat
                .as_deref()
                .is_none_or(|required| required == seat)
                && (!requires_role_bypass || grant.role.is_some())
        })
    }

    /// Build selector rules from this view:
    /// - `roles_allowed` bypass is enabled ONLY for seats covered by an active
    ///   grant that explicitly names the dispatched role.
    /// - When ordinary capacity failed (`!ordinary_capacity_ok`) and every
    ///   matching grant names a required `--seat`, seat selection is
    ///   restricted to those targeted seats.
    pub fn selector_rules(&self, ordinary_capacity_ok: bool) -> selector::GrantSelectorRules {
        let mut bypass_roles_allowed_any_seat = false;
        let mut bypass_roles_allowed_seats = std::collections::BTreeSet::new();
        for grant in &self.matching_grants {
            if grant.role.is_some() {
                match &grant.seat {
                    None => bypass_roles_allowed_any_seat = true,
                    Some(seat) => {
                        bypass_roles_allowed_seats.insert(seat.clone());
                    }
                }
            }
        }
        let required_seats = if ordinary_capacity_ok
            || self.matching_grants.is_empty()
            || self.matching_grants.iter().any(|g| g.seat.is_none())
        {
            None
        } else {
            Some(
                self.matching_grants
                    .iter()
                    .filter_map(|g| g.seat.clone())
                    .collect(),
            )
        };
        selector::GrantSelectorRules {
            required_seats,
            bypass_roles_allowed_any_seat,
            bypass_roles_allowed_seats,
        }
    }
}

/// Project `state` at timestamp `now` into a [`GrantCapacityView`] for
/// `(project, role)`.
pub fn grant_capacity_view(
    state: &mv_state::grant_store::GrantState,
    project: &str,
    role: &str,
    now: i64,
) -> GrantCapacityView {
    let mut view = GrantCapacityView::default();
    for grant in state.active_at(now) {
        if grant.project != project {
            view.other_project_remaining = view
                .other_project_remaining
                .saturating_add(grant.remaining_lanes);
            let entry = view
                .other_project_reserved
                .entry(grant.project.clone())
                .or_default();
            *entry = entry.saturating_add(grant.remaining_lanes);
        } else if grant
            .role
            .as_deref()
            .is_none_or(|required| required == role)
        {
            view.matching_grants.push(grant.clone());
        }
    }
    view.matching_grants.sort_by(|a, b| {
        let rank = |g: &mv_state::grant_store::Grant| match (g.seat.is_some(), g.role.is_some()) {
            (true, true) => 0u8,
            (true, false) => 1u8,
            (false, true) => 2u8,
            (false, false) => 3u8,
        };
        (rank(a), a.expires_at, &a.id).cmp(&(rank(b), b.expires_at, &b.id))
    });
    view
}

/// Result of checking fleet/project capacity against active operator grants at
/// final admission for a concrete `(project, role, seat)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantCapacityDecision {
    /// Admitted under ordinary fleet/project capacity (after counting other
    /// projects' active reservations). No grant is consumed.
    Ordinary,
    /// Admitted with a matching active grant. `grant_id` must be consumed
    /// atomically while the fleet lock is held. `bypassed_capacity` is `true`
    /// when ordinary fleet/project capacity would have refused this dispatch.
    Granted {
        grant_id: String,
        bypassed_capacity: bool,
    },
}

fn check_ordinary_capacity_with_grants(
    inputs: &FleetCapacityInputs,
    view: &GrantCapacityView,
) -> Result<(), DispatchError> {
    let adjusted = view.adjust_capacity_for_ordinary(inputs);
    match check_fleet_capacity(&adjusted) {
        Ok(()) => Ok(()),
        Err(DispatchError::FleetCapExceeded { cap, occupied, .. })
            if view.other_project_remaining > 0 =>
        {
            Err(DispatchError::FleetCapExceededWithGrants {
                running: inputs.fleet_open,
                reserved: view.other_project_remaining,
                cap,
                occupied,
            })
        }
        Err(err) => Err(err),
    }
}

/// Plan-time fleet/project capacity check aware of active operator grants.
///
/// Returns `Ok(true)` when ordinary capacity passes, `Ok(false)` when ordinary
/// capacity failed but `view` has at least one active grant matching
/// `(project, role)` (so seat selection must target a seat covered by it), or
/// `Err(...)` when ordinary capacity failed and no matching grant exists.
/// An own queue's hard capacity must pass even with a matching grant.
pub fn check_fleet_capacity_with_grants(
    inputs: &FleetCapacityInputs,
    view: &GrantCapacityView,
) -> Result<bool, DispatchError> {
    if view.own_queue {
        check_fleet_capacity(inputs)?;
    }
    match check_ordinary_capacity_with_grants(inputs, view) {
        Ok(()) => Ok(true),
        Err(_) if !view.matching_grants.is_empty() => Ok(false),
        Err(err) => Err(err),
    }
}

/// Final fleet-lock admission decision for a concrete `(project, role, seat)`.
///
/// - Ordinary dispatch counts `other_project_remaining` against
///   `max_concurrent` and preserves other projects' floor gaps after
///   subtracting reservations belonging to granted projects.
/// - A matching active grant (matching `project`, optional `role`, optional
///   `seat`, and — when `requires_role_bypass` is `true` — explicitly naming
///   `role`) is selected for atomic consumption and allows bypassing fleet
///   `max_concurrent`, project ceiling, and floor-borrowing refusals.
/// - Own queues always enforce their hard capacity first; a matching grant
///   is consumed only for explicit role authorization, never fleet capacity.
/// - If `requires_role_bypass` is `true` and no active grant explicitly names
///   `role` (and `seat`, if specified), admission is refused even when
///   ordinary capacity is available.
pub fn evaluate_final_admission_with_grants(
    inputs: &FleetCapacityInputs,
    view: &GrantCapacityView,
    seat: &str,
    requires_role_bypass: bool,
) -> Result<GrantCapacityDecision, DispatchError> {
    if view.own_queue {
        check_fleet_capacity(inputs)?;
        if !requires_role_bypass {
            return Ok(GrantCapacityDecision::Ordinary);
        }
    }
    let ordinary = check_ordinary_capacity_with_grants(inputs, view);
    if let Some(grant) = view.matching_grant_for_seat(seat, requires_role_bypass) {
        return Ok(GrantCapacityDecision::Granted {
            grant_id: grant.id.clone(),
            bypassed_capacity: ordinary.is_err(),
        });
    }
    if requires_role_bypass {
        return Err(DispatchError::GrantRoleBypassMissing {
            seat: seat.to_string(),
        });
    }
    ordinary?;
    Ok(GrantCapacityDecision::Ordinary)
}

// --- Single-seat projects, own queues, per-project seat caps ---------------
//
// Card `20261207-b-540d0a`. The config keys live in `mv_config::load`
// (`ProjectPlacement`, `SeatSettings`); these are the pure decisions the
// dispatch path applies at plan time and again at admission.

/// How a project's `seat` pin shapes one dispatch's chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatPin {
    /// No `seat` configured: the role's own chain, preferences, and
    /// exclusions apply unchanged.
    Unpinned,
    /// The chain is `[seat]` alone; `--prefer`, fleet preference, and
    /// `accounts prefer` reordering never apply.
    Pinned {
        seat: String,
        /// A Critic reviewing on the pinned seat's own vendor: its
        /// dispatch record carries `single_vendor_review=true`, and
        /// [`DispatchRequest::pinned_vendor`] drops that vendor from the
        /// author exclusions so the review can run at all.
        single_vendor_review: bool,
    },
    /// A pinned project's Critic with `borrow_critic = true`, dispatched
    /// with `--exclude-vendor` naming the pinned vendor: it uses the
    /// role's configured chain like an unpinned project.
    BorrowedCritic { seat: String },
}

impl SeatPin {
    /// The seat a pinned chain resolves to, if any.
    pub fn pinned_seat(&self) -> Option<&str> {
        match self {
            Self::Pinned { seat, .. } => Some(seat),
            Self::Unpinned | Self::BorrowedCritic { .. } => None,
        }
    }

    pub fn single_vendor_review(&self) -> bool {
        matches!(
            self,
            Self::Pinned {
                single_vendor_review: true,
                ..
            }
        )
    }
}

/// Decide how `seat` (the project's pin, if any) applies to a dispatch of
/// `role`. `excluded_vendors` are this dispatch's explicit
/// `--exclude-vendor` values, already resolved to vendors
/// ([`resolve_exclude_vendor`]).
pub fn resolve_seat_pin(
    project: &str,
    seat: Option<&str>,
    seat_vendor: &str,
    borrow_critic: bool,
    role: &str,
    reviewer_role: &str,
    excluded_vendors: &[String],
) -> Result<SeatPin, DispatchError> {
    let Some(seat) = seat else {
        return Ok(SeatPin::Unpinned);
    };
    let excludes_pinned = excluded_vendors.iter().any(|v| v == seat_vendor);
    if role == reviewer_role {
        if borrow_critic && excludes_pinned {
            return Ok(SeatPin::BorrowedCritic {
                seat: seat.to_string(),
            });
        }
        return Ok(SeatPin::Pinned {
            seat: seat.to_string(),
            single_vendor_review: true,
        });
    }
    if excludes_pinned {
        return Err(DispatchError::SeatPinExcluded {
            project: project.to_string(),
            seat: seat.to_string(),
            vendor: seat_vendor.to_string(),
            role: role.to_string(),
        });
    }
    Ok(SeatPin::Pinned {
        seat: seat.to_string(),
        single_vendor_review: false,
    })
}

/// A seat's fleet-wide limit: the lower of the state-file cap (`accounts
/// limit`, which quota tuning also writes) and the operator's
/// `[seats.<seat>] max_lanes` ceiling. `None` when neither is set.
pub fn seat_limit(state_cap: Option<u32>, seat_max_lanes: Option<u32>) -> Option<u32> {
    match (state_cap, seat_max_lanes) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The `(cap, open)` pair one seat is checked against for one project:
/// the fleet-wide pair (`global_cap` against `global_open`, lanes on that
/// seat across every project, fleet and own-queue alike) unless this
/// project's own `seat_caps` entry is already full, in which case that
/// pair binds instead. A seat is admitted only when neither is full, so
/// the effective room is `min(project cap - project lanes, global
/// headroom)`.
pub fn bind_project_seat_cap(
    global_cap: Option<u32>,
    global_open: Option<u32>,
    project_cap: Option<u32>,
    project_open: u32,
) -> (Option<u32>, Option<u32>) {
    match project_cap {
        Some(cap) if project_open >= cap => (Some(cap), Some(project_open)),
        _ => (global_cap, global_open),
    }
}

/// An own-queue project's capacity inputs: its own worker lanes against
/// its own `max_lanes`, in place of the fleet's count and
/// `max_concurrent`. Other projects' floors never bind it, since it never
/// borrows fleet slots.
pub fn own_queue_capacity_inputs(
    inputs: &FleetCapacityInputs,
    own_open: u32,
    max_lanes: u32,
) -> FleetCapacityInputs {
    FleetCapacityInputs {
        max_concurrent: max_lanes,
        fleet_open: own_open,
        project_open: inputs.project_open,
        project_min_slots: 0,
        project_max_slots: inputs.project_max_slots,
        other_floor_gaps: Vec::new(),
        batch_count: inputs.batch_count,
        occupied: OccupiedList::default(),
    }
}

/// An own-queue project's grant view: reservations hold fleet slots, not
/// this project's own queue. Matching grants retain role authorization,
/// but can never bypass the substituted hard `max_lanes` ceiling and are
/// consumed only when role authorization is required.
pub fn own_queue_grant_view(view: &GrantCapacityView) -> GrantCapacityView {
    GrantCapacityView {
        own_queue: true,
        other_project_remaining: 0,
        other_project_reserved: std::collections::BTreeMap::new(),
        matching_grants: view.matching_grants.clone(),
    }
}

/// Rename a fleet-cap refusal raised against
/// [`own_queue_capacity_inputs`] to the own-queue refusal it really is.
pub fn own_queue_error(error: DispatchError, project: &str) -> DispatchError {
    match error {
        DispatchError::FleetCapExceeded { running, cap, .. }
        | DispatchError::FleetCapExceededWithGrants { running, cap, .. } => {
            DispatchError::OwnQueueFull {
                project: project.to_string(),
                open: running,
                max_lanes: cap,
            }
        }
        other => other,
    }
}

/// Everything [`plan_dispatch`] needs about one dispatch request that
/// does not come from a live store (concurrency, halt, routing log) —
/// those are supplied separately so this struct stays plain data.
#[derive(Debug, Clone)]
pub struct DispatchRequest<'a> {
    pub role: &'a str,
    pub reviewer_role: &'a str,
    pub nexus_role: &'a str,
    pub project: &'a str,
    pub task_id: &'a str,
    pub task_len_chars: usize,
    /// Task ids named by `--reviewing`.
    pub reviewing: &'a [String],
    /// Raw `--exclude-vendor` values, unresolved.
    pub explicit_exclude_vendor: &'a [String],
    /// Raw `--prefer <seat>` values from this dispatch invocation, ordered.
    /// Overrides `fleet_prefer` when non-empty.
    pub dispatch_prefer: &'a [String],
    /// Fleet-wide default preferred seats from runtime state (`accounts prefer`).
    pub fleet_prefer: &'a [String],
    /// A seat-pinned Critic's own vendor ([`SeatPin::single_vendor_review`]):
    /// dropped from the author exclusions so the review runs on the pinned
    /// seat. `None` for every other dispatch.
    pub pinned_vendor: Option<&'a str>,
    pub chain: &'a [Seat],
    pub policy: FallbackPolicy,
    pub review_policy: ReviewPolicy,
    /// `config.dispatch_min_quota_percent`; `0`/`None` disables it.
    pub fleet_min_quota_percent: Option<f64>,
    /// `--wait-for-seat`.
    pub wait_for_capacity: bool,
    /// `None` waits indefinitely; `Some(1800.0)` is the CLI default. One
    /// budget for the whole dispatch: fleet-capacity and seat waits both
    /// draw on it, counted from [`DispatchRequest::already_waited`].
    pub capacity_timeout: Option<f64>,
    /// Seconds this same dispatch already spent waiting before this
    /// [`plan_dispatch`] call — `0.0` on a first attempt, the elapsed wait
    /// when a caller re-plans after admission found the fleet full again
    /// (card `20261122-b-4c82c5`), so `capacity_timeout` stays a bound on
    /// the whole wait and a timed-out refusal reports all of it.
    pub already_waited: f64,
    pub force: bool,
    pub dry_run: bool,
    /// A quota-parked sidecar (`quota-pending`/`quota-wrapped`) already
    /// read by the caller via [`read_quota_park`]. `None` when the
    /// project is not quota-parked: missing sidecar, or a fleet
    /// `pending`/`wrapped`/`up` value, none of which refuse dispatch.
    pub quota_park: Option<QuotaPark>,
}

/// Maximum number of task ids listed explicitly in a fleet-cap refusal's
/// `counted:` detail line.
pub const MAX_OCCUPIED_DISPLAY_IDS: usize = 8;

/// Maximum rendered byte length of the `counted: ...` detail line
/// (excluding its leading newline) in a fleet-cap refusal.
pub const MAX_OCCUPIED_DISPLAY_BYTES: usize = 256;

/// Maximum byte length of any single task id rendered in `counted: ...`.
const MAX_OCCUPIED_ID_BYTES: usize = 64;

/// Counted fleet-worker occupancy carried onto a fleet-cap refusal:
/// sorted brief task ids plus a count of untagged slots (live untracked
/// worker panes or legacy rows with no task id). Never carries pane text
/// or agent names. Empty [`Display`](fmt::Display) when both are empty.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OccupiedList {
    pub task_ids: Vec<String>,
    pub untagged: u32,
}

impl OccupiedList {
    /// Normalized, deterministically sorted occupancy for a refusal detail
    /// line. Any empty, control-only, or Unicode-format-only task id is
    /// counted as `untagged` rather than emitted as a blank label.
    pub fn new(task_ids: Vec<String>, untagged: u32) -> Self {
        let mut clean = Vec::with_capacity(task_ids.len());
        let mut total_untagged = untagged;
        for raw in task_ids {
            match sanitize_task_id(&raw) {
                Some(id) => clean.push(id),
                None => total_untagged = total_untagged.saturating_add(1),
            }
        }
        clean.sort();
        Self {
            task_ids: clean,
            untagged: total_untagged,
        }
    }

    /// Total occupied slots represented by this list (`task_ids.len() + untagged`).
    pub fn total(&self) -> u32 {
        u32::try_from(self.task_ids.len())
            .unwrap_or(u32::MAX)
            .saturating_add(self.untagged)
    }

    /// Whether no occupancy entries were collected.
    pub fn is_empty(&self) -> bool {
        self.task_ids.is_empty() && self.untagged == 0
    }

    /// Renders the bounded `counted: ...` line (without a leading newline),
    /// or `None` when empty.
    fn format_counted_line(&self) -> Option<String> {
        let mut ids: Vec<String> = Vec::with_capacity(self.task_ids.len());
        let mut total_untagged = self.untagged;
        for raw in &self.task_ids {
            match sanitize_task_id(raw) {
                Some(id) => ids.push(id),
                None => total_untagged = total_untagged.saturating_add(1),
            }
        }
        if ids.is_empty() {
            if total_untagged == 0 {
                return None;
            }
            return Some(format!("counted: {total_untagged} untagged"));
        }
        ids.sort();
        let total_ids = ids.len();
        let mut line = String::from("counted: ");
        let mut shown = 0usize;
        for raw_id in ids.iter().take(MAX_OCCUPIED_DISPLAY_IDS) {
            let id = truncate_utf8(raw_id, MAX_OCCUPIED_ID_BYTES);
            let sep = if shown == 0 { "" } else { ", " };
            let remaining_after = total_ids - (shown + 1);
            let trailer = occupied_trailer(remaining_after, total_untagged);
            let needed = line.len() + sep.len() + id.len() + trailer.len();
            if needed > MAX_OCCUPIED_DISPLAY_BYTES {
                break;
            }
            line.push_str(sep);
            line.push_str(&id);
            shown += 1;
        }
        let omitted = total_ids - shown;
        if shown == 0 {
            let summary = if total_untagged > 0 {
                format!("counted: +{omitted} more, +{total_untagged} untagged")
            } else {
                format!("counted: +{omitted} more")
            };
            return Some(summary);
        }
        line.push_str(&occupied_trailer(omitted, total_untagged));
        Some(line)
    }
}

fn sanitize_task_id(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !is_unicode_format(*c))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Unicode format (Cf) characters that can disguise a displayed task id:
/// bidi embeddings/overrides (`U+202A`–`U+202E`) and isolates
/// (`U+2066`–`U+2069`), zero-width (`U+200B`–`U+200D`, `U+2060`, `U+FEFF`),
/// Arabic letter mark (`U+061C`), and Mongolian vowel separator (`U+180E`).
/// Explicit ranges, so this crate does not take a general-category dependency.
fn is_unicode_format(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200D}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let ellipsis = "...";
    let budget = max_bytes.saturating_sub(ellipsis.len());
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        if idx + ch.len_utf8() > budget {
            break;
        }
        end = idx + ch.len_utf8();
    }
    let mut out = String::with_capacity(end + ellipsis.len());
    out.push_str(&s[..end]);
    out.push_str(ellipsis);
    out
}

fn occupied_trailer(omitted: usize, untagged: u32) -> String {
    match (omitted, untagged) {
        (0, 0) => String::new(),
        (m, 0) => format!(" (+{m} more)"),
        (0, u) => format!(" (+{u} untagged)"),
        (m, u) => format!(" (+{m} more, +{u} untagged)"),
    }
}

impl fmt::Display for OccupiedList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(line) = self.format_counted_line() {
            write!(f, "\n{line}")
        } else {
            Ok(())
        }
    }
}

/// Every typed refusal [`plan_dispatch`] and its helpers can raise.
/// Mirrors the distinct exception classes in `dispatch.py`/`accounts.py`
/// this module's brief covers; `mv-cli`'s exit-code boundary maps these
/// to `EXIT_NEEDS_CONFIG`/`EXIT_ERROR` (`commands::dispatch`'s own match
/// over this enum).
#[derive(Debug, Clone, thiserror::Error)]
pub enum DispatchError {
    /// `raw` (from `--exclude-vendor`) resolves to no configured vendor,
    /// account, or account kind.
    #[error(
        "{raw:?} is not a known vendor, account, or account kind. \
         Vendors: {vendors:?}. Accounts: {accounts:?}. Kinds: {kinds:?}."
    )]
    UnknownVendor {
        raw: String,
        vendors: Vec<String>,
        accounts: Vec<String>,
        kinds: Vec<String>,
    },

    /// `raw` (from `--prefer`) resolves to no configured account name or short
    /// code.
    #[error("{raw:?} is not a known account. Accounts: {accounts:?}.")]
    UnknownPreferredSeat { raw: String, accounts: Vec<String> },

    /// `--reviewing` named a task id with no dispatch recorded in the
    /// given project's routing log.
    #[error("task {task_id:?} was never dispatched in project {project:?}'s routing log")]
    UnknownReviewedTask { task_id: String, project: String },

    /// The project's routing log exists but cannot be read, so a reviewed
    /// task's dispatch record can be neither found nor ruled out.
    #[error(transparent)]
    RoutingHistoryUnreadable(#[from] HistoryUnreadable),
    /// Admission state exists but cannot be trusted.
    #[error(transparent)]
    AdmissionState(#[from] mv_state::breaker_store::StoreError),

    /// The reviewed task's routing-log entry has no recorded account to
    /// resolve a vendor from.
    #[error("task {task_id:?}'s routing-log entry has no recorded account")]
    ReviewedTaskMissingAccount { task_id: String },

    /// The reviewed task's recorded account is no longer configured.
    #[error("task {task_id:?}'s recorded account {account:?} is no longer in config")]
    ReviewedTaskAccountGone { task_id: String, account: String },

    /// Critic dispatch was given neither `--reviewing` nor
    /// `--exclude-vendor`, so there is no author vendor to exclude.
    #[error(
        "\nCritic dispatch needs --reviewing <task-id> or --exclude-vendor <vendor> — neither was given, so there is no author vendor to exclude and this dispatch would be free to land on the author's own vendor.\n\
         Name the lane under review with --reviewing, or exclude a vendor directly with --exclude-vendor.\n"
    )]
    ReviewerVendorUnknown,

    /// `--reviewing` named more lanes than `review_policy.batch_max_lanes`
    /// allows in one batch.
    #[error("--reviewing named {count} lanes, over the configured batch_max_lanes of {max}")]
    TooManyLanes { count: usize, max: usize },

    /// The project already used its rolling 24h Critic-dispatch budget
    /// (`review_policy.budget_per_window`).
    #[error(
        "project {project:?} has already made {used}/{budget} Critic dispatches in the last 24h"
    )]
    ReviewBudgetExceeded {
        project: String,
        used: u32,
        budget: u32,
    },

    /// The fleet is halted and `--force` was not given.
    #[error("dispatch refused: {}; use --force to override.", fleet_halt_line(.reason, .since.as_deref()))]
    FleetHaltActive {
        reason: String,
        since: Option<String>,
    },

    /// The fleet halt store could not be read, so dispatch refuses rather
    /// than guessing whether a halt is active.
    #[error("dispatch refused: could not verify fleet halt ({detail})")]
    FleetHaltUnreadable { detail: String },

    /// The project is quota-parked (`quota-pending` or `quota-wrapped`)
    /// and `--force` was not given. Unlike [`Self::FleetHaltActive`], a dry
    /// run is not exempt: `--dry-run` must report the same named refusal.
    #[error(
        "dispatch refused: {}; use --force to override.",
        quota_park_reason(.project, .state, .resets_at.as_deref())
    )]
    QuotaParked {
        project: String,
        state: String,
        resets_at: Option<String>,
    },

    /// The project's passdown sidecar could not be read as a known state, so
    /// dispatch refuses rather than guessing whether it is quota-parked.
    #[error("dispatch refused: could not verify quota park ({detail})")]
    QuotaParkUnreadable { detail: String },

    /// Starting this batch would exceed `max_concurrent`. Led by the same
    /// `workers N/CAP` count `multiverse workers` prints (cards
    /// `20261122-b-4ad223`, `20261122-b-8a6be8`), so dispatch, council, and
    /// the `--wait-for-seat` progress line all name the number the panel
    /// shows rather than a second phrasing of it. When the caller collected
    /// occupancy identities, the message names them (card
    /// `20261207-b-4cee5a`) so a later mismatch report is diagnosable.
    #[error(
        "workers {running}/{cap}: {running} agent(s) already running and max_concurrent is {cap}; \
         nothing was started{occupied}"
    )]
    FleetCapExceeded {
        running: u32,
        cap: u32,
        occupied: OccupiedList,
    },

    /// Starting this batch would exceed `max_concurrent` once active operator
    /// lane reservations held by other projects are counted as occupied.
    #[error(
        "workers {running}/{cap} (+ {reserved} reserved by active grants): {} effective slot(s) \
         occupied and max_concurrent is {cap}; nothing was started{occupied}",
        running.saturating_add(*.reserved)
    )]
    FleetCapExceededWithGrants {
        running: u32,
        reserved: u32,
        cap: u32,
        occupied: OccupiedList,
    },

    /// The selected seat's `roles_allowed` does not include this role and no
    /// active operator grant explicitly names both the role (and seat, if set).
    #[error(
        "dispatch refused: seat {seat:?} does not allow this role without an active operator \
         grant explicitly naming the role"
    )]
    GrantRoleBypassMissing { seat: String },

    /// Starting this batch would exceed the project's own slot ceiling.
    #[error("project already has {open} agent(s) running and its ceiling is {ceiling}; nothing was started")]
    ProjectCeilingExceeded { open: u32, ceiling: u32 },

    /// An own-queue project (`queue = "own"`) is already at its own
    /// `max_lanes`; the fleet's `max_concurrent` is never consulted for it.
    #[error(
        "own queue {project} {open}/{max_lanes}: {open} lane(s) already running and the \
         project's max_lanes is {max_lanes}; nothing was started"
    )]
    OwnQueueFull {
        project: String,
        open: u32,
        max_lanes: u32,
    },

    /// A seat-pinned project was asked to exclude its only seat's vendor
    /// for a role that may not borrow another one.
    #[error(
        "project {project:?} is pinned to seat {seat:?} (vendor {vendor:?}); excluding that \
         vendor would leave this {role} no seat. Only a Critic may borrow another vendor, and \
         only when the project sets borrow_critic = true"
    )]
    SeatPinExcluded {
        project: String,
        seat: String,
        vendor: String,
        role: String,
    },

    /// A seat-pinned project's only seat cannot take this dispatch now —
    /// it never falls back to another seat.
    #[error(
        "project {project:?} is pinned to seat {seat:?} ({limit}); it never falls back to \
         another seat, so nothing was started: {reason}"
    )]
    SeatPinUnavailable {
        project: String,
        seat: String,
        limit: String,
        reason: String,
    },

    /// Starting this batch would borrow fleet capacity that another
    /// project still needs to reach its own configured floor.
    #[error(
        "starting another agent here would leave only {free_after} free fleet slot(s) \
         (max_concurrent is {max_concurrent}), but other projects still need \
         {needed_elsewhere} slot(s) to reach their own floor: {limiting:?}"
    )]
    ProjectFloorBorrowRefused {
        free_after: u32,
        max_concurrent: u32,
        needed_elsewhere: u32,
        limiting: Vec<(String, u32)>,
    },

    /// No seat in the chain was available or willing; wraps the
    /// selector's own exhaustion error.
    #[error(transparent)]
    ChainExhausted(#[from] ChainExhaustedError),

    /// `--wait-for-seat` failed while waiting on a seat; wraps the
    /// selector's own wait error.
    #[error(transparent)]
    Wait(#[from] WaitError),

    /// `--wait-for-seat` spent its whole budget waiting on fleet or
    /// project capacity and `refusal` still stood (card
    /// `20261122-b-4c82c5`): the same refusal a synchronous check raises,
    /// plus how long this dispatch waited for it to clear on the first
    /// line, keeping any trailing `counted:` detail line underneath.
    #[error("{}", format_capacity_wait_timed_out(.refusal, *.waited_secs))]
    CapacityWaitTimedOut {
        refusal: Box<DispatchError>,
        waited_secs: f64,
    },
}

/// The suffix a `--wait-for-seat` refusal carries once its wait ran out —
/// [`DispatchError::CapacityWaitTimedOut`]'s own, shared with a timed-out
/// seat wait ([`WaitError::TimedOut`]) and `mv-cli`'s admission-time
/// refusal so all three say it the same way.
pub fn waited_note(waited_secs: f64) -> String {
    format!(" (gave up after waiting {waited_secs:.0}s with --wait-for-seat)")
}

/// Appends [`waited_note`] to the first line of `refusal`, leaving any
/// trailing detail lines (such as a fleet-cap refusal's `counted: ...`
/// line) intact underneath so callers reading line 1 see the exact same
/// first line as before.
pub fn append_waited_note(refusal: &str, waited_secs: f64) -> String {
    let note = waited_note(waited_secs);
    match refusal.split_once('\n') {
        Some((first, rest)) => format!("{first}{note}\n{rest}"),
        None => format!("{refusal}{note}"),
    }
}

fn format_capacity_wait_timed_out(refusal: &DispatchError, waited_secs: f64) -> String {
    append_waited_note(&refusal.to_string(), waited_secs)
}

/// Polls `capacity` — a fresh re-count on every call, never a frozen
/// snapshot — at the same cadence [`selector::select_or_wait`] already
/// uses for a capped seat, until [`check_fleet_capacity`] passes or
/// `timeout` elapses. Card `20261110-b-c314f9`: [`plan_dispatch`] used to
/// run `check_fleet_capacity` exactly once, against the snapshot taken
/// before this dispatch asked to wait at all, so `--wait-for-seat`
/// refused a full fleet immediately instead of waiting for a slot the
/// same way it already waits for a capped seat. A fleet already *over*
/// its cap (the cap lowered under live agents) waits the same way: the
/// check is `open + batch > cap`, so it refuses — and is retried — at
/// and above the cap alike.
///
/// `already_waited` is counted against `timeout` (one budget per
/// dispatch). Returns the total waited so far on success; on timeout,
/// [`DispatchError::CapacityWaitTimedOut`] wrapping the refusal a
/// synchronous `check_fleet_capacity` call would have raised, with how
/// long was waited (card `20261122-b-4c82c5`).
#[cfg(test)]
fn wait_for_fleet_capacity(
    capacity: &mut dyn FnMut() -> FleetCapacityInputs,
    timeout: Option<f64>,
    already_waited: f64,
    poll_interval: f64,
    sleeper: &mut dyn selector::Sleeper,
    on_wait: &mut dyn FnMut(&str),
) -> Result<f64, DispatchError> {
    wait_for_fleet_capacity_with_grants(
        &mut || Ok(capacity()),
        &|| GrantCapacityView::default(),
        timeout,
        already_waited,
        poll_interval,
        sleeper,
        on_wait,
    )
    .map(|(waited, _, _)| waited)
}

fn wait_for_fleet_capacity_with_grants(
    capacity: &mut dyn FnMut() -> Result<FleetCapacityInputs, HistoryUnreadable>,
    grants: &dyn Fn() -> GrantCapacityView,
    timeout: Option<f64>,
    already_waited: f64,
    poll_interval: f64,
    sleeper: &mut dyn selector::Sleeper,
    on_wait: &mut dyn FnMut(&str),
) -> Result<(f64, bool, GrantCapacityView), DispatchError> {
    let mut waited = already_waited.max(0.0);
    loop {
        let view = grants();
        match check_fleet_capacity_with_grants(&capacity()?, &view) {
            Ok(ordinary_ok) => return Ok((waited, ordinary_ok, view)),
            Err(err) => {
                if let Some(timeout) = timeout {
                    if waited >= timeout {
                        return Err(DispatchError::CapacityWaitTimedOut {
                            refusal: Box::new(err),
                            waited_secs: waited,
                        });
                    }
                }
                on_wait(&format!("waiting for fleet capacity: {err}"));
                let this_sleep = match timeout {
                    None => poll_interval,
                    Some(timeout) => poll_interval.min(timeout - waited),
                }
                .max(0.0);
                sleeper.sleep(std::time::Duration::from_secs_f64(this_sleep));
                waited += this_sleep;
            }
        }
    }
}

/// `DispatchPlanner.plan` (`dispatch.py:1073-1305`), narrowed to this
/// crate's decision scope: halt, fleet/project capacity, reviewer
/// preconditions, exclude-vendor resolution, then seat selection. Checks
/// run in Python's own order — refuse before spending anything.
///
/// `capacity` is a callback rather than a frozen [`FleetCapacityInputs`]
/// so a `--wait-for-seat` dispatch can re-count it on every poll (card
/// `20261110-b-c314f9`) — a caller that is not waiting still only ever
/// calls it once.
///
/// `chain_source` is the same idea for the seat chain (card
/// `20261123-b-31b32b`): a `--wait-for-seat` dispatch hands it to
/// [`selector::select_or_wait`], which calls it fresh on every poll, so a
/// capped seat whose open count drops mid-wait is seen on the next poll.
/// It used to get a static copy of `req.chain`, so a seat full when the
/// wait began stayed full until the timeout. A dispatch that does not
/// wait selects from `req.chain` and never calls it.
///
/// `sleeper` is the same injectable seam [`selector::select_or_wait`]
/// already takes — a real caller passes `&mut selector::RealSleeper`, a
/// test passes a fake that records calls instead of blocking (card
/// `20261110-b-839ec1`: without this seam, the `wait_for_capacity &&
/// !dry_run` branch could only be exercised with a real sleep, so no
/// plan_dispatch-level test ever covered it).
#[allow(clippy::too_many_arguments)]
pub fn plan_dispatch(
    req: &DispatchRequest,
    routing: &dyn RoutingLookup,
    accounts: &dyn AccountLookup,
    budget: &dyn ReviewBudget,
    capacity: &mut dyn FnMut() -> FleetCapacityInputs,
    chain_source: &mut dyn FnMut() -> Vec<Seat>,
    halt: &dyn HaltQuery,
    breaker: &dyn BreakerQuery,
    sleeper: &mut dyn selector::Sleeper,
    now: Instant,
) -> Result<Selection, DispatchError> {
    plan_dispatch_with_quota(
        req,
        routing,
        accounts,
        budget,
        capacity,
        chain_source,
        halt,
        breaker,
        sleeper,
        now,
        &|| None,
    )
}

/// Dispatch account selection with fresh passive quota evidence on each attempt.
#[allow(clippy::too_many_arguments)]
pub fn plan_dispatch_with_quota(
    req: &DispatchRequest,
    routing: &dyn RoutingLookup,
    accounts: &dyn AccountLookup,
    budget: &dyn ReviewBudget,
    capacity: &mut dyn FnMut() -> FleetCapacityInputs,
    chain_source: &mut dyn FnMut() -> Vec<Seat>,
    halt: &dyn HaltQuery,
    breaker: &dyn BreakerQuery,
    sleeper: &mut dyn selector::Sleeper,
    now: Instant,
    quota: &dyn Fn() -> Option<selector::QuotaSnapshot>,
) -> Result<Selection, DispatchError> {
    plan_dispatch_with_quota_and_grants(
        req,
        routing,
        accounts,
        budget,
        capacity,
        chain_source,
        halt,
        breaker,
        sleeper,
        now,
        quota,
        &|| GrantCapacityView::default(),
    )
}

/// Dispatch account selection with fresh passive quota evidence and active
/// operator lane grant awareness on each attempt.
#[allow(clippy::too_many_arguments)]
pub fn plan_dispatch_with_quota_and_grants(
    req: &DispatchRequest,
    routing: &dyn RoutingLookup,
    accounts: &dyn AccountLookup,
    budget: &dyn ReviewBudget,
    capacity: &mut dyn FnMut() -> FleetCapacityInputs,
    chain_source: &mut dyn FnMut() -> Vec<Seat>,
    halt: &dyn HaltQuery,
    breaker: &dyn BreakerQuery,
    sleeper: &mut dyn selector::Sleeper,
    now: Instant,
    quota: &dyn Fn() -> Option<selector::QuotaSnapshot>,
    grants: &dyn Fn() -> GrantCapacityView,
) -> Result<Selection, DispatchError> {
    plan_dispatch_checked_with_quota_and_grants(
        req,
        routing,
        accounts,
        budget,
        &mut || Ok(capacity()),
        &mut || Ok(chain_source()),
        halt,
        breaker,
        sleeper,
        &mut |_message: &str| {},
        now,
        quota,
        grants,
    )
}

/// Dispatch planning with fallible capacity and live seat-chain reads.
/// Unknown history refuses immediately, including during a wait poll.
/// `on_wait` gets a message naming what is full before each sleep of a
/// `--wait-for-seat` dispatch, for fleet capacity and for seats alike; the
/// caller decides what to print.
#[allow(clippy::too_many_arguments)]
pub fn plan_dispatch_checked_with_quota_and_grants(
    req: &DispatchRequest,
    routing: &dyn RoutingLookup,
    accounts: &dyn AccountLookup,
    budget: &dyn ReviewBudget,
    capacity: &mut dyn FnMut() -> Result<FleetCapacityInputs, HistoryUnreadable>,
    chain_source: &mut dyn FnMut() -> Result<Vec<Seat>, DispatchError>,
    halt: &dyn HaltQuery,
    breaker: &dyn BreakerQuery,
    sleeper: &mut dyn selector::Sleeper,
    on_wait: &mut dyn FnMut(&str),
    now: Instant,
    quota: &dyn Fn() -> Option<selector::QuotaSnapshot>,
    grants: &dyn Fn() -> GrantCapacityView,
) -> Result<Selection, DispatchError> {
    check_halt(
        halt,
        HaltCheck {
            force: req.force,
            dry_run: req.dry_run,
        },
    )?;
    // Quota park is not exempted by dry_run: a preview must report the
    // same named refusal a real dispatch would. `--force` overrides, and
    // the caller (mv-cli) prints the overridden reason.
    let _ = check_quota_park(req.quota_park.as_ref(), req.force)?;

    // A dry run never waits on fleet capacity, matching the seat-level
    // exemption below (`dispatch.py`'s `plan`: `False` is passed for
    // dry-run) — it plans and renders only, so it always takes the
    // no-wait path regardless of `--wait-for-seat`.
    let (waited, ordinary_capacity_ok, grant_view) = if req.wait_for_capacity && !req.dry_run {
        // Refuse a request no amount of waiting can fix before waiting for
        // it. Every check runs again below, on what is true after the wait.
        // The review budget is left to that second run: its rolling window
        // can free up meanwhile.
        check_reviewer_preconditions(
            req.role,
            req.reviewer_role,
            req.project,
            req.reviewing,
            req.explicit_exclude_vendor,
            &ReviewPolicy {
                budget_per_window: 0,
                ..req.review_policy
            },
            budget,
            now,
        )?;
        author_exclusions(
            req.project,
            req.reviewing,
            req.explicit_exclude_vendor,
            routing,
            accounts,
        )?;
        resolve_preferred_seats(req.dispatch_prefer, accounts)?;
        wait_for_fleet_capacity_with_grants(
            capacity,
            grants,
            req.capacity_timeout,
            req.already_waited,
            selector::DEFAULT_POLL_INTERVAL_SECS,
            sleeper,
            on_wait,
        )?
    } else {
        let view = grants();
        let ordinary_ok = check_fleet_capacity_with_grants(&capacity()?, &view)?;
        (req.already_waited, ordinary_ok, view)
    };
    check_reviewer_preconditions(
        req.role,
        req.reviewer_role,
        req.project,
        req.reviewing,
        req.explicit_exclude_vendor,
        &req.review_policy,
        budget,
        now,
    )?;

    let mut trail = author_exclusions(
        req.project,
        req.reviewing,
        req.explicit_exclude_vendor,
        routing,
        accounts,
    )?;
    if let Some(pinned) = req.pinned_vendor {
        trail.vendors.retain(|vendor| vendor != pinned);
    }

    let resolved_dispatch_prefer = resolve_preferred_seats(req.dispatch_prefer, accounts)?;
    let resolved_fleet_prefer = resolve_fleet_preferred_seats(req.fleet_prefer, accounts);
    let preference =
        selector::resolve_preference(&resolved_dispatch_prefer, &resolved_fleet_prefer);
    let active_preference = (!preference.is_empty()).then_some(&preference);

    let grant_rules = grant_view.selector_rules(ordinary_capacity_ok);
    let active_grant_rules = (!grant_rules.is_empty()).then_some(&grant_rules);

    let floors = QuotaFloors {
        reviewer_min_quota_percent: if req.role == req.reviewer_role {
            req.review_policy.min_quota_percent
        } else {
            None
        },
        fleet_min_quota_percent: req.fleet_min_quota_percent,
    };
    let params = selector::SelectParams {
        role: req.role,
        project: req.project,
        reviewer_role: req.reviewer_role,
        nexus_role: req.nexus_role,
        exclude_vendors: &trail.vendors,
        task_len_chars: req.task_len_chars,
        floors,
        policy: req.policy,
        task_id: req.task_id,
        trial_token: None,
    };

    // A dry run never waits: it plans and renders only, so it always
    // takes the no-wait path regardless of `--wait-for-seat`
    // (`dispatch.py`'s `plan`: `False` is passed for dry-run).
    if req.wait_for_capacity && !req.dry_run {
        let opts = selector::WaitOptions {
            // Whatever the fleet-capacity wait above already spent comes
            // out of the same `--wait-for-seat-seconds` budget.
            timeout: req.capacity_timeout.map(|t| (t - waited).max(0.0)),
            poll_interval: selector::DEFAULT_POLL_INTERVAL_SECS,
            sleeper,
            on_wait,
        };
        // A timed-out seat wait reports the whole dispatch's wait (card
        // `20261123-b-853616`), not only the seat-level part of it — the
        // same budget [`DispatchError::CapacityWaitTimedOut`] counts.
        selector::select_or_wait_checked_with_quota_preference_and_grants(
            &params,
            breaker,
            chain_source,
            opts,
            Instant::now,
            quota,
            active_preference,
            active_grant_rules,
        )
        .map_err(|err| match err {
            selector::CheckedWaitError::Source(error) => error,
            selector::CheckedWaitError::Wait(WaitError::TimedOut { error, waited_secs }) => {
                DispatchError::Wait(WaitError::TimedOut {
                    error,
                    waited_secs: waited + waited_secs,
                })
            }
            selector::CheckedWaitError::Wait(other) => DispatchError::Wait(other),
        })
    } else {
        Ok(selector::select_with_quota_preference_and_grants(
            req.chain,
            &params,
            breaker,
            now,
            quota().as_ref(),
            active_preference,
            active_grant_rules,
        )?)
    }
}

/// Historical routing records retain both the old and current role names.
/// Missing logs are empty; unreadable logs (a directory, a symlink, a failed
/// open, or a hub mail directory that cannot be resolved:
/// [`mv_state::log::read_history_for_root`]'s refusals) must not fabricate an
/// unused budget. A damaged line is skipped, as every fold skips it.
pub fn recent_reviewer_dispatch_count(
    root: &std::path::Path,
    now: time::OffsetDateTime,
) -> std::io::Result<usize> {
    let (_, snapshot) = mv_state::log::read_history_for_root(root)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let since = now - time::Duration::hours(24);
    Ok(snapshot
        .records(mv_state::index::Selector::Tasks)
        .iter()
        .filter_map(|record| record.parse().ok())
        .filter(|record| record.event() == "dispatch")
        .filter(|record| {
            record
                .fields
                .get("role")
                .is_some_and(|role| matches!(role.as_str(), "reviewer" | "critic"))
        })
        .filter(|record| {
            mv_core::time::parse_flexible(&record.when)
                .is_ok_and(|when| when >= since && when <= now)
        })
        .count())
}

/// Backlog items in `project_root` that were answered but nobody closed yet —
/// Python's `dispatch._unclosed_answered_items` (`dispatch.py:394-407`):
/// `state == "asked"` with at least one annotation recorded `by == "human"`,
/// or an answer from the local page, since the card was last reopened.
/// An item merely `asked`, with no answer yet, is excluded on
/// purpose (matching Python's own docstring) — it is waiting on the human's
/// own response time, not the project's, and blocking dispatch on it would
/// punish the project for that wait.
pub fn unclosed_answered_items(
    project_root: &std::path::Path,
) -> Result<Vec<mv_state::backlog::BacklogItem>, DispatchError> {
    Ok(mv_state::backlog::read_items_checked(project_root, false)?
        .into_iter()
        .filter(|item| item.state == "asked" && mv_state::backlog::answered(item).is_some())
        .collect())
}

/// `AnsweredItemsUnclosedError`'s own message (`dispatch.py:360-369`),
/// verbatim: the project name, every unclosed item's id, and the fix. No
/// `--force`-style escape is ported either — Python's own docstring is
/// explicit that this gate is absolute, the honest fix being to close the
/// item, not to add a second way around doing so.
pub fn answered_items_unclosed_message(
    project_name: &str,
    items: &[mv_state::backlog::BacklogItem],
) -> String {
    let named = items
        .iter()
        .map(|item| format!("  {}", item.item))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{project_name} has {} backlog item(s) that were answered and never closed:\n{named}\n\
         Act on the answer, then close each one with `backlog done <item> --evidence ...` — \
         dispatch refuses this project until every item above is closed.",
        items.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn reclaim_into_lane_refuses_unreadable_history_without_closing() {
        struct Panes {
            closed: usize,
        }
        impl mv_state::tasks::AgentPanes for Panes {
            fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
                Vec::new()
            }
            fn close(&mut self, _: &str) -> bool {
                self.closed += 1;
                true
            }
        }
        let root = mv_core::test_support::private_tempdir();
        let path = root.path().join(".multiverse").join("routing.log");
        std::fs::create_dir_all(&path).unwrap();
        let mut panes = Panes { closed: 0 };
        let error = reclaim_into_lane(
            root.path(),
            "20261221-builder-aaaaaa",
            &mut panes,
            |_, _| panic!("must not consider closing"),
        )
        .unwrap_err();
        assert!(error.contains("routing history unreadable"), "{error}");
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        assert_eq!(panes.closed, 0);
    }

    /// Ask for a status file again in `reclaim_into_lane` and a lane whose
    /// brief was held back stays closed to `--into` after its text is gone;
    /// ignore `before_close` and the pane closes with the text in it.
    #[test]
    fn reclaim_into_lane_takes_a_held_pane_only_once_its_input_line_is_empty() {
        use mv_state::tasks::{LiveAgent, LiveAgentStatus, BRIEF_HELD};

        const LANE: &str = "20200101-builder-aaaaaa";
        struct Panes {
            closed: Vec<String>,
        }
        impl mv_state::tasks::AgentPanes for Panes {
            fn list(&mut self) -> Vec<LiveAgent> {
                unreachable!("reclaim uses list_checked")
            }
            fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
                Some(vec![LiveAgentStatus {
                    pane_id: "w1:p1".to_string(),
                    name: Some("lane-agent".to_string()),
                    status: Some(mv_herdr::envelope::AgentState::Idle),
                }])
            }
            fn pane_label(&mut self, _: &str) -> Option<String> {
                Some(format!("builder {LANE}"))
            }
            fn close(&mut self, pane: &str) -> bool {
                self.closed.push(pane.to_string());
                true
            }
        }

        let root = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(root.path().join(".multiverse").join("worktrees").join(LANE))
            .unwrap();
        std::fs::write(
            root.path().join(".multiverse").join("routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={LANE}\trole=builder\t\
                 agent=lane-agent\tbranch=multiverse/{LANE}\n\
                 2020-01-01T00:02:00+00:00\tevent=result\ttask={LANE}\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\tpane=w1:p1\t\
                 reason={BRIEF_HELD}: someone is typing\n"
            ),
        )
        .unwrap();

        let mut panes = Panes { closed: Vec::new() };
        let error = reclaim_into_lane(root.path(), LANE, &mut panes, |_, _| false).unwrap_err();
        assert!(error.contains("text in its input line"), "{error}");
        assert!(panes.closed.is_empty(), "{:?}", panes.closed);

        assert_eq!(
            reclaim_into_lane(root.path(), LANE, &mut panes, |_, _| true),
            Ok(1)
        );
        assert_eq!(panes.closed, ["w1:p1"]);
    }

    #[test]
    fn reclaim_into_lane_matches_a_status_stamped_before_the_start_by_launch_id() {
        // Revert mutation: pass `launch_id: None` in reclaim_into_lane's
        // TaskRef. The outcome is already recorded, so only that read
        // decides whether the pane closes.
        use mv_state::tasks::{LiveAgent, LiveAgentStatus, LAUNCH_ID_FILE};
        use std::time::{Duration, UNIX_EPOCH};

        const LANE: &str = "20200101-builder-aaaaaa";
        const LAUNCH: &str = "0123456789abcdef0123456789abcdef";
        const EARLIER_LAUNCH: &str = "fedcba9876543210fedcba9876543210";
        /// `event=started` in the log below: 2020-01-01T00:01:00Z.
        const STARTED_AT: u64 = 1_577_836_860;

        struct Panes {
            closed: Vec<String>,
        }
        impl mv_state::tasks::AgentPanes for Panes {
            fn list(&mut self) -> Vec<LiveAgent> {
                unreachable!("reclaim uses list_checked")
            }
            fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
                Some(vec![LiveAgentStatus {
                    pane_id: "w1:p1".to_string(),
                    name: Some("lane-agent".to_string()),
                    status: Some(mv_herdr::envelope::AgentState::Idle),
                }])
            }
            fn pane_label(&mut self, _: &str) -> Option<String> {
                Some(format!("builder {LANE}"))
            }
            fn close(&mut self, pane: &str) -> bool {
                self.closed.push(pane.to_string());
                true
            }
        }

        for (on_disk, reclaimed) in [(LAUNCH, true), (EARLIER_LAUNCH, false)] {
            let root = mv_core::test_support::private_tempdir();
            let task_dir = root.path().join(".multiverse").join("tasks").join(LANE);
            std::fs::create_dir_all(&task_dir).unwrap();
            std::fs::write(
                root.path().join(".multiverse").join("routing.log"),
                format!(
                    "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={LANE}\trole=builder\t\
                     agent=lane-agent\tbranch=multiverse/{LANE}\tlaunch_id={LAUNCH}\n\
                     2020-01-01T00:01:00+00:00\tevent=started\ttask={LANE}\tpane=w1:p1\n\
                     2020-01-01T00:02:00+00:00\tevent=result\ttask={LANE}\tstatus=done\t\
                     state=done\trevisions=0\n"
                ),
            )
            .unwrap();
            std::fs::write(task_dir.join(LAUNCH_ID_FILE), on_disk).unwrap();
            let status = task_dir.join("status");
            std::fs::write(&status, "done\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&status)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(STARTED_AT - 10))
                .unwrap();

            let mut panes = Panes { closed: Vec::new() };
            let outcome = reclaim_into_lane(root.path(), LANE, &mut panes, |_, _| true);
            if reclaimed {
                assert_eq!(outcome, Ok(1));
                assert_eq!(panes.closed, ["w1:p1"]);
            } else {
                let error = outcome.unwrap_err();
                assert!(error.contains("has no terminal status"), "{error}");
                assert!(panes.closed.is_empty(), "{:?}", panes.closed);
            }
        }
    }

    #[test]
    fn answered_items_refuse_unreadable_history() {
        let root = mv_core::test_support::private_tempdir();
        assert!(unclosed_answered_items(root.path()).unwrap().is_empty());
        let path = root.path().join(".multiverse").join("routing.log");
        std::fs::create_dir_all(&path).unwrap();
        let error = unclosed_answered_items(root.path()).unwrap_err();
        assert!(
            matches!(&error, DispatchError::RoutingHistoryUnreadable(history) if history.path == path)
        );
    }

    #[test]
    fn background_work_uses_the_seat_kinds_own_classifier() {
        let claude =
            include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
        let agy =
            include_str!("../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
        let agy_idle =
            include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");
        assert!(super::pane_busy_with_background_work("claude", claude));
        assert!(super::pane_busy_with_background_work("antigravity", agy));
        assert!(!super::pane_busy_with_background_work("claude", agy));
        assert!(!super::pane_busy_with_background_work(
            "antigravity",
            claude
        ));
        assert!(!super::pane_busy_with_background_work(
            "antigravity",
            agy_idle
        ));
        assert!(!super::pane_busy_with_background_work("codex", agy));
    }

    struct FakeAccounts {
        vendor_by_name: HashMap<String, String>,
        vendor_by_kind: HashMap<String, Vec<String>>,
        vendors: Vec<String>,
    }

    impl AccountLookup for FakeAccounts {
        fn all_vendors(&self) -> Vec<String> {
            self.vendors.clone()
        }
        fn all_account_names(&self) -> Vec<String> {
            self.vendor_by_name.keys().cloned().collect()
        }
        fn all_kinds(&self) -> Vec<String> {
            self.vendor_by_kind.keys().cloned().collect()
        }
        fn vendor_exists(&self, raw: &str) -> bool {
            self.vendors.iter().any(|v| v == raw)
        }
        fn vendor_of_account(&self, raw: &str) -> Option<String> {
            self.vendor_by_name.get(raw).cloned()
        }
        fn vendors_of_kind(&self, raw: &str) -> Vec<String> {
            self.vendor_by_kind.get(raw).cloned().unwrap_or_default()
        }
    }

    fn fake_accounts() -> FakeAccounts {
        FakeAccounts {
            vendor_by_name: HashMap::from([
                ("claude-personal".to_string(), "claude".to_string()),
                ("codex-work".to_string(), "chatgpt".to_string()),
            ]),
            vendor_by_kind: HashMap::from([(
                "codex".to_string(),
                vec!["chatgpt".to_string(), "chatgpt:work".to_string()],
            )]),
            vendors: vec![
                "claude".to_string(),
                "chatgpt".to_string(),
                "chatgpt:work".to_string(),
                "grok".to_string(),
            ],
        }
    }

    struct FakeRouting {
        entries: HashMap<(String, String), LoggedDispatch>,
    }

    impl RoutingLookup for FakeRouting {
        fn dispatch_for_task(
            &self,
            project: &str,
            task_id: &str,
        ) -> Result<Option<LoggedDispatch>, HistoryUnreadable> {
            Ok(self
                .entries
                .get(&(project.to_string(), task_id.to_string()))
                .cloned())
        }
    }

    // --- exclude-vendor resolution ---

    #[test]
    fn reviewer_budget_counts_recent_dispatches_with_old_and_new_role_names() {
        let dir = mv_core::test_support::private_tempdir();
        let now = mv_core::time::parse_flexible("2026-11-02T12:00:00+00:00").unwrap();
        assert_eq!(recent_reviewer_dispatch_count(dir.path(), now).unwrap(), 0);
        std::fs::create_dir(dir.path().join(".multiverse")).unwrap();
        let log = mv_state::log::ProjectLog::new(dir.path());
        std::fs::write(
            log.path(),
            concat!(
                "2026-11-02T10:00:00+00:00\tevent=dispatch\trole=reviewer\n",
                "2026-11-02T11:00:00Z\tevent=dispatch\trole=critic\n",
                "2026-10-31T12:00:00+00:00\tevent=dispatch\trole=reviewer\n",
                "2026-11-03T12:00:00+00:00\tevent=dispatch\trole=critic\n",
                "2026-11-02T10:00:00+00:00\tevent=result\trole=critic\n",
                "2026-11-02T10:00:00+00:00\tevent=dispatch\trole=builder\n",
                "invalid\tevent=dispatch\trole=critic\n",
            ),
        )
        .unwrap();
        assert_eq!(recent_reviewer_dispatch_count(dir.path(), now).unwrap(), 2);
        let saved = dir.path().join(".multiverse").join("saved.log");
        std::fs::rename(log.path(), &saved).unwrap();
        // Unix only: Windows gives a plain user no link to a file; mv-state tests
        // what a history file that is a link does there.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&saved, log.path()).unwrap();
            let error = recent_reviewer_dispatch_count(dir.path(), now).unwrap_err();
            assert!(error.to_string().contains("is a symlink"), "{error}");
            std::fs::remove_file(log.path()).unwrap();
        }
        std::fs::create_dir(log.path()).unwrap();
        assert!(recent_reviewer_dispatch_count(dir.path(), now).is_err());
    }

    /// Card `20261224-b-467ffc`: a hub whose mail directory cannot be
    /// resolved is an error, never an unused review budget. Revert check:
    /// read through `ProjectLog::new(root).path()` again and the tombstone
    /// without `mail/` counts 0, the forked logs count 1.
    #[test]
    fn reviewer_budget_errors_when_the_mail_directory_cannot_be_resolved() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let now = mv_core::time::parse_flexible("2026-11-02T12:00:00+00:00").unwrap();
        let state_dir = root.join(".multiverse");
        std::fs::create_dir(&state_dir).unwrap();
        let legacy = state_dir.join("routing.log");
        std::fs::write(&legacy, b"").unwrap();
        // Mode 0400, or the read-only attribute on Windows, marks a tombstone.
        let mut permissions = std::fs::metadata(&legacy).unwrap().permissions();
        #[cfg(unix)]
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o400);
        #[cfg(windows)]
        permissions.set_readonly(true);
        std::fs::set_permissions(&legacy, permissions).unwrap();

        let error = recent_reviewer_dispatch_count(&root, now).unwrap_err();
        assert!(error.to_string().contains("tombstone"), "{error}");

        // With `mail/` restored, the same tombstone reads normally.
        let mail = state_dir.join("mail");
        std::fs::create_dir(&mail).unwrap();
        let record = "2026-11-02T11:00:00+00:00\tevent=dispatch\trole=critic\n";
        std::fs::write(mail.join("routing.log"), record).unwrap();
        assert_eq!(recent_reviewer_dispatch_count(&root, now).unwrap(), 1);

        // A non-empty legacy log beside `mail/` is a fork, refused too.
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let state_dir = root.join(".multiverse");
        std::fs::create_dir_all(state_dir.join("mail")).unwrap();
        std::fs::write(state_dir.join("mail").join("routing.log"), record).unwrap();
        std::fs::write(state_dir.join("routing.log"), record).unwrap();
        let error = recent_reviewer_dispatch_count(&root, now).unwrap_err();
        assert!(error.to_string().contains("forked"), "{error}");
    }

    /// Card `20261221-b-1996b4`: an unreadable routing log is an error on
    /// every routing lookup, never "this task was never dispatched" (which
    /// would let a Critic dispatch report an unknown task, or a review
    /// chain stop at the fix round and diff the wrong lane). Revert check:
    /// fold the lookup's error back to `None` in `ProjectLogRouting` and
    /// `author_vendor` returns `UnknownReviewedTask` here.
    #[test]
    fn routing_lookups_refuse_unreadable_history_instead_of_not_found() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mv-engine-tests");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(&base).unwrap();
        let log = dir.path().join(".multiverse").join("routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let routing = ProjectLogRouting {
            project: "example",
            root: dir.path(),
        };
        let task = "20261221-builder-aaaaaa";
        let error = routing.dispatch_for_task("example", task).unwrap_err();
        assert_eq!(error.path, log);
        assert!(error.reason.contains("is a directory"), "{error}");
        // Another project's lookup never reads this log at all.
        assert_eq!(routing.dispatch_for_task("elsewhere", task), Ok(None));

        let accounts = fake_accounts();
        let error = author_vendor("example", task, &routing, &accounts).unwrap_err();
        assert!(
            matches!(error, DispatchError::RoutingHistoryUnreadable(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("routing history unreadable"));
        let error = author_exclusions("example", &[task.to_string()], &[], &routing, &accounts)
            .unwrap_err();
        assert!(
            matches!(error, DispatchError::RoutingHistoryUnreadable(_)),
            "{error:?}"
        );
        assert!(resolve_reviewing_lane_in_root(dir.path(), task).is_err());
        let error = reviewing_lane_diff(dir.path(), task, 10).unwrap_err();
        assert!(error.contains("routing history unreadable"), "{error}");
    }

    #[test]
    fn exclude_vendor_literal_wins_over_a_shadowing_account() {
        let mut accounts = fake_accounts();
        accounts
            .vendor_by_name
            .insert("claude".to_string(), "grok".to_string());
        accounts.vendors.push("claude".to_string());
        let resolved = resolve_exclude_vendor("claude", &accounts).unwrap();
        assert_eq!(resolved, vec!["claude".to_string()]);
    }

    #[test]
    fn exclude_vendor_by_account_name_resolves_to_its_vendor() {
        let accounts = fake_accounts();
        let resolved = resolve_exclude_vendor("claude-personal", &accounts).unwrap();
        assert_eq!(resolved, vec!["claude".to_string()]);
    }

    #[test]
    fn exclude_vendor_codex_skips_both_codex_and_its_sibling_pool_in_a_reviewer_chain() {
        let accounts = fake_accounts();
        let mut resolved = resolve_exclude_vendor("codex", &accounts).unwrap();
        resolved.sort();
        assert_eq!(
            resolved,
            vec!["chatgpt".to_string(), "chatgpt:work".to_string()]
        );
    }

    #[test]
    fn exclude_vendor_unknown_value_is_refused() {
        let accounts = fake_accounts();
        let err = resolve_exclude_vendor("not-a-thing", &accounts).unwrap_err();
        assert!(matches!(err, DispatchError::UnknownVendor { .. }));
    }

    // --- cross-vendor / author resolution ---

    #[test]
    fn reviewing_an_unknown_task_id_refuses() {
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let err =
            author_vendor("example", "20261101-builder-abcdef", &routing, &accounts).unwrap_err();
        assert!(matches!(err, DispatchError::UnknownReviewedTask { .. }));
    }

    #[test]
    fn reviewing_a_task_with_no_recorded_account_refuses() {
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::from([(
                ("example".to_string(), "t1".to_string()),
                LoggedDispatch {
                    account: None,
                    ..Default::default()
                },
            )]),
        };
        let err = author_vendor("example", "t1", &routing, &accounts).unwrap_err();
        assert!(matches!(
            err,
            DispatchError::ReviewedTaskMissingAccount { .. }
        ));
    }

    #[test]
    fn reviewing_a_task_whose_account_is_gone_from_config_refuses() {
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::from([(
                ("example".to_string(), "t1".to_string()),
                LoggedDispatch {
                    account: Some("deleted-account".to_string()),
                    ..Default::default()
                },
            )]),
        };
        let err = author_vendor("example", "t1", &routing, &accounts).unwrap_err();
        assert!(matches!(err, DispatchError::ReviewedTaskAccountGone { .. }));
    }

    #[test]
    fn reviewing_a_task_id_from_another_project_does_not_resolve() {
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::from([(
                ("other-project".to_string(), "t1".to_string()),
                LoggedDispatch {
                    account: Some("claude-personal".to_string()),
                    ..Default::default()
                },
            )]),
        };
        let err = author_vendor("example", "t1", &routing, &accounts).unwrap_err();
        assert!(matches!(err, DispatchError::UnknownReviewedTask { .. }));
    }

    #[test]
    fn reviewing_a_fixer_task_excludes_its_vendor_and_the_trail_says_why() {
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::from([(
                ("example".to_string(), "t1".to_string()),
                LoggedDispatch {
                    account: Some("claude-personal".to_string()),
                    ..Default::default()
                },
            )]),
        };
        let trail =
            author_exclusions("example", &["t1".to_string()], &[], &routing, &accounts).unwrap();
        assert_eq!(trail.vendors, vec!["claude".to_string()]);
        assert!(trail.notes[0].contains("author of task"));
        assert!(trail.notes[0].contains("t1"));
    }

    #[test]
    fn reviewing_and_exclude_vendor_compose_to_exclude_both() {
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::from([(
                ("example".to_string(), "t1".to_string()),
                LoggedDispatch {
                    account: Some("claude-personal".to_string()),
                    ..Default::default()
                },
            )]),
        };
        let trail = author_exclusions(
            "example",
            &["t1".to_string()],
            &["grok".to_string()],
            &routing,
            &accounts,
        )
        .unwrap();
        let mut vendors = trail.vendors.clone();
        vendors.sort();
        assert_eq!(vendors, vec!["claude".to_string(), "grok".to_string()]);
    }

    // --- reviewer preconditions ---

    struct FakeBudget(u32);
    impl ReviewBudget for FakeBudget {
        fn reviewer_dispatch_count(&self, _project: &str, _now: Instant) -> u32 {
            self.0
        }
    }

    #[test]
    fn reviewer_with_neither_reviewing_nor_exclude_vendor_is_refused() {
        let budget = FakeBudget(0);
        let err = check_reviewer_preconditions(
            "critic",
            "critic",
            "example",
            &[],
            &[],
            &ReviewPolicy::default(),
            &budget,
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::ReviewerVendorUnknown));
    }

    #[test]
    fn non_reviewer_roles_skip_the_reviewer_gate_entirely() {
        let budget = FakeBudget(0);
        assert!(check_reviewer_preconditions(
            "builder",
            "critic",
            "example",
            &[],
            &[],
            &ReviewPolicy::default(),
            &budget,
            Instant::now(),
        )
        .is_ok());
    }

    #[test]
    fn too_many_lanes_named_at_once_is_refused() {
        let budget = FakeBudget(0);
        let policy = ReviewPolicy {
            batch_max_lanes: 1,
            ..Default::default()
        };
        let err = check_reviewer_preconditions(
            "critic",
            "critic",
            "example",
            &["t1".to_string(), "t2".to_string()],
            &[],
            &policy,
            &budget,
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::TooManyLanes { count: 2, max: 1 }
        ));
    }

    #[test]
    fn review_budget_exceeded_refuses_another_reviewer_dispatch() {
        let budget = FakeBudget(3);
        let policy = ReviewPolicy {
            batch_max_lanes: 10,
            budget_per_window: 3,
            ..Default::default()
        };
        let err = check_reviewer_preconditions(
            "critic",
            "critic",
            "example",
            &["t1".to_string()],
            &[],
            &policy,
            &budget,
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::ReviewBudgetExceeded {
                used: 3,
                budget: 3,
                ..
            }
        ));
        let message = err.to_string();
        assert!(message.contains("Critic dispatches"), "{message:?}");
        assert!(!message.to_lowercase().contains("reviewer"), "{message:?}");
    }

    #[test]
    fn a_zero_budget_never_refuses() {
        let budget = FakeBudget(1000);
        let policy = ReviewPolicy {
            batch_max_lanes: 10,
            ..Default::default() // budget_per_window defaults to 0 = unlimited
        };
        let err = check_reviewer_preconditions(
            "critic",
            "critic",
            "example",
            &["t1".to_string()],
            &[],
            &policy,
            &budget,
            Instant::now(),
        );
        assert!(err.is_ok());
    }

    // --- fleet halt ---

    struct FakeHalt(Result<Option<FleetHalt>, String>);
    impl HaltQuery for FakeHalt {
        fn read(&self) -> Result<Option<FleetHalt>, String> {
            self.0.clone()
        }
    }

    #[test]
    fn real_dispatch_refuses_during_halt() {
        let halt = FakeHalt(Ok(Some(FleetHalt {
            reason: "investigating a stuck lane".to_string(),
            since: Some("2026-11-02T12:00:00+00:00".to_string()),
        })));
        let err = check_halt(
            &halt,
            HaltCheck {
                force: false,
                dry_run: false,
            },
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("dispatch refused"));
        assert!(message.contains("investigating a stuck lane"));
        assert!(message.contains("--force"));
        assert_eq!(
            message,
            "dispatch refused: fleet halted since 2026-11-02T12:00:00+00:00: \
             investigating a stuck lane; use --force to override."
        );
    }

    #[test]
    fn real_dispatch_refuses_during_halt_with_no_recorded_timestamp() {
        let halt = FakeHalt(Ok(Some(FleetHalt {
            reason: "investigating a stuck lane".to_string(),
            since: None,
        })));
        let err = check_halt(
            &halt,
            HaltCheck {
                force: false,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "dispatch refused: fleet halted: investigating a stuck lane; \
             use --force to override."
        );
    }

    #[test]
    fn force_overrides_an_active_halt() {
        let halt = FakeHalt(Ok(Some(FleetHalt {
            reason: "halted".to_string(),
            since: None,
        })));
        assert!(check_halt(
            &halt,
            HaltCheck {
                force: true,
                dry_run: false,
            },
        )
        .is_ok());
    }

    #[test]
    fn dry_run_is_exempt_from_the_halt_check() {
        let halt = FakeHalt(Ok(Some(FleetHalt {
            reason: "halted".to_string(),
            since: None,
        })));
        assert!(check_halt(
            &halt,
            HaltCheck {
                force: false,
                dry_run: true,
            },
        )
        .is_ok());
    }

    #[test]
    fn an_unreadable_halt_store_is_itself_a_refusal() {
        let halt = FakeHalt(Err("permission denied".to_string()));
        let err = check_halt(
            &halt,
            HaltCheck {
                force: true,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::FleetHaltUnreadable { .. }));
    }

    #[test]
    fn dispatch_rechecks_halt_before_starting_a_pane_never_exempted_by_dry_run() {
        // The pre-pane-creation check has no dry_run exemption, unlike the
        // planning-time check — a dry run never reaches it, but if it did,
        // it must still refuse.
        let halt = FakeHalt(Ok(Some(FleetHalt {
            reason: "late halt".to_string(),
            since: None,
        })));
        let err = check_halt_before_pane_creation(&halt, false).unwrap_err();
        assert!(matches!(err, DispatchError::FleetHaltActive { .. }));
    }

    // --- quota park (card 20261130-b-f39dae slice 6) ---

    fn parked(state: &str, resets_at: Option<&str>) -> QuotaPark {
        QuotaPark {
            project: "example".to_string(),
            state: state.to_string(),
            resets_at: resets_at.map(str::to_string),
        }
    }

    #[test]
    fn quota_wrapped_refuses_with_the_named_reason_and_reset_clock() {
        let err = check_quota_park(
            Some(&parked("quota-wrapped", Some("2026-12-08T00:00:00Z"))),
            false,
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message
                .starts_with("dispatch refused: project example is quota-parked (quota-wrapped)"),
            "{message}"
        );
        assert!(
            message.contains("weekly quota resets at 2026-12-08T00:00:00Z"),
            "{message}"
        );
        assert!(message.contains("quota_backup_accounts"), "{message}");
        assert!(message.contains("sweep --tick"), "{message}");
        assert!(message.contains("multiverse timer"), "{message}");
        assert!(message.contains("use --force to override"), "{message}");
        assert!(matches!(err, DispatchError::QuotaParked { .. }));
    }

    #[test]
    fn quota_pending_refuses_the_same_way_without_a_reset_clock() {
        let err = check_quota_park(Some(&parked("quota-pending", None)), false).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("project example is quota-parked (quota-pending)"),
            "{message}"
        );
        assert!(!message.contains("resets at"), "{message}");
        assert!(
            message.contains("once the weekly quota resets"),
            "{message}"
        );
        assert!(matches!(
            err,
            DispatchError::QuotaParked {
                state, ..
            } if state == "quota-pending"
        ));
    }

    #[test]
    fn force_overrides_a_quota_park_and_returns_the_reason() {
        let note = check_quota_park(Some(&parked("quota-wrapped", Some("soon"))), true)
            .unwrap()
            .expect("overridden reason");
        assert!(note.starts_with("dispatch override:"), "{note}");
        assert!(note.contains("quota-parked (quota-wrapped)"), "{note}");
        assert!(note.contains("resets at soon"), "{note}");
        assert!(
            note.contains("Dispatching anyway because --force was given"),
            "{note}"
        );
        assert!(!note.contains("use --force to override"), "{note}");
    }

    #[test]
    fn a_missing_quota_park_never_refuses() {
        assert_eq!(check_quota_park(None, false).unwrap(), None);
        assert_eq!(check_quota_park(None, true).unwrap(), None);
    }

    fn write_sidecar(dir: &Path, value: &str) {
        std::fs::create_dir_all(dir.join(".multiverse")).unwrap();
        std::fs::write(dir.join(crate::nexus_seed::PASSDOWN_STATE_FILE), value).unwrap();
    }

    #[test]
    fn read_quota_park_preserves_missing_and_known_values() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        assert_eq!(read_quota_park(&root, "example").unwrap(), None);

        for fleet in ["pending", "wrapped", "up"] {
            write_sidecar(&root, fleet);
            assert_eq!(
                read_quota_park(&root, "example").unwrap(),
                None,
                "fleet sidecar {fleet:?} must not refuse"
            );
        }

        write_sidecar(&root, "quota-wrapped\n");
        let park = read_quota_park(&root, "example")
            .unwrap()
            .expect("quota-wrapped");
        assert_eq!(park.state, "quota-wrapped");
        assert_eq!(park.project, "example");
        assert_eq!(park.resets_at, None);

        write_sidecar(&root, "quota-pending");
        let park = read_quota_park(&root, "example")
            .unwrap()
            .expect("quota-pending");
        assert_eq!(park.state, "quota-pending");
    }

    fn assert_quota_park_unreadable(root: &Path) {
        let error = read_quota_park(root, "example").unwrap_err();
        // mv-cli maps this variant to EngineError::QuotaParked and exit 1.
        assert!(matches!(error, DispatchError::QuotaParkUnreadable { .. }));
        let message = error.to_string();
        let path = mv_core::path::join(root, crate::nexus_seed::PASSDOWN_STATE_FILE);
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(
            message.contains("inspect it, then remove it or restore a known value"),
            "{message}"
        );
    }

    #[test]
    fn read_quota_park_refuses_a_directory() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join(crate::nexus_seed::PASSDOWN_STATE_FILE);
        std::fs::create_dir_all(&path).unwrap();
        assert_quota_park_unreadable(&root);
        assert!(path.is_dir());
    }

    // Unix only: a link to a file; the next test makes a folder link everywhere.
    #[cfg(unix)]
    #[test]
    fn read_quota_park_refuses_a_symlink_without_changing_its_target() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".multiverse")).unwrap();
        let target = root.join("target.state");
        let path = root.join(crate::nexus_seed::PASSDOWN_STATE_FILE);
        std::os::unix::fs::symlink(&target, &path).unwrap();
        for value in ["up\n", "quota-wrapped\n"] {
            std::fs::write(&target, value).unwrap();
            assert_quota_park_unreadable(&root);
            assert_eq!(std::fs::read(&target).unwrap(), value.as_bytes());
            assert!(std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }

    #[test]
    fn read_quota_park_refuses_a_dangling_symlink() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().to_path_buf();
        std::fs::create_dir(root.join(".multiverse")).unwrap();
        let target = root.join("missing.state");
        // The target is gone only after the link: a folder link needs one.
        std::fs::create_dir(&target).unwrap();
        mv_core::test_support::link_dir(
            &target,
            &root.join(crate::nexus_seed::PASSDOWN_STATE_FILE),
        );
        std::fs::remove_dir(&target).unwrap();
        assert_quota_park_unreadable(&root);
        assert!(!target.exists());
    }

    #[test]
    fn read_quota_park_refuses_an_unknown_value() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        write_sidecar(&root, "unknown\n");
        assert_quota_park_unreadable(&root);
    }

    #[test]
    fn read_quota_park_refuses_a_torn_value() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        write_sidecar(&root, "quota-wrappe");
        assert_quota_park_unreadable(&root);
    }

    #[test]
    fn read_quota_park_refuses_an_empty_value() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        write_sidecar(&root, " \n");
        assert_quota_park_unreadable(&root);
    }

    #[test]
    fn read_quota_park_refuses_non_utf8() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(crate::nexus_seed::PASSDOWN_STATE_FILE),
            b"quota-wrapped\xff\n",
        )
        .unwrap();
        assert_quota_park_unreadable(&root);
    }

    #[test]
    fn read_quota_park_prefers_the_park_record_clock_then_passdown() {
        let dir = mv_core::test_support::private_tempdir();
        write_sidecar(dir.path(), "quota-wrapped");
        std::fs::write(
            dir.path().join(crate::nexus_seed::PASSDOWN_FILE),
            "## STATE\n\nWeekly quota park.\n\nresets_at: from-passdown\n",
        )
        .unwrap();
        let park = read_quota_park(dir.path(), "example").unwrap().unwrap();
        assert_eq!(park.resets_at.as_deref(), Some("from-passdown"));

        std::fs::write(
            dir.path().join(QUOTA_PARK_FILE),
            "pool=claude:nexus\nseat=nexus-seat\nresets_at=from-sidecar\nparked_at=2026-12-01T00:00:00Z\n",
        )
        .unwrap();
        let park = read_quota_park(dir.path(), "example").unwrap().unwrap();
        assert_eq!(park.resets_at.as_deref(), Some("from-sidecar"));
    }

    #[test]
    fn read_quota_park_ignores_an_unknown_stub_clock() {
        let dir = mv_core::test_support::private_tempdir();
        write_sidecar(dir.path(), "quota-pending");
        std::fs::write(
            dir.path().join(crate::nexus_seed::PASSDOWN_FILE),
            "resets_at: unknown\n",
        )
        .unwrap();
        let park = read_quota_park(dir.path(), "example").unwrap().unwrap();
        assert_eq!(park.resets_at, None);
    }

    fn plan_with_park(
        park: Option<QuotaPark>,
        force: bool,
        dry_run: bool,
    ) -> Result<Selection, DispatchError> {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let req = DispatchRequest {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            project: "example",
            task_id: "20261102-builder-abcdef",
            task_len_chars: 10,
            reviewing: &[],
            explicit_exclude_vendor: &[],
            dispatch_prefer: &[],
            fleet_prefer: &[],
            pinned_vendor: None,
            chain: &chain,
            policy: FallbackPolicy::Degrade,
            review_policy: ReviewPolicy::default(),
            fleet_min_quota_percent: None,
            wait_for_capacity: false,
            capacity_timeout: None,
            already_waited: 0.0,
            force,
            dry_run,
            quota_park: park,
        };
        plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
    }

    #[test]
    fn plan_dispatch_refuses_a_quota_wrapped_project_even_on_dry_run() {
        let err =
            plan_with_park(Some(parked("quota-wrapped", Some("soon"))), false, true).unwrap_err();
        assert!(matches!(err, DispatchError::QuotaParked { .. }));
        assert!(err.to_string().contains("quota-parked (quota-wrapped)"));
    }

    #[test]
    fn plan_dispatch_refuses_a_quota_pending_project() {
        let err = plan_with_park(Some(parked("quota-pending", None)), false, false).unwrap_err();
        assert!(matches!(
            err,
            DispatchError::QuotaParked { ref state, .. } if state == "quota-pending"
        ));
    }

    #[test]
    fn plan_dispatch_force_overrides_a_quota_park() {
        let selection = plan_with_park(Some(parked("quota-wrapped", None)), true, false).unwrap();
        assert_eq!(selection.seat.name, "a");
    }

    #[test]
    fn plan_dispatch_does_not_treat_a_fleet_wrapped_sidecar_as_parked() {
        // The reader returns None for fleet values; plan_dispatch must
        // still select when that None is what the caller passes.
        let selection = plan_with_park(None, false, false).unwrap();
        assert_eq!(selection.seat.name, "a");
    }

    // --- fleet/project capacity ---

    fn capacity() -> FleetCapacityInputs {
        FleetCapacityInputs {
            max_concurrent: 5,
            fleet_open: 2,
            project_open: 1,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        }
    }

    #[test]
    fn concurrency_or_raise_refuses_at_the_fleet_cap() {
        let mut inputs = capacity();
        inputs.fleet_open = 5;
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert!(matches!(err, DispatchError::FleetCapExceeded { .. }));
    }

    #[test]
    fn fleet_cap_refusal_lists_counted_occupancy() {
        let mut inputs = capacity();
        inputs.fleet_open = 5;
        inputs.max_concurrent = 5;
        inputs.occupied = OccupiedList::new(
            vec![
                "20261207-builder-bbbbbb".into(),
                "20261207-builder-aaaaaa".into(),
            ],
            1,
        );
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert_eq!(
            err.to_string(),
            "workers 5/5: 5 agent(s) already running and max_concurrent is 5; nothing was started\n\
             counted: 20261207-builder-aaaaaa, 20261207-builder-bbbbbb (+1 untagged)"
        );

        inputs.occupied = OccupiedList::new(Vec::new(), 2);
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert_eq!(
            err.to_string(),
            "workers 5/5: 5 agent(s) already running and max_concurrent is 5; nothing was started\n\
             counted: 2 untagged"
        );

        inputs.occupied = OccupiedList::default();
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert_eq!(
            err.to_string(),
            "workers 5/5: 5 agent(s) already running and max_concurrent is 5; nothing was started"
        );
    }

    #[test]
    fn fleet_cap_refusal_bounds_item_count_and_byte_length() {
        // More task ids than MAX_OCCUPIED_DISPLAY_IDS: bounded prefix + (+M more).
        let mut inputs = capacity();
        inputs.fleet_open = 14;
        inputs.max_concurrent = 12;
        inputs.occupied = OccupiedList::new(
            (1..=12)
                .rev()
                .map(|i| format!("20261207-builder-{i:06}"))
                .collect(),
            2,
        );
        let err = check_fleet_capacity(&inputs).unwrap_err();
        let text = err.to_string();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(
            lines[0],
            "workers 14/12: 14 agent(s) already running and max_concurrent is 12; nothing was started"
        );
        assert!(
            lines[1].len() <= MAX_OCCUPIED_DISPLAY_BYTES,
            "counted line exceeded byte cap: {} > {MAX_OCCUPIED_DISPLAY_BYTES}: {}",
            lines[1].len(),
            lines[1]
        );
        assert!(lines[1].contains("20261207-builder-000001"), "{text}");
        assert!(lines[1].contains("20261207-builder-000008"), "{text}");
        assert!(!lines[1].contains("20261207-builder-000009"), "{text}");
        assert!(lines[1].ends_with(" (+4 more, +2 untagged)"), "{text}");

        // Without untagged entries, trailer carries only (+M more).
        inputs.occupied.untagged = 0;
        let text_no_untagged = check_fleet_capacity(&inputs).unwrap_err().to_string();
        let line2 = text_no_untagged.lines().nth(1).unwrap();
        assert!(line2.ends_with(" (+4 more)"), "{text_no_untagged}");
        assert!(!line2.contains("untagged"), "{text_no_untagged}");
        assert!(line2.len() <= MAX_OCCUPIED_DISPLAY_BYTES, "{line2}");

        // Overlong labels + embedded control/newline chars: bounded by byte
        // ceiling and never adds extra lines.
        let mut overlong: Vec<String> = (0..10)
            .map(|i| format!("task-{i:02}-{}", "x".repeat(200)))
            .collect();
        overlong.push("20261207-builder-ctrl\ninjected-line".into());
        inputs.occupied = OccupiedList::new(overlong, 0);
        let text_long = check_fleet_capacity(&inputs).unwrap_err().to_string();
        let long_lines: Vec<&str> = text_long.lines().collect();
        assert_eq!(long_lines.len(), 2, "{text_long}");
        assert!(
            long_lines[1].len() <= MAX_OCCUPIED_DISPLAY_BYTES,
            "overlong counted line exceeded byte cap: {} > {MAX_OCCUPIED_DISPLAY_BYTES}: {}",
            long_lines[1].len(),
            long_lines[1]
        );
        assert!(long_lines[1].contains("..."), "{text_long}");
        assert!(long_lines[1].contains("(+"), "{text_long}");
        assert!(long_lines[1].ends_with(" more)"), "{text_long}");

        // CapacityWaitTimedOut keeps waited_note on the first line and the
        // counted line underneath.
        let timed_out = DispatchError::CapacityWaitTimedOut {
            refusal: Box::new(DispatchError::FleetCapExceeded {
                running: 1,
                cap: 1,
                occupied: OccupiedList::new(vec!["20261207-builder-aaaaaa".into()], 0),
            }),
            waited_secs: 5.0,
        };
        assert_eq!(
            timed_out.to_string(),
            "workers 1/1: 1 agent(s) already running and max_concurrent is 1; nothing was started \
             (gave up after waiting 5s with --wait-for-seat)\n\
             counted: 20261207-builder-aaaaaa"
        );
    }

    #[test]
    fn sanitize_task_id_drops_each_unicode_format_class() {
        assert_eq!(
            sanitize_task_id("ab\u{202A}cd\u{202E}ef").as_deref(),
            Some("abcdef"),
            "bidi embeddings/overrides U+202A-U+202E"
        );
        assert_eq!(
            sanitize_task_id("ab\u{2066}cd\u{2069}ef").as_deref(),
            Some("abcdef"),
            "bidi isolates U+2066-U+2069"
        );
        assert_eq!(
            sanitize_task_id("ab\u{200B}c\u{200C}d\u{200D}e\u{2060}f\u{FEFF}g").as_deref(),
            Some("abcdefg"),
            "zero-width U+200B-U+200D, U+2060, U+FEFF"
        );
        assert_eq!(
            sanitize_task_id("ab\u{061C}cd").as_deref(),
            Some("abcd"),
            "Arabic letter mark U+061C"
        );
        assert_eq!(
            sanitize_task_id("ab\u{180E}cd").as_deref(),
            Some("abcd"),
            "Mongolian vowel separator U+180E"
        );
        assert_eq!(
            sanitize_task_id("\u{202E}\u{200B}\u{061C}"),
            None,
            "format-only input is untagged, not a blank label"
        );
        assert_eq!(
            OccupiedList::new(vec!["\u{202A}\u{2060}".into()], 0).untagged,
            1
        );
    }

    #[test]
    fn sanitize_task_id_keeps_ordinary_text_and_non_latin_letters() {
        assert_eq!(
            sanitize_task_id("20261207-builder-aaaaaa").as_deref(),
            Some("20261207-builder-aaaaaa")
        );
        assert_eq!(
            sanitize_task_id("  20261207-builder-aaaaaa  ").as_deref(),
            Some("20261207-builder-aaaaaa")
        );
        assert_eq!(
            sanitize_task_id("задача-αβ-タスク").as_deref(),
            Some("задача-αβ-タスク")
        );
        assert_eq!(
            sanitize_task_id("عميل-builder").as_deref(),
            Some("عميل-builder")
        );
    }

    #[test]
    fn project_slots_or_raise_refuses_at_its_own_ceiling() {
        let mut inputs = capacity();
        inputs.project_max_slots = Some(1);
        inputs.project_open = 1;
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert!(matches!(err, DispatchError::ProjectCeilingExceeded { .. }));
    }

    #[test]
    fn an_unconfigured_project_falls_back_to_the_fleet_cap_as_its_ceiling() {
        let mut inputs = capacity();
        inputs.project_max_slots = None;
        inputs.project_open = 4; // under max_concurrent (5), fine
        assert!(check_fleet_capacity(&inputs).is_ok());
        inputs.project_open = 5; // now at the fleet cap itself
        assert!(matches!(
            check_fleet_capacity(&inputs).unwrap_err(),
            DispatchError::ProjectCeilingExceeded { .. }
        ));
    }

    #[test]
    fn project_slots_or_raise_never_refuses_a_project_still_under_its_own_floor() {
        let mut inputs = capacity();
        inputs.project_min_slots = 3;
        inputs.project_open = 0;
        inputs.fleet_open = 4; // would leave 0 free after this batch
        inputs.other_floor_gaps = vec![("other".to_string(), 10)]; // huge unmet need elsewhere
                                                                   // This batch (count=1) stays within its own floor gap (3), so the
                                                                   // cross-project borrow check is bypassed entirely.
        assert!(check_fleet_capacity(&inputs).is_ok());
    }

    #[test]
    fn project_slots_or_raise_refuses_a_borrow_that_would_starve_another_floor() {
        let mut inputs = capacity();
        inputs.max_concurrent = 5;
        inputs.fleet_open = 4;
        inputs.project_open = 2; // already past its own floor (0), so this is a "borrow"
        inputs.project_min_slots = 0;
        inputs.other_floor_gaps = vec![("needy".to_string(), 2)];
        // free_after = 5 - (4+1) = 0, needed_elsewhere = 2 > 0 -> refused.
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert!(matches!(
            err,
            DispatchError::ProjectFloorBorrowRefused { .. }
        ));
    }

    #[test]
    fn project_slots_or_raise_checks_only_the_batch_overage_past_the_floor() {
        let mut inputs = capacity();
        inputs.max_concurrent = 5;
        inputs.fleet_open = 3;
        inputs.project_open = 0;
        inputs.project_min_slots = 1;
        inputs.batch_count = 2; // 1 catches the floor up, the 2nd is a real borrow
        inputs.other_floor_gaps = vec![("needy".to_string(), 1)];
        // floor_gap = 1, batch_count (2) > floor_gap, so the borrow check
        // runs: free_after = 5 - (3+2) = 0, needed_elsewhere = 1 -> refused.
        let err = check_fleet_capacity(&inputs).unwrap_err();
        assert!(matches!(
            err,
            DispatchError::ProjectFloorBorrowRefused { .. }
        ));
    }

    // --- end-to-end plan_dispatch ---

    struct AlwaysOpenBreaker;
    impl BreakerQuery for AlwaysOpenBreaker {
        fn status(
            &self,
            _pool: &str,
        ) -> Result<selector::BreakerStatus, mv_state::breaker_store::StoreError> {
            Ok(selector::BreakerStatus::CLOSED)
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

    fn plain_seat(name: &str) -> Seat {
        Seat {
            name: name.to_string(),
            vendor: "claude".to_string(),
            pool: "claude:personal".to_string(),
            kind: "claude".to_string(),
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

    #[test]
    fn plan_dispatch_refuses_during_halt_before_touching_selection() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(Some(FleetHalt {
            reason: "halted".to_string(),
            since: None,
        })));
        let req = DispatchRequest {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            project: "example",
            task_id: "20261102-builder-abcdef",
            task_len_chars: 10,
            reviewing: &[],
            explicit_exclude_vendor: &[],
            dispatch_prefer: &[],
            fleet_prefer: &[],
            pinned_vendor: None,
            chain: &chain,
            policy: FallbackPolicy::Degrade,
            review_policy: ReviewPolicy::default(),
            fleet_min_quota_percent: None,
            wait_for_capacity: false,
            capacity_timeout: None,
            already_waited: 0.0,
            force: false,
            dry_run: false,
            quota_park: None,
        };
        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::FleetHaltActive { .. }));
    }

    #[test]
    fn plan_dispatch_selects_a_seat_when_every_check_passes() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let req = DispatchRequest {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            project: "example",
            task_id: "20261102-builder-abcdef",
            task_len_chars: 10,
            reviewing: &[],
            explicit_exclude_vendor: &[],
            dispatch_prefer: &[],
            fleet_prefer: &[],
            pinned_vendor: None,
            chain: &chain,
            policy: FallbackPolicy::Degrade,
            review_policy: ReviewPolicy::default(),
            fleet_min_quota_percent: None,
            wait_for_capacity: false,
            capacity_timeout: None,
            already_waited: 0.0,
            force: false,
            dry_run: false,
            quota_park: None,
        };
        let selection = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "a");
    }

    #[test]
    fn plan_dispatch_dry_run_never_waits_on_a_capped_seat() {
        let mut capped = plain_seat("capped");
        capped.cap = Some(1);
        capped.open_count = Some(1);
        let chain = [capped];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let req = DispatchRequest {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            project: "example",
            task_id: "20261102-builder-abcdef",
            task_len_chars: 10,
            reviewing: &[],
            explicit_exclude_vendor: &[],
            dispatch_prefer: &[],
            fleet_prefer: &[],
            pinned_vendor: None,
            chain: &chain,
            policy: FallbackPolicy::Queue,
            review_policy: ReviewPolicy::default(),
            fleet_min_quota_percent: None,
            wait_for_capacity: true, // requested, but...
            capacity_timeout: Some(0.01),
            already_waited: 0.0,
            force: false,
            dry_run: true, // ...dry-run must still return immediately, never wait.
            quota_park: None,
        };
        // A capped, fully-occupied seat with wait_for_capacity=true would
        // otherwise poll; dry_run must force the no-wait path so this
        // returns (with a refusal) immediately rather than sleeping.
        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::ChainExhausted(_)));
    }

    // --- wait_for_fleet_capacity / card 20261110-b-c314f9 ---

    struct FakeSleeper {
        calls: Vec<std::time::Duration>,
    }

    impl selector::Sleeper for FakeSleeper {
        fn sleep(&mut self, duration: std::time::Duration) {
            self.calls.push(duration);
        }
    }

    fn full_capacity() -> FleetCapacityInputs {
        FleetCapacityInputs {
            max_concurrent: 1,
            fleet_open: 1,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        }
    }

    /// Finding B21. Revert: check the request only after the capacity wait
    /// and both refusals arrive as a timeout, after sleeping it out.
    #[test]
    fn plan_dispatch_refuses_bad_input_before_waiting_for_capacity() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let halt = FakeHalt(Ok(None));
        let unknown_seat = ["no-such-seat".to_string()];
        let plan = |role: &str, prefer: &[String]| {
            let req = DispatchRequest {
                role,
                reviewer_role: "critic",
                nexus_role: "nexus",
                project: "example",
                task_id: "20261102-builder-abcdef",
                task_len_chars: 10,
                reviewing: &[],
                explicit_exclude_vendor: &[],
                dispatch_prefer: prefer,
                fleet_prefer: &[],
                pinned_vendor: None,
                chain: &chain,
                policy: FallbackPolicy::Degrade,
                review_policy: ReviewPolicy::default(),
                fleet_min_quota_percent: None,
                wait_for_capacity: true,
                capacity_timeout: Some(100.0),
                already_waited: 0.0,
                force: false,
                dry_run: false,
                quota_park: None,
            };
            let mut sleeper = FakeSleeper { calls: vec![] };
            let refusal = plan_dispatch(
                &req,
                &routing,
                &accounts,
                &FakeBudget(0),
                &mut full_capacity,
                &mut || chain.to_vec(),
                &halt,
                &AlwaysOpenBreaker,
                &mut sleeper,
                Instant::now(),
            )
            .unwrap_err();
            (refusal, sleeper.calls.len())
        };

        let (refusal, sleeps) = plan("critic", &[]);
        assert!(
            matches!(refusal, DispatchError::ReviewerVendorUnknown),
            "{refusal}"
        );
        assert_eq!(sleeps, 0);
        let (refusal, sleeps) = plan("builder", &unknown_seat);
        assert!(
            matches!(refusal, DispatchError::UnknownPreferredSeat { .. }),
            "{refusal}"
        );
        assert_eq!(sleeps, 0);
        // A sound request still waits.
        let (refusal, sleeps) = plan("builder", &[]);
        assert!(
            matches!(refusal, DispatchError::CapacityWaitTimedOut { .. }),
            "{refusal}"
        );
        assert!(sleeps > 0);
    }

    #[test]
    fn wait_for_fleet_capacity_polls_until_a_slot_frees_then_succeeds() {
        // The fleet is full for the first N (here, 2) re-counts, then a
        // finished-but-unrecorded lane frees up — the same shape
        // `open_task_count`'s own fix (card 20261110-b-fa4365) now lets a
        // reconcile/sweep eventually produce.
        let polls = std::cell::Cell::new(0u32);
        let mut capacity = || {
            let n = polls.get();
            polls.set(n + 1);
            let mut inputs = full_capacity();
            if n >= 2 {
                inputs.fleet_open = 0;
            }
            inputs
        };
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut messages = Vec::new();
        let mut on_wait = |msg: &str| messages.push(msg.to_string());

        wait_for_fleet_capacity(
            &mut capacity,
            Some(100.0),
            0.0,
            1.0,
            &mut sleeper,
            &mut on_wait,
        )
        .expect("capacity frees on the third re-count");

        assert_eq!(polls.get(), 3);
        assert_eq!(sleeper.calls.len(), 2);
        assert_eq!(messages.len(), 2);
        assert!(
            messages[0]
                .starts_with("waiting for fleet capacity: workers 1/1: 1 agent(s) already running"),
            "{}",
            messages[0]
        );
    }

    #[test]
    fn wait_for_fleet_capacity_times_out_with_the_original_refusal_and_how_long_it_waited() {
        let mut capacity = full_capacity;
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| {};

        let err = wait_for_fleet_capacity(
            &mut capacity,
            Some(5.0),
            0.0,
            2.0,
            &mut sleeper,
            &mut on_wait,
        )
        .unwrap_err();

        let DispatchError::CapacityWaitTimedOut {
            refusal,
            waited_secs,
        } = &err
        else {
            panic!("expected a timed-out wait, got {err:?}");
        };
        assert!(matches!(
            **refusal,
            DispatchError::FleetCapExceeded {
                running: 1,
                cap: 1,
                ..
            }
        ));
        assert_eq!(*waited_secs, 5.0);
        assert_eq!(
            err.to_string(),
            "workers 1/1: 1 agent(s) already running and max_concurrent is 1; nothing was started \
             (gave up after waiting 5s with --wait-for-seat)"
        );
    }

    /// Card `20261122-b-4c82c5`: a re-plan after admission found the fleet
    /// full again carries the wait it already spent, so the budget bounds
    /// the whole dispatch and the refusal reports all of it.
    #[test]
    fn wait_for_fleet_capacity_counts_an_earlier_wait_against_the_same_budget() {
        let mut capacity = full_capacity;
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| {};

        let err = wait_for_fleet_capacity(
            &mut capacity,
            Some(10.0),
            8.0,
            30.0,
            &mut sleeper,
            &mut on_wait,
        )
        .unwrap_err();

        assert_eq!(sleeper.calls, vec![std::time::Duration::from_secs(2)]);
        assert!(
            err.to_string()
                .ends_with("(gave up after waiting 10s with --wait-for-seat)"),
            "{err}"
        );
    }

    // --- plan_dispatch's own wait_for_capacity wiring / card 20261110-b-839ec1 ---
    //
    // `wait_for_fleet_capacity` above is tested directly, but until now
    // nothing exercised `plan_dispatch`'s own `if req.wait_for_capacity &&
    // !req.dry_run` branch end to end — flipping that condition to `if
    // false && ...` left every dispatch:: test green. These three cover the
    // branch the way `plan_dispatch` itself takes it: through the public
    // entry point, with a fake sleeper standing in for `RealSleeper`.

    fn base_wait_req<'a>(
        chain: &'a [Seat],
        wait_for_capacity: bool,
        dry_run: bool,
    ) -> DispatchRequest<'a> {
        DispatchRequest {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            project: "example",
            task_id: "20261102-builder-abcdef",
            task_len_chars: 10,
            reviewing: &[],
            explicit_exclude_vendor: &[],
            dispatch_prefer: &[],
            fleet_prefer: &[],
            pinned_vendor: None,
            chain,
            policy: FallbackPolicy::Degrade,
            review_policy: ReviewPolicy::default(),
            fleet_min_quota_percent: None,
            wait_for_capacity,
            capacity_timeout: Some(100.0),
            already_waited: 0.0,
            force: false,
            dry_run,
            quota_park: None,
        }
    }

    #[test]
    fn plan_dispatch_waits_for_fleet_capacity_then_selects_a_seat_after_one_fake_sleep() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let req = base_wait_req(&chain, true, false);

        let polls = std::cell::Cell::new(0u32);
        let mut capacity = || {
            let n = polls.get();
            polls.set(n + 1);
            let mut inputs = full_capacity();
            if n >= 1 {
                inputs.fleet_open = 0; // free on the second call
            }
            inputs
        };
        let mut sleeper = FakeSleeper { calls: vec![] };

        let selection = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut capacity,
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .expect("capacity frees on the second re-count");

        assert_eq!(selection.seat.name, "a");
        assert_eq!(polls.get(), 2);
        assert_eq!(sleeper.calls.len(), 1);
    }

    #[test]
    fn plan_dispatch_dry_run_refuses_a_full_fleet_at_once_without_sleeping() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        // wait_for_capacity is requested, but dry_run must still force the
        // no-wait path (matches the seat-level exemption covered by
        // `plan_dispatch_dry_run_never_waits_on_a_capped_seat` above).
        let req = base_wait_req(&chain, true, true);
        let mut sleeper = FakeSleeper { calls: vec![] };

        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut full_capacity,
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .unwrap_err();

        assert!(matches!(err, DispatchError::FleetCapExceeded { .. }));
        assert!(sleeper.calls.is_empty());
    }

    #[test]
    fn plan_dispatch_without_wait_for_capacity_refuses_a_full_fleet_at_once() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let req = base_wait_req(&chain, false, false);
        let mut sleeper = FakeSleeper { calls: vec![] };

        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut full_capacity,
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .unwrap_err();

        assert!(matches!(err, DispatchError::FleetCapExceeded { .. }));
        assert!(sleeper.calls.is_empty());
    }

    /// Card `20261122-b-4c82c5`: a fleet already *over* its cap (the cap
    /// lowered under live agents — 12/10 in the report) waits exactly like
    /// a fleet at its cap, re-counting each poll until the count drops
    /// below the cap, then selects.
    #[test]
    fn plan_dispatch_waits_on_a_fleet_over_its_cap_until_the_count_drops() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let req = base_wait_req(&chain, true, false);

        let polls = std::cell::Cell::new(0u32);
        let mut capacity = || {
            let n = polls.get();
            polls.set(n + 1);
            let mut inputs = full_capacity();
            inputs.max_concurrent = 10;
            // cap + 1 for the first three re-counts, then cap - 1.
            inputs.fleet_open = if n < 3 { 11 } else { 9 };
            inputs
        };
        let mut sleeper = FakeSleeper { calls: vec![] };

        let selection = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut capacity,
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .expect("the over-cap fleet drops below its cap on the fourth re-count");

        assert_eq!(selection.seat.name, "a");
        assert_eq!(polls.get(), 4);
        assert_eq!(sleeper.calls.len(), 3);
    }

    /// Card `20261122-b-4c82c5`: a short limit against a fleet that stays
    /// over its cap refuses with the capacity refusal and how long it
    /// waited, after polling rather than at once.
    #[test]
    fn plan_dispatch_over_cap_with_a_short_limit_reports_how_long_it_waited() {
        let chain = [plain_seat("a")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let mut req = base_wait_req(&chain, true, false);
        req.capacity_timeout = Some(45.0);
        let mut capacity = || {
            let mut inputs = full_capacity();
            inputs.max_concurrent = 10;
            inputs.fleet_open = 12;
            inputs
        };
        let mut sleeper = FakeSleeper { calls: vec![] };

        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut capacity,
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .unwrap_err();

        assert_eq!(
            sleeper.calls,
            vec![
                std::time::Duration::from_secs(30),
                std::time::Duration::from_secs(15)
            ]
        );
        assert_eq!(
            err.to_string(),
            "workers 12/10: 12 agent(s) already running and max_concurrent is 10; nothing was \
             started (gave up after waiting 45s with --wait-for-seat)"
        );
    }

    #[test]
    fn checked_plan_propagates_history_error_during_seat_wait() {
        let mut full = plain_seat("capped");
        full.cap = Some(1);
        full.open_count = Some(1);
        let chain = [full];
        let mut req = base_wait_req(&chain, true, false);
        req.policy = FallbackPolicy::Queue;
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut messages = Vec::new();
        let mut polls = 0;
        let error = checked_history_error();
        let result = plan_dispatch_checked_with_quota_and_grants(
            &req,
            &routing,
            &fake_accounts(),
            &FakeBudget(0),
            &mut || Ok(capacity()),
            &mut || {
                polls += 1;
                if polls == 1 {
                    Ok(chain.to_vec())
                } else {
                    Err(error.clone().into())
                }
            },
            &FakeHalt(Ok(None)),
            &AlwaysOpenBreaker,
            &mut sleeper,
            &mut |message: &str| messages.push(message.to_string()),
            Instant::now(),
            &|| None,
            &|| GrantCapacityView::default(),
        );
        assert!(
            matches!(result, Err(DispatchError::RoutingHistoryUnreadable(history)) if history == error)
        );
        assert_eq!(polls, 2);
        assert_eq!(sleeper.calls.len(), 1);
        // Revert: hand the seat wait a no-op `on_wait` and it waits in silence.
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].contains("waiting on the selected seat (capped: at cap: 1/1 open agents"),
            "{messages:?}"
        );
    }

    fn checked_history_error() -> HistoryUnreadable {
        HistoryUnreadable {
            path: "project/.multiverse/routing.log".into(),
            reason: "is a directory".into(),
        }
    }

    #[test]
    fn checked_capacity_wait_propagates_history_error_without_sleeping() {
        let mut sleeper = FakeSleeper { calls: vec![] };
        let error = checked_history_error();
        let result = wait_for_fleet_capacity_with_grants(
            &mut || Err(error.clone()),
            &|| GrantCapacityView::default(),
            Some(60.0),
            0.0,
            1.0,
            &mut sleeper,
            &mut |_| panic!("must not wait"),
        );
        assert!(
            matches!(result, Err(DispatchError::RoutingHistoryUnreadable(history)) if history == error)
        );
        assert!(sleeper.calls.is_empty());
    }

    /// Card `20261123-b-31b32b`: a `--wait-for-seat` dispatch whose only
    /// seat is at its open-agent cap re-reads the chain every poll, so the
    /// seat is picked up once its count drops. Handing the selector a
    /// static copy of `req.chain` (the old wiring) polls the at-cap
    /// snapshot until the timeout instead.
    #[test]
    fn plan_dispatch_picks_up_a_capped_seat_whose_count_drops_mid_wait() {
        let mut capped = plain_seat("capped");
        capped.cap = Some(2);
        capped.open_count = Some(2);
        let chain = [capped];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let mut req = base_wait_req(&chain, true, false);
        req.policy = FallbackPolicy::Queue;
        req.capacity_timeout = Some(120.0);

        let reads = std::cell::Cell::new(0u32);
        let mut chain_source = || {
            let n = reads.get();
            reads.set(n + 1);
            let mut seats = chain.to_vec();
            if n >= 2 {
                seats[0].open_count = Some(1);
            }
            seats
        };
        let mut sleeper = FakeSleeper { calls: vec![] };

        let selection = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut capacity,
            &mut chain_source,
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .expect("the seat's live count drops below its cap on the third read");

        assert_eq!(selection.seat.name, "capped");
        assert_eq!(reads.get(), 3);
        assert_eq!(sleeper.calls.len(), 2);
    }

    /// Card `20261122-b-4c82c5`: time spent waiting on fleet capacity comes
    /// out of the same budget the seat wait then gets.
    #[test]
    fn plan_dispatch_seat_wait_gets_only_what_the_fleet_wait_left() {
        let mut capped = plain_seat("capped");
        capped.cap = Some(1);
        capped.open_count = Some(1);
        let chain = [capped];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));
        let mut req = base_wait_req(&chain, true, false);
        req.policy = FallbackPolicy::Queue;
        req.capacity_timeout = Some(40.0);
        let polls = std::cell::Cell::new(0u32);
        let mut capacity = || {
            let n = polls.get();
            polls.set(n + 1);
            let mut inputs = full_capacity();
            if n >= 1 {
                inputs.fleet_open = 0;
            }
            inputs
        };
        let mut sleeper = FakeSleeper { calls: vec![] };

        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut capacity,
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
        )
        .unwrap_err();

        assert!(matches!(err, DispatchError::Wait(_)), "{err:?}");
        assert_eq!(
            sleeper.calls,
            vec![
                std::time::Duration::from_secs(30),
                std::time::Duration::from_secs(10)
            ]
        );
        // Card `20261123-b-853616`: the refusal says how long the whole
        // dispatch waited — fleet wait and seat wait together.
        assert!(
            err.to_string()
                .ends_with(" (gave up after waiting 40s with --wait-for-seat)"),
            "{err}"
        );
    }

    #[test]
    fn plan_dispatch_applies_fleet_prefer_and_lets_dispatch_prefer_override_it() {
        let chain = [plain_seat("claude-personal"), plain_seat("codex-work")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));

        let fleet = vec!["codex-work".to_string()];
        let mut req = base_wait_req(&chain, false, true);
        req.fleet_prefer = &fleet;
        let sel_fleet = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(sel_fleet.seat.name, "codex-work");
        assert_eq!(sel_fleet.outcome(), "preferred");

        let flag = vec!["claude-personal".to_string()];
        req.dispatch_prefer = &flag;
        let sel_flag = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(sel_flag.seat.name, "claude-personal");
        assert_eq!(sel_flag.outcome(), "preferred");
        assert_eq!(
            sel_flag.preference.as_ref().and_then(|p| p.source),
            Some(selector::PreferenceSource::DispatchFlag)
        );
    }

    #[test]
    fn plan_dispatch_refuses_unknown_explicit_prefer_but_fails_open_on_stale_fleet_prefer() {
        let chain = [plain_seat("claude-personal"), plain_seat("codex-work")];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let halt = FakeHalt(Ok(None));

        let stale_fleet = vec!["deleted-seat".to_string()];
        let mut req = base_wait_req(&chain, false, true);
        req.fleet_prefer = &stale_fleet;
        let sel = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(sel.seat.name, "claude-personal");
        assert_eq!(sel.outcome(), "chain-primary");

        let bad_flag = vec!["no-such-seat".to_string()];
        req.dispatch_prefer = &bad_flag;
        let err = plan_dispatch(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut || capacity(),
            &mut || chain.to_vec(),
            &halt,
            &AlwaysOpenBreaker,
            &mut selector::RealSleeper,
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::UnknownPreferredSeat { .. }));
    }

    // --- card 20261204-b-8ac789: --reviewing fix-round lane resolution ---

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = mv_state::worktrees::test_support::git()
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {dir:?}");
    }

    fn init_temp_repo() -> tempfile::TempDir {
        let dir = mv_core::test_support::private_tempdir();
        git_ok(dir.path(), &["init", "-q", "-b", "main"]);
        git_ok(dir.path(), &["config", "user.email", "t@example.invalid"]);
        git_ok(dir.path(), &["config", "user.name", "Test"]);
        git_ok(dir.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.path().join("README.md"), "base\n").unwrap();
        git_ok(dir.path(), &["add", "."]);
        git_ok(dir.path(), &["commit", "-q", "-m", "initial"]);
        dir
    }

    /// Card `20261204-b-8ac789`: `--reviewing` resolves a fix-round task
    /// (single `--into` / `--from-revise` hop or a two-round chain) through
    /// the project's routing log to the owning lane, producing the exact same
    /// lane diff against the merge base and the same excluded author vendor.
    ///
    /// Revert check: reverting [`resolve_reviewing_lane`] so it returns
    /// `task_id` unchanged makes `reviewing_lane_diff` for `fix1` and `fix2`
    /// fail with `has no branch to diff against` (explicitly confirmed by the
    /// raw `crate::lane_diff::lane_diff` assertion below).
    #[test]
    fn reviewing_fix_round_and_chain_resolve_to_owning_lane_diff_and_same_author_vendor() {
        let repo = init_temp_repo();
        let orig = "20261204-builder-aaa111";
        let fix1 = "20261204-builder-bbb222";
        let fix2_branch = "20261204-builder-ccc333";
        let fix2_into = "20261204-builder-ddd444";
        let unknown = "20261204-builder-ffffff";

        // Branch the original writer's lane without recording refs/multiverse/base
        // so diffing exercises merge-base resolution even after `main` advances.
        let branch = format!("multiverse/{orig}");
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        std::fs::write(repo.path().join("lib.rs"), "pub fn v1() {}\n").unwrap();
        git_ok(repo.path(), &["add", "."]);
        git_ok(repo.path(), &["commit", "-q", "-m", "orig work"]);
        std::fs::write(
            repo.path().join("lib.rs"),
            "pub fn v1() {}\npub fn fix1() {}\n",
        )
        .unwrap();
        git_ok(repo.path(), &["add", "."]);
        git_ok(repo.path(), &["commit", "-q", "-m", "fix round 1"]);
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        std::fs::write(repo.path().join("main_only.txt"), "later\n").unwrap();
        git_ok(repo.path(), &["add", "."]);
        git_ok(repo.path(), &["commit", "-q", "-m", "advance main"]);

        std::fs::create_dir_all(repo.path().join(".multiverse")).unwrap();
        std::fs::write(
            repo.path().join(".multiverse").join("routing.log"),
            format!(
                "2026-12-04T00:00:00Z\tevent=dispatch\ttask={orig}\tproject=example\trole=builder\taccount=claude-personal\tbranch=multiverse/{orig}\n\
                 2026-12-04T01:00:00Z\tevent=dispatch\ttask={fix1}\tproject=example\trole=builder\taccount=claude-personal\tbranch=multiverse/{orig}\n\
                 2026-12-04T02:00:00Z\tevent=dispatch\ttask={fix2_branch}\tproject=example\trole=builder\taccount=claude-personal\tbranch=multiverse/{fix1}\n\
                 2026-12-04T03:00:00Z\tevent=dispatch\ttask={fix2_into}\tproject=example\trole=builder\taccount=claude-personal\tbranch=\tinto={fix1}\n"
            ),
        )
        .unwrap();

        let accounts = fake_accounts();
        let routing = ProjectLogRouting {
            project: "example",
            root: repo.path(),
        };

        // 1. Original writer: unchanged lane diff and author vendor.
        let (orig_target, orig_diff) = reviewing_lane_diff(repo.path(), orig, 1500).unwrap();
        assert_eq!(orig_target.lane_task_id, orig);
        assert!(!orig_target.is_adopted());
        assert_eq!(orig_diff.touched_files, vec!["lib.rs".to_string()]);
        assert!(orig_diff.body_text.contains("+pub fn fix1() {}"));
        assert!(!orig_diff.body_text.contains("main_only"));
        let orig_exclusions =
            author_exclusions("example", &[orig.to_string()], &[], &routing, &accounts).unwrap();
        assert_eq!(orig_exclusions.vendors, vec!["claude".to_string()]);

        // 2. Fix round (--into / --from-revise): same lane diff and same excluded author vendor.
        let (fix1_target, fix1_diff) = reviewing_lane_diff(repo.path(), fix1, 1500).unwrap();
        assert_eq!(fix1_target.lane_task_id, orig);
        assert!(fix1_target.is_adopted());
        assert_eq!(fix1_diff, orig_diff);
        let fix1_exclusions =
            author_exclusions("example", &[fix1.to_string()], &[], &routing, &accounts).unwrap();
        assert_eq!(fix1_exclusions.vendors, orig_exclusions.vendors);

        // 3. Chain of two fix rounds (via `branch=` and via `into=`): resolves to `orig`.
        let (fix2_target, fix2_diff) = reviewing_lane_diff(repo.path(), fix2_branch, 1500).unwrap();
        assert_eq!(
            fix2_target.chain,
            vec![fix2_branch.to_string(), fix1.to_string(), orig.to_string()]
        );
        assert_eq!(fix2_target.lane_task_id, orig);
        assert_eq!(fix2_diff, orig_diff);
        let fix2_exclusions = author_exclusions(
            "example",
            &[fix2_branch.to_string()],
            &[],
            &routing,
            &accounts,
        )
        .unwrap();
        assert_eq!(fix2_exclusions.vendors, orig_exclusions.vendors);

        let (fix2_into_target, fix2_into_diff) =
            reviewing_lane_diff(repo.path(), fix2_into, 1500).unwrap();
        assert_eq!(
            fix2_into_target.chain,
            vec![fix2_into.to_string(), fix1.to_string(), orig.to_string()]
        );
        assert_eq!(fix2_into_target.lane_task_id, orig);
        assert_eq!(fix2_into_diff, orig_diff);

        // 4. Unknown task: clear error from both author lookup and lane diff.
        let unknown_vendor_err =
            author_exclusions("example", &[unknown.to_string()], &[], &routing, &accounts)
                .unwrap_err();
        assert!(matches!(
            unknown_vendor_err,
            DispatchError::UnknownReviewedTask { ref task_id, .. } if task_id == unknown
        ));
        let unknown_diff_err = reviewing_lane_diff(repo.path(), unknown, 1500).unwrap_err();
        assert!(
            unknown_diff_err.contains(unknown)
                && unknown_diff_err.contains("has no branch to diff against"),
            "{unknown_diff_err}"
        );

        // 5. Revert check: without fix-round resolution, raw `lane_diff` on `fix1`
        //    refuses with `NoLaneDiff` ("has no branch to diff against").
        let raw_err = crate::lane_diff::lane_diff(repo.path(), fix1, 1500).unwrap_err();
        assert_eq!(
            raw_err,
            crate::lane_diff::LaneDiffError::NoLaneDiff {
                task_id: fix1.to_string(),
            }
        );
    }

    #[test]
    fn reviewing_fix_round_with_no_lane_names_owning_task_in_error() {
        let repo = init_temp_repo();
        let orig = "20261204-builder-aaa111";
        let fix1 = "20261204-builder-bbb222";
        let scout = "20261204-scout-ccc333";

        std::fs::create_dir_all(repo.path().join(".multiverse")).unwrap();
        std::fs::write(
            repo.path().join(".multiverse").join("routing.log"),
            format!(
                "2026-12-04T00:00:00Z\tevent=dispatch\ttask={orig}\tproject=example\trole=builder\taccount=claude-personal\tbranch=multiverse/{orig}\n\
                 2026-12-04T01:00:00Z\tevent=dispatch\ttask={fix1}\tproject=example\trole=builder\taccount=claude-personal\tbranch=multiverse/{orig}\n\
                 2026-12-04T02:00:00Z\tevent=dispatch\ttask={scout}\tproject=example\trole=scout\taccount=claude-personal\tbranch=main\n"
            ),
        )
        .unwrap();

        let err = reviewing_lane_diff(repo.path(), fix1, 1500).unwrap_err();
        assert!(
            err.contains(fix1)
                && err.contains(&format!("owning lane {orig:?}"))
                && err.contains("has no branch to diff against"),
            "{err}"
        );

        let scout_err = reviewing_lane_diff(repo.path(), scout, 1500).unwrap_err();
        assert!(
            scout_err.contains(scout)
                && !scout_err.contains("owning lane")
                && scout_err.contains("has no branch to diff against"),
            "{scout_err}"
        );
    }

    #[test]
    fn reviewing_fix_round_handles_cycles_cross_vendor_chains_and_missing_fix_account() {
        let accounts = fake_accounts();
        let orig = "20261204-builder-aaa111";
        let fix_cross = "20261204-builder-bbb222";
        let fix_no_acct = "20261204-builder-ccc333";
        let cyc_a = "20261204-builder-ddd444";
        let cyc_b = "20261204-builder-eee555";

        let routing = FakeRouting {
            entries: HashMap::from([
                (
                    ("example".to_string(), orig.to_string()),
                    LoggedDispatch {
                        account: Some("claude-personal".to_string()),
                        branch: Some(format!("multiverse/{orig}")),
                        into: None,
                    },
                ),
                (
                    ("example".to_string(), fix_cross.to_string()),
                    LoggedDispatch {
                        account: Some("codex-work".to_string()),
                        branch: Some(format!("multiverse/{orig}")),
                        into: None,
                    },
                ),
                (
                    ("example".to_string(), fix_no_acct.to_string()),
                    LoggedDispatch {
                        account: None,
                        branch: Some(format!("multiverse/{orig}")),
                        into: None,
                    },
                ),
                (
                    ("example".to_string(), cyc_a.to_string()),
                    LoggedDispatch {
                        account: Some("claude-personal".to_string()),
                        branch: Some(format!("multiverse/{cyc_b}")),
                        into: None,
                    },
                ),
                (
                    ("example".to_string(), cyc_b.to_string()),
                    LoggedDispatch {
                        account: Some("claude-personal".to_string()),
                        branch: Some(format!("multiverse/{cyc_a}")),
                        into: None,
                    },
                ),
            ]),
        };

        // Cross-vendor fix round excludes both the fix-round vendor and the owning lane vendor.
        let mut cross_vendors = author_exclusions(
            "example",
            &[fix_cross.to_string()],
            &[],
            &routing,
            &accounts,
        )
        .unwrap()
        .vendors;
        cross_vendors.sort();
        assert_eq!(
            cross_vendors,
            vec!["chatgpt".to_string(), "claude".to_string()]
        );

        // Fix round without an account falls back to its owning lane's author vendor.
        let fallback = author_exclusions(
            "example",
            &[fix_no_acct.to_string()],
            &[],
            &routing,
            &accounts,
        )
        .unwrap();
        assert_eq!(fallback.vendors, vec!["claude".to_string()]);
        assert_eq!(
            author_vendor("example", fix_no_acct, &routing, &accounts).unwrap(),
            "claude"
        );

        // Cycles terminate safely.
        let cyc = resolve_reviewing_lane("example", cyc_a, &routing).unwrap();
        assert_eq!(cyc.chain, vec![cyc_a.to_string(), cyc_b.to_string()]);
    }

    // --- operator lane grant cap math and admission ---

    fn active_grant(
        id: &str,
        project: &str,
        remaining: u32,
        expires_at: i64,
        seat: Option<&str>,
        role: Option<&str>,
    ) -> mv_state::grant_store::Grant {
        mv_state::grant_store::Grant {
            id: id.into(),
            project: project.into(),
            total_lanes: remaining,
            consumed_lanes: 0,
            remaining_lanes: remaining,
            released_unused: 0,
            created_at: 10,
            expires_at,
            finished_at: None,
            seat: seat.map(str::to_string),
            role: role.map(str::to_string),
            operator: "operator".into(),
            reason: "capacity grant".into(),
            card: None,
            brief: None,
            status: mv_state::grant_store::GrantStatus::Active,
            notice: Default::default(),
        }
    }

    fn grant_state_with(
        grants: Vec<mv_state::grant_store::Grant>,
    ) -> mv_state::grant_store::GrantState {
        let mut state = mv_state::grant_store::GrantState::default();
        for grant in grants {
            state.active.insert(grant.id.clone(), grant);
        }
        state
    }

    #[test]
    fn other_project_reservation_blocks_ordinary_work_for_last_lane_until_expiry() {
        let state = grant_state_with(vec![active_grant(
            "grant-b",
            "project-b",
            1,
            100,
            None,
            None,
        )]);
        let inputs = FleetCapacityInputs {
            max_concurrent: 4,
            fleet_open: 3,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };

        // Active grant at t=50 reserves the 4th lane: ordinary work for
        // project-a is refused even though only 3 workers are live.
        let view = grant_capacity_view(&state, "project-a", "builder", 50);
        assert_eq!(view.other_project_remaining, 1);
        let err =
            evaluate_final_admission_with_grants(&inputs, &view, "seat-a", false).unwrap_err();
        assert!(matches!(
            err,
            DispatchError::FleetCapExceededWithGrants {
                running: 3,
                reserved: 1,
                cap: 4,
                ..
            }
        ));
        assert!(err
            .to_string()
            .contains("workers 3/4 (+ 1 reserved by active grants)"));

        // At exact expiry (t=100), grant is no longer active and ordinary work passes.
        let expired_view = grant_capacity_view(&state, "project-a", "builder", 100);
        assert_eq!(expired_view.other_project_remaining, 0);
        assert_eq!(
            evaluate_final_admission_with_grants(&inputs, &expired_view, "seat-a", false).unwrap(),
            GrantCapacityDecision::Ordinary
        );
    }

    #[test]
    fn grant_allows_max_concurrent_overage_while_blocking_other_projects() {
        let state = grant_state_with(vec![active_grant(
            "grant-over",
            "project-a",
            6,
            200,
            None,
            None,
        )]);
        let full_inputs = FleetCapacityInputs {
            max_concurrent: 4,
            fleet_open: 4,
            project_open: 2,
            project_min_slots: 0,
            project_max_slots: Some(2),
            other_floor_gaps: vec![("project-b".into(), 1)],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };

        // Matching granted dispatch for project-a bypasses max_concurrent (4/4),
        // project ceiling (2/2), and floor borrowing.
        let view_a = grant_capacity_view(&state, "project-a", "builder", 50);
        assert_eq!(
            evaluate_final_admission_with_grants(&full_inputs, &view_a, "seat-a", false).unwrap(),
            GrantCapacityDecision::Granted {
                grant_id: "grant-over".into(),
                bypassed_capacity: true,
            }
        );

        // Even at 0 live workers, project-b is blocked by project-a's 6-lane over-cap reservation.
        let empty_inputs = FleetCapacityInputs {
            max_concurrent: 4,
            fleet_open: 0,
            project_open: 0,
            project_min_slots: 1,
            project_max_slots: None,
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };
        let view_b = grant_capacity_view(&state, "project-b", "builder", 50);
        let err = evaluate_final_admission_with_grants(&empty_inputs, &view_b, "seat-a", false)
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::FleetCapExceededWithGrants {
                running: 0,
                reserved: 6,
                cap: 4,
                ..
            }
        ));
    }

    #[test]
    fn other_projects_preserve_floor_gaps_after_subtracting_granted_reservations() {
        // max_concurrent = 4, live_open = 1 (project-a).
        // project-b has min_slots=1 (gap=1, no grant).
        // project-c has min_slots=1 (gap=1, active grant remaining=2).
        let state = grant_state_with(vec![active_grant(
            "grant-c",
            "project-c",
            2,
            200,
            None,
            None,
        )]);
        let view_a = grant_capacity_view(&state, "project-a", "builder", 50);
        let inputs = FleetCapacityInputs {
            max_concurrent: 4,
            fleet_open: 1,
            project_open: 1,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![("project-b".into(), 1), ("project-c".into(), 1)],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };
        // effective_open = 1 + 2 = 3; batch 1 would leave free_after = 0,
        // while project-b still needs its 1 floor slot (project-c's 1 floor
        // gap is already covered by its 2-lane grant, not double-counted).
        let err =
            evaluate_final_admission_with_grants(&inputs, &view_a, "seat-a", false).unwrap_err();
        match err {
            DispatchError::ProjectFloorBorrowRefused {
                free_after,
                max_concurrent,
                needed_elsewhere,
                limiting,
            } => {
                assert_eq!(free_after, 0);
                assert_eq!(max_concurrent, 4);
                assert_eq!(needed_elsewhere, 1);
                assert_eq!(limiting, vec![("project-b".into(), 1)]);
            }
            other => panic!("expected ProjectFloorBorrowRefused, got {other:?}"),
        }

        // If project-c has only 1 reserved lane (covering its own gap=1),
        // then effective_open = 1 + 1 = 2, free_after = 4 - 3 = 1 >= 1 (for
        // project-b), so project-a IS admitted without double-counting project-c.
        let state_one = grant_state_with(vec![active_grant(
            "grant-c1",
            "project-c",
            1,
            200,
            None,
            None,
        )]);
        let view_a1 = grant_capacity_view(&state_one, "project-a", "builder", 50);
        assert_eq!(
            evaluate_final_admission_with_grants(&inputs, &view_a1, "seat-a", false).unwrap(),
            GrantCapacityDecision::Ordinary
        );
    }

    #[test]
    fn project_ceiling_bypass_requires_a_matching_grant_role_and_seat() {
        let state = grant_state_with(vec![active_grant(
            "grant-b-seat2",
            "project-a",
            1,
            200,
            Some("seat-b"),
            Some("builder"),
        )]);
        let ceiling_hit = FleetCapacityInputs {
            max_concurrent: 8,
            fleet_open: 1,
            project_open: 1,
            project_min_slots: 0,
            project_max_slots: Some(1),
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };

        // Different role on the same project does NOT bypass project ceiling.
        let scout_view = grant_capacity_view(&state, "project-a", "scout", 50);
        assert!(matches!(
            evaluate_final_admission_with_grants(&ceiling_hit, &scout_view, "seat-b", false),
            Err(DispatchError::ProjectCeilingExceeded {
                open: 1,
                ceiling: 1
            })
        ));

        // Wrong seat on the same project/role does NOT bypass project ceiling.
        let builder_view = grant_capacity_view(&state, "project-a", "builder", 50);
        assert!(matches!(
            evaluate_final_admission_with_grants(&ceiling_hit, &builder_view, "seat-a", false),
            Err(DispatchError::ProjectCeilingExceeded {
                open: 1,
                ceiling: 1
            })
        ));

        // Exact matching (project, role, seat) bypasses project ceiling.
        assert_eq!(
            evaluate_final_admission_with_grants(&ceiling_hit, &builder_view, "seat-b", false)
                .unwrap(),
            GrantCapacityDecision::Granted {
                grant_id: "grant-b-seat2".into(),
                bypassed_capacity: true,
            }
        );
    }

    #[test]
    fn roles_allowed_bypass_requires_explicit_role_grant_and_prefers_most_specific() {
        let wildcard_only = grant_state_with(vec![active_grant(
            "grant-any",
            "project-a",
            2,
            200,
            None,
            None,
        )]);
        let roomy = FleetCapacityInputs {
            max_concurrent: 4,
            fleet_open: 0,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };
        let view_wild = grant_capacity_view(&wildcard_only, "project-a", "builder", 50);
        // Wildcard grant (role=None) NEVER bypasses roles_allowed, even with free slots.
        assert!(matches!(
            evaluate_final_admission_with_grants(&roomy, &view_wild, "seat-a", true),
            Err(DispatchError::GrantRoleBypassMissing { .. })
        ));

        // When both wildcard and explicit role+seat grant exist, the explicit
        // grant is selected first and authorizes the roles_allowed bypass.
        let both = grant_state_with(vec![
            active_grant("grant-wild", "project-a", 1, 150, None, None),
            active_grant(
                "grant-explicit-late",
                "project-a",
                1,
                300,
                Some("seat-a"),
                Some("builder"),
            ),
            active_grant(
                "grant-explicit-soon",
                "project-a",
                1,
                180,
                Some("seat-a"),
                Some("builder"),
            ),
        ]);
        let view_both = grant_capacity_view(&both, "project-a", "builder", 50);
        assert_eq!(
            evaluate_final_admission_with_grants(&roomy, &view_both, "seat-a", true).unwrap(),
            GrantCapacityDecision::Granted {
                grant_id: "grant-explicit-soon".into(),
                bypassed_capacity: false,
            }
        );
    }

    #[test]
    fn plan_dispatch_with_grants_targets_granted_seat_and_preserves_halt_and_seat_safety() {
        let mut seat_a = plain_seat("seat-a");
        let mut seat_b = plain_seat("seat-b");
        seat_b.roles_allowed = Some(vec!["scout".into()]);
        let chain = [seat_a.clone(), seat_b.clone()];
        let accounts = fake_accounts();
        let routing = FakeRouting {
            entries: HashMap::new(),
        };
        let budget = FakeBudget(0);
        let req = DispatchRequest {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            project: "project-a",
            task_id: "20261206-builder-111111",
            task_len_chars: 10,
            reviewing: &[],
            explicit_exclude_vendor: &[],
            dispatch_prefer: &[],
            fleet_prefer: &[],
            pinned_vendor: None,
            chain: &chain,
            policy: FallbackPolicy::Warn,
            review_policy: ReviewPolicy::default(),
            fleet_min_quota_percent: Some(10.0),
            wait_for_capacity: false,
            capacity_timeout: None,
            already_waited: 0.0,
            force: false,
            dry_run: false,
            quota_park: None,
        };
        let state = grant_state_with(vec![active_grant(
            "grant-seat-b",
            "project-a",
            1,
            200,
            Some("seat-b"),
            Some("builder"),
        )]);
        let view = grant_capacity_view(&state, "project-a", "builder", 50);

        // Fleet is full (4/4), but matching grant targets seat-b and explicitly
        // names builder: seat-a is skipped and seat-b is selected.
        let mut sleeper = FakeSleeper { calls: vec![] };
        let sel = plan_dispatch_with_quota_and_grants(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut full_capacity,
            &mut || chain.to_vec(),
            &FakeHalt(Ok(None)),
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
            &|| None,
            &|| view.clone(),
        )
        .unwrap();
        assert_eq!(sel.seat.name, "seat-b");

        // Fleet halt still refuses even with an active grant.
        let halted = FakeHalt(Ok(Some(FleetHalt {
            reason: "maintenance".into(),
            since: None,
        })));
        let err = plan_dispatch_with_quota_and_grants(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut full_capacity,
            &mut || chain.to_vec(),
            &halted,
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
            &|| None,
            &|| view.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::FleetHaltActive { .. }));

        // With grants absent (the fail-open fallback when grant-state.json is
        // unreadable), ordinary caps still refuse a full fleet and a roomy
        // fleet proceeds on seat-a without bypassing seat-b's roles_allowed.
        let err = plan_dispatch_with_quota_and_grants(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut full_capacity,
            &mut || chain.to_vec(),
            &FakeHalt(Ok(None)),
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
            &|| None,
            &|| GrantCapacityView::default(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::FleetCapExceeded { .. }));
        let mut roomy_capacity = || FleetCapacityInputs {
            max_concurrent: 4,
            fleet_open: 0,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![],
            occupied: OccupiedList::default(),
            batch_count: 1,
        };
        let ordinary_sel = plan_dispatch_with_quota_and_grants(
            &req,
            &routing,
            &accounts,
            &budget,
            &mut roomy_capacity,
            &mut || chain.to_vec(),
            &FakeHalt(Ok(None)),
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
            &|| None,
            &|| GrantCapacityView::default(),
        )
        .unwrap();
        assert_eq!(ordinary_sel.seat.name, "seat-a");

        // If seat-b is draining (below quota floor), grant does NOT override
        // seat safety and does NOT fall back to non-granted seat-a.
        seat_b.quota_primary_percent = Some(5.0);
        seat_a.quota_primary_percent = Some(90.0);
        let draining_chain = [seat_a, seat_b];
        let mut draining_req = req.clone();
        draining_req.chain = &draining_chain;
        let err = plan_dispatch_with_quota_and_grants(
            &draining_req,
            &routing,
            &accounts,
            &budget,
            &mut full_capacity,
            &mut || draining_chain.to_vec(),
            &FakeHalt(Ok(None)),
            &AlwaysOpenBreaker,
            &mut sleeper,
            Instant::now(),
            &|| None,
            &|| view.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::ChainExhausted(_)));
    }

    // --- Card 20261207-b-540d0a: single-seat projects -----------------------

    #[test]
    fn an_unpinned_project_is_unpinned_for_every_role() {
        for role in ["builder", "critic", "nexus"] {
            assert_eq!(
                resolve_seat_pin("demo", None, "codex", false, role, "critic", &[]).unwrap(),
                SeatPin::Unpinned
            );
        }
    }

    #[test]
    fn a_pinned_project_pins_every_role_and_flags_a_same_vendor_critic() {
        for role in ["builder", "scout", "nexus", "seer"] {
            let pin = resolve_seat_pin("demo", Some("seat-a"), "codex", false, role, "critic", &[])
                .unwrap();
            assert_eq!(pin.pinned_seat(), Some("seat-a"), "{role}");
            assert!(!pin.single_vendor_review(), "{role}");
        }
        let critic = resolve_seat_pin(
            "demo",
            Some("seat-a"),
            "codex",
            false,
            "critic",
            "critic",
            &["codex".to_string()],
        )
        .unwrap();
        assert_eq!(critic.pinned_seat(), Some("seat-a"));
        assert!(critic.single_vendor_review());
    }

    #[test]
    fn only_a_borrowing_critic_excluding_the_pinned_vendor_leaves_the_pin() {
        let excluded = ["codex".to_string()];
        let borrowed = resolve_seat_pin(
            "demo",
            Some("seat-a"),
            "codex",
            true,
            "critic",
            "critic",
            &excluded,
        )
        .unwrap();
        assert_eq!(
            borrowed,
            SeatPin::BorrowedCritic {
                seat: "seat-a".into()
            }
        );
        assert_eq!(borrowed.pinned_seat(), None);
        // borrow_critic without the exclusion still reviews on the pin.
        let same_seat = resolve_seat_pin(
            "demo",
            Some("seat-a"),
            "codex",
            true,
            "critic",
            "critic",
            &[],
        )
        .unwrap();
        assert!(same_seat.single_vendor_review());
        // A non-Critic role may never exclude its only seat.
        let err = resolve_seat_pin(
            "demo",
            Some("seat-a"),
            "codex",
            true,
            "builder",
            "critic",
            &excluded,
        )
        .unwrap_err();
        assert!(matches!(err, DispatchError::SeatPinExcluded { .. }));
        assert!(err.to_string().contains("seat-a"), "{err}");
    }

    #[test]
    fn seat_limit_is_the_lower_of_state_cap_and_seat_ceiling() {
        assert_eq!(seat_limit(None, None), None);
        assert_eq!(seat_limit(Some(3), None), Some(3));
        assert_eq!(seat_limit(None, Some(4)), Some(4));
        assert_eq!(seat_limit(Some(6), Some(4)), Some(4));
        assert_eq!(seat_limit(Some(2), Some(4)), Some(2));
    }

    #[test]
    fn a_full_project_seat_cap_binds_even_with_global_headroom() {
        // Project cap 1 with 1 lane open: full, though the seat has room.
        assert_eq!(
            bind_project_seat_cap(Some(4), Some(1), Some(1), 1),
            (Some(1), Some(1))
        );
        // Project cap with room: the fleet-wide pair decides.
        assert_eq!(
            bind_project_seat_cap(Some(4), Some(3), Some(2), 0),
            (Some(4), Some(3))
        );
        assert_eq!(
            bind_project_seat_cap(Some(4), Some(4), Some(2), 0),
            (Some(4), Some(4))
        );
        // No project cap: unchanged, including an unknown count.
        assert_eq!(
            bind_project_seat_cap(Some(4), None, None, 9),
            (Some(4), None)
        );
        // Uncapped seat, capped project.
        assert_eq!(
            bind_project_seat_cap(None, None, Some(2), 2),
            (Some(2), Some(2))
        );
        assert_eq!(bind_project_seat_cap(None, None, Some(2), 1), (None, None));
    }

    fn fleet_at_max() -> FleetCapacityInputs {
        FleetCapacityInputs {
            max_concurrent: 2,
            fleet_open: 2,
            project_open: 0,
            project_min_slots: 0,
            project_max_slots: None,
            other_floor_gaps: vec![("other".into(), 2)],
            occupied: OccupiedList::default(),
            batch_count: 1,
        }
    }

    #[test]
    fn an_own_queue_dispatch_ignores_a_full_fleet() {
        let fleet = fleet_at_max();
        assert!(matches!(
            check_fleet_capacity(&fleet),
            Err(DispatchError::FleetCapExceeded { .. })
        ));
        let own = own_queue_capacity_inputs(&fleet, 1, 2);
        assert!(check_fleet_capacity(&own).is_ok());
    }

    #[test]
    fn an_own_queue_at_max_lanes_refuses_naming_its_own_queue() {
        let own = own_queue_capacity_inputs(&fleet_at_max(), 2, 2);
        let err = own_queue_error(check_fleet_capacity(&own).unwrap_err(), "demo");
        assert!(
            matches!(
                err,
                DispatchError::OwnQueueFull {
                    open: 2,
                    max_lanes: 2,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.to_string().starts_with("own queue demo 2/2"), "{err}");
        assert!(!err.to_string().contains("max_concurrent"), "{err}");
    }

    #[test]
    fn an_own_queue_does_not_count_other_projects_grants() {
        let view = GrantCapacityView {
            own_queue: false,
            other_project_remaining: 5,
            other_project_reserved: [("other".to_string(), 5)].into_iter().collect(),
            matching_grants: Vec::new(),
        };
        let own = own_queue_capacity_inputs(&fleet_at_max(), 0, 2);
        assert!(check_fleet_capacity_with_grants(&own, &view).is_err());
        assert!(check_fleet_capacity_with_grants(&own, &own_queue_grant_view(&view)).unwrap());
    }
    #[test]
    fn matching_grant_never_bypasses_own_queue_max_lanes() {
        let state = grant_state_with(vec![active_grant(
            "own-grant",
            "demo",
            2,
            100,
            Some("seat-a"),
            Some("scout"),
        )]);
        let view = own_queue_grant_view(&grant_capacity_view(&state, "demo", "scout", 50));
        let full = own_queue_capacity_inputs(&fleet_at_max(), 2, 2);
        assert!(check_fleet_capacity_with_grants(&full, &view).is_err());
        for role_bypass in [false, true] {
            assert!(
                evaluate_final_admission_with_grants(&full, &view, "seat-a", role_bypass).is_err()
            );
        }
        let room = own_queue_capacity_inputs(&fleet_at_max(), 1, 2);
        assert_eq!(
            evaluate_final_admission_with_grants(&room, &view, "seat-a", false).unwrap(),
            GrantCapacityDecision::Ordinary
        );
        assert!(matches!(
            evaluate_final_admission_with_grants(&room, &view, "seat-a", true).unwrap(),
            GrantCapacityDecision::Granted {
                bypassed_capacity: false,
                ..
            }
        ));
    }
}
