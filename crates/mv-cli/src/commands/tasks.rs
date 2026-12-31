//! `tasks [projects...] [--task ID] [--status S] ...`: task status listing,
//! plus `--supersede`/`--acknowledge` outcome-record correction and
//! `--reconcile`/`--close-stranded`/`--reclaimable`'s own write legs.
//!
//! `--supersede`/`--acknowledge` are ported to `mv_state::tasks`
//! (`outcome_targets`/`append_supersede_if_absent`/
//! `append_acknowledge_if_absent`, mirroring `accounts._outcome_targets`/
//! `append_supersede_if_absent`/`append_acknowledge_if_absent`): a dry run
//! by default, with `--yes` required to actually write.
//! `--close-stranded`/`--reclaimable` are the same shape, ported to
//! [`mv_state::tasks::close_stranded`]/[`mv_state::tasks::reclaimable_panes`]
//! (mirroring `tasks.close_stranded`/`runner.reclaimable_panes` — Part A of
//! `multiverse/tasks.py`'s stranded-task machinery). Part B runs through
//! [`mv_state::tasks::sweep_project_with_tasks`]: auto-supersede first,
//! then lease-expire the remaining AWAITING tasks. Auto-supersede itself
//! has no elapsed-time gate, matching Python's `converge_stale`.
//!
//! The read-only listing below reconstructs each task's history straight
//! from `routing.log` (`dispatch`/`started`/`result` events) plus the task
//! directory's own `status` file, classifying every task as `recorded` (a
//! `result` event closes the loop — shown with `#<line>`, the routing-log
//! line that recorded it), `unrecorded` (the status file reached a
//! terminal value but no `result` event was ever logged for it — a
//! dispatcher that died or raced ahead of the agent), `running` (a
//! `started` pane is working or has no reported state), `stalled` (a live
//! pane explicitly not working), or `awaiting` (nothing terminal and no
//! live pane either — uncertain, not dead). This mirrors `cmd_tasks`
//! (`cli.py:7112`, spec-cli.md). The task/role/account/state widths are
//! minimum widths, with explicit spaces between fields. Keeping the
//! separators separate from padding preserves readability when a task,
//! role or account exceeds its column's width. Worker table widths
//! are independent of these task-listing fields.
//!
//! Pane liveness goes through [`AgentPanes::list_checked`]: `None` is a
//! failed probe (unfinished tasks stay RUNNING) and `Some` (possibly
//! empty) is a confirmed listing. Writes — auto-reconcile, `--reconcile`,
//! `--reclaimable --yes`, blocking-prompt trips, hub seat-out sync — stay
//! in this command and in [`mv_state::tasks::reconcile_project`]. Classification
//! reuses the listing snapshot; reclamation still requires a fresh idle/done
//! observation with the exact dispatched name before a pane can close.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_board::layout::sanitize_field;
use mv_config::roles::Role;
use mv_engine::breaker::{self, BreakerKind};
use mv_engine::limits;
use mv_engine::mv_herdr::envelope::AgentState;
use mv_engine::runner::naming;
use mv_state::activity::{self, ProjectLog as ActivityLog};
use mv_state::index::{records as index_records, Selector};
use mv_state::tasks::{
    is_failed_start, read_writer_status_verbose, tasks_reconcile_skip, AgentPanes, HerdrAgents,
    LaneProbeCache, LiveAgentStatus, ReconcileRequest, StatusRead, SweepTask, TaskRef, TaskStatus,
    TasksReconcileSkip,
};
use time::OffsetDateTime;

use crate::exit::{Failure, UNKNOWN};

use super::current_project_root;
use super::dispatch::ReclaimShellCheck;
use super::doctor::{project_path, state_dir_from_config};

const DASH: &str = "\u{2014}";
const ID_WIDTH: usize = 26;
const ROLE_WIDTH: usize = 10;
const ACCOUNT_WIDTH: usize = 10;
const STATE_WIDTH: usize = 11;

/// Everything this reader keeps from one task's `routing.log` history.
/// `role`/`account` come from the most recent `dispatch` record (ported
/// from the old `latest_dispatch` helper this replaces); `started_pane`,
/// `pane_event_pane`, and `result_status`/`result_line` are `None` until
/// their event is seen, exactly like a task that never got that far.
#[derive(Debug, Default, Clone)]
struct TaskEvents {
    role: String,
    account: String,
    agent: String,
    branch: String,
    launch_id: Option<String>,
    dispatched_at: Option<OffsetDateTime>,
    started_at: Option<OffsetDateTime>,
    started_pane: Option<String>,
    /// `event=pane`'s own `pane=` field — written the instant the pane
    /// exists, before `started_pane` (`record_pane`, Scout 67a619 finding
    /// 1). The only pane this reader has for a task killed between pane
    /// creation and `agent start` (card `20261118-b-c328a3` M2) — see
    /// [`TaskEvents::effective_pane`]'s fallback.
    pane_event_pane: Option<String>,
    result_status: Option<String>,
    /// 1-indexed line in `routing.log`, shown as `#<N>` next to a
    /// `recorded` task so a human can jump straight to the record. Stale
    /// convergence retains the prior ordinal (or None) until the next read.
    result_line: Option<usize>,
    /// Whether the outcome above is a failed-to-start one, which a later
    /// `started` clears ([`is_failed_start`]).
    failed_start: bool,
    corrected: bool,
    acknowledged: Vec<usize>,
    /// The `rule=` of every `event=limit` recorded since this task's current
    /// pane started: banners a listing has already reported once.
    limit_rules: Vec<String>,
    /// Whether a later task was started in [`TaskEvents::effective_pane`]:
    /// the pane id is that task's now.
    pane_reused: bool,
}

impl TaskEvents {
    /// The pane to treat as "where this task is running": `started_pane`
    /// when `agent start` recorded one, else the earlier, durable
    /// `event=pane` line — the only pane recorded for a task killed
    /// between pane creation and `agent start` (card `20261118-b-c328a3`
    /// M2). Every direct `started_pane` read in this module that means
    /// "the task's live pane" goes through this one helper instead, so
    /// the fallback cannot drift between call sites again (card
    /// `20261118-b-9226e1`).
    fn effective_pane(&self) -> Option<&str> {
        self.started_pane
            .as_deref()
            .or(self.pane_event_pane.as_deref())
    }

    /// The agent `live` lists in this task's pane, unless it is somebody
    /// else's by now. The same rule as [`mv_state::tasks::SweepTask::own_agent`].
    fn own_agent<'a>(&self, live: &'a [LiveAgentStatus]) -> Option<&'a LiveAgentStatus> {
        let pane = self.effective_pane().filter(|_| !self.pane_reused)?;
        live.iter()
            .find(|agent| agent.pane_id == pane)
            .filter(|agent| {
                mv_state::tasks::may_be_same_agent(&self.agent, agent.name.as_deref().unwrap_or(""))
            })
    }
}

/// One pass over `routing.log`'s task-lifecycle events
/// (`dispatch`/`started`/`result`/`supersede`, everything
/// `index::Selector::Tasks` already parses), keyed by task id, plus the
/// order each task id was first seen in — the routing log's own dispatch
/// order, which `build_rows` lists in rather than alphabetically (card
/// `20261102-b-a5782d`). A missing or unreadable log is simply "no
/// history for any task", the same fail-open posture the rest of this
/// read-only command takes.
///
/// A `dispatch` event resets every field for its task id, same as
/// `mv_state::tasks::task_events`'s own fold (added porting reconcile,
/// card `20261102-b-fde23e`/`20261102-b-1b2d80`) and Python's `read_log`:
/// a fix round that reuses a task id must not inherit an earlier round's
/// pane or outcome. A `supersede` event overwrites `result_status` and
/// `result_line` the same way a later `result` would (card
/// `20261102-b-28afef`), mirroring `mv_state::tasks::task_events`'s own
/// `supersede` arm — a closer's corrected outcome record must win over
/// the pre-correction one this reader would otherwise keep showing. This
/// reader keeps its own fold rather than reusing that one directly — its
/// `TaskEvents` carries `account` and a display `result_line` ordinal
/// that function's own `SweepTask` has no use for, and duplicating the
/// few lines of fold logic here costs less than reshaping either shape
/// to fit the other.
fn gather_task_events(root: &Path) -> (HashMap<String, TaskEvents>, Vec<String>) {
    #[cfg(test)]
    GATHER_TASK_EVENTS_COUNT.with(|count| count.set(count.get() + 1));
    let mut by_task: HashMap<String, TaskEvents> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    // The task that was started last in each pane.
    let mut pane_owner: HashMap<String, String> = HashMap::new();
    let Ok(log_path) = mv_state::log::routing_log_path_for_root(root) else {
        return (by_task, order);
    };
    let Ok(records) = index_records(&log_path, Selector::Tasks) else {
        return (by_task, order);
    };
    for record in &records {
        let Ok(parsed) = record.parse() else {
            continue;
        };
        let Some(task_id) = parsed.fields.get("task").cloned() else {
            continue;
        };
        if !by_task.contains_key(&task_id) {
            order.push(task_id.clone());
        }
        if matches!(parsed.event(), "pane" | "started") {
            if let Some(pane) = parsed.fields.get("pane") {
                pane_owner.insert(pane.clone(), task_id.clone());
            }
        }
        match parsed.event() {
            "dispatch" => {
                by_task.insert(
                    task_id,
                    TaskEvents {
                        role: parsed.fields.get("role").cloned().unwrap_or_default(),
                        account: parsed.fields.get("account").cloned().unwrap_or_default(),
                        agent: parsed.fields.get("agent").cloned().unwrap_or_default(),
                        branch: parsed.fields.get("branch").cloned().unwrap_or_default(),
                        launch_id: parsed.fields.get("launch_id").cloned(),
                        dispatched_at: mv_core::time::parse_flexible(&parsed.when).ok(),
                        started_at: None,
                        started_pane: None,
                        pane_event_pane: None,
                        result_status: None,
                        result_line: None,
                        failed_start: false,
                        corrected: false,
                        acknowledged: Vec::new(),
                        limit_rules: Vec::new(),
                        pane_reused: false,
                    },
                );
            }
            "pane" => {
                let entry = by_task.entry(task_id).or_default();
                entry.pane_event_pane = parsed.fields.get("pane").cloned();
                entry.limit_rules.clear();
            }
            "started" => {
                let entry = by_task.entry(task_id).or_default();
                entry.started_pane = parsed.fields.get("pane").cloned();
                entry.started_at = mv_core::time::parse_flexible(&parsed.when).ok();
                entry.limit_rules.clear();
                if std::mem::take(&mut entry.failed_start) {
                    entry.result_status = None;
                    entry.result_line = None;
                }
            }
            "limit" => {
                if let Some(rule) = parsed.fields.get("rule") {
                    let entry = by_task.entry(task_id).or_default();
                    entry.limit_rules.push(rule.clone());
                }
            }
            "result" => {
                let entry = by_task.entry(task_id).or_default();
                entry.result_status = parsed.fields.get("status").cloned();
                entry.result_line = Some(record.entry.ordinal as usize + 1);
                entry.failed_start = is_failed_start(&parsed);
            }
            "supersede" => {
                let entry = by_task.entry(task_id).or_default();
                entry.result_status = parsed.fields.get("status").cloned();
                entry.result_line = Some(record.entry.ordinal as usize + 1);
                entry.failed_start = false;
                entry.corrected = true;
            }
            "acknowledged" => {
                if let Some(line) = parsed
                    .fields
                    .get("acknowledges")
                    .and_then(|line| line.parse().ok())
                {
                    by_task.entry(task_id).or_default().acknowledged.push(line);
                }
            }
            _ => {}
        }
    }
    for (task_id, events) in &mut by_task {
        events.pane_reused = events
            .effective_pane()
            .and_then(|pane| pane_owner.get(pane))
            .is_some_and(|owner| owner != task_id);
    }
    (by_task, order)
}

#[cfg(test)]
thread_local! {
    static GATHER_TASK_EVENTS_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static AGY_BUSY_FOLD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LAST_LIST_STATES: std::cell::RefCell<Vec<(String, &'static str)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A raw `routing.log` `role=` value, translated to its current display
/// name — mirroring `commands::board_data::display_role`'s own translation
/// of the same on-disk shape for the board's own cards (card
/// `20261109-b-2a3755`). A legacy on-disk key (`fixer`, `librarian`,
/// `orchestrator`, …) renders as its current config key; anything else
/// (an already-current key, or a string that is neither) round-trips
/// unchanged. `routing.log` itself is never touched — only what this
/// reader prints.
fn display_role(raw: &str) -> String {
    match mv_config::roles::Role::from_any_config_key(raw) {
        Ok(role) => role.config_key().to_string(),
        Err(_) => raw.to_string(),
    }
}

/// One rendered row, already resolved to display text.
struct Row {
    task_id: String,
    role: String,
    account: String,
    state: &'static str,
    suffix: String,
    flagged: bool,
    note: Option<String>,
}

fn display_row(row: &Row) -> (String, Option<String>) {
    let marker = if row.flagged { "  * " } else { "    " };
    let line = format!(
        "{marker}{:ID_WIDTH$} {:ROLE_WIDTH$} {:ACCOUNT_WIDTH$} {:STATE_WIDTH$} {}",
        sanitize_field(&row.task_id),
        sanitize_field(&row.role),
        sanitize_field(&row.account),
        sanitize_field(row.state),
        sanitize_field(&row.suffix),
    );
    let note = row
        .note
        .as_deref()
        .map(|note| format!("      {}", sanitize_field(note)));
    (line, note)
}

/// Classify one task from its `routing.log` history, status file, and the
/// fleet's current live panes. Mirrors `cmd_tasks`'s four outcomes: a
/// `result` event closes the loop (`recorded`); a terminal status file
/// with no matching `result` event is `unrecorded` (flagged); a live pane
/// with nothing terminal yet is `running` while working or unclassified,
/// and `stalled` (flagged) when explicitly not working; anything else is
/// `awaiting` (flagged) — uncertain, not dead, because the result (if
/// any) is sitting unread in a pane this reader never had a way to check.
///
/// A fifth outcome, `garbled` (flagged), always wins over `running`/
/// `stalled`/`awaiting`: a status file holding a token outside
/// `done`/`blocked`/`failed` is never shown as merely running, no matter
/// what the live pane reports — card `20261117-b-437eeb`. `--close-stranded`
/// can record a terminal outcome for it (see `is_garbled_status_candidate`
/// in `mv_state::tasks`).
///
/// `skip` is [`tasks_reconcile_skip`]'s answer for this task — the very
/// function `tasks --reconcile`'s own write leg gates on — so an
/// `unrecorded` note names the reason that leg will skip it, and says
/// "`--reconcile` records it" only when `skip` is `None`. The gate never
/// waits on a gone pane, only a `Working` one, so "until the pane
/// settles" was wrong for every gone pane (card `20261219-b-c5c71a`).
fn classify(
    events: Option<&TaskEvents>,
    file_status: Option<TaskStatus>,
    unrecognized_status: Option<&str>,
    skip: Option<&TasksReconcileSkip>,
    live: Option<&[LiveAgentStatus]>,
) -> (&'static str, String, bool, Option<String>) {
    if let Some(events) = events {
        if let Some(status) = &events.result_status {
            // A correction answers a wrong record, but one that says
            // `blocked` still waits for its Nexus, as on the board.
            let flagged = status != "done"
                && (!events.corrected || status == "blocked")
                && !events
                    .result_line
                    .is_some_and(|line| events.acknowledged.contains(&line));
            let suffix = match events.result_line {
                Some(line) => format!("{status} #{line}"),
                None => status.clone(),
            };
            return ("recorded", suffix, flagged, None);
        }
    }
    if let Some(raw) = unrecognized_status {
        let token = mv_board::layout::truncate(raw, 80);
        let note = format!(
            "status file holds an unrecognized value ('{token}'): neither empty (still running) \
             nor one of done/blocked/failed — needs a look, not an assumption either way. \
             `--close-stranded` can record a terminal outcome for it."
        );
        return ("garbled", DASH.to_string(), true, Some(note));
    }
    // A kill between pane creation and `agent start` leaves only
    // `event=pane` (`started_pane` is `None`), but Herdr still lists
    // that pane live under the dispatched agent — falling back to it
    // here is what keeps that crash window classifying running/stalled
    // instead of a lying "awaiting" (card `20261118-b-c328a3` M2).
    let started_pane = events.and_then(TaskEvents::effective_pane);
    let own_agent = events
        .zip(live)
        .and_then(|(events, live)| events.own_agent(live));
    let pane_is_live = own_agent.is_some();

    if let Some(status) = file_status {
        let status = status.as_str();
        let working = own_agent.is_some_and(|agent| agent.status == Some(AgentState::Working));
        let note = if working || skip == Some(&TasksReconcileSkip::PaneWorking) {
            format!("status file says '{status}', but pane is still working: a live fix round, \
                     not a lingering finish — `--reconcile` leaves it alone until the pane settles.")
        } else if let Some(TasksReconcileSkip::DirtyLane(detail)) = skip {
            format!(
                "status file says '{status}', but its lane has uncommitted changes ({detail}) — \
                 `--reconcile` will not record a '{status}' its tree disagrees with. Commit or \
                 remove them, then `--reconcile`."
            )
        } else if let Some(TasksReconcileSkip::UnreadableLane(detail)) = skip {
            format!(
                "status file says '{status}', but its lane could not be read ({detail}) — \
                 `--reconcile` leaves it unrecorded until git can. Run `git status` in the lane \
                 to see why, then `--reconcile`."
            )
        } else if let Some(skip) = skip {
            // `Recorded`/`NoStatus`: this listing's own fold read the task
            // as unrecorded with a terminal status, but the write leg's
            // did not. Say so rather than promise a write it will skip.
            let why = match skip {
                TasksReconcileSkip::Recorded => "it already reads an outcome as recorded",
                _ => "it reads no current status file for this run",
            };
            format!(
                "status file says '{status}', but `--reconcile` skips it: {why}. Needs a human \
                 look at `routing.log` and the status file."
            )
        } else if started_pane.is_some() && live.is_some() && !pane_is_live {
            format!(
                "status file says '{status}' and its pane is gone (pane gone, status {status}) — \
                 `--reconcile` records it."
            )
        } else {
            format!("finished as '{status}' after its dispatch gave up. `--reconcile` records it.")
        };
        return ("unrecorded", status.to_string(), true, Some(note));
    }

    // A failed `agent list` is not "nothing live": unfinished work stays
    // RUNNING until we can actually ask. Confirmed-empty (`Some(&[])`) is
    // the only listing that may promote a no-status task to AWAITING.
    if live.is_none() {
        return ("running", DASH.to_string(), true, None);
    }

    if pane_is_live {
        let status = own_agent.and_then(|agent| agent.status);
        if let Some(status) = status.filter(|status| *status != AgentState::Working) {
            let pane = started_pane.expect("live pane has a recorded id");
            let note = format!(
                "live in pane '{pane}' but agent is live but not working ({}): not dead and \
                 not still spending — go look at the pane.",
                status.as_str()
            );
            return ("stalled", DASH.to_string(), true, Some(note));
        }
        return ("running", DASH.to_string(), true, None);
    }
    let pane_is_listed = live.is_some_and(|agents| {
        started_pane.is_some_and(|pane| agents.iter().any(|agent| agent.pane_id == pane))
    });
    let note = if pane_is_listed {
        "no status file and its pane id is another agent's now: uncertain, not dead. Its own \
         pane is gone; that agent's pane does not hold the result."
            .to_string()
    } else if started_pane.is_some() {
        "no status file and recorded pane is not among live panes: uncertain, not dead. The \
         result, if any, is in its pane."
            .to_string()
    } else {
        "no status file and no agent recorded for this dispatch: uncertain, not dead. The \
         result, if any, is in its pane."
            .to_string()
    };
    ("awaiting", DASH.to_string(), true, Some(note))
}

/// Resolve the single project `--supersede`/`--acknowledge` corrects a
/// record in: an explicitly named project (refusing more than one, same as
/// `cmd_tasks`), else the cwd-inferred project, else a refusal naming
/// `flag` rather than silently spanning the fleet (`cli.py:7206-7267`).
fn resolve_single_project(args: &ArgMatches, flag: &str, verb: &str) -> Result<PathBuf, Failure> {
    let explicit: Vec<String> = args
        .get_many::<String>("projects")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    if !explicit.is_empty() {
        if explicit.len() != 1 {
            return Err(Failure::Config(format!(
                "{flag} {verb} one project; name exactly one (got {}: {}).",
                explicit.len(),
                sanitize_field(&explicit.join(", "))
            )));
        }
        let config = super::load_config(args)?;
        return super::project_root_by_name(&config, &explicit[0]);
    }
    super::current_project(args)
        .map(|(_, root)| root)
        .map_err(|_| {
            Failure::Config(format!(
                "no project named, and cwd is outside every configured project: refusing to \
             {flag} across the whole fleet silently. Name the project, or run this from \
             inside one."
            ))
        })
}

/// `"  - line {ordinal} ({when})"` per known outcome line, newest first, or
/// the Python-matching placeholder when there are none
/// (`accounts.UnknownSupersedeTargetError`/`UnknownAcknowledgeTargetError`).
fn known_lines(when_by_ordinal: &std::collections::BTreeMap<u64, String>) -> String {
    if when_by_ordinal.is_empty() {
        return "  (no outcome records at all)".to_string();
    }
    when_by_ordinal
        .iter()
        .map(|(ordinal, when)| format!("  - line {ordinal} ({})", sanitize_field(when)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `repr()`-shaped quoting for the `--supersede` dry-run preview line,
/// also used by backlog cwd-scope diagnostics, matching Python for a
/// plain, printable reason.
pub(super) fn python_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    sanitize_field(&out)
}

/// Mirrors `mv_state::tasks`'s own injection guard at the flag boundary, so
/// a bad `--supersede`/`--status`/`--state`/`--acknowledge` value is
/// refused with a usage exit code before `supersede`/`acknowledge` ever
/// reaches the state layer — never relying on that layer's own refusal
/// alone to be the only thing standing between a bad flag and a corrupted
/// routing-log line (card `20261116-b-5f49bd`).
fn invalid_log_field(flag: &str, value: &str) -> Option<String> {
    if value.contains(['\t', '\r', '\n', '=']) {
        return Some(format!(
            "{flag}: must not contain a tab, carriage return, line feed, or '=' — any of those \
             could smuggle an extra field into the tab-separated routing-log line (got {value:?})"
        ));
    }
    if value.starts_with(' ') || value.ends_with(' ') {
        return Some(format!(
            "{flag}: must not have a leading or trailing space (got {value:?})"
        ));
    }
    None
}

fn read_only_mode(args: &ArgMatches) -> bool {
    args.get_flag("read-only") || std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1")
}

/// `tasks --supersede TASK --supersedes N --status S --state TEXT --reason
/// TEXT [--revisions N] [--yes]`: correct one wrong outcome record
/// (`_cmd_tasks_supersede`, `cli.py:7782`).
fn supersede(args: &ArgMatches) -> Result<(), Failure> {
    let task = args
        .get_one::<String>("supersede")
        .expect("checked by caller")
        .clone();
    let (Some(&supersedes), Some(status), Some(state)) = (
        args.get_one::<i64>("supersedes"),
        args.get_one::<String>("status"),
        args.get_one::<String>("state"),
    ) else {
        return Err(Failure::Config(
            "--supersede requires --supersedes, --status and --state.".into(),
        ));
    };
    let status = status.clone();
    let state = state.clone();
    let reason = args
        .get_one::<String>("reason")
        .cloned()
        .unwrap_or_default();
    let revisions = *args.get_one::<i64>("revisions").unwrap_or(&0);
    let yes = args.get_flag("yes");

    for (flag, value) in [
        ("--supersede", task.as_str()),
        ("--status", status.as_str()),
        ("--state", state.as_str()),
    ] {
        if let Some(message) = invalid_log_field(flag, value) {
            eprintln!("tasks: {message}", message = sanitize_field(&message));
            return Err(Failure::Reported(UNKNOWN));
        }
    }

    if reason.is_empty() {
        return Err(Failure::Operation(format!(
            "refusing to supersede {task}@line {supersedes} with no reason: a correction with \
             no evidence is the same unsupported assertion this mechanism exists to fix",
            task = sanitize_field(&task)
        )));
    }
    let root = resolve_single_project(args, "--supersede", "corrects one record in")?;
    let targets = mv_state::tasks::outcome_targets(&root, &task)
        .map_err(|error| Failure::Operation(error.to_string()))?;
    let supersedes_ord = u64::try_from(supersedes)
        .ok()
        .filter(|ord| targets.targetable.contains(ord));
    let Some(supersedes_ord) = supersedes_ord else {
        return Err(Failure::Operation(format!(
            "{task} has no outcome record at line {supersedes} to supersede.\nknown outcome \
             record lines for {task}:\n{}",
            known_lines(&targets.when_by_ordinal),
            task = sanitize_field(&task)
        )));
    };
    let attempted = (status.clone(), state.clone());
    if let Some(existing) = targets.applied.get(&supersedes_ord) {
        if existing == &attempted {
            println!(
                "{task}@line {supersedes_ord}: already superseded with status={} state={} — \
                 nothing to write.",
                sanitize_field(&existing.0),
                sanitize_field(&existing.1),
                task = sanitize_field(&task)
            );
            return Ok(());
        }
        let when = targets
            .when_by_ordinal
            .get(&supersedes_ord)
            .cloned()
            .unwrap_or_default();
        return Err(Failure::Operation(format!(
            "{task}@line {supersedes_ord} ({when}) was already superseded with \
             status={} state={}; refusing to also record status={} state={} for the same \
             target — supersede the corrector instead, not the same target twice",
            sanitize_field(&existing.0),
            sanitize_field(&existing.1),
            sanitize_field(&attempted.0),
            sanitize_field(&attempted.1),
            task = sanitize_field(&task),
            when = sanitize_field(&when)
        )));
    }

    let (current_status, current_state) =
        mv_state::tasks::current_outcome_fields(&root, supersedes_ord);
    let when = targets
        .when_by_ordinal
        .get(&supersedes_ord)
        .cloned()
        .unwrap_or_default();
    println!("{task}@line {supersedes_ord}", task = sanitize_field(&task));
    println!(
        "  current:  when={when} status={current_status} state={current_state}",
        when = sanitize_field(&when),
        current_status = sanitize_field(&current_status),
        current_state = sanitize_field(&current_state)
    );
    println!(
        "  proposed: status={status} state={state} reason={} revisions={revisions}",
        python_repr(&reason),
        status = sanitize_field(&status),
        state = sanitize_field(&state)
    );

    if !yes || read_only_mode(args) {
        println!("  dry run: nothing was written. Add --yes to record this correction.");
        return Ok(());
    }

    let appended = mv_state::tasks::append_supersede_if_absent(
        &root,
        &task,
        supersedes_ord,
        &status,
        &state,
        &reason,
        revisions,
        None,
    )
    .map_err(|e| Failure::Operation(sanitize_field(&e.to_string())))?;
    if appended {
        println!(
            "  recorded the correction for {task}@line {supersedes_ord}.",
            task = sanitize_field(&task)
        );
    } else {
        println!(
            "  already recorded; nothing written for {task}@line {supersedes_ord}.",
            task = sanitize_field(&task)
        );
    }
    // Card 20261122-b-40cb46: a correction to `done` also brings the lane's
    // own status file into line with the routing log, when the worktree
    // the task ran in (its own, or the one a `dispatch --into` round
    // adopted) still exists — so nothing that still reads that file sees
    // the pre-correction verdict. Idempotent, so a repeat of an
    // already-recorded correction repairs a file a hand edit left behind.
    if status == "done" {
        match mv_state::worktrees::rewrite_lane_status(&root, &task, &status) {
            Ok(Some(path)) => println!(
                "  rewrote {} to done.",
                sanitize_field(&path.display().to_string())
            ),
            Ok(None) => {}
            Err(error) => {
                return Err(Failure::Operation(format!(
                    "recorded the correction for {task}@line {supersedes_ord}, but could not \
                     rewrite its lane status file: {error}",
                    task = sanitize_field(&task),
                    error = sanitize_field(&error.to_string())
                )))
            }
        }
    }
    Ok(())
}

/// `tasks --acknowledge TASK --acknowledges N [--yes]`: mark one outcome
/// record reviewed, never touching its verdict
/// (`_cmd_tasks_acknowledge`, `cli.py:7901`).
fn acknowledge(args: &ArgMatches) -> Result<(), Failure> {
    let task = args
        .get_one::<String>("acknowledge")
        .expect("checked by caller")
        .clone();
    let Some(&acknowledges) = args.get_one::<i64>("acknowledges") else {
        return Err(Failure::Config(
            "--acknowledge requires --acknowledges.".into(),
        ));
    };
    let yes = args.get_flag("yes");

    if let Some(message) = invalid_log_field("--acknowledge", &task) {
        eprintln!("tasks: {message}", message = sanitize_field(&message));
        return Err(Failure::Reported(UNKNOWN));
    }

    let root = resolve_single_project(args, "--acknowledge", "marks one record in")?;
    let targets = mv_state::tasks::outcome_targets(&root, &task)
        .map_err(|error| Failure::Operation(error.to_string()))?;
    let acknowledges_ord = u64::try_from(acknowledges)
        .ok()
        .filter(|ord| targets.targetable.contains(ord));
    let Some(acknowledges_ord) = acknowledges_ord else {
        return Err(Failure::Operation(format!(
            "{task} has no outcome record at line {acknowledges} to acknowledge.\nknown \
             outcome record lines for {task}:\n{}",
            known_lines(&targets.when_by_ordinal),
            task = sanitize_field(&task)
        )));
    };

    let (current_status, current_state) =
        mv_state::tasks::current_outcome_fields(&root, acknowledges_ord);
    let when = targets
        .when_by_ordinal
        .get(&acknowledges_ord)
        .cloned()
        .unwrap_or_default();
    println!(
        "{task}@line {acknowledges_ord}",
        task = sanitize_field(&task)
    );
    println!(
        "  current: when={when} status={current_status} state={current_state}",
        when = sanitize_field(&when),
        current_status = sanitize_field(&current_status),
        current_state = sanitize_field(&current_state)
    );

    if !yes || read_only_mode(args) {
        println!("  dry run: nothing was written. Add --yes to record this acknowledgement.");
        return Ok(());
    }

    let appended =
        mv_state::tasks::append_acknowledge_if_absent(&root, &task, acknowledges_ord, None)
            .map_err(|e| Failure::Operation(sanitize_field(&e.to_string())))?;
    if appended {
        println!(
            "  recorded the acknowledgement for {task}@line {acknowledges_ord}.",
            task = sanitize_field(&task)
        );
    } else {
        println!(
            "  already recorded; nothing written for {task}@line {acknowledges_ord}.",
            task = sanitize_field(&task)
        );
    }
    Ok(())
}

/// The command's public entry point: delegates to [`run_with`], the real
/// body, wired to the real [`HerdrAgents`] pane source. See `run_with`'s
/// own doc comment for why the split exists.
pub fn run(args: &ArgMatches) -> Result<(), Failure> {
    let result = run_with(args, &mut HerdrAgents);
    // A fleet pass reports unreadable projects while continuing the healthy
    // projects. Its queue drain must still run before returning exit 1.
    if !matches!(result, Ok(()) | Err(Failure::Reported(1))) {
        return result;
    }
    // Card `20261220-b-0c58c5`: name an unserved registered-suite request
    // and the host-job start command. Read-only, so `--read-only` too.
    if args.get_flag("reconcile") {
        if let Ok(config) = super::load_config(args) {
            let scope = reconcile_scope(args);
            for line in super::heavy::suite_request_nudges(
                &config,
                scope.as_deref(),
                std::time::SystemTime::now(),
            ) {
                println!("{line}", line = sanitize_field(&line));
            }
        }
    }
    // Card `20261208-b-b9ced6` slice 3: a reconcile that settled a worker
    // starts the next queued dispatch into the room it freed (the drain
    // takes `dispatch.lock`, then `queue.lock`, only to reserve a picked
    // ticket's seat, never while it lists or probes). Never under `--read-only`
    // or `MULTIVERSE_READ_ONLY=1`, and never for a plain listing. An empty
    // queue is a no-op with no output. The drain is fleet-wide; only its
    // output is scoped to the projects this run reconciled (card
    // `20261219-b-fffec3`).
    if args.get_flag("reconcile") && !read_only_mode(args) {
        let override_path = args.get_one::<String>("config").map(PathBuf::from);
        if let Ok(config_path) =
            mv_config::load::resolve_config_path_from_env(override_path.as_deref())
        {
            if config_path.is_file() {
                let scope = reconcile_scope(args);
                for line in
                    super::dispatch::drain_queue_for_reconcile(&config_path, scope.as_deref())
                {
                    println!("{line}", line = sanitize_field(&line));
                }
            }
        }
    }
    result
}

/// The projects a successful `tasks --reconcile` ran for, which scope the
/// queue drain's still-queued lines: the named projects, else the project
/// cwd is inside. `None`, the whole fleet, from inside the hub (which
/// widens to every project, as [`list_hub_widened`] does) or when neither
/// resolves.
fn reconcile_scope(args: &ArgMatches) -> Option<Vec<String>> {
    let named: Vec<String> = args
        .get_many::<String>("projects")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    if !named.is_empty() {
        let config = super::load_config(args).ok()?;
        let cwd = std::env::current_dir().ok();
        let (resolved, _) = resolve_requested_projects(&config, cwd.as_deref(), &named);
        return Some(resolved.into_iter().map(|project| project.name).collect());
    }
    match super::current_project(args) {
        Ok((name, _)) if name != mv_state::activity::HUB_PROJECT_NAME => Some(vec![name]),
        _ => None,
    }
}

/// Resolves `tasks`'s requested project tokens the same way `backlog
/// list`'s own tokens resolve (`backlog::resolve_named_project`): a literal
/// `[projects.<name>]` key first, else `.`, a relative path, or an
/// absolute path resolved against `cwd` (card `20261117-b-486a55` — `tasks`
/// used to require an exact config key, with no path handling at all, so
/// `tasks .` failed with "no such project: ." even from inside a
/// configured project's own directory). Returns the resolved
/// [`mv_config::load::Project`] for every token that resolves, and every
/// token that resolves to nothing, in request order.
fn resolve_requested_projects<'a>(
    config: &mv_config::load::Config,
    cwd: Option<&Path>,
    requested: &'a [String],
) -> (Vec<mv_config::load::Project>, Vec<&'a String>) {
    let mut resolved = Vec::with_capacity(requested.len());
    let mut unknown = Vec::new();
    for name in requested {
        match super::backlog::resolve_named_project(config, cwd, name) {
            Some(project) => resolved.push(project),
            None => unknown.push(name),
        }
    }
    (resolved, unknown)
}

/// `run`'s own body, with the one live seam (`--reconcile`'s pane-liveness
/// check) injected — mirrors `sweep::run_with`'s split for the same reason:
/// a test can hand this a scripted [`AgentPanes`] instead of `HerdrAgents`,
/// so `cargo test` never spawns a real Herdr.
fn run_with(args: &ArgMatches, agents: &mut impl AgentPanes) -> Result<(), Failure> {
    if let Some(selector) = args.get_one::<String>("for-pane") {
        return inspect_pane(args, selector, agents);
    }
    if args.get_one::<String>("supersede").is_some() {
        return supersede(args);
    }
    if args.get_one::<String>("acknowledge").is_some() {
        return acknowledge(args);
    }

    let reconcile = args.get_flag("reconcile");
    if args.get_one::<String>("task").is_some() && !reconcile {
        return Err(Failure::Config(
            "--task only makes sense with --reconcile.".to_string(),
        ));
    }
    let close_stranded = args.get_flag("close-stranded");
    let reclaimable = args.get_flag("reclaimable");
    // Whether a process still uses a lane cannot be told on Windows, so nothing
    // is closed there. Said before the listing records anything.
    if cfg!(windows) && args.get_flag("yes") && !read_only_mode(args) {
        for (mode, given) in [
            ("--close-stranded", close_stranded),
            ("--reclaimable", reclaimable),
        ] {
            if given {
                return Err(Failure::Operation(format!(
                    "tasks {mode} --yes is not supported on Windows yet"
                )));
            }
        }
    }

    let named: Vec<String> = args
        .get_many::<String>("projects")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();

    if !named.is_empty() {
        let config = super::load_config(args)?;
        let cwd = std::env::current_dir().ok();
        let (resolved, unknown) = resolve_requested_projects(&config, cwd.as_deref(), &named);
        if !unknown.is_empty() {
            if let Some(err) = super::renamed_projects_error(&config, &unknown) {
                return Err(err);
            }
            let mut known: Vec<&str> = config.projects.keys().map(String::as_str).collect();
            known.sort_unstable();
            let known = if known.is_empty() {
                "(none)".to_string()
            } else {
                known.join(", ")
            };
            let unknown = unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(Failure::Config(format!(
                "no such project: {unknown}; configured: {known} (see `multiverse projects`)",
                unknown = sanitize_field(&unknown),
                known = sanitize_field(&known)
            )));
        }
        let names: Vec<String> = resolved.iter().map(|p| p.name.clone()).collect();
        if args.get_one::<String>("task").is_some() && names.len() != 1 {
            return Err(Failure::Config(format!(
                "--task reconciles one task in one project; name exactly one (got {}: {}).",
                names.len(),
                sanitize_field(&names.join(", "))
            )));
        }
        if reconcile && !read_only_mode(args) {
            sync_seat_outages_if_hub_in_scope(&config, &names, args)?;
        }
        let mut failed = false;
        for project in &resolved {
            match project_path(project) {
                Some(root) => {
                    if let Err(error) = list(root, Some(&project.name), args, agents, Some(&config))
                    {
                        if !reconcile || resolved.len() == 1 {
                            return Err(error);
                        }
                        eprintln!(
                            "{}: {error}",
                            sanitize_field(&project.name),
                            error = sanitize_field(&error.to_string())
                        );
                        failed = true;
                    }
                }
                None => {
                    println!("{}", project_heading(&project.name));
                    println!("    (path not yet configured)");
                }
            }
        }
        if failed {
            return Err(Failure::Reported(1));
        }
        return Ok(());
    }

    if let Ok((name, root)) = super::current_project(args) {
        if name == mv_state::activity::HUB_PROJECT_NAME {
            return list_hub_widened(args, agents);
        }
        // Python `cmd_tasks` (`cli.py:7176-7180`) prints this preamble
        // with `print(...)` — one trailing newline, no extra blank line.
        // Found via `conformance/diff_fuzz.py` seed 9000.
        println!(
            "(cwd is inside project '{name}' — scoping to it. Name other projects, or run \
             from outside any project, for the whole fleet.)",
            name = sanitize_field(&name)
        );
        let config = super::load_config(args).ok();
        return list(&root, Some(&name), args, agents, config.as_ref());
    }
    // `current_project` failed only because cwd isn't inside any project
    // *this* config registers — not because no config loaded at all.
    // `current_project_root(args)` now refuses outright in exactly that
    // case (card `20261106-b-fd2d3e` folded the config-vouching check into
    // the walk itself, replacing the `config_available(args)` guard this
    // call site used to need by hand), so falling through to the
    // config-driven fleet listing below when it errs matches Python's
    // `cmd_tasks` (`cli.py:7222-7223`), which has no cwd-walk notion at all
    // and widens to every configured project the same way when cwd
    // resolves to none of them. Only when no config could be loaded at
    // all — the walk's one remaining legitimate use, e.g. Herdr invoking
    // this as a global-context plugin action with no multiverse config
    // present (card `20261102-b-2691da`) — does the walk still apply.
    if let Ok(root) = current_project_root(args) {
        return list(&root, None, args, agents, None);
    }
    if close_stranded {
        return Err(Failure::Config(
            "no project named, and cwd is outside every configured project: refusing to \
             --close-stranded the whole fleet silently. Name the project(s), or run this \
             from inside one."
                .to_string(),
        ));
    }
    if reclaimable {
        return Err(Failure::Config(
            "no project named, and cwd is outside every configured project: refusing to \
             --reclaimable the whole fleet silently. Name the project(s), or run this from \
             inside one."
                .to_string(),
        ));
    }
    // Not inside, or at, any configured project, and no `.multiverse/`
    // ancestor either — e.g. Herdr invoking this as a global-context
    // plugin action from the plugin checkout directory. The help text
    // above promises "the whole fleet" for exactly this case; fall back
    // to it instead of failing (card 20261102-b-2691da).
    list_fleet(args, agents)
}

/// Plugin pane inspection is always a reader, independent of cwd and of
/// the automatic reconciliation performed by the ordinary task listing.
fn inspect_pane(
    args: &ArgMatches,
    selector: &str,
    agents: &mut impl AgentPanes,
) -> Result<(), Failure> {
    if selector.is_empty() {
        return Err(Failure::Config(
            "pane or agent name must not be empty".into(),
        ));
    }
    let config = super::load_config(args)?;
    let mut matches = Vec::new();
    for project in config.projects.values() {
        let Some(root) = project_path(project) else {
            continue;
        };
        let tasks = mv_state::tasks::sweep_tasks_checked(root)
            .map_err(|error| Failure::Operation(format!("project {:?}: {error}", project.name)))?;
        for task in tasks {
            if task.pane.as_deref() == Some(selector) || task.agent.as_deref() == Some(selector) {
                matches.push((project.name.clone(), root.to_path_buf(), task));
            }
        }
    }
    if matches.len() != 1 {
        return Err(Failure::Config(format!(
            "expected one task for pane or agent {selector:?}; found {}",
            matches.len()
        )));
    }
    let (project, root, task) = matches.pop().expect("one match");
    let live = agents.list_checked();
    let (events, _) = gather_task_events(&root);
    let (state, _, _, _) = classify(
        events.get(&task.task_id),
        task.file_status,
        task.unrecognized_status.as_deref(),
        None,
        live.as_deref(),
    );
    let status = task
        .status
        .or(task.file_status)
        .map_or(state, TaskStatus::as_str);
    let cards: Vec<_> = mv_state::backlog::read_items_checked(&root, false)
        .map_err(|error| Failure::Operation(error.to_string()))?
        .into_iter()
        .filter(|item| item.task_id == task.task_id)
        .map(|item| item.item)
        .collect();
    let lane = mv_state::tasks::lane_task_id(&task);
    let worktree = if !task.branch.starts_with("multiverse/") {
        root.clone()
    } else {
        mv_state::tasks::safe_lane_root(&root, lane).unwrap_or_else(|| root.clone())
    };
    for line in inspect_lines(&task, &project, status, state, &cards, &worktree) {
        println!("{line}");
    }
    reclaimable_and_report(
        &root,
        args,
        agents,
        Some(&config),
        live.as_deref(),
        Some(&task.task_id),
    );
    Ok(())
}

fn inspect_lines(
    task: &SweepTask,
    project: &str,
    status: &str,
    state: &str,
    cards: &[String],
    worktree: &Path,
) -> Vec<String> {
    // Plugin events take the project from `project: `. A name that cannot be
    // printed as it is could then mean another project, so it gets another
    // label, and the event does nothing.
    let label = if sanitize_field(project) == project {
        "project"
    } else {
        "project (name not printable as it is)"
    };
    vec![
        format!("task: {}", task.task_id),
        format!("{label}: {project}"),
        format!("role: {}", display_role(&task.role)),
        format!("status: {status} ({state})"),
        format!(
            "card: {}",
            if cards.is_empty() {
                DASH.into()
            } else {
                cards.join(", ")
            }
        ),
        format!("worktree: {}", worktree.display()),
        format!("pane: {}", task.pane.as_deref().unwrap_or(DASH)),
        format!("agent: {}", task.agent.as_deref().unwrap_or(DASH)),
        "reclaim preview (snapshot; nothing is closed):".to_string(),
    ]
    .into_iter()
    .map(|line| sanitize_field(&line))
    .collect()
}

fn project_heading(name: &str) -> String {
    format!("\n{}", sanitize_field(name))
}

fn backlog_line(item: &mv_state::backlog::BacklogItem) -> String {
    sanitize_field(&format!(
        "    {} {} {}",
        item.item, item.priority, item.title
    ))
}

fn orphan_pane_line(orphan: &LiveAgentStatus) -> String {
    sanitize_field(&format!(
        "  orphan pane {} (agent {}): no task record — close it in Herdr if it is not yours",
        orphan.pane_id,
        orphan.name.as_deref().unwrap_or("")
    ))
}

fn seat_outage_fenced_line(names: &str) -> String {
    sanitize_field(&format!("  fenced: {names}"))
}

/// Every configured project's task list, one after another — the fleet
/// view `run` falls back to when cwd resolves to no project at all. Mirrors
/// `board`'s own no-project-in-scope fallback
/// (`board_data::LiveSource::resolve_scope`'s `BoardScope::Default` arm):
/// show every configured project rather than erroring.
fn list_fleet(args: &ArgMatches, agents: &mut impl AgentPanes) -> Result<(), Failure> {
    let config = super::load_config(args)?;
    if config.projects.is_empty() {
        return Err(Failure::Config(
            "no projects configured; run `multiverse add` or `multiverse new`".to_owned(),
        ));
    }
    refuse_task_unless_one_project(args, config.projects.len(), &config)?;
    if args.get_flag("reconcile") && !read_only_mode(args) {
        let names: Vec<String> = config.project_order.clone();
        sync_seat_outages_if_hub_in_scope(&config, &names, args)?;
    }
    println!(
        "(cwd is outside any project — showing the whole fleet: {} project(s).)",
        config.projects.len()
    );
    list_configured_projects(&config, args, agents)
}

/// Every configured project's task list, with no preamble — the silent
/// widening Python's `cmd_tasks` applies when cwd is inside the hub
/// project itself (`HUB_PROJECT_NAME`, `cli.py` ~7166-7179): the hub is
/// the fleet operator's own vantage point, not "a project" to scope down
/// to, so a bare `tasks`/`tasks --reconcile` run from inside it must see
/// every project, with no "scoping to it" preamble implying anything was
/// skipped. Mirrors the same rule `backlog::resolve_list_projects`
/// (`backlog.rs:284`) and `board_data::LiveSource::resolve_scope`
/// (`board_data.rs:574`) already apply via the same constant (card
/// `20261102-b-f507d9`).
fn list_hub_widened(args: &ArgMatches, agents: &mut impl AgentPanes) -> Result<(), Failure> {
    let config = super::load_config(args)?;
    if config.projects.is_empty() {
        return Err(Failure::Config(
            "no projects configured; run `multiverse add` or `multiverse new`".to_owned(),
        ));
    }
    refuse_task_unless_one_project(args, config.projects.len(), &config)?;
    if args.get_flag("reconcile") && !read_only_mode(args) {
        let names: Vec<String> = config.project_order.clone();
        sync_seat_outages_if_hub_in_scope(&config, &names, args)?;
    }
    list_configured_projects(&config, args, agents)
}

fn refuse_task_unless_one_project(
    args: &ArgMatches,
    count: usize,
    config: &mv_config::load::Config,
) -> Result<(), Failure> {
    if args.get_one::<String>("task").is_none() || count == 1 {
        return Ok(());
    }
    let names = config.project_order.join(", ");
    Err(Failure::Config(format!(
        "--task reconciles one task in one project; name exactly one (got {count}: {names}).",
        names = sanitize_field(&names)
    )))
}

/// Every configured project, in `config.toml`'s own declaration order
/// rather than `config.projects`' alphabetical `BTreeMap` order — card
/// `20261102-b-d10803`, the same gap `backlog::projects_in_declaration_
/// order` (`backlog.rs`, card `20261102-b-624f17`) already fixed for
/// `backlog list`: Python's `cmd_tasks` iterates `config.projects.values
/// ()`, a plain `dict` that keeps the config file's own insertion order
/// (`cli.py:7172,7223`). `project_order` already guarantees every key in
/// `projects` appears exactly once (`mv_config::load::Config::
/// project_order`'s own doc comment), so the lookup below cannot miss.
fn projects_in_declaration_order(
    config: &mv_config::load::Config,
) -> Vec<(&str, &mv_config::load::Project)> {
    config
        .project_order
        .iter()
        .filter_map(|name| {
            config
                .projects
                .get(name)
                .map(|project| (name.as_str(), project))
        })
        .collect()
}

/// The loop both [`list_fleet`] and [`list_hub_widened`] share: every
/// configured project's task list, one after another, blank-line
/// separated.
fn list_configured_projects(
    config: &mv_config::load::Config,
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
) -> Result<(), Failure> {
    let mut failed = false;
    for (name, project) in projects_in_declaration_order(config) {
        match project_path(project) {
            Some(root) => {
                if let Err(error) = list(root, Some(name), args, agents, Some(config)) {
                    if !args.get_flag("reconcile") || config.projects.len() == 1 {
                        return Err(error);
                    }
                    eprintln!(
                        "{name}: {error}",
                        name = sanitize_field(name),
                        error = sanitize_field(&error.to_string())
                    );
                    failed = true;
                }
            }
            None => {
                println!("{}", project_heading(name));
                println!("    (path not yet configured)");
            }
        }
    }
    if failed {
        Err(Failure::Reported(1))
    } else {
        Ok(())
    }
}

/// Every row `list` would print for `root`, plus how many need attention —
/// pulled out of `list` itself so the task universe this builds from
/// (`routing.log`, never a raw directory scan — see its own doc comment)
/// is directly testable without capturing stdout.
///
/// `sweep` is the caller's own [`mv_state::tasks::sweep_tasks`] snapshot
/// when it already loaded one; otherwise one is loaded only if some row
/// is unrecorded with a terminal status — the one case whose note needs
/// [`tasks_reconcile_skip`], `tasks --reconcile`'s own gate (card
/// `20261219-b-c5c71a`).
fn build_rows(
    root: &Path,
    args: &ArgMatches,
    live: Option<&[LiveAgentStatus]>,
    task_events: &HashMap<String, TaskEvents>,
    entries: &[String],
    sweep: Option<&[SweepTask]>,
) -> (Vec<Row>, usize) {
    let only_task = args.get_one::<String>("task").map(String::as_str);
    let mut loaded_sweep: Option<Vec<SweepTask>> = None;
    let mut lane_probe_cache = LaneProbeCache::new();

    // The task universe comes from `routing.log`, mirroring Python's
    // `read_log` — never a raw scan of `.multiverse/tasks`. A directory
    // scan also matched a stray loose file sitting directly under
    // `tasks/` (never inside its own `<id>/` directory — its filename
    // alone still satisfies the generic task-id pattern) and a task
    // directory whose dispatch predates the routing log's earliest
    // surviving entry; Python's reader never learns about either one,
    // since both are invisible to `read_log` by construction (card
    // `20261102-b-1b2d80`, the same root cause `mv_state::tasks::
    // sweep_tasks` had).
    //
    // Listed in the order each task id was first seen in the log — its
    // own dispatch order — not alphabetically, matching `cmd_tasks`
    // (card `20261102-b-a5782d`: an alphabetical sort here used to
    // reorder every listing relative to Python's). The caller gathers
    // once after any pre-list write and passes that snapshot in.

    let mut rows = Vec::new();
    let mut needs_look = 0usize;
    for task_id in entries {
        if let Some(only) = only_task {
            if task_id != only {
                continue;
            }
        }
        let events = task_events.get(task_id);
        let lane_id = events
            .map(|events| {
                events
                    .branch
                    .strip_prefix("multiverse/")
                    .unwrap_or(task_id.as_str())
            })
            .unwrap_or(task_id.as_str());
        let since = events.and_then(|e| e.started_at.or(e.dispatched_at));
        let (file_status, unrecognized_status) = match read_writer_status_verbose(
            root,
            TaskRef {
                task_id,
                lane_task_id: lane_id,
                launch_id: events.and_then(|e| e.launch_id.as_deref()),
            },
            since,
        ) {
            StatusRead::Terminal(status) => (Some(status), None),
            StatusRead::Unrecognized(raw) => (None, Some(raw)),
            StatusRead::Absent => (None, None),
        };

        // Only a row this listing will show `unrecorded` gets a note about
        // what `--reconcile` does with it, so only that row pays for the
        // gate's answer (and, for a writing-role `done`, its one
        // `git status --porcelain`). The gate keys the status file, the
        // pane and the lane exactly as the write leg does: an `--into`
        // task's own id and pane, its lane owner's worktree.
        let skip = if file_status.is_some()
            && events.is_some_and(|events| events.result_status.is_none())
        {
            let tasks = match sweep {
                Some(tasks) => tasks,
                None => {
                    if loaded_sweep.is_none() {
                        match mv_state::tasks::sweep_tasks_checked(root) {
                            Ok(tasks) => loaded_sweep = Some(tasks),
                            Err(error) => {
                                println!("  {error}");
                                return (Vec::new(), 0);
                            }
                        }
                    }
                    loaded_sweep.as_deref().expect("loaded above")
                }
            };
            tasks
                .iter()
                .find(|task| task.task_id == *task_id)
                .and_then(|task| {
                    tasks_reconcile_skip(root, task, live.unwrap_or(&[]), &mut lane_probe_cache)
                })
        } else {
            None
        };
        let (state, suffix, flagged, mut note) = classify(
            events,
            file_status,
            unrecognized_status.as_deref(),
            skip.as_ref(),
            live,
        );
        if state == "running" {
            // A healthy, working agent (or one Herdr can't currently be
            // asked about at all — the `live.is_none()` case `classify`
            // also routes here) is never "possibly frozen" on age alone —
            // a Builder routinely runs for hours. Scout 342332 finding
            // 4's own age-only gate here (reverted: frozen-pane rework)
            // flagged nearly every healthy lane. The real signal lives in
            // the `stalled` branch below, where Herdr actually reports the
            // pane idle/done — not working.
            if let Some(events) = events {
                let elapsed = events
                    .dispatched_at
                    .map(|stamp| mv_core::time::now_utc() - stamp)
                    .filter(|elapsed| !elapsed.is_negative())
                    .map(mv_state::tasks::format_elapsed)
                    .unwrap_or_else(|| "unknown".into());
                note = Some(format!("dispatched {elapsed} ago, still running as {} — and still spending. Nothing here will stop it.", python_repr(&events.agent)));
            }
        } else if state == "stalled" {
            // Frozen-pane rework (Scout 342332 finding 4, reworked): gate
            // "possibly frozen" on a real signal, not age alone. Signal
            // (a) — Herdr reports the agent idle/done (ready for input,
            // not working) while no terminal status file exists — is the
            // host-sleep shape seen on 2026-11-17: an idle prompt, no
            // status, hours old. `blocked`/`unknown` keep `classify`'s
            // plain stalled note unconditionally: `blocked` is ambiguous
            // without more context and `unknown` proves nothing either
            // way (`AgentState`'s own doc comment). Reuses
            // `mv_board::layout::STALE_AFTER_MINUTES`, the same threshold
            // `board_data`'s stale-pane check already applies, rather
            // than a second number for the same kind of silence.
            if let Some(events) = events {
                let status = live.and_then(|agents| {
                    agents
                        .iter()
                        .find(|agent| Some(agent.pane_id.as_str()) == events.effective_pane())
                        .and_then(|agent| agent.status)
                });
                if let Some(status) = status.filter(|status| status.is_ready_for_input()) {
                    let dispatched_elapsed = events
                        .dispatched_at
                        .map(|stamp| mv_core::time::now_utc() - stamp)
                        .filter(|elapsed| !elapsed.is_negative());
                    if dispatched_elapsed.is_some_and(|elapsed| {
                        elapsed > time::Duration::minutes(mv_board::layout::STALE_AFTER_MINUTES)
                    }) {
                        let elapsed = dispatched_elapsed
                            .map(mv_state::tasks::format_elapsed)
                            .unwrap_or_else(|| "unknown".into());
                        note = Some(format!(
                            "possibly frozen: agent reports {} with no status file for \
                             {elapsed} \u{2014} not acted on; try `herdr agent prompt {}` or \
                             `dispatch --into {task_id}`.",
                            status.as_str(),
                            events.agent,
                        ));
                    }
                }
            }
        }
        if flagged {
            needs_look += 1;
        }
        let (role, account) = events
            .map(|events| (display_role(&events.role), events.account.clone()))
            .unwrap_or_else(|| ("-".to_string(), "-".to_string()));
        rows.push(Row {
            task_id: task_id.clone(),
            role,
            account,
            state,
            suffix,
            flagged,
            note,
        });
    }
    (rows, needs_look)
}

/// Card `20261204-b-967102`: an Antigravity (`agy`) lane Herdr reports
/// idle/done with no status file whose visible pane still shows a
/// background task running (`N task(s)` in the footer, or a
/// `● [HH:MM:SS] … running` line) is working, not stalled. Uses the same
/// `read_visible` path `probe_blocking_prompt` already pays; display
/// only, like the board's `waiting-on-shell` override. A missing config,
/// failed read, or non-agy seat leaves the stalled / possibly-frozen
/// note `build_rows` already wrote.
fn apply_agy_busy_overrides(
    rows: &mut [Row],
    live: Option<&[LiveAgentStatus]>,
    config: Option<&mv_config::load::Config>,
    agents: &mut impl AgentPanes,
    events: &HashMap<String, TaskEvents>,
) {
    if !rows.iter().any(|row| row.state == "stalled") {
        return;
    }
    #[cfg(test)]
    AGY_BUSY_FOLD_COUNT.with(|count| count.set(count.get() + 1));
    let Some(config) = config else {
        return;
    };
    let Some(live) = live else {
        return;
    };
    for row in rows.iter_mut() {
        if row.state != "stalled" {
            continue;
        }
        let Some(events) = events.get(&row.task_id) else {
            continue;
        };
        let Some(account) = config.accounts.get(&events.account) else {
            continue;
        };
        if account.kind != "antigravity" {
            continue;
        }
        let Some(pane) = events.effective_pane() else {
            continue;
        };
        let Some(current) = live.iter().find(|agent| agent.pane_id == pane) else {
            continue;
        };
        if !current.status.is_some_and(AgentState::is_ready_for_input) {
            continue;
        }
        let Some(text) = agents.read_visible(pane) else {
            continue;
        };
        if !mv_engine::sweep_nudges::waiting_on_agy_task(&text) {
            continue;
        }
        row.state = "running";
        row.note = Some(
            "waiting-on-task: a background task is still running \u{2014} not finished, \
             do not reclaim"
                .to_string(),
        );
    }
}

// Python `cmd_tasks` (`cli.py:7668-7669`) sorts on `(priority, created_at)`
// only, with no id tie-break; `sorted()` is stable, so two items sharing a
// priority and a second-granularity `created_at` keep `read_items`'s own
// first-seen/log order. `sort_by` here is stable too, so matching that key
// exactly (no `item` id third term) reproduces the same fallback -- a
// previous version tie-broke by `item` id, a random-looking hex suffix
// unrelated to creation order, and so diverged from Python on every such
// tie (seed 12000: two same-second P2 items printed in a different order).
fn sort_open_backlog(items: &mut [mv_state::backlog::BacklogItem]) {
    items.sort_by(|a, b| (&a.priority, &a.created_at).cmp(&(&b.priority, &b.created_at)));
}

/// Reuse one already-observed listing for a helper's classification pass.
/// Later probes still reach Herdr so pane teardown always gets fresh evidence.
struct ObservedAgents<'a, A> {
    agents: &'a mut A,
    first: Option<Option<Vec<LiveAgentStatus>>>,
}

impl<'a, A: AgentPanes> ObservedAgents<'a, A> {
    fn new(agents: &'a mut A, live: Option<&[LiveAgentStatus]>) -> Self {
        Self {
            agents,
            first: Some(live.map(<[_]>::to_vec)),
        }
    }
}

impl<A: AgentPanes> AgentPanes for ObservedAgents<'_, A> {
    fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
        self.list_checked()
            .unwrap_or_default()
            .into_iter()
            .map(|agent| mv_state::tasks::LiveAgent {
                pane_id: agent.pane_id,
            })
            .collect()
    }

    fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
        self.first
            .take()
            .unwrap_or_else(|| self.agents.list_checked())
    }

    fn close(&mut self, pane: &str) -> bool {
        self.agents.close(pane)
    }

    fn read_visible(&mut self, pane: &str) -> Option<String> {
        self.agents.read_visible(pane)
    }

    fn confirm_live(
        &mut self,
        pane_id: &str,
        name: &str,
    ) -> Option<mv_state::tasks::LiveConfirmation> {
        self.agents.confirm_live(pane_id, name)
    }

    fn pane_label(&mut self, pane_id: &str) -> Option<String> {
        self.agents.pane_label(pane_id)
    }

    fn read_pane(&mut self, pane_id: &str) -> Option<String> {
        self.agents.read_pane(pane_id)
    }

    fn read_styled(&mut self, pane_id: &str) -> Option<String> {
        self.agents.read_styled(pane_id)
    }

    fn open_panes(&mut self) -> Option<Vec<mv_state::tasks::OpenPane>> {
        self.agents.open_panes()
    }
}

/// Fail with exit 1 naming `root`'s routing log when it exists but cannot
/// be read (a directory, a symlink, mode 000, ...), matching `activity`'s
/// posture; otherwise warn on stderr for every line the history folds
/// skip (damaged, or from a newer schema), naming the file and line.
fn report_history(root: &Path) -> Result<(), Failure> {
    let warnings = mv_state::log::check_history(root)
        .map_err(|error| Failure::Operation(sanitize_field(&error.to_string())))?;
    for warning in warnings {
        eprintln!("{warning}", warning = sanitize_field(&warning.to_string()));
    }
    Ok(())
}

fn list(
    root: &Path,
    project_name: Option<&str>,
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
) -> Result<(), Failure> {
    // An unreadable routing log must not list, or reconcile, as a project
    // with no history: fail naming the file before any fold or write. Each
    // line the folds below skip is named on stderr instead.
    report_history(root)?;
    let live = agents.list_checked();
    let acknowledged_only = args.get_flag("acknowledged");
    let read_only = acknowledged_only || read_only_mode(args);
    let explicit_reconcile = args.get_flag("reconcile");
    let no_reconcile = args.get_flag("no-reconcile");

    // Automatic listing records UNRECORDED, closes settled panes, and
    // converges stale AWAITING tasks before print — Python
    // `cli.py:7314-7358`. Explicit `--reconcile` prints first, then writes.
    let outcome_lines = if !read_only && !no_reconcile && !explicit_reconcile {
        Some(auto_reconcile_project(
            root,
            args,
            agents,
            config,
            live.as_deref(),
        ))
    } else {
        None
    };

    let mut sweep_tasks = if !read_only && !no_reconcile {
        Some(
            mv_state::tasks::sweep_tasks_checked(root)
                .map_err(|error| Failure::Operation(error.to_string()))?,
        )
    } else {
        None
    };
    let merged_backlog = if let Some(tasks) = sweep_tasks.as_ref() {
        mv_state::tasks::close_merged_backlog_links(root, tasks, true)
    } else {
        Vec::new()
    };

    let (mut events, order) = gather_task_events(root);
    if let Some(outcome_lines) = outcome_lines.as_ref() {
        for (id, task_events) in &mut events {
            if let Some(line) = outcome_lines.get(id) {
                task_events.result_line = *line;
            }
        }
    }
    let (mut rows, mut needs_look) = build_rows(
        root,
        args,
        live.as_deref(),
        &events,
        &order,
        sweep_tasks.as_deref(),
    );
    if acknowledged_only {
        let counted = super::board_data::acknowledged_outcomes(root, live.as_deref());
        rows.retain(|row| counted.contains(&row.task_id));
        needs_look = 0;
    }
    if rows.iter().any(|row| row.state == "stalled") {
        apply_agy_busy_overrides(&mut rows, live.as_deref(), config, agents, &events);
    }
    #[cfg(test)]
    LAST_LIST_STATES.with(|slot| {
        *slot.borrow_mut() = rows
            .iter()
            .map(|row| (row.task_id.clone(), row.state))
            .collect();
    });
    // Python `cmd_tasks` (`cli.py:7368-7381`) is silent when a project has
    // no dispatched tasks *and* no open backlog — it never prints
    // "no tasks found". Open backlog is a section of this listing, not a
    // fake task row. Found via `conformance/diff_fuzz.py` seed 9000.
    let mut open_items = if acknowledged_only {
        Vec::new()
    } else {
        mv_state::backlog::read_items_checked(root, true)
            .map_err(|error| Failure::Operation(error.to_string()))?
    };
    sort_open_backlog(&mut open_items);

    if !rows.is_empty() || !open_items.is_empty() || !merged_backlog.is_empty() {
        if let Some(name) = project_name {
            // Python `cmd_tasks` (`cli.py:7381`) prints `f"\n{project.name}"`
            // so a blank line always precedes the project header when the
            // project has anything to show. Found via
            // `conformance/diff_fuzz.py` seed 9000.
            println!("{}", project_heading(name));
        }
        for (item, evidence, _) in &merged_backlog {
            println!(
                " backlog {item} closed (evidence {evidence})",
                item = sanitize_field(item),
                evidence = sanitize_field(evidence)
            );
        }
        for row in &rows {
            let (line, note) = display_row(row);
            println!("{line}", line = sanitize_field(&line));
            if let Some(note) = note {
                println!("{note}", note = sanitize_field(&note));
            }
            probe_blocking_prompt(root, row, args, agents, config, live.as_deref(), &events);
        }
    }
    if explicit_reconcile {
        if !read_only {
            reconcile_and_report(
                root,
                ReconcileSweep {
                    project_name,
                    tasks: sweep_tasks.as_deref_mut(),
                },
                &rows,
                args,
                agents,
                config,
                live.as_deref(),
            );
        }
        redeliver_trust_dialogs_and_report(root, args, config, live.as_deref(), !read_only);
    }
    if !read_only && args.get_flag("close-stranded") {
        close_stranded_and_report(root, &rows, args, agents, live.as_deref());
    }
    if args.get_flag("reclaimable") {
        reclaimable_and_report(root, args, agents, config, live.as_deref(), None);
    }
    // Python `cmd_tasks` (`cli.py:7662-7663`) prints `open backlog:` after
    // the `--reconcile`/`--close-stranded`/`--reclaimable` write-leg
    // reports above, not before them — this used to print it inside the
    // row-listing block, ahead of those reports, which put it in the wrong
    // place relative to `would close`/`NOT closed`/`stale bookkeeping`
    // lines. Found via `conformance/diff_fuzz.py` seed 50015.
    if !open_items.is_empty() {
        println!("  open backlog:");
        for item in &open_items {
            println!("{}", backlog_line(item));
        }
    }
    if needs_look > 0 {
        println!();
        println!("{needs_look} task(s) marked * need a look.");
    }
    Ok(())
}

/// What to do about a dry run's list: `hint`, except where `--yes` is refused.
fn yes_hint(hint: &str) -> &str {
    if cfg!(windows) {
        "--yes is not supported on Windows yet."
    } else {
        hint
    }
}

/// `--close-stranded`'s own write leg, run after the listing above —
/// mirrors `cmd_tasks`'s own order: a task with a live agent is named as
/// refused before anything closes (it is `RUNNING` or `STALLED`, not
/// stranded — a task with a recoverable status file is `unrecorded`,
/// `--reconcile`'s own, untouched here), then every determination
/// [`mv_state::tasks::close_stranded`] computed is printed with its
/// evidence, dry-run or not.
///
/// `STALLED` is refused alongside `RUNNING` (card `20261106-b-2c3d2f`
/// Decision 1): the listing just called this row's pane live but not
/// `Working`, and closing it in the same invocation would record an
/// outcome for an agent the listing itself still shows live.
fn close_stranded_and_report(
    root: &Path,
    rows: &[Row],
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    live: Option<&[LiveAgentStatus]>,
) {
    if live.is_none() {
        return;
    }
    let live_agent_rows: Vec<&str> = rows
        .iter()
        .filter(|row| matches!(row.state, "running" | "stalled"))
        .map(|row| row.task_id.as_str())
        .collect();
    if !live_agent_rows.is_empty() {
        println!(
            "  refusing to close {} task(s) with a live agent — not stranded: {}",
            live_agent_rows.len(),
            sanitize_field(&live_agent_rows.join(", "))
        );
    }

    let apply = args.get_flag("yes");
    let mut observed = ObservedAgents::new(agents, live);
    let closures = mv_state::tasks::close_stranded(root, apply, &mut observed);
    let unreadable = |closure: &mv_state::tasks::StrandedClosure| {
        closure.state == mv_state::tasks::LANE_UNREADABLE
    };
    for closure in &closures {
        if unreadable(closure) {
            println!(
                "  left {} unrecorded (state={})\n      evidence: {}",
                sanitize_field(&closure.task_id),
                sanitize_field(closure.state),
                sanitize_field(&closure.evidence)
            );
            continue;
        }
        let verb = if closure.recorded {
            "closed"
        } else if !apply {
            "would close"
        } else {
            "already recorded"
        };
        println!(
            "  {verb} {} as {} (state={})\n      evidence: {}",
            sanitize_field(&closure.task_id),
            closure.status,
            sanitize_field(closure.state),
            sanitize_field(&closure.evidence)
        );
    }
    if !apply && !closures.iter().all(unreadable) {
        println!(
            "  dry run: nothing was written. {}",
            yes_hint("Add --yes to record these outcomes.")
        );
    }
}

/// `--reclaimable`'s own write leg, run after the listing above — mirrors
/// `cmd_tasks`'s own order. `--yes` re-lists and only closes a pane that
/// is still idle/done under the same agent; WORKING/BLOCKED/unknown fail
/// closed (`cli.py:7583-7616` / `_reclaim_pane_confirmation`).
///
/// Card `20261115-b-9815fe` / the operator's kill rule: leftover listing is
/// checked only after a candidate's own pane is actually confirmed
/// `"closed"` this pass — never for `"NOT closed"`, where the pane safety
/// check itself refused, and the process this lane still shows may belong
/// to an occupant this run never confirmed gone. Lingering processes are
/// reported with pid, command and cwd; the operator ends them by hand.
/// Without `--yes` nothing closes, so every candidate's own lingering
/// process is still listed there, the same shape `--prune` already uses.
/// Card `20261122-b-78bcf9`: a just-closed lane and a stale entry whose
/// pane was already gone both get the leftover listing.
///
/// Card `20261122-b-4ad223`: a candidate on a Claude seat whose pane
/// footer still shows a running background shell is printed `kept …
/// waiting-on-shell` and never closed, `--yes` or not — a recorded lane
/// can still have its own suite running. Antigravity seats receive the same
/// protection when their pane shows a running background task. An unreadable
/// Claude or Antigravity pane is kept too. `mv_state::tasks::reclaimable_panes`
/// cannot apply this itself (mv-state sits below the mv-engine classifier), so the
/// candidates are filtered here, by the same
/// [`super::dispatch::reclaim_shell_check`] the pre-dispatch reclaim uses.
/// `config` of `None` (no loadable config) skips the check.
///
/// Task `20261225-builder-d41830`: a lane recorded failed-to-start whose
/// pane is still open is listed on its own, after the rest
/// ([`failed_starts_and_report`]). It is taken out of the two lists above:
/// with no agent in its pane it would read there as already gone. A lane
/// still parked on a trust dialog is listed last, and never closed
/// ([`parked_on_dialog_and_report`]).
fn reclaimable_and_report(
    root: &Path,
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
    live: Option<&[LiveAgentStatus]>,
    task_filter: Option<&str>,
) {
    if live.is_none() {
        println!("  reclaimable: unknown (Herdr agent listing unavailable)");
        return;
    }
    let apply = args.get_flag("yes") && !read_only_mode(args) && task_filter.is_none();
    let failed_starts = mv_state::tasks::failed_start_panes(root, agents);
    let failed_starts_unknown = failed_starts.is_none();
    let mut failed_starts = failed_starts.unwrap_or_default();
    let mut observed = ObservedAgents::new(agents, live);
    let (mut candidates, mut stale) = mv_state::tasks::reclaimable_panes(root, &mut observed);
    let is_failed_start = |task: &mv_state::tasks::ReclaimCandidate| {
        failed_starts
            .iter()
            .any(|failed| failed.candidate.task_id == task.task_id)
    };
    candidates.retain(|task| !is_failed_start(task));
    stale.retain(|task| !is_failed_start(task));
    if let Some(task_id) = task_filter {
        candidates.retain(|task| task.task_id == task_id);
        stale.retain(|task| task.task_id == task_id);
        failed_starts.retain(|failed| failed.candidate.task_id == task_id);
        if candidates.is_empty() && failed_starts.is_empty() {
            println!("  reclaimable: no (not a close candidate)");
        }
    }

    // Card `20261122-b-78bcf9`: every candidate's lane is now checked for
    // leftovers once its pane closes (or, without `--yes`, previewed), so
    // the task snapshot is needed whenever there is any candidate or stale
    // entry at all.
    let lane_tasks = if !candidates.is_empty() || !stale.is_empty() || !failed_starts.is_empty() {
        match mv_state::tasks::sweep_tasks_checked(root) {
            Ok(tasks) => tasks,
            Err(error) => {
                println!("  {error}");
                return;
            }
        }
    } else {
        Vec::new()
    };
    let mut closable = candidates.len();
    let confirmed = if apply && !candidates.is_empty() {
        agents.list_checked()
    } else {
        None
    };
    let ancestors = if !candidates.is_empty() || !stale.is_empty() || !failed_starts.is_empty() {
        super::worktrees::own_ancestors().ok()
    } else {
        None
    };
    let ancestors = ancestors.as_deref();
    for candidate in &candidates {
        let shell_check =
            if reclaim_pane_is_safe(candidate, if apply { confirmed.as_deref() } else { live }) {
                super::dispatch::reclaim_shell_check(root, config, &lane_tasks, candidate, agents)
            } else {
                ReclaimShellCheck::Clear
            };
        if let Some(reason) = shell_kept_because(shell_check) {
            closable -= 1;
            println!(
                "  kept {} ({}, agent={}, pane={}) — {reason}",
                sanitize_field(&candidate.task_id),
                sanitize_field(&display_role(&candidate.role)),
                python_repr(candidate.agent.as_deref().unwrap_or("")),
                python_repr(&candidate.pane),
                reason = sanitize_field(reason)
            );
            continue;
        }
        let verb = if !apply {
            "would close"
        } else if reclaim_pane_is_safe(candidate, confirmed.as_deref())
            && agents.close(&candidate.pane)
        {
            "closed"
        } else {
            "NOT closed"
        };
        // Python (`cli.py:7617-7619`) prints `agent={task.agent!r}` ahead
        // of `pane={task.pane!r}` — both missing-field-absent-as-`''` and
        // single-quoted, not `{:?}`'s always-double-quoted Debug form.
        // Found via `conformance/diff_fuzz.py` seed 50015.
        println!(
            "  {verb} {} ({}, agent={}, pane={})",
            sanitize_field(&candidate.task_id),
            sanitize_field(&display_role(&candidate.role)),
            python_repr(candidate.agent.as_deref().unwrap_or("")),
            python_repr(&candidate.pane)
        );
        if apply && verb == "NOT closed" {
            println!(
                "      pane could not be confirmed idle under the same agent twice — left open \
                 even with --yes"
            );
        }
        if verb == "closed" || !apply {
            for note in reap_lane_notes(root, &lane_tasks, &candidate.task_id, ancestors) {
                println!("{note}", note = sanitize_field(&note));
            }
        }
    }
    if closable > 0 && !apply {
        println!(
            "  dry run: nothing was closed. {}",
            yes_hint("Add --yes to close these panes.")
        );
    }

    if !stale.is_empty() {
        println!("  stale bookkeeping — pane already gone, holds no slot:");
        for candidate in &stale {
            println!(
                "    {} ({}, agent={}, pane={})",
                sanitize_field(&candidate.task_id),
                sanitize_field(&display_role(&candidate.role)),
                python_repr(candidate.agent.as_deref().unwrap_or("")),
                python_repr(&candidate.pane)
            );
            if apply {
                mv_state::tasks::append_stale_pane_if_absent(
                    root,
                    &candidate.task_id,
                    &candidate.pane,
                );
            }
            // Card `20261122-b-78bcf9`: a pane already gone is the same dead
            // lane a close just made — leftovers are listed so the operator
            // can end them by hand.
            for note in reap_lane_notes(root, &lane_tasks, &candidate.task_id, ancestors) {
                println!("  {note}", note = sanitize_field(&note));
            }
        }
    }

    if failed_starts_unknown {
        println!("  failed-to-start panes: unknown (Herdr pane listing unavailable)");
    }
    failed_starts_and_report(
        root,
        &failed_starts,
        &lane_tasks,
        ancestors,
        agents,
        config,
        apply,
    );
    parked_on_dialog_and_report(root, task_filter, agents, config);
}

/// `--reclaimable`'s list of lanes whose pane still shows the trust dialog
/// that kept dispatch from sending their brief. Dispatch does not record
/// those failed-to-start, so [`failed_starts_and_report`] never sees them.
fn parked_on_dialog_and_report(
    root: &Path,
    task_filter: Option<&str>,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
) {
    let mut parked = mv_state::tasks::sweep_tasks(root);
    parked.retain(|task| {
        !task.recorded
            && task.started_at.is_none()
            && task.file_status.is_none()
            && task_filter.is_none_or(|only| only == task.task_id)
            && super::sweep::trust_dialog_evidence(root, &task.task_id)
    });
    if parked.is_empty() {
        return;
    }
    let Some(open) = agents.open_panes() else {
        println!("  panes waiting on a dialog: unknown (Herdr pane listing unavailable)");
        return;
    };
    let mut heading = Some("  brief not sent, pane waiting on a dialog:");
    for task in &parked {
        let Some(pane) = task.pane.as_deref() else {
            continue;
        };
        if !open.iter().any(|current| {
            current.pane_id == pane
                && mv_state::tasks::label_names_task(current.label.as_deref(), &task.task_id)
        }) {
            continue;
        }
        let kind = super::sweep::account_kind(config, task.account.as_deref());
        let Some(dialog) = agents
            .read_pane(pane)
            .and_then(|text| mv_engine::runner::human_dialog(&text, kind))
        else {
            continue;
        };
        if let Some(heading) = heading.take() {
            println!("{heading}");
        }
        println!(
            "    kept {} ({}, agent={}, pane={}) — needs a human: {dialog}",
            sanitize_field(&task.task_id),
            sanitize_field(&display_role(&task.role)),
            python_repr(task.agent.as_deref().unwrap_or("")),
            python_repr(pane)
        );
    }
}

/// Why a failed start's open `pane` is left for a human: the vendor dialog on
/// its screen, or a screen that could not be read to rule one out.
fn dialog_kept_because(agents: &mut impl AgentPanes, pane: &str, kind: &str) -> Option<String> {
    match agents.read_pane(pane) {
        Some(text) => mv_engine::runner::human_dialog(&text, kind)
            .map(|dialog| format!("needs a human: {dialog}")),
        None => Some("its screen could not be read to rule out a waiting dialog".to_string()),
    }
}

/// [`super::dispatch::holds_unsent_text`] for `candidate`'s task in `tasks`.
fn holds_unsent_text(
    root: &Path,
    config: Option<&mv_config::load::Config>,
    tasks: &[SweepTask],
    candidate: &mv_state::tasks::ReclaimCandidate,
    occupied: bool,
    agents: &mut impl AgentPanes,
) -> bool {
    tasks
        .iter()
        .find(|task| task.task_id == candidate.task_id)
        .is_some_and(|task| {
            let pane = &candidate.pane;
            super::dispatch::holds_unsent_text(root, config, task, pane, occupied, agents)
        })
}

/// Why a pane [`super::dispatch::reclaim_shell_check`] did not clear is kept.
fn shell_kept_because(check: ReclaimShellCheck) -> Option<&'static str> {
    check.kept_because()
}

/// `--reclaimable`'s failed-to-start list: each lane recorded that way whose
/// pane is still open, and with `apply` the close of every one that nothing
/// alive needs and that shows no dialog waiting for a human
/// ([`dialog_kept_because`]). Just before each close the lane, its pane, its
/// screen and the agent in it are read again, and just after it Herdr is
/// asked whether the pane is gone. A pane with an agent in it gets the same
/// background-work check as any other candidate; one with none has no such
/// work to find.
fn failed_starts_and_report(
    root: &Path,
    failed_starts: &[mv_state::tasks::FailedStartPane],
    lane_tasks: &[SweepTask],
    ancestors: Option<&[u32]>,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
    apply: bool,
) {
    if failed_starts.is_empty() {
        return;
    }
    println!("  failed to start, pane still open:");
    let mut closable = 0;
    for failed in failed_starts {
        let candidate = &failed.candidate;
        let account = lane_tasks
            .iter()
            .find(|task| task.task_id == candidate.task_id)
            .and_then(|task| task.account.as_deref());
        let kind = super::sweep::account_kind(config, account);
        let kept_because = dialog_kept_because(agents, &candidate.pane, kind)
            .or_else(|| {
                let occupied = failed.occupied;
                if apply
                    || !holds_unsent_text(root, config, lane_tasks, candidate, occupied, agents)
                {
                    return None;
                }
                shell_kept_because(ReclaimShellCheck::HeldText).map(str::to_string)
            })
            .or_else(|| failed.keep.map(str::to_string))
            .or_else(|| {
                let config = config
                    .filter(|_| failed.occupied && matches!(kind, "claude" | "antigravity"))?;
                shell_kept_because(super::dispatch::reclaim_shell_check(
                    root,
                    Some(config),
                    lane_tasks,
                    candidate,
                    agents,
                ))
                .map(str::to_string)
            });
        let (verb, detail) = if let Some(reason) = kept_because {
            ("kept", format!(" — {reason}"))
        } else {
            closable += 1;
            if apply {
                close_failed_start(root, candidate, lane_tasks, config, kind, agents)
            } else {
                ("would close", String::new())
            }
        };
        println!(
            "    {verb} {} ({}, agent={}, pane={}){detail}",
            sanitize_field(&candidate.task_id),
            sanitize_field(&display_role(&candidate.role)),
            python_repr(candidate.agent.as_deref().unwrap_or("")),
            python_repr(&candidate.pane)
        );
        if matches!(verb, "closed" | "would close") {
            for note in reap_lane_notes(root, lane_tasks, &candidate.task_id, ancestors) {
                println!("  {note}", note = sanitize_field(&note));
            }
        }
    }
    if closable > 0 && !apply {
        println!(
            "  dry run: nothing was closed. {}",
            yes_hint("Add --yes to close these panes.")
        );
    }
}

/// Close one failed start's pane, if a fresh read still says it can be, and
/// return the verb and detail to print.
fn close_failed_start(
    root: &Path,
    candidate: &mv_state::tasks::ReclaimCandidate,
    lane_tasks: &[SweepTask],
    config: Option<&mv_config::load::Config>,
    kind: &str,
    agents: &mut impl AgentPanes,
) -> (&'static str, String) {
    let fresh = mv_state::tasks::failed_start_panes(root, agents).and_then(|fresh| {
        fresh.into_iter().find(|failed| {
            failed.candidate.task_id == candidate.task_id
                && failed.candidate.pane == candidate.pane
                && failed.keep.is_none()
        })
    });
    let occupied = fresh.as_ref().map(|failed| failed.occupied);
    let still_closable =
        occupied.is_some() && dialog_kept_because(agents, &candidate.pane, kind).is_none();
    if !still_closable {
        return (
            "NOT closed",
            " — a second look could not confirm it is safe to close".to_string(),
        );
    }
    if holds_unsent_text(
        root,
        config,
        lane_tasks,
        candidate,
        occupied.unwrap_or(false),
        agents,
    ) {
        return ("kept", format!(" — {}", super::dispatch::HELD_TEXT_REASON));
    }
    if !agents.close(&candidate.pane) {
        return ("NOT closed", " — Herdr refused the close".to_string());
    }
    let detail = match agents.open_panes() {
        Some(open) if open.iter().all(|pane| pane.pane_id != candidate.pane) => ", confirmed gone",
        Some(_) => ", but Herdr still lists the pane",
        None => ", but could not confirm it is gone",
    };
    ("closed", detail.to_string())
}

/// `candidate`'s own lane's lingering host processes: leftover listing
/// for `--reclaimable`. `tasks` is a snapshot already read once by the
/// caller — `sweep_tasks` reads the whole routing log, so this stays one
/// read per `--reclaimable` pass, not one per candidate. Never signals.
///
/// Card `20261122-b-78bcf9`: the caller only reaches this once the lane's
/// pane is closed (or, previewing, would be) or already gone, so the lane
/// is dead and [`super::worktrees::leftover_protected`]'s short list
/// applies — a `zsh -c` left behind is listed like the `tail -f` beside
/// it. Card `20261124-b-8b4bba`: an interactive session or a plain remote
/// command is named as an ssh session
/// ([`super::worktrees::ssh_never_reaped`]); mux masters and `-W` proxies
/// are named as leftovers the operator ends by hand. A lane with no
/// worktree on disk is never probed at all.
fn reap_lane_notes(
    root: &Path,
    tasks: &[mv_state::tasks::SweepTask],
    task_id: &str,
    ancestors: Option<&[u32]>,
) -> Vec<String> {
    let Some(task) = tasks.iter().find(|task| task.task_id == task_id) else {
        return Vec::new();
    };
    let lane_path = mv_core::path::join(root, ".multiverse/worktrees")
        .join(mv_state::tasks::lane_task_id(task));
    if !lane_path.is_dir() {
        return Vec::new();
    }
    // Without this process's own ancestors nothing tells what is protected.
    let (Some(ancestors), Some(snapshot)) = (ancestors, lane_process_table()) else {
        return vec!["      warning: process-cwd probe unknown".to_string()];
    };
    super::worktrees::reap_lane_notes(&lane_path, Some(&snapshot), true, ancestors)
        .into_iter()
        .map(|note| format!("  {note}"))
        .collect()
}

// Card `20261123-b-c2b3f1`: the process table `reap_lane_notes` reads
// under test — empty unless a test injects rows naming its own spawned
// child. The real host-wide `ps`/`lsof` probe timed out on a loaded host
// ("process-cwd probe unknown"), so no test here runs it. A thread-local,
// like `board_data`'s probe counters, so parallel `#[test]` functions
// never see each other's tables.
#[cfg(test)]
thread_local! {
    static LANE_PROCESS_TABLE: std::cell::RefCell<Vec<mv_engine::dockerreport::ProcessCwd>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// One [`mv_engine::dockerreport::process_cwds`] snapshot — under test,
/// the table this thread injected instead.
fn lane_process_table() -> Option<Vec<mv_engine::dockerreport::ProcessCwd>> {
    #[cfg(test)]
    return Some(LANE_PROCESS_TABLE.with(|table| table.borrow().clone()));
    #[cfg(not(test))]
    mv_engine::dockerreport::process_cwds()
}

/// `--reconcile`'s own write leg, run after the listing above has already
/// printed — mirrors `cmd_tasks`'s own order: the rows above still show
/// each task's pre-reconcile state (an `unrecorded` row keeps its "—
/// `--reconcile` records it" note even for the task this call is about to
/// record), and only this trailing line reports what actually got written,
/// exactly as `tasklog.reconcile`'s own summary does.
///
/// `--task` narrows which task is recorded (`mv_state::tasks::
/// reconcile_settled`'s `only_task`); unlike Python, it also narrows which
/// row the listing above printed in the first place (`list`'s own
/// `only_task` filter, pre-existing and unrelated to this call) — see this
/// task's result.md for that one shape mismatch.
fn reclaim_pane_is_safe(
    candidate: &mv_state::tasks::ReclaimCandidate,
    live: Option<&[LiveAgentStatus]>,
) -> bool {
    let Some(live) = live else {
        return false;
    };
    let Some(current) = live.iter().find(|agent| agent.pane_id == candidate.pane) else {
        return false;
    };
    if candidate.agent.as_deref().unwrap_or("") != current.name.as_deref().unwrap_or("") {
        return false;
    }
    current.status.is_some_and(AgentState::is_ready_for_input)
}

/// Card `20261122-b-19f279`: `tasks --reconcile` (and `--read-only`)
/// re-delivers a brief that dispatch never sent because the pane was
/// still on a trust dialog. Write mode actually sends; read-only reports
/// "would re-deliver".
fn redeliver_trust_dialogs_and_report(
    root: &Path,
    args: &ArgMatches,
    config: Option<&mv_config::load::Config>,
    live: Option<&[LiveAgentStatus]>,
    apply: bool,
) {
    let tasks = match mv_state::tasks::sweep_tasks_checked(root) {
        Ok(tasks) => tasks,
        Err(error) => {
            println!("  {error}");
            return;
        }
    };
    let only_task = args.get_one::<String>("task").map(String::as_str);
    let mut herdr = mv_engine::runner::ProcessHerdr;
    let actions = super::sweep::redeliver_cleared_trust_dialogs(
        root,
        &tasks,
        live,
        config,
        apply,
        only_task,
        &mut herdr,
        &mv_engine::runner::Timing::default(),
    );
    for note in super::sweep::trust_redeliver_notes(&actions, !apply) {
        println!("  {note}", note = sanitize_field(&note));
    }
}

/// `--reconcile`'s extra inputs: the listing's project label (orphan
/// report) and the merged-backlog `sweep_tasks` snapshot when `list`
/// already loaded one.
struct ReconcileSweep<'a> {
    project_name: Option<&'a str>,
    tasks: Option<&'a mut [mv_state::tasks::SweepTask]>,
}

fn reconcile_and_report(
    root: &Path,
    sweep: ReconcileSweep<'_>,
    rows: &[Row],
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
    live: Option<&[LiveAgentStatus]>,
) {
    let only_task = args.get_one::<String>("task").map(String::as_str);
    if let Some(task_id) = only_task {
        match rows.iter().find(|row| row.task_id == task_id) {
            None => println!(
                "  --task {} not found among this project's dispatched tasks",
                python_repr(task_id)
            ),
            Some(row) if row.state != "unrecorded" => println!(
                "  --task {} is {}, not unrecorded — nothing for --reconcile to do",
                python_repr(task_id),
                row.state
            ),
            _ => {}
        }
    }
    let (lease_minutes, overrides) = lease_settings(config);
    let mut observed = ObservedAgents::new(agents, live);
    let req = ReconcileRequest {
        only_task,
        close_panes: true,
        expire_stale: false,
        lease_minutes,
        lease_overrides: &overrides,
        now: mv_core::time::now_utc(),
        require_live: false,
    };
    let print_report = |outcome: &mv_state::tasks::ReconcileOutcome| {
        for line in reconcile_report_lines(outcome) {
            println!("{line}", line = sanitize_field(&line));
        }
    };
    let current_panes = if let Some(tasks) = sweep.tasks {
        let outcome = mv_state::tasks::reconcile_project_with_tasks(
            root,
            req,
            &mut observed,
            tasks,
            |task, agents| {
                super::dispatch::pane_may_close(
                    root,
                    config,
                    task,
                    task.pane.as_deref().unwrap_or(""),
                    agents,
                )
            },
        );
        print_report(&outcome);
        mv_state::tasks::current_pane_agents_from(tasks)
    } else {
        let outcome =
            mv_state::tasks::reconcile_project(root, req, &mut observed, |task, agents| {
                super::dispatch::pane_may_close(
                    root,
                    config,
                    task,
                    task.pane.as_deref().unwrap_or(""),
                    agents,
                )
            });
        print_report(&outcome);
        match mv_state::tasks::current_pane_agents(root) {
            Ok(panes) => panes,
            Err(error) => {
                println!("  {error}");
                return;
            }
        }
    };
    report_orphan_panes(sweep.project_name, config, live, &current_panes);
}

/// `--reconcile`'s summary lines for one pass: how many outcomes it
/// recorded, and — card `20261219-b-ed12f0` — every settled task it owed
/// an outcome but could not append, in the wording `sweep`'s own
/// `degraded_notes` uses. Such a task stays unrecorded, so the next
/// `--reconcile` or sweep pass retries it; before this, the only trace
/// was a stderr warning while sweep and board both reported it.
fn reconcile_report_lines(outcome: &mv_state::tasks::ReconcileOutcome) -> Vec<String> {
    let mut lines = Vec::new();
    if !outcome.adopted.is_empty() {
        lines.push(format!(
            "  adopted {} lane(s) recorded failed-to-start but running: {}",
            outcome.adopted.len(),
            outcome.adopted.join(", "),
        ));
    }
    if !outcome.recorded.is_empty() {
        lines.push(format!(
            "  recorded {} outcome(s) that were finished but unlogged",
            outcome.recorded.len()
        ));
    }
    if !outcome.append_failed.is_empty() {
        lines.push(format!(
            "  degraded: routing append failed; {} not recorded ({}); retry pending",
            super::sweep::outcomes(outcome.append_failed.len()),
            outcome.append_failed.join(", "),
        ));
    }
    lines
}

/// Current role codes a live agent's dispatch-time name could carry —
/// duplicated from `dispatch::role_short` (private to that file, and
/// outside this task's write scope) rather than shared, since both are
/// nine-arm matches on the same nine [`Role`] variants and neither is
/// likely to drift without the other noticing in review.
fn lane_role_short(role: Role) -> &'static str {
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

/// Every Herdr agent name `naming::agent_name` could mint for one of
/// `project_name`'s own dispatched lanes — current role/seat codes only,
/// instance 1 through [`naming::MAX_NAME_INSTANCE`], the same budget
/// `naming::unique_agent_name` retries against: a hand-copied, truncated
/// range here once stopped at instance 9 and silently missed a collision
/// past it (card `20261118-b-c328a3` M4). [`Role::Nexus`] is skipped even
/// when a chain names it:
/// Nexus's own pane is never dispatched through `routing.log` the way a
/// task's lane is, so it is not a "lane" this orphan check is about.
///
/// Returns an empty set — never a panic or a guess — when `config` is
/// absent or does not know `project_name`; every caller already treats
/// that as "nothing to report" (`tasks --reconcile`'s orphan-pane line,
/// card `20261118-b-fde912`).
fn project_lane_agent_names(
    project_name: &str,
    config: Option<&mv_config::load::Config>,
) -> HashSet<String> {
    let mut names = HashSet::new();
    let Some(config) = config else {
        return names;
    };
    let Some(project) = config.projects.get(project_name) else {
        return names;
    };
    let short = project.short.as_deref().unwrap_or("");
    for (role, chain) in &project.chains {
        if *role == Role::Nexus {
            continue;
        }
        for account_name in chain {
            let Some(account) = config.accounts.get(account_name) else {
                continue;
            };
            for instance in 1..=naming::MAX_NAME_INSTANCE {
                let suffix = instance.to_string();
                let instance_arg = (instance > 1).then_some(suffix.as_str());
                if let Ok(name) = naming::agent_name(
                    &project.name,
                    lane_role_short(*role),
                    instance_arg,
                    &account.short,
                    short,
                ) {
                    names.insert(name);
                }
            }
        }
    }
    names
}

/// `--reconcile`'s orphan-pane line (card `20261118-b-fde912` step 1,
/// report-only): a live Herdr agent whose name matches `project_name`'s
/// own lane naming but whose pane [`mv_state::tasks::current_pane_agents`]
/// either has no current record of, or currently records for a different
/// agent name. Printed, never acted on — no close, no prompt, no write —
/// one line per orphan, nothing when there are none, so every existing
/// conformance scenario's output stays byte-identical (PARITY FIRST: this
/// is new Rust-only reporting with no Python reference, and the one way
/// to keep it from leaking into scenarios that never meant to exercise it
/// is to stay silent until there is something real to say).
///
/// Checking the agent name along with the pane, not just the pane id by
/// itself, is what catches a pane Herdr recycles for a different,
/// never-dispatched agent after the one this project's log recorded for
/// it is gone — a plain pane-id membership test (the old `known_panes`)
/// kept reading that pane as "known" forever once any dispatch round had
/// ever named it (card `20261118-b-c328a3` M1).
fn report_orphan_panes(
    project_name: Option<&str>,
    config: Option<&mv_config::load::Config>,
    live: Option<&[LiveAgentStatus]>,
    current_panes: &HashMap<String, HashSet<String>>,
) {
    let (Some(project_name), Some(live)) = (project_name, live) else {
        return;
    };
    let lane_names = project_lane_agent_names(project_name, config);
    if lane_names.is_empty() {
        return;
    }
    let mut orphans: Vec<&LiveAgentStatus> = live
        .iter()
        .filter(|agent| {
            agent
                .name
                .as_deref()
                .is_some_and(|name| lane_names.contains(name))
                && !current_panes
                    .get(&agent.pane_id)
                    .zip(agent.name.as_ref())
                    .is_some_and(|(recorded, name)| recorded.contains(name))
        })
        .collect();
    orphans.sort_by(|a, b| a.pane_id.cmp(&b.pane_id));
    for orphan in orphans {
        println!("{}", orphan_pane_line(orphan));
    }
}

fn auto_reconcile_project(
    root: &Path,
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
    live: Option<&[LiveAgentStatus]>,
) -> HashMap<String, Option<usize>> {
    if live.is_none() {
        return HashMap::new();
    }
    let (before, _) = gather_task_events(root);
    let (lease_minutes, overrides) = lease_settings(config);
    let mut observed = ObservedAgents::new(agents, live);
    let outcome = mv_state::tasks::reconcile_project(
        root,
        ReconcileRequest {
            only_task: None,
            close_panes: !args.get_flag("reclaimable"),
            expire_stale: !args.get_flag("close-stranded"),
            lease_minutes,
            lease_overrides: &overrides,
            now: mv_core::time::now_utc(),
            require_live: true,
        },
        &mut observed,
        |task, agents| {
            super::dispatch::pane_may_close(
                root,
                config,
                task,
                task.pane.as_deref().unwrap_or(""),
                agents,
            )
        },
    );
    // Python re-reads outcomes recorded by reconciliation, then converges
    // stale tasks in memory without updating their outcome ordinals. Keep
    // those prior ordinals (including None) for this invocation's listing.
    let mut outcome_lines: HashMap<String, Option<usize>> = before
        .into_iter()
        .map(|(id, events)| (id, events.result_line))
        .collect();
    if !outcome.recorded.is_empty() {
        // A newly reconciled BLOCKED task can also be superseded in this
        // pass. Retain its reconciliation result's line, before the later
        // correction, just as Python's intermediate re-read does.
        if let Ok(log_path) = mv_state::log::routing_log_path_for_root(root) {
            for record in index_records(&log_path, Selector::Tasks).unwrap_or_default() {
                let Ok(parsed) = record.parse() else {
                    continue;
                };
                if parsed.event() == "result" {
                    if let Some(id) = parsed.fields.get("task") {
                        if outcome.recorded.contains(id) {
                            outcome_lines
                                .insert(id.clone(), Some(record.entry.ordinal as usize + 1));
                        }
                    }
                }
            }
        }
    }
    outcome_lines
}

fn lease_settings(config: Option<&mv_config::load::Config>) -> (u32, HashMap<String, u32>) {
    let Some(config) = config else {
        return (60, HashMap::new());
    };
    let overrides = config
        .accounts
        .iter()
        .filter_map(|(name, account)| {
            account
                .awaiting_lease_minutes_override
                .map(|minutes| (name.clone(), minutes))
        })
        .collect();
    (config.awaiting_lease_minutes, overrides)
}

fn breaker_kind_token(kind: BreakerKind) -> &'static str {
    match kind {
        BreakerKind::Weekly => "weekly",
        BreakerKind::Budget => "budget",
        BreakerKind::Rolling => "rolling",
    }
}

/// Fence the pool of an idle lane whose pane shows a limit banner, and log
/// it. Only a banner that is news counts: a pane left idle keeps showing the
/// same one, and looking at it again must not extend its fence, undo a reset
/// or add to the history.
fn probe_blocking_prompt(
    root: &Path,
    row: &Row,
    args: &ArgMatches,
    agents: &mut impl AgentPanes,
    config: Option<&mv_config::load::Config>,
    live: Option<&[LiveAgentStatus]>,
    events: &HashMap<String, TaskEvents>,
) {
    if !matches!(row.state, "running" | "stalled") {
        return;
    }
    let Some(live) = live else {
        return;
    };
    let Some(events) = events.get(&row.task_id) else {
        return;
    };
    let Some(pane) = events.effective_pane() else {
        return;
    };
    if events.agent.is_empty() {
        return;
    }
    let Some(current) = live.iter().find(|agent| agent.pane_id == pane) else {
        return;
    };
    if current.status == Some(AgentState::Working) {
        return;
    }
    let Some(config) = config else {
        return;
    };
    let Some(account) = config.accounts.get(&events.account) else {
        return;
    };
    let Some(text) = agents.read_visible(pane) else {
        return;
    };
    let now = mv_core::time::now_utc();
    let Some(verdict) = limits::classify(&text, &account.kind, Some(now)) else {
        return;
    };
    if read_only_mode(args) {
        return;
    }
    let state_dir = state_dir_from_config(&config.source_path);
    if events.limit_rules.contains(&verdict.rule)
        && breaker::banner_already_tripped(
            &state_dir,
            root,
            &account.pool,
            now,
            verdict.kind,
            &verdict.rule,
            &text,
        )
    {
        return;
    }
    if let Err(error) = breaker::trip(
        &state_dir,
        &account.pool,
        now,
        breaker::TripRequest {
            vendor: &account.vendor,
            kind: verdict.kind,
            rule: &verdict.rule,
            caller: "tasks",
            evidence_path: None,
            pane_text: Some(&text),
            project_root: Some(root),
            task_id: Some(&row.task_id),
            manual: false,
            reset_at: verdict.reset_at,
        },
    ) {
        // Pane probing is advisory: retain the limit event below, but make
        // a refused fence visible on every listing until the store is fixed.
        println!(
            "  seat probe not actioned: {}",
            sanitize_field(&error.to_string())
        );
    }
    let stamp = mv_core::time::now_stamp();
    let line = format!(
        "{stamp}\tevent=limit\ttask={}\trule={}\tkind={}",
        row.task_id,
        verdict.rule,
        breaker_kind_token(verdict.kind)
    );
    let _ = mv_state::log::ProjectLog::new(root).append(&line);
}

/// Pull `(pool, detail)` out of a `SEAT OUT:` report body, or `None`.
/// Mirrors `activity.parse_seat_out`.
fn parse_seat_out(body: &str) -> Option<(String, String)> {
    let rest = body.strip_prefix("SEAT OUT:")?.trim();
    let em = rest.find('—').map(|i| (i, "—"));
    let hyphen = rest.find(" - ").map(|i| (i, " - "));
    let (pos, sep) = match (em, hyphen) {
        (Some(a), Some(b)) if a.0 <= b.0 => a,
        (Some(_), Some(b)) => b,
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let pool = rest[..pos].trim();
    let detail = rest[pos + sep.len()..].trim();
    if pool.is_empty() || detail.is_empty() {
        None
    } else {
        Some((pool.to_string(), detail.to_string()))
    }
}

fn sync_seat_outages_if_hub_in_scope(
    config: &mv_config::load::Config,
    named: &[String],
    _args: &ArgMatches,
) -> Result<(), Failure> {
    if !named
        .iter()
        .any(|name| name == mv_state::activity::HUB_PROJECT_NAME)
    {
        return Ok(());
    }
    let Some(hub) = config.projects.get(mv_state::activity::HUB_PROJECT_NAME) else {
        return Ok(());
    };
    let Some(hub_root) = hub.path.value().map(Path::new) else {
        return Ok(());
    };
    if let Err(err) = sync_seat_outages(config, hub_root) {
        println!(
            "\nseat outage sync ({}): {err}",
            mv_state::activity::HUB_PROJECT_NAME,
            err = sanitize_field(&err)
        );
        return Err(Failure::Reported(1));
    }
    Ok(())
}

fn sync_seat_outages(config: &mv_config::load::Config, hub_root: &Path) -> Result<(), String> {
    let log = ActivityLog::open(mv_state::activity::HUB_PROJECT_NAME.to_string(), hub_root);
    let state_dir = hub_root.join(".multiverse");
    let page =
        activity::read_inbox(&state_dir, &log, usize::MAX, false).map_err(|e| e.to_string())?;
    let breaker_dir = state_dir_from_config(&config.source_path);
    let now = mv_core::time::now_utc();
    let mut tripped: Vec<(String, String, String)> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for message in &page.messages {
        let Some((pool, detail)) = parse_seat_out(&message.body) else {
            continue;
        };
        let Some(account) = config
            .accounts
            .values()
            .find(|account| account.pool == pool)
        else {
            skipped.push((
                message.id.clone(),
                format!("no configured account uses pool {pool:?}"),
            ));
            continue;
        };
        match breaker::trip(
            &breaker_dir,
            &pool,
            now,
            breaker::TripRequest {
                vendor: &account.vendor,
                kind: BreakerKind::Budget,
                rule: "",
                caller: "tasks",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: false,
                reset_at: None,
            },
        ) {
            Ok(_) => tripped.push((pool, detail, message.id.clone())),
            // Do not advance the inbox cursor past a fence we could not
            // persist. The report must be retried after the store is fixed.
            Err(breaker::TripError::Store(err)) => return Err(err.to_string()),
            Err(err) => skipped.push((message.id.clone(), err.to_string())),
        }
    }
    if !tripped.is_empty() {
        let names = tripped
            .iter()
            .map(|(pool, detail, _)| format!("{pool} — {detail}"))
            .collect::<Vec<_>>()
            .join("; ");
        println!(
            "\nseat outage sync ({})",
            mv_state::activity::HUB_PROJECT_NAME
        );
        println!("{}", seat_outage_fenced_line(&names));
        let body = format!("SEAT OUT FENCED: {names}");
        let mut recipients = Vec::new();
        for (project_name, project) in &config.projects {
            if project_name == mv_state::activity::HUB_PROJECT_NAME {
                continue;
            }
            let Some(path) = project.path.value() else {
                continue;
            };
            let may_send = config
                .activity_pairs
                .get(mv_state::activity::HUB_PROJECT_NAME)
                .is_some_and(|allowed| allowed.iter().any(|p| p == project_name));
            recipients.push((
                ActivityLog::open(project_name.clone(), Path::new(path)),
                may_send,
            ));
        }
        let msg_id = format!("seat-out-fenced:{}", {
            let mut ids: Vec<&str> = tripped.iter().map(|(_, _, id)| id.as_str()).collect();
            ids.sort_unstable();
            ids.join(",")
        });
        let _ = activity::broadcast(activity::BroadcastRequest {
            from_project: mv_state::activity::HUB_PROJECT_NAME,
            body: &body,
            ask: false,
            recipients: &recipients,
            msg_id: &msg_id,
            redact: &mv_core::redact::redact,
        });
    }
    for (id, reason) in &skipped {
        let _ = id;
        println!(
            "  seat report not actioned: {reason}",
            reason = sanitize_field(reason)
        );
    }
    if let Some(seq) = page.through_seq {
        let _ = activity::acknowledge(&state_dir, &log, seq, page.messages.len() as u64);
    }
    recheck_fenced_seats(config, &breaker_dir);
    Ok(())
}

fn recheck_fenced_seats(config: &mv_config::load::Config, breaker_dir: &Path) {
    let entries = match mv_state::breaker_store::load(breaker_dir) {
        Ok(entries) => entries,
        Err(error) => {
            println!("{}", super::board_data::admission_degraded_line(&error));
            return;
        }
    };
    let now = mv_core::time::now_utc();
    let mut recovered = Vec::new();
    for (pool, entry) in &entries {
        let status = breaker::read_status(Some(entry), None, now);
        if !status.open {
            continue;
        }
        let Some(account) = config
            .accounts
            .values()
            .find(|account| &account.pool == pool)
        else {
            continue;
        };
        if account.vendor != "local" {
            continue;
        }
        if breaker::reset(breaker_dir, pool, now, "seat recovery probe").is_ok() {
            recovered.push(pool.clone());
        }
    }
    if !recovered.is_empty() {
        println!("  recovered: {}", sanitize_field(&recovered.join(", ")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::command;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;
    #[cfg(unix)]
    use crate::commands::worktrees::lane_child::LaneChild;
    use mv_state::tasks::LiveAgent;

    /// Card `20261114-b-74029b`: `probe_blocking_prompt` (this file's own
    /// `breaker::trip` call, line ~1355) reaches
    /// `mv_config::load::config_state_dir_from_env`, the same failure
    /// mode `commands::sweep`/`commands::dispatch`/`commands::council`/
    /// `commands::review_policy`/`commands::seat` each close with a
    /// guard of this same name — this module had none, so the one test
    /// that reaches that call (`blocking_prompt_trips_the_pool_and_
    /// records_event_limit`) relied on whatever `$MULTIVERSE_STATE_DIR`
    /// happened to already be set to in this process.
    struct StateDirEnvGuard {
        _herdr: HerdrEnvGuard,
        _dir: tempfile::TempDir,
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

    const TERMINAL_ATTACK: &str = "visible\x1b]52;c;secret\x07\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\x1b[2J\x1b[4A\x07\u{9b}2J\0\nnext";

    fn assert_safe_field_output(text: &str) {
        assert!(
            text.chars().all(|c| !c.is_control() || c == '\n'),
            "{text:?}"
        );
        assert!(text.contains("visiblelink"), "{text:?}");
        assert!(text.contains("\\nnext"), "{text:?}");
        assert!(!text.contains("secret"), "{text:?}");
    }

    #[test]
    fn terminal_safety_tasks_repr() {
        let rendered = python_repr(TERMINAL_ATTACK);
        assert!(rendered.chars().all(|c| !c.is_control()), "{rendered:?}");
        assert!(rendered.contains("\\nnext"), "{rendered:?}");
        assert_eq!(python_repr("ordinary text"), "'ordinary text'");
    }

    #[test]
    fn terminal_safety_tasks_scope_error() {
        let args = matches(&["tasks", TERMINAL_ATTACK, "other"]);
        let error =
            resolve_single_project(&args, "--acknowledge", "marks one record in").unwrap_err();
        assert_eq!(error.code(), 3);
        assert_safe_field_output(&error.to_string());
        assert_eq!(error.to_string().lines().count(), 1);
    }

    #[test]
    fn terminal_safety_tasks_list() {
        let root = temp_dir("terminal-list");
        let mut item = mv_state::backlog::add(
            &root,
            "ordinary title",
            "nexus",
            "",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        item.item = TERMINAL_ATTACK.into();
        item.priority = TERMINAL_ATTACK.into();
        item.title = TERMINAL_ATTACK.into();
        let heading = project_heading(TERMINAL_ATTACK);
        assert_safe_field_output(&heading);
        assert_eq!(heading.lines().count(), 2);
        let line = backlog_line(&item);
        assert_safe_field_output(&line);
        assert_eq!(line.lines().count(), 1);
        let (row, note) = display_row(&Row {
            task_id: TERMINAL_ATTACK.into(),
            role: TERMINAL_ATTACK.into(),
            account: TERMINAL_ATTACK.into(),
            state: "recorded",
            suffix: TERMINAL_ATTACK.into(),
            flagged: false,
            note: Some(TERMINAL_ATTACK.into()),
        });
        assert_safe_field_output(&row);
        assert_safe_field_output(&note.unwrap());
        assert_eq!(row.lines().count(), 1);
    }

    #[test]
    fn terminal_safety_tasks_inspect() {
        let root = temp_dir("terminal-inspect");
        seed_started(&root, "20260101-builder-aaaaaa", "pane");
        let mut task = mv_state::tasks::sweep_tasks(&root).pop().unwrap();
        task.task_id = TERMINAL_ATTACK.into();
        task.role = TERMINAL_ATTACK.into();
        task.pane = Some(TERMINAL_ATTACK.into());
        task.agent = Some(TERMINAL_ATTACK.into());
        let lines = inspect_lines(
            &task,
            TERMINAL_ATTACK,
            "done",
            "recorded",
            &[TERMINAL_ATTACK.into()],
            Path::new(TERMINAL_ATTACK),
        );
        for (index, line) in lines.iter().enumerate() {
            if ![3, 8].contains(&index) {
                assert_safe_field_output(line);
            }
            assert_eq!(line.lines().count(), 1, "{line:?}");
        }
    }

    /// Card 20261230-b-9bf441. Fails if a plugin event could read the changed
    /// form of a name, which can be the name of another project.
    #[test]
    fn a_project_name_that_changes_when_printed_is_not_given_to_events() {
        let root = temp_dir("inspect-project-name");
        seed_started(&root, "20260101-builder-aaaaaa", "pane");
        let task = mv_state::tasks::sweep_tasks(&root).pop().unwrap();
        let lines = |project| inspect_lines(&task, project, "done", "recorded", &[], &root);
        for name in ["two words", "caf\u{e9}", "sandbox"] {
            assert_eq!(lines(name)[1], format!("project: {name}"));
        }
        for name in ["two\twords", "sand\u{1b}[0mbox", "sand\nbox"] {
            let lines = lines(name);
            assert!(
                !lines.iter().any(|line| line.starts_with("project: ")),
                "{lines:?}"
            );
            assert!(lines[1].starts_with("project (name not printable as it is): "));
        }
    }

    #[test]
    fn terminal_safety_tasks_orphan() {
        let line = orphan_pane_line(&LiveAgentStatus {
            pane_id: TERMINAL_ATTACK.into(),
            name: Some(TERMINAL_ATTACK.into()),
            status: None,
        });
        assert_safe_field_output(&line);
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn terminal_safety_tasks_outage() {
        let line = seat_outage_fenced_line(&format!("pool — {TERMINAL_ATTACK}"));
        assert_safe_field_output(&line);
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn card68e9f5_unknown_live_pane_remains_running() {
        let events = TaskEvents {
            started_pane: Some("w1:p1".into()),
            ..TaskEvents::default()
        };
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: None,
        }];
        assert_eq!(
            classify(Some(&events), None, None, None, Some(&live)).0,
            "running"
        );
        assert_eq!(
            classify(Some(&events), None, None, None, Some(&[])).0,
            "awaiting"
        );
    }

    /// Card `20261118-b-c328a3` M2: a kill between pane creation and
    /// `agent start` leaves only `event=pane` recorded (`started_pane` is
    /// `None`), but Herdr still lists the pane live under the dispatched
    /// agent. `classify` must read `pane_event_pane` the same way
    /// `started_pane` — a live, working agent on that pane reads as
    /// `running`, not the old lying `awaiting`. Revert check: drop the
    /// `.or(events.pane_event_pane.as_deref())` fallback in `classify` and
    /// this fails (`awaiting`, not `running`).
    #[test]
    fn classify_falls_back_to_the_pane_event_when_started_never_landed() {
        let events = TaskEvents {
            pane_event_pane: Some("w1:p1".into()),
            ..TaskEvents::default()
        };
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Working),
        }];
        assert_eq!(
            classify(Some(&events), None, None, None, Some(&live)).0,
            "running"
        );
        assert_eq!(
            classify(Some(&events), None, None, None, Some(&[])).0,
            "awaiting"
        );
    }

    #[test]
    fn display_role_translates_a_legacy_key_and_passes_unknown_through() {
        assert_eq!(display_role("fixer"), "builder");
        assert_eq!(display_role("builder"), "builder");
        assert_eq!(display_role("archaeologist"), "archaeologist");
    }

    #[test]
    fn nonworking_live_panes_are_stalled_with_the_python_note() {
        let events = TaskEvents {
            started_pane: Some("w1:p2".into()),
            ..Default::default()
        };
        for status in [
            AgentState::Idle,
            AgentState::Done,
            AgentState::Blocked,
            AgentState::Unknown,
        ] {
            let live = [LiveAgentStatus {
                pane_id: "w1:p2".into(),
                name: None,
                status: Some(status),
            }];
            let (state, suffix, flagged, note) =
                classify(Some(&events), None, None, None, Some(&live));
            assert_eq!(state, "stalled", "{}", status.as_str());
            assert_eq!(suffix, DASH);
            assert!(flagged);
            assert_eq!(note.unwrap(), format!(
                "live in pane 'w1:p2' but agent is live but not working ({}): not dead and not still spending — go look at the pane.", status.as_str()
            ));
        }
        let live = [LiveAgentStatus {
            pane_id: "w1:p2".into(),
            name: None,
            status: Some(AgentState::Working),
        }];
        assert_eq!(
            classify(Some(&events), None, None, None, Some(&live)),
            ("running", DASH.into(), true, None)
        );
    }

    fn matches(words: &[&str]) -> clap::ArgMatches {
        let m = command()
            .try_get_matches_from(std::iter::once("multiverse").chain(words.iter().copied()))
            .unwrap();
        m.subcommand_matches("tasks").unwrap().clone()
    }

    /// Fails if Windows, where no process can be seen to use a lane, closes
    /// something or gets as far as the config.
    #[cfg(windows)]
    #[test]
    fn windows_refuses_to_close_anything() {
        for mode in ["--close-stranded", "--reclaimable"] {
            let error = run_with(
                &matches(&["tasks", mode, "--yes"]),
                &mut FakeAgents::new(&[]),
            )
            .unwrap_err();
            assert_eq!(error.code(), 1);
            assert_eq!(
                error.to_string(),
                format!("tasks {mode} --yes is not supported on Windows yet")
            );
        }
    }

    fn listing_rows(
        root: &Path,
        args: &ArgMatches,
        live: Option<&[LiveAgentStatus]>,
    ) -> (Vec<Row>, usize) {
        let (events, order) = gather_task_events(root);
        build_rows(root, args, live, &events, &order, None)
    }

    #[test]
    fn a_launch_id_keeps_an_early_stamped_status_in_the_listing() {
        // Revert mutation: pass `launch_id: None` in `build_rows`.
        let id = "20261102-scout-aaaaaa";
        for (logged, state) in [(true, "unrecorded"), (false, "awaiting")] {
            let temp = mv_core::test_support::private_tempdir();
            let root = temp.path();
            let dir = root.join(".multiverse/tasks").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            mv_state::tasks::write_launch_id(&dir).unwrap();
            let launch_id = mv_state::tasks::read_launch_id(&dir).unwrap();
            let field = if logged {
                format!("\tlaunch_id={launch_id}")
            } else {
                String::new()
            };
            std::fs::write(
                root.join(".multiverse/routing.log"),
                format!(
                    "2026-11-02T00:00:00Z\tevent=dispatch\ttask={id}\trole=scout\taccount=seat-a{field}\n\
                     2026-11-02T00:00:01Z\tevent=started\ttask={id}\tpane=p:gone\n"
                ),
            )
            .unwrap();
            let status = dir.join("status");
            std::fs::write(&status, "done").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&status)
                .unwrap()
                .set_modified(time::macros::datetime!(2026-11-01 23:59:51 UTC).into())
                .unwrap();
            let (rows, _) = listing_rows(root, &matches(&["tasks"]), Some(&[]));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].state, state, "logged {logged}");
        }
    }

    fn reset_listing_counters() {
        GATHER_TASK_EVENTS_COUNT.with(|count| count.set(0));
        AGY_BUSY_FOLD_COUNT.with(|count| count.set(0));
        LAST_LIST_STATES.with(|slot| slot.borrow_mut().clear());
    }

    fn gather_count() -> usize {
        GATHER_TASK_EVENTS_COUNT.with(std::cell::Cell::get)
    }

    fn agy_fold_count() -> usize {
        AGY_BUSY_FOLD_COUNT.with(std::cell::Cell::get)
    }

    fn last_list_states() -> Vec<(String, &'static str)> {
        LAST_LIST_STATES.with(|slot| slot.borrow().clone())
    }

    /// Scripted stand-in for [`HerdrAgents`] — same seam `sweep.rs`'s own
    /// tests use, so `--reconcile`'s pane-liveness check never spawns a
    /// real Herdr under `cargo test`.
    struct FakeAgents {
        panes: Vec<LiveAgentStatus>,
        fail_next_probes: usize,
        visible: HashMap<String, String>,
        probes: usize,
        /// `pane get`'s own `label`, by pane id — card `20261106-b-
        /// 9d70c7`'s occupancy gate. A pane with no entry here models a
        /// fake that was never told to answer this probe, same posture
        /// as the trait default: `pane_label` returns `None`.
        labels: HashMap<String, String>,
        /// `agent get`'s own `cwd`, by pane id — the gate's second
        /// witness, read through `confirm_live`.
        cwds: HashMap<String, std::path::PathBuf>,
    }

    impl FakeAgents {
        fn new(panes: &[&str]) -> Self {
            Self {
                panes: panes
                    .iter()
                    .map(|pane_id| LiveAgentStatus {
                        pane_id: pane_id.to_string(),
                        name: None,
                        status: None,
                    })
                    .collect(),
                fail_next_probes: 0,
                visible: HashMap::new(),
                probes: 0,
                labels: HashMap::new(),
                cwds: HashMap::new(),
            }
        }

        fn fail_next(mut self, times: usize) -> Self {
            self.fail_next_probes = times;
            self
        }

        fn with_status(mut self, pane_id: &str, status: AgentState) -> Self {
            if let Some(agent) = self.panes.iter_mut().find(|a| a.pane_id == pane_id) {
                agent.status = Some(status);
            } else {
                self.panes.push(LiveAgentStatus {
                    pane_id: pane_id.to_string(),
                    name: None,
                    status: Some(status),
                });
            }
            self
        }

        fn with_visible(mut self, pane_id: &str, text: &str) -> Self {
            self.visible.insert(pane_id.to_string(), text.to_string());
            self
        }

        fn with_label(mut self, pane_id: &str, label: &str) -> Self {
            self.labels.insert(pane_id.to_string(), label.to_string());
            self
        }

        #[cfg(unix)]
        fn with_cwd(mut self, pane_id: &str, cwd: impl Into<std::path::PathBuf>) -> Self {
            self.cwds.insert(pane_id.to_string(), cwd.into());
            self
        }
    }

    impl AgentPanes for FakeAgents {
        fn list(&mut self) -> Vec<LiveAgent> {
            self.probes += 1;
            self.panes
                .iter()
                .map(|agent| LiveAgent {
                    pane_id: agent.pane_id.clone(),
                })
                .collect()
        }
        fn close(&mut self, pane_id: &str) -> bool {
            self.panes.retain(|agent| agent.pane_id != pane_id);
            self.labels.remove(pane_id);
            true
        }
        /// A labelled pane is open, with or without an agent in `panes`.
        fn open_panes(&mut self) -> Option<Vec<mv_state::tasks::OpenPane>> {
            Some(
                self.labels
                    .iter()
                    .map(|(pane_id, label)| mv_state::tasks::OpenPane {
                        pane_id: pane_id.clone(),
                        label: Some(label.clone()),
                    })
                    .collect(),
            )
        }
        fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
            self.probes += 1;
            if self.fail_next_probes > 0 {
                self.fail_next_probes -= 1;
                return None;
            }
            Some(self.panes.clone())
        }
        fn read_visible(&mut self, pane_id: &str) -> Option<String> {
            self.visible.get(pane_id).cloned()
        }
        fn read_styled(&mut self, pane_id: &str) -> Option<String> {
            self.visible.get(pane_id).cloned()
        }
        fn pane_label(&mut self, pane_id: &str) -> Option<String> {
            self.labels.get(pane_id).cloned()
        }
        fn confirm_live(
            &mut self,
            pane_id: &str,
            name: &str,
        ) -> Option<mv_state::tasks::LiveConfirmation> {
            let agent = self
                .panes
                .iter()
                .find(|a| a.pane_id == pane_id && a.name.as_deref().unwrap_or("") == name)?;
            Some(mv_state::tasks::LiveConfirmation {
                ready: agent.status.is_some_and(AgentState::is_ready_for_input),
                state_change_seq: None,
                cwd: self.cwds.get(pane_id).cloned(),
                terminal_id: None,
            })
        }
    }

    fn live_ids(ids: &[&str]) -> Vec<LiveAgentStatus> {
        ids.iter()
            .map(|pane_id| LiveAgentStatus {
                pane_id: pane_id.to_string(),
                name: None,
                status: None,
            })
            .collect()
    }

    /// A lane directory `reclaim_lane_checks`'s own clean-lane gate will
    /// actually treat as clean: `lane_porcelain` runs `git status
    /// --porcelain` in it and fail-closes (excludes the candidate from
    /// `reclaimable_panes` entirely) on anything but a real, clean git
    /// checkout — a plain directory with no `.git` makes that query fail
    /// and the candidate silently vanish, which cost this file one
    /// confusing failure before landing on this helper.
    fn init_clean_lane(lane: &Path) -> std::path::PathBuf {
        std::fs::create_dir_all(lane).unwrap();
        assert!(mv_state::worktrees::test_support::git()
            .current_dir(lane)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());
        lane.to_path_buf()
    }

    /// Removed on drop, including on panic (card `20261115-b-3e0fde`: the
    /// plain `PathBuf` this replaced only cleaned up on each test's own
    /// trailing `remove_dir_all` call, so an earlier assertion failure left
    /// it behind in `TMPDIR`). `Deref`s to `Path` so every existing call
    /// site keeps reading `&dir`/`dir.join(...)` unchanged.
    struct TempDir(std::path::PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl AsRef<std::path::Path> for TempDir {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "mv-cli-tasks-test-{tag}-{}-{}",
            std::process::id(),
            tag.len()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    /// A `--config` file registering one project named `name` at
    /// `project_dir`.
    fn write_config(dir: &Path, project_dir: &Path, name: &str) -> PathBuf {
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[projects.{name}]\npath = {:?}\n",
                project_dir.to_str().unwrap()
            ),
        )
        .unwrap();
        path
    }

    fn matches_cfg(words: &[&str], config_path: &Path) -> clap::ArgMatches {
        let mut full: Vec<&str> = words.to_vec();
        full.push("--config");
        let config_str = config_path.to_str().unwrap();
        full.push(config_str);
        matches(&full)
    }

    #[test]
    fn inspect_pane_reports_unreadable_history_instead_of_no_match() {
        let _guard = StateDirEnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let config = write_config(&root, &root, "demo");
        let args = matches_cfg(&["tasks", "--for-pane", "w1:p1"], &config);
        let mut agents = FakeAgents::new(&[]);
        let error = inspect_pane(&args, "w1:p1", &mut agents).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(
            error.to_string().contains(&log.display().to_string()),
            "{error}"
        );
        assert_eq!(agents.probes, 0);
    }

    fn write_result(root: &Path, task: &str) {
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\t\
                 state=merged\trevisions=0"
            ))
            .unwrap();
    }

    /// Serializes the tests below that must change the real process cwd —
    /// one to exercise `current_project_root()`'s raw ancestor walk
    /// end-to-end, another (`tasks_dot_lists_the_cwd_project`, card
    /// `20261117-b-486a55`) to exercise `.` resolving against cwd through
    /// `resolve_requested_projects`. No other test in this crate changes
    /// cwd or depends on an unmodified one (every other call into
    /// `current_project`/`current_project_root` either names its project
    /// explicitly, fails before project resolution, or pins an explicit
    /// `root` straight into `list`/`build_rows`), so the only hazard this
    /// guards against is two such tests racing each other. Restores the
    /// previous cwd on drop, even on panic, mirroring
    /// `worktrees::herdr_env`'s process-global lock for the same kind of
    /// ambient state.
    struct CwdGuard {
        previous: PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl CwdGuard {
        fn set(dir: &Path) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.previous);
        }
    }

    #[test]
    fn bare_tasks_in_a_sandboxed_nested_lane_never_writes_the_real_project_it_sits_inside() {
        // Task 20261106-fixer-dabb0d: a dev lane's sandbox config is
        // nested *inside* a real project's checkout (the dev/use split),
        // and registers no project at the lane's own path. Before this
        // fix, `current_project(args)` failing for that reason — not
        // because the config failed to load — still fell through to
        // `current_project_root()`'s raw ancestor walk, which found the
        // real project's own `.multiverse/` one level up and handed it
        // straight to `list`'s auto-reconcile, with no config in hand to
        // say that root was never registered. `run_with` (not `run`) is
        // used so this reaches that real cwd-dependent path with a
        // `FakeAgents` instead of a real Herdr, the same seam every other
        // `--reconcile`-adjacent test here already uses.
        let dir = temp_dir("nested-sandbox");
        let real_root = dir.join("real-project");
        let lane_root = real_root.join(".multiverse").join("worktrees").join("lane");
        std::fs::create_dir_all(&lane_root).unwrap();

        // The real project has one dispatched, unrecorded task: a
        // terminal status file with no matching `event=result` yet —
        // exactly what an auto-reconcile pass would write an outcome for,
        // proving a write reached this root were one to occur.
        mv_state::log::ProjectLog::new(&real_root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-real01\t\
                 branch=\trole=fixer\taccount=test-seat",
            )
            .unwrap();
        std::fs::create_dir_all(real_root.join(".multiverse/tasks/20261101-fixer-real01")).unwrap();
        std::fs::write(
            real_root
                .join(".multiverse/tasks/20261101-fixer-real01")
                .join("status"),
            "done\n",
        )
        .unwrap();
        // `is_tasks_reconcile_candidate` also requires a usable `result.md`
        // for a `done` outcome before it will record anything — without
        // this, auto-reconcile has nothing to write regardless of which
        // root it runs against, which would make this test pass for the
        // wrong reason.
        std::fs::write(
            real_root
                .join(".multiverse/tasks/20261101-fixer-real01")
                .join("result.md"),
            "# Result\ndone\n",
        )
        .unwrap();
        let real_log = real_root.join(".multiverse/routing.log");
        let before = std::fs::read_to_string(&real_log).unwrap();

        // The lane's own sandbox config registers a project elsewhere
        // entirely — never the lane's own path, never the real project's.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let config = write_config(&dir, &elsewhere, "elsewhere");

        let guard = CwdGuard::set(&lane_root);
        let args = matches_cfg(&["tasks"], &config);
        let result = run_with(&args, &mut FakeAgents::new(&[]));
        drop(guard);

        assert!(result.is_ok(), "{:?}", result.err());
        assert_eq!(
            std::fs::read_to_string(&real_log).unwrap(),
            before,
            "a sandboxed lane nested inside a real project must never auto-reconcile \
             (write to) that real project"
        );
    }

    // `--close-stranded`/`--reclaimable` are ported (card 20261102-b-fde23e)
    // to `mv_state::tasks::close_stranded`/`reclaimable_panes` — no longer a
    // blanket refusal, so there is no early, pre-project-resolution check
    // left to exercise safely through `run()` the way the old version of
    // this test did (`run()`'s own `HerdrAgents` and `current_project_root`'s
    // cwd walk are exactly what a test must never reach unmocked — see
    // `reconcile_task_without_the_flag_refuses_before_touching_any_project`'s
    // own comment for why). Their real behavior is covered by the
    // `list`-level tests below, which pin an explicit `root` and a
    // `FakeAgents`, the same seam every `--reconcile` test already uses.

    #[test]
    fn reconcile_task_without_the_flag_refuses_before_touching_any_project() {
        // Checked ahead of any project resolution (`run()`'s own early
        // `--task`/`--reconcile` validation) — safe to exercise with no
        // `--config` for the same reason the test above is: this must never
        // reach `current_project`/`current_project_root()`, which would
        // otherwise resolve to whatever real project happens to contain
        // this test binary's working directory.
        let args = matches(&["tasks", "--task", "20250101-fixer-aaaaaa"]);
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err
            .to_string()
            .contains("--task only makes sense with --reconcile"));
    }

    #[test]
    fn supersede_requires_supersedes_status_and_state() {
        let args = matches(&["tasks", "--supersede", "lane"]);
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err.to_string().contains("--supersede requires"));
    }

    #[test]
    fn acknowledge_requires_acknowledges() {
        let args = matches(&["tasks", "--acknowledge", "lane"]);
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err.to_string().contains("--acknowledge requires"));
    }

    #[test]
    fn supersede_refuses_more_than_one_named_project() {
        let args = matches(&[
            "tasks",
            "one",
            "two",
            "--supersede",
            "lane",
            "--supersedes",
            "1",
            "--status",
            "done",
            "--state",
            "settled",
            "--reason",
            "r",
        ]);
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err
            .to_string()
            .contains("corrects one record in one project; name exactly one (got 2: one, two)"));
    }

    #[test]
    fn supersede_dry_run_writes_nothing_and_yes_appends_once() {
        let dir = temp_dir("supersede-dry-run");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_result(&project, "20261101-fixer-aaaaaa");
        let config = write_config(&dir, &project, "sandbox");
        let log_path = project.join(".multiverse/routing.log");

        let before = std::fs::read_to_string(&log_path).unwrap();
        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--supersede",
                "20261101-fixer-aaaaaa",
                "--supersedes",
                "1",
                "--status",
                "blocked",
                "--state",
                "reconciled-by-merge",
                "--reason",
                "the merge never happened",
            ],
            &config,
        );
        run(&args).unwrap();
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            before,
            "a dry run must not write"
        );

        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--supersede",
                "20261101-fixer-aaaaaa",
                "--supersedes",
                "1",
                "--status",
                "blocked",
                "--state",
                "reconciled-by-merge",
                "--reason",
                "the merge never happened",
                "--yes",
            ],
            &config,
        );
        run(&args).unwrap();
        let after = std::fs::read_to_string(&log_path).unwrap();
        assert!(after.contains("event=supersede"));
        assert!(after.contains("supersedes=1"));

        // Recording the same correction again appends nothing further.
        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--supersede",
                "20261101-fixer-aaaaaa",
                "--supersedes",
                "1",
                "--status",
                "blocked",
                "--state",
                "reconciled-by-merge",
                "--reason",
                "the merge never happened",
                "--yes",
            ],
            &config,
        );
        run(&args).unwrap();
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            after,
            "the same correction twice appends once"
        );
    }

    /// Card 20261122-b-40cb46: `--supersede --status done --yes` also
    /// rewrites the task's status file in the worktree it ran in — here an
    /// adopted `dispatch --into` round, whose own id has no worktree — and
    /// a dry run leaves that file alone.
    #[test]
    fn supersede_to_done_rewrites_the_lane_status_file() {
        let dir = temp_dir("supersede-rewrites-lane");
        let project = dir.join("project");
        let owner = "20261101-builder-aaaaaa";
        let adopted = "20261101-builder-bbbbbb";
        let status_path = project
            .join(".multiverse/worktrees")
            .join(owner)
            .join(".multiverse/tasks")
            .join(adopted)
            .join("status");
        std::fs::create_dir_all(status_path.parent().unwrap()).unwrap();
        std::fs::write(&status_path, "blocked\n").unwrap();
        let log = mv_state::log::ProjectLog::new(&project);
        log.append(&format!(
            "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={adopted}\trole=builder\t\
             branch=multiverse/{owner}"
        ))
        .unwrap();
        log.append(&format!(
            "2026-11-01T00:10:00+00:00\tevent=result\ttask={adopted}\tstatus=blocked\t\
             state=reconciled\trevisions=0"
        ))
        .unwrap();
        let config = write_config(&dir, &project, "sandbox");
        let words = |yes: bool| {
            let mut words = vec![
                "tasks",
                "sandbox",
                "--supersede",
                adopted,
                "--supersedes",
                "2",
                "--status",
                "done",
                "--state",
                "verified",
                "--reason",
                "the nexus re-ran the checks",
            ];
            if yes {
                words.push("--yes");
            }
            matches_cfg(&words, &config)
        };

        run(&words(false)).unwrap();
        assert_eq!(std::fs::read_to_string(&status_path).unwrap(), "blocked\n");

        run(&words(true)).unwrap();
        assert_eq!(std::fs::read_to_string(&status_path).unwrap(), "done\n");
    }

    #[test]
    fn supersede_refuses_an_unknown_ordinal() {
        let dir = temp_dir("supersede-unknown");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_result(&project, "20261101-fixer-bbbbbb");
        let config = write_config(&dir, &project, "sandbox");

        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--supersede",
                "20261101-fixer-bbbbbb",
                "--supersedes",
                "99",
                "--status",
                "blocked",
                "--state",
                "reconciled-by-merge",
                "--reason",
                "r",
                "--yes",
            ],
            &config,
        );
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 1);
        assert!(err.to_string().contains("has no outcome record at line 99"));
    }

    /// Backlog `20261206-b-696f73`: every `--supersede`/`--acknowledge`
    /// refusal past argument parsing exits with an exact code and leading
    /// text — 3 (`Failure::Config`) when the project to correct cannot be
    /// resolved, 1 (`Failure::Operation`) when the record or the request
    /// itself is refused — and writes nothing.
    #[test]
    fn supersede_and_acknowledge_refusals_carry_their_exact_exit_codes() {
        let dir = temp_dir("supersede-acknowledge-exit-codes");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let task = "20261101-fixer-ffffff";
        write_result(&project, task);
        let config = write_config(&dir, &project, "sandbox");
        let log_path = project.join(".multiverse/routing.log");
        let supersede = |extra: &[&str]| {
            let mut words = vec![
                "tasks",
                "--supersede",
                task,
                "--supersedes",
                "1",
                "--status",
                "blocked",
                "--state",
                "reconciled-by-merge",
            ];
            words.extend_from_slice(extra);
            matches_cfg(&words, &config)
        };
        let acknowledge = |extra: &[&str]| {
            let mut words = vec!["tasks", "--acknowledge", task];
            words.extend_from_slice(extra);
            matches_cfg(&words, &config)
        };
        let before = std::fs::read_to_string(&log_path).unwrap();
        let cases: Vec<(clap::ArgMatches, u8, String)> = vec![
            (
                supersede(&["sandbox", "--yes"]),
                1,
                format!("refusing to supersede {task}@line 1 with no reason"),
            ),
            (
                supersede(&["ghost", "--reason", "r", "--yes"]),
                3,
                "config error: unknown project \"ghost\"".to_string(),
            ),
            (
                acknowledge(&["one", "two", "--acknowledges", "1"]),
                3,
                "config error: --acknowledge marks one record in one project; name exactly one \
                 (got 2: one, two)."
                    .to_string(),
            ),
            (
                acknowledge(&["ghost", "--acknowledges", "1"]),
                3,
                "config error: unknown project \"ghost\"".to_string(),
            ),
            (
                acknowledge(&["sandbox", "--acknowledges", "99", "--yes"]),
                1,
                format!("{task} has no outcome record at line 99 to acknowledge."),
            ),
            (
                acknowledge(&["sandbox", "--acknowledges=-1", "--yes"]),
                1,
                format!("{task} has no outcome record at line -1 to acknowledge."),
            ),
        ];
        for (args, code, prefix) in cases {
            let err = run(&args).unwrap_err();
            assert_eq!(err.code(), code, "{err}");
            assert!(
                err.to_string().starts_with(&prefix),
                "{err:?} vs {prefix:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), before);

        // A second, different correction of the same target is refused
        // (1) rather than recorded beside the first.
        run(&supersede(&["sandbox", "--reason", "first", "--yes"])).unwrap();
        let after_first = std::fs::read_to_string(&log_path).unwrap();
        let mut words = vec![
            "tasks",
            "sandbox",
            "--supersede",
            task,
            "--supersedes",
            "1",
            "--status",
            "done",
            "--state",
            "verified",
            "--reason",
            "second",
            "--yes",
        ];
        let err = run(&matches_cfg(&words, &config)).unwrap_err();
        assert_eq!(err.code(), 1, "{err}");
        assert!(
            err.to_string().starts_with(&format!(
                "{task}@line 1 (2026-11-01T00:00:00+00:00) was already superseded with \
                 status=blocked state=reconciled-by-merge; refusing"
            )),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), after_first);

        // No project named and the cwd outside every configured project:
        // a refusal to span the fleet silently (3), for both flags.
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        words.retain(|word| *word != "sandbox");
        let guard = CwdGuard::set(&outside);
        let supersede_err = run(&matches_cfg(&words, &config)).unwrap_err();
        let acknowledge_err = run(&acknowledge(&["--acknowledges", "1"])).unwrap_err();
        drop(guard);
        for err in [supersede_err, acknowledge_err] {
            assert_eq!(err.code(), 3, "{err}");
            assert!(
                err.to_string().starts_with(
                    "config error: no project named, and cwd is outside every configured project"
                ),
                "{err}"
            );
        }
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), after_first);
    }

    #[test]
    fn acknowledge_dry_run_writes_nothing_and_yes_appends_once() {
        let dir = temp_dir("acknowledge-dry-run");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_result(&project, "20261101-fixer-cccccc");
        let config = write_config(&dir, &project, "sandbox");
        let log_path = project.join(".multiverse/routing.log");

        let before = std::fs::read_to_string(&log_path).unwrap();
        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--acknowledge",
                "20261101-fixer-cccccc",
                "--acknowledges",
                "1",
            ],
            &config,
        );
        run(&args).unwrap();
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            before,
            "a dry run must not write"
        );

        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--acknowledge",
                "20261101-fixer-cccccc",
                "--acknowledges",
                "1",
                "--yes",
            ],
            &config,
        );
        run(&args).unwrap();
        let after = std::fs::read_to_string(&log_path).unwrap();
        assert!(after.contains("event=acknowledged"));

        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--acknowledge",
                "20261101-fixer-cccccc",
                "--acknowledges",
                "1",
                "--yes",
            ],
            &config,
        );
        run(&args).unwrap();
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            after,
            "acknowledging twice appends once"
        );
    }

    #[test]
    fn supersede_rejects_a_tab_in_state_before_writing_anything() {
        let dir = temp_dir("supersede-field-injection");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_result(&project, "20261101-fixer-dddddd");
        let config = write_config(&dir, &project, "sandbox");
        let log_path = project.join(".multiverse/routing.log");
        let before = std::fs::read_to_string(&log_path).unwrap();

        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--supersede",
                "20261101-fixer-dddddd",
                "--supersedes",
                "1",
                "--status",
                "blocked",
                "--state",
                "a\tstatus=X",
                "--reason",
                "r",
                "--yes",
            ],
            &config,
        );
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 2);
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            before,
            "a --state value that could smuggle a field must write nothing"
        );
    }

    #[test]
    fn acknowledge_rejects_a_tab_in_task_before_writing_anything() {
        let dir = temp_dir("acknowledge-field-injection");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_result(&project, "20261101-fixer-eeeeee");
        let config = write_config(&dir, &project, "sandbox");
        let log_path = project.join(".multiverse/routing.log");
        let before = std::fs::read_to_string(&log_path).unwrap();

        let args = matches_cfg(
            &[
                "tasks",
                "sandbox",
                "--acknowledge",
                "20261101-fixer-eeeeee\tstatus=X",
                "--acknowledges",
                "1",
                "--yes",
            ],
            &config,
        );
        let err = run(&args).unwrap_err();
        assert_eq!(err.code(), 2);
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            before,
            "a --acknowledge value that could smuggle a field must write nothing"
        );
    }

    #[test]
    fn lists_task_directories_by_status_absence_means_running() {
        let root = temp_dir("list");
        let tasks_dir = root.join(".multiverse/tasks");
        // The listing's task universe comes from `routing.log` (mirroring
        // Python's `read_log`), not from `.multiverse/tasks` directly — so
        // every task here needs its own `dispatch` line, matching what a
        // real dispatch always writes before anything else.
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-abcdef\t\
                 branch=\trole=fixer\taccount=test-seat",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:01+00:00\tevent=dispatch\ttask=20261101-fixer-123456\t\
                 branch=\trole=fixer\taccount=test-seat",
            )
            .unwrap();
        std::fs::create_dir_all(tasks_dir.join("20261101-fixer-abcdef")).unwrap();
        std::fs::write(
            tasks_dir.join("20261101-fixer-abcdef").join("status"),
            "done\n",
        )
        .unwrap();
        std::fs::create_dir_all(tasks_dir.join("20261101-fixer-123456")).unwrap();

        let args = matches(&["tasks"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let args = matches(&["tasks", "--status", "running"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let args = matches(&["tasks", "--task", "20261101-fixer-abcdef"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
    }

    #[test]
    fn a_loose_file_and_a_pre_log_directory_never_become_rows() {
        // Card 20261102-b-1b2d80: a large real project
        // had 34 stray `<id>-result.md` files sitting directly under
        // `.multiverse/tasks/` rather than inside their own `<id>/`
        // directory, and another real project had task
        // directories whose dispatch predated the routing log's earliest
        // surviving entry. A directory scan picked up both as if they were
        // real tasks — the generic task-id pattern a loose file's own name
        // can satisfy, and a directory on disk existing independently of
        // any log entry. Neither should ever become a row once the task
        // universe is sourced from the log instead (`build_rows`'s own doc
        // comment).
        let root = temp_dir("list-phantom-tasks");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-real01\t\
                 branch=\trole=fixer\taccount=test-seat",
            )
            .unwrap();
        // The loose file: same directory level as a real task dir, never
        // its own `<id>/status` layout.
        write(
            &root.join(".multiverse/tasks/20260101-fixer-ffffff-result.md"),
            "leftover content from some earlier mistake\n",
        );
        // The pre-log directory: a real `<id>/status` layout, but no
        // routing-log entry of its own at all.
        write(
            &root.join(".multiverse/tasks/20250101-explorer-999999/status"),
            "done",
        );

        let args = matches(&["tasks"]);
        let (rows, needs_look) = listing_rows(&root, &args, Some(&[]));
        let ids: Vec<&str> = rows.iter().map(|row| row.task_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["20261101-fixer-real01"],
            "only the logged task may ever become a row"
        );
        assert_eq!(needs_look, 1, "the one real task is still awaiting/flagged");
    }

    #[test]
    fn a_missing_task_directory_is_an_empty_list_not_an_error() {
        let root = temp_dir("missing");
        let args = matches(&["tasks"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
    }

    #[test]
    fn open_backlog_is_listed_when_there_are_no_dispatched_tasks() {
        // Python `cmd_tasks` (`cli.py:7662-7680`) prints an `open backlog:`
        // section; Rust used to print `no tasks found` and hide the cards.
        // Found via `conformance/diff_fuzz.py` seed 9000.
        let root = temp_dir("open-backlog");
        mv_state::backlog::add(
            &root,
            "fix the thing",
            "sandbox",
            "",
            None,
            None,
            None,
            "P2",
            None,
        )
        .unwrap();
        let items = mv_state::backlog::read_items(&root, true);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "fix the thing");
        assert_eq!(items[0].priority, "P2");
        let args = matches(&["tasks"]);
        let (rows, _) = listing_rows(&root, &args, Some(&[]));
        assert!(rows.is_empty(), "backlog cards are not dispatched tasks");
    }

    #[test]
    fn open_backlog_ties_break_by_creation_order_not_item_id() {
        // Python's tie-break for two open items sharing a priority and a
        // second-granularity `created_at` is `sorted()`'s own stability,
        // i.e. creation/log order. A previous Rust version added the
        // item id as an explicit third sort key, which tie-broke by the
        // id's random-looking hex suffix instead -- unrelated to creation
        // order, and observed to disagree with Python at seed 12000.
        use time::macros::datetime;

        let root = temp_dir("open-backlog-tie-break");
        let when = datetime!(2026-11-03 12:00:00 UTC);
        mv_state::backlog::add(
            &root,
            "first created",
            "sandbox",
            "",
            None,
            None,
            None,
            "P2",
            Some(when),
        )
        .unwrap();
        mv_state::backlog::add(
            &root,
            "second created",
            "sandbox",
            "",
            None,
            None,
            None,
            "P2",
            Some(when),
        )
        .unwrap();

        let mut items = mv_state::backlog::read_items(&root, true);
        assert_eq!(
            items[0].created_at, items[1].created_at,
            "ties require equal timestamps"
        );
        sort_open_backlog(&mut items);
        assert_eq!(
            items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            vec!["first created", "second created"],
        );
    }

    #[test]
    fn open_backlog_ties_break_by_creation_order_even_when_item_ids_sort_the_other_way() {
        // The test above builds its two items through `backlog::add`,
        // whose random-hex `item` id makes it a coin flip against the bug
        // this guards: the old third sort key (`item` id) agreed with
        // creation order about as often as it disagreed. Pin the ids
        // explicitly, in the opposite order from creation, so a
        // reintroduced `item`-id tie-break fails this test every run, not
        // only at seed 12000.
        fn item(id: &str, title: &str) -> mv_state::backlog::BacklogItem {
            mv_state::backlog::BacklogItem {
                item: id.to_string(),
                state: "open".to_string(),
                priority: "P2".to_string(),
                title: title.to_string(),
                why: String::new(),
                due: String::new(),
                role: String::new(),
                source: String::new(),
                by: String::new(),
                evidence: String::new(),
                created_at: "2026-11-03T12:00:00+00:00".to_string(),
                updated_at: "2026-11-03T12:00:00+00:00".to_string(),
                annotations: Vec::new(),
                options: Vec::new(),
                recommendation: None,
                task_id: String::new(),
                covers_card: false,
                ordinary: false,
                notes_at_link: 0,
            }
        }

        let mut items = vec![
            item("zzzzzz", "first created"),
            item("aaaaaa", "second created"),
        ];
        sort_open_backlog(&mut items);
        assert_eq!(
            items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            vec!["first created", "second created"],
            "creation order must win the tie even when the item id sorts the other way"
        );
    }

    fn write_dispatch_log(root: &Path, task: &str) {
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tbranch=\trole=explorer"
            ))
            .unwrap();
    }

    #[test]
    fn reconcile_records_a_settled_unrecorded_task_and_reports_the_count() {
        // Was refused outright before this task ported `--reconcile`
        // (card 20261102-b-fde23e); now it should actually write the
        // missing outcome and say so, mirroring `cmd_tasks`'s own
        // `recorded N outcome(s) that were finished but unlogged` line.
        let root = temp_dir("reconcile-settled");
        write_dispatch_log(&root, "20261101-explorer-aaaaaa");
        std::fs::create_dir_all(root.join(".multiverse/tasks/20261101-explorer-aaaaaa")).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20261101-explorer-aaaaaa/status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20261101-explorer-aaaaaa/result.md"),
            "# Result\ndone.\n",
        )
        .unwrap();

        let args = matches(&["tasks", "--reconcile"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(
                "event=result\ttask=20261101-explorer-aaaaaa\tstatus=done\tstate=reconciled"
            ),
            "the settled task's outcome must actually be recorded: {log:?}"
        );
    }

    #[test]
    fn reconcile_records_a_done_task_with_no_result_md_and_it_stops_needing_a_look() {
        // Scout `20261117-scout-9c0832` rank 2: before this fix,
        // `is_tasks_reconcile_candidate` silently refused a `done` status
        // with no usable `result.md`, so the row stayed `unrecorded`/
        // flagged "* need a look" forever — even though `classify`'s own
        // note claimed `--reconcile` would fix it. No command could ever
        // clear it short of hand-editing the task directory.
        let root = temp_dir("reconcile-done-without-result");
        write_dispatch_log(&root, "20261101-explorer-ffffff");
        std::fs::create_dir_all(root.join(".multiverse/tasks/20261101-explorer-ffffff")).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20261101-explorer-ffffff/status"),
            "done",
        )
        .unwrap();
        // Deliberately no result.md at all.

        let before = matches(&["tasks"]);
        let (_, needs_look_before) = listing_rows(&root, &before, Some(&[]));
        assert_eq!(
            needs_look_before, 1,
            "an unrecorded done task with no result.md starts out flagged"
        );

        let args = matches(&["tasks", "--reconcile"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(
                "event=result\ttask=20261101-explorer-ffffff\tstatus=done\tstate=done-without-result"
            ),
            "the done-but-no-result task must be recorded, carrying that annotation: {log:?}"
        );

        let after = matches(&["tasks"]);
        let (_, needs_look_after) = listing_rows(&root, &after, Some(&[]));
        assert_eq!(
            needs_look_after, 0,
            "once --reconcile has recorded it, the task must no longer need a look"
        );
    }

    #[test]
    fn reconcile_with_read_only_never_writes() {
        let root = temp_dir("reconcile-read-only");
        write_dispatch_log(&root, "20261101-explorer-bbbbbb");
        std::fs::create_dir_all(root.join(".multiverse/tasks/20261101-explorer-bbbbbb")).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks/20261101-explorer-bbbbbb/status"),
            "done",
        )
        .unwrap();
        let before = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();

        let args = matches(&["tasks", "--reconcile", "--read-only"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let after = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(before, after, "--read-only must never record an outcome");
    }

    #[test]
    fn reconcile_with_an_unknown_task_reports_not_found() {
        let root = temp_dir("reconcile-task-not-found");
        write_dispatch_log(&root, "20261101-explorer-cccccc");

        let args = matches(&["tasks", "--reconcile", "--task", "20261101-explorer-zzzzzz"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        // Nothing to assert on stdout here without capturing it; the real
        // assertion is that this does not panic and records nothing.
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("state=reconciled"));
    }

    #[test]
    fn reconcile_with_task_filters_to_only_that_task() {
        let root = temp_dir("reconcile-task-filter");
        write_dispatch_log(&root, "20261101-explorer-dddddd");
        write_dispatch_log(&root, "20261101-explorer-eeeeee");
        for task in ["20261101-explorer-dddddd", "20261101-explorer-eeeeee"] {
            std::fs::create_dir_all(root.join(".multiverse/tasks").join(task)).unwrap();
            std::fs::write(
                root.join(".multiverse/tasks").join(task).join("status"),
                "done",
            )
            .unwrap();
            std::fs::write(
                root.join(".multiverse/tasks").join(task).join("result.md"),
                "# Result\ndone.\n",
            )
            .unwrap();
        }

        let args = matches(&["tasks", "--reconcile", "--task", "20261101-explorer-dddddd"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("task=20261101-explorer-dddddd\tstatus=done\tstate=reconciled"));
        assert!(!log.contains("task=20261101-explorer-eeeeee\tstatus=done\tstate=reconciled"));
    }

    #[test]
    fn close_stranded_records_an_awaiting_task_and_leaves_a_running_one_alone() {
        // Card 20261102-b-fde23e: was refused outright before this task
        // ported `--close-stranded`.
        let root = temp_dir("close-stranded-cli");
        write_dispatch_log(&root, "20261101-explorer-aaaaaa");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-bbbbbb\t\
                 branch=multiverse/20261101-fixer-bbbbbb\trole=fixer",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=started\ttask=20261101-fixer-bbbbbb\tpane=w1:p1",
            )
            .unwrap();

        let args = matches(&["tasks", "--close-stranded", "--yes"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&["w1:p1"]), None).is_ok());

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains(
            "event=result\ttask=20261101-explorer-aaaaaa\tstatus=failed\tstate=no-branch-expected"
        ));
        assert!(
            !log.contains("task=20261101-fixer-bbbbbb\tstatus="),
            "a task with a live agent is RUNNING, not stranded, and must never be closed"
        );
    }

    #[test]
    fn close_stranded_dry_run_writes_nothing() {
        let root = temp_dir("close-stranded-dry-run");
        write_dispatch_log(&root, "20261101-explorer-cccccc");
        let before = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();

        let args = matches(&["tasks", "--close-stranded"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let after = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(before, after, "a dry run must never write");
    }

    #[test]
    fn close_stranded_with_read_only_never_writes() {
        let root = temp_dir("close-stranded-read-only");
        write_dispatch_log(&root, "20261101-explorer-gggggg");
        let before = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();

        let args = matches(&["tasks", "--close-stranded", "--yes", "--read-only"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());

        let after = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert_eq!(before, after, "--read-only must never record an outcome");
    }

    #[test]
    fn reclaimable_closes_a_live_recorded_clean_pane_with_yes() {
        let root = temp_dir("reclaimable-cli");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-dddddd\t\
                 branch=main\trole=fixer",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask=20261101-fixer-dddddd\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1",
            )
            .unwrap();

        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_label("w1:p1", "fixer · 20261101-fixer-dddddd");
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert!(
            agents.list().is_empty(),
            "a live, recorded, clean-lane pane must be closed"
        );
    }

    #[test]
    fn reclaimable_dry_run_closes_nothing() {
        let root = temp_dir("reclaimable-dry-run");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-eeeeee\t\
                 branch=main\trole=fixer",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask=20261101-fixer-eeeeee\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1",
            )
            .unwrap();

        let args = matches(&["tasks", "--reclaimable"]);
        let mut agents = FakeAgents::new(&["w1:p1"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert_eq!(
            agents.list(),
            vec![mv_state::tasks::LiveAgent {
                pane_id: "w1:p1".to_string()
            }],
            "a dry run must never close a pane"
        );
    }

    /// Task `20261225-builder-d41830`: a failed start's pane with no agent
    /// in it is still open, so it is closed with `--yes`, never recorded as
    /// a stale pane. One whose agent is working is left alone, and so is one
    /// that shows a usage-limit dialog or could not be read (task
    /// `20261225-builder-f9a816`).
    #[test]
    fn reclaimable_closes_an_open_failed_start_pane_only_with_yes() {
        // Revert mutation: drop the `failed_start_panes` call in
        // `reclaimable_and_report`.
        const TASK: &str = "20261220-scout-aaaaaa";
        const DEAD: Option<&str> = Some("host % codex --sandbox 'workspace-wri\nquote> ");
        let dialog = Some(include_str!(
            "../../../../tests/fixtures/rate-limit/codex-out-of-credits.txt"
        ));
        let cases: [(&[&str], bool, Option<&str>, bool); 7] = [
            (&["--yes"], false, DEAD, true),
            (&["--yes"], false, Some(""), true),
            (&[], false, DEAD, false),
            (&["--yes", "--read-only"], false, DEAD, false),
            (&["--yes"], true, DEAD, false),
            (&["--yes"], false, dialog, false),
            (&["--yes"], false, None, false),
        ];
        for (flags, working, screen, closes) in cases {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path();
            let log = mv_state::log::ProjectLog::new(root);
            for line in [
                format!("event=dispatch\ttask={TASK}\trole=scout\tagent=demo-scou-gk"),
                format!("event=pane\ttask={TASK}\tpane=w1:p1"),
                format!(
                    "event=result\ttask={TASK}\tstatus=failed\tstate=failed-to-start\t\
                     revisions=0\tpane=w1:p1\treason=never-started"
                ),
            ] {
                log.append(&format!("2026-12-20T00:00:00+00:00\t{line}"))
                    .unwrap();
            }
            let before = std::fs::read(log.path()).unwrap();
            let mut agents = FakeAgents::new(&[]).with_label("w1:p1", &format!("scout {TASK}"));
            if let Some(screen) = screen {
                agents = agents.with_visible("w1:p1", screen);
            }
            if working {
                agents.panes.push(LiveAgentStatus {
                    pane_id: "w1:p1".to_string(),
                    name: Some("demo-scou-gk".to_string()),
                    status: Some(AgentState::Working),
                });
            }
            let mut argv = vec!["tasks", "--no-reconcile", "--reclaimable"];
            argv.extend(flags);
            assert!(list(root, None, &matches(&argv), &mut agents, None).is_ok());
            assert_eq!(
                agents.labels.is_empty(),
                closes,
                "{flags:?}, working: {working}, screen: {screen:?}"
            );
            assert_eq!(
                std::fs::read(log.path()).unwrap(),
                before,
                "{flags:?}: no stale-pane line for a pane that is open"
            );
        }
    }

    /// Cards `20261230-b-e5d490` and `20261230-b-bfa520`. Drop the
    /// `holds_unsent_text` check from `failed_starts_and_report` and from
    /// `close_failed_start`, and the panes with text in them close. Let an
    /// unknown box keep the pane of an ordinary failed start and it stays.
    #[test]
    fn reclaimable_keeps_a_failed_start_with_text_in_its_input_line() {
        const TASK: &str = "20261220-scout-aaaaaa";
        // The footer is faint, as in `input_line`'s own Codex screen: in a box
        // without a background only that tells it from a draft.
        const DRAFT: &str =
            "Ready >\n› half a line\n\n  \u{1b}[2msample-model · 90% left\u{1b}[0m\n";
        const EMPTY: &str = "Ready >\n› \n\n  \u{1b}[2msample-model · 90% left\u{1b}[0m\n";
        let held = format!("{}: someone is typing", mv_state::tasks::BRIEF_HELD);
        for (reason, occupied, screen, closes) in [
            (held.as_str(), true, DRAFT, false),
            (held.as_str(), false, DRAFT, false),
            (held.as_str(), true, EMPTY, true),
            (held.as_str(), false, EMPTY, true),
            (held.as_str(), true, "a splash", false),
            // The agent has exited, and its box with it.
            (held.as_str(), false, "host % ", true),
            ("start-error", true, DRAFT, false),
            ("start-error", false, DRAFT, false),
            ("start-error", true, EMPTY, true),
            ("start-error", true, "a splash", true),
            ("start-error", false, "host % ", true),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path();
            let config = crate::commands::load_config_str(
                &format!(
                    "[accounts.seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\n\
                     config_dir = {:?}\nshort = 'cx'\n[projects.demo]\npath = {:?}\n",
                    root.join("vendor").to_str().unwrap(),
                    root.to_str().unwrap()
                ),
                &root.join("config.toml"),
            )
            .unwrap();
            let log = mv_state::log::ProjectLog::new(root);
            for line in [
                format!(
                    "event=dispatch\ttask={TASK}\trole=scout\taccount=seat\tagent=demo-scou-cx"
                ),
                format!(
                    "event=result\ttask={TASK}\tstatus=failed\tstate=failed-to-start\t\
                     revisions=0\tpane=w1:p1\treason={reason}"
                ),
            ] {
                log.append(&format!("2026-12-20T00:00:00+00:00\t{line}"))
                    .unwrap();
            }
            let mut agents = FakeAgents::new(&[])
                .with_label("w1:p1", &format!("scout {TASK}"))
                .with_visible("w1:p1", screen);
            if occupied {
                agents.panes.push(LiveAgentStatus {
                    pane_id: "w1:p1".to_string(),
                    name: Some("demo-scou-cx".to_string()),
                    status: Some(AgentState::Idle),
                });
            }
            let argv = ["tasks", "--no-reconcile", "--reclaimable", "--yes"];
            assert!(list(root, None, &matches(&argv), &mut agents, Some(&config)).is_ok());
            assert_eq!(
                agents.labels.is_empty(),
                closes,
                "{reason}, occupied: {occupied}, screen: {screen:?}"
            );
        }
    }

    #[test]
    fn reclaimable_read_only_with_yes_still_closes_and_writes_nothing() {
        let root = temp_dir("reclaimable-read-only");
        let log = mv_state::log::ProjectLog::new(&root);
        log.append(
            "2026-12-04T00:00:00Z\tevent=dispatch\ttask=20261204-critic-aaaaaa\trole=critic",
        )
        .unwrap();
        log.append("2026-12-04T00:01:00Z\tevent=result\ttask=20261204-critic-aaaaaa\tstatus=done\tstate=done\tpane=w1:p1").unwrap();
        let before = std::fs::read(log.path()).unwrap();
        let args = matches(&["tasks", "--read-only", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Idle);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert_eq!(agents.list().len(), 1);
        assert_eq!(std::fs::read(log.path()).unwrap(), before);
    }

    /// `--reclaimable` without `--yes` previews the pane close and lists
    /// leftovers; it never closes the pane and never signals the leftover.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reclaimable_without_yes_previews_and_signals_nothing() {
        let root = temp_dir("reclaimable-leftover-dry");
        let task_id = "20261101-fixer-ffffff";
        mv_state::log::ProjectLog::new(&root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
                 branch=multiverse/{task_id}\trole=fixer"
            ))
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(&format!(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask={task_id}\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1"
            ))
            .unwrap();
        // `reclaim_lane_checks`'s own clean-lane gate treats a still-live
        // pane with no terminal status file as a live occupant it must
        // protect (`lane_clean_for_reclaim`) — a real dispatched task
        // always has this file too, so write it here for the same reason
        // `init_clean_lane` exists: without it the candidate silently
        // never reaches `reclaimable_panes` at all.
        write(
            &root.join(".multiverse/tasks").join(task_id).join("status"),
            "done\n",
        );
        let lane = init_clean_lane(&root.join(".multiverse/worktrees").join(task_id));
        let mut child = LaneChild::sleep_in(&lane);
        inject_lane_process(&lane, &child);

        let args = matches(&["tasks", "--reclaimable"]);
        let mut agents = FakeAgents::new(&["w1:p1"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert_eq!(
            agents.list(),
            vec![mv_state::tasks::LiveAgent {
                pane_id: "w1:p1".to_string()
            }],
            "without --yes must never close the pane"
        );
        assert!(
            child.not_signalled(),
            "leftover listing must never signal the lane process"
        );
    }

    /// After a successful close, leftovers stay running. `--reclaimable
    /// --yes` closes the pane and lists the leftover; the operator ends
    /// it by hand.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reclaimable_yes_closes_the_pane_and_leaves_the_lane_process() {
        let root = temp_dir("reclaimable-leftover-yes");
        let task_id = "20261101-fixer-gggggg";
        mv_state::log::ProjectLog::new(&root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
                 branch=multiverse/{task_id}\trole=fixer"
            ))
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(&format!(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask={task_id}\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1"
            ))
            .unwrap();
        write(
            &root.join(".multiverse/tasks").join(task_id).join("status"),
            "done\n",
        );
        let lane = init_clean_lane(&root.join(".multiverse/worktrees").join(task_id));
        let mut child = LaneChild::sleep_in(&lane);
        inject_lane_process(&lane, &child);

        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_label("w1:p1", &format!("fixer · {task_id}"))
            .with_cwd("w1:p1", lane.clone());
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert!(
            agents.list().is_empty(),
            "a live, recorded, clean-lane pane must still be closed"
        );
        assert!(
            child.not_signalled(),
            "--reclaimable --yes must never signal the lane process"
        );
    }

    /// Makes `child`, `sleep` with its cwd in `lane`, the one process
    /// `reap_lane_notes` sees on this test's thread (card
    /// `20261123-b-c2b3f1`) — the real host-wide probe never runs here.
    #[cfg(unix)]
    fn inject_lane_process(lane: &Path, child: &LaneChild) {
        let row = child.row(lane, "sleep");
        super::LANE_PROCESS_TABLE.with(|table| *table.borrow_mut() = vec![row]);
    }

    #[cfg(unix)]
    fn recorded_done_lane(root: &Path, task_id: &str) -> PathBuf {
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
                 branch=multiverse/{task_id}\trole=fixer"
            ))
            .unwrap();
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask={task_id}\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1"
            ))
            .unwrap();
        write(
            &root.join(".multiverse/tasks").join(task_id).join("status"),
            "done\n",
        );
        init_clean_lane(&root.join(".multiverse/worktrees").join(task_id))
    }

    /// `--reclaimable --yes` closes the pane and leaves the leftover
    /// running — the `tail -f` a Claude lane leaves behind used to outlive
    /// the close and block `--merge`; the operator ends it by hand.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reclaimable_yes_closes_the_pane_and_leaves_the_lane_leftover() {
        let root = temp_dir("reclaimable-yes-leftover");
        let task_id = "20261101-fixer-hhhhhh";
        let lane = recorded_done_lane(&root, task_id);
        let mut child = LaneChild::sleep_in(&lane);
        inject_lane_process(&lane, &child);

        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_label("w1:p1", &format!("fixer · {task_id}"))
            .with_cwd("w1:p1", lane.clone());
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert!(agents.list().is_empty(), "the pane must still be closed");
        assert!(
            child.not_signalled(),
            "--reclaimable --yes must never signal the closed lane's leftover"
        );
    }

    /// Without `--yes` nothing closes and the leftover is only ever listed.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reclaimable_without_yes_never_signals_a_leftover() {
        let root = temp_dir("reclaimable-no-yes-leftover");
        let task_id = "20261101-fixer-iiiiii";
        let lane = recorded_done_lane(&root, task_id);
        let mut child = LaneChild::sleep_in(&lane);
        inject_lane_process(&lane, &child);

        let args = matches(&["tasks", "--reclaimable"]);
        let mut agents = FakeAgents::new(&["w1:p1"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert!(
            child.not_signalled(),
            "a preview must never signal the lane's leftover"
        );
    }

    /// A recorded lane whose pane is already gone lands in "stale
    /// bookkeeping"; leftovers there are listed and never signalled.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reclaimable_lists_a_stale_lane_leftover_and_signals_nothing() {
        let root = temp_dir("reclaimable-stale-leftover");
        let task_id = "20261101-fixer-jjjjjj";
        let lane = recorded_done_lane(&root, task_id);
        let mut child = LaneChild::sleep_in(&lane);
        inject_lane_process(&lane, &child);

        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w9:p9"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert!(
            child.not_signalled(),
            "a stale leftover must never be signalled"
        );
    }

    /// Card `20261124-b-8b4bba` proof: `--reclaimable --yes` on a dead
    /// lane uses `--merge`'s own ssh classifier for the leftover listing.
    /// The snapshot shows each of three ssh processes only as `ssh`
    /// (macOS's `comm=`); their full command lines say a `docker --context`
    /// ControlMaster, a `-W` proxy, and an interactive session. None is
    /// signalled, and nothing asks a master to `-O exit`.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reclaimable_lists_ssh_mux_and_w_proxy_and_never_signals() {
        use crate::commands::worktrees::LEFTOVER_ARGS;
        let root = temp_dir("reclaimable-leftover-ssh");
        let task_id = "20261101-fixer-kkkkkk";
        let lane = recorded_done_lane(&root, task_id);
        let mut master = LaneChild::sleep_in(&lane);
        let mut proxy = LaneChild::sleep_in(&lane);
        let mut session = LaneChild::sleep_in(&lane);
        let rows = vec![
            master.row(&lane, "ssh"),
            proxy.row(&lane, "ssh"),
            session.row(&lane, "ssh"),
        ];
        super::LANE_PROCESS_TABLE.with(|table| *table.borrow_mut() = rows);
        LEFTOVER_ARGS.with(|args| {
            let mut args = args.borrow_mut();
            args.insert(
                master.id(),
                "ssh -o ControlMaster=auto -o ControlPath=/tmp/cm-kkkkkk -o \
                 ControlPersist=15m -- host docker system dial-stdio"
                    .to_string(),
            );
            args.insert(proxy.id(), "ssh -W [192.0.2.5]:22 jump".to_string());
            args.insert(session.id(), "ssh build-host".to_string());
        });

        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w9:p9"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert!(master.not_signalled(), "the mux master must survive");
        assert!(proxy.not_signalled(), "the -W proxy must survive");
        assert!(
            session.not_signalled(),
            "an interactive ssh must never be signaled"
        );
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn minimal_config(projects_toml: &str) -> String {
        crate::commands::native_paths(&format!(
            "[accounts.seat]\n\
             kind = \"codex\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:test\"\n\n\
             {projects_toml}\n\
             [roles.scout]\n\
             write_scope = \"none\"\n\
             effort = \"low\"\n\
             on_exhausted = \"queue\"\n\
             skills = []\n\n\
             [roles.scout.models]\n\
             codex = \"gpt-test\"\n"
        ))
    }

    /// Card `20261102-b-d10803`: `config.projects` is a `BTreeMap`, so
    /// iterating it directly would print `alpha` before `zeta` regardless
    /// of which one `config.toml` declared first — `projects_in_
    /// declaration_order` must return the file's own order instead.
    #[test]
    fn projects_in_declaration_order_follows_the_config_file_not_the_alphabet() {
        let base = temp_dir("declaration-order");
        let zeta = base.join("zeta");
        let alpha = base.join("alpha");
        std::fs::create_dir_all(&zeta).unwrap();
        std::fs::create_dir_all(&alpha).unwrap();

        let config_path = base.join("config.toml");
        write(
            &config_path,
            &minimal_config(&format!(
                "[projects.zeta]\n\
                 path = {:?}\n\n\
                 [projects.zeta.chains]\n\
                 scout = [\"seat\"]\n\n\
                 [projects.alpha]\n\
                 path = {:?}\n\n\
                 [projects.alpha.chains]\n\
                 scout = [\"seat\"]\n\n",
                zeta.display(),
                alpha.display()
            )),
        );

        let args = matches(&["tasks", "--config", config_path.to_str().unwrap()]);
        let config = super::super::load_config(&args).unwrap();
        let names: Vec<&str> = projects_in_declaration_order(&config)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["zeta", "alpha"]);
    }

    /// The fallback `run` takes when cwd resolves to no project at all —
    /// not a configured project's path, and no `.multiverse/` ancestor
    /// either, which is exactly how Herdr invokes a global-context action
    /// (card 20261102-b-2691da). Every configured project must still show
    /// up, not just the one `cwd` happens to be nearest to.
    #[test]
    fn list_fleet_covers_every_configured_project() {
        let base = temp_dir("fleet-covers-every-project");
        let alpha = base.join("alpha");
        let beta = base.join("beta");
        write(
            &alpha
                .join(".multiverse/tasks/20261101-fixer-aaaaaa")
                .join("status"),
            "done\n",
        );
        std::fs::create_dir_all(&beta).unwrap();

        let config_path = base.join("config.toml");
        write(
            &config_path,
            &minimal_config(&format!(
                "[projects.alpha]\n\
                 path = {:?}\n\n\
                 [projects.alpha.chains]\n\
                 scout = [\"seat\"]\n\n\
                 [projects.beta]\n\
                 path = {:?}\n\n\
                 [projects.beta.chains]\n\
                 scout = [\"seat\"]\n\n",
                alpha.display(),
                beta.display()
            )),
        );

        let args = matches(&["tasks", "--config", config_path.to_str().unwrap()]);
        assert!(list_fleet(&args, &mut FakeAgents::new(&[])).is_ok());
    }

    /// Card 20261102-b-f507d9: `run` had no hub-widens-to-fleet rule, so a
    /// bare `tasks`/`tasks --reconcile` run from inside the hub project's
    /// own directory only scoped to that one project. `list_hub_widened`
    /// is the silent (no-preamble) widening `run` falls back to for that
    /// case instead of `list`-ing just the hub; this pins that it covers
    /// every configured project the same way `list_fleet` does.
    #[test]
    fn list_hub_widened_covers_every_configured_project() {
        let base = temp_dir("hub-widened-covers-every-project");
        let alpha = base.join("alpha");
        let beta = base.join("beta");
        write(
            &alpha
                .join(".multiverse/tasks/20261101-fixer-aaaaaa")
                .join("status"),
            "done\n",
        );
        std::fs::create_dir_all(&beta).unwrap();

        let config_path = base.join("config.toml");
        write(
            &config_path,
            &minimal_config(&format!(
                "[projects.alpha]\n\
                 path = {:?}\n\n\
                 [projects.alpha.chains]\n\
                 scout = [\"seat\"]\n\n\
                 [projects.beta]\n\
                 path = {:?}\n\n\
                 [projects.beta.chains]\n\
                 scout = [\"seat\"]\n\n",
                alpha.display(),
                beta.display()
            )),
        );

        let args = matches(&["tasks", "--config", config_path.to_str().unwrap()]);
        assert!(list_hub_widened(&args, &mut FakeAgents::new(&[])).is_ok());
    }

    #[test]
    fn list_fleet_reports_an_unfilled_project_path_instead_of_erroring() {
        let base = temp_dir("fleet-unfilled-path");
        let config_path = base.join("config.toml");
        write(
            &config_path,
            &minimal_config(
                "[projects.alpha]\n\
                 path = \"<<PLACEHOLDER: path>>\"\n\n",
            ),
        );

        let args = matches(&["tasks", "--config", config_path.to_str().unwrap()]);
        assert!(list_fleet(&args, &mut FakeAgents::new(&[])).is_ok());
    }

    #[test]
    fn list_fleet_on_an_empty_fleet_is_a_config_error_not_a_panic() {
        let base = temp_dir("fleet-no-projects");
        let config_path = base.join("config.toml");
        write(&config_path, &minimal_config(""));

        let args = matches(&["tasks", "--config", config_path.to_str().unwrap()]);
        let err = list_fleet(&args, &mut FakeAgents::new(&[])).unwrap_err();
        assert!(err.to_string().contains("no projects configured"));
    }

    #[test]
    fn a_result_event_is_recorded_with_its_routing_log_line() {
        let root = temp_dir("recorded");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=fixer\taccount=old-seat\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=done\n",
        );
        write(
            &root.join(".multiverse/tasks/20250101-fixer-aaaaaa/status"),
            "done",
        );
        let (events, _order) = gather_task_events(&root);
        let (state, suffix, flagged, note) = classify(
            events.get("20250101-fixer-aaaaaa"),
            Some(TaskStatus::Done),
            None,
            None,
            Some(&[]),
        );
        assert_eq!(state, "recorded");
        assert_eq!(suffix, "done #3");
        assert!(!flagged);
        assert!(note.is_none());
    }

    /// Card `20261225-b-d9cf34`: the listing shows an adopted lane as running.
    #[test]
    fn a_started_after_a_failed_start_reads_as_running_not_recorded() {
        let dir = mv_core::test_support::private_tempdir();
        let task = "20261220-builder-aaaaaa";
        write(
            &dir.path().join(".multiverse/routing.log"),
            &format!(
                "2026-12-20T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\taccount=seat\n\
                 2026-12-20T00:06:00+00:00\tevent=result\ttask={task}\tstatus=failed\tstate=failed-to-start\n\
                 2026-12-20T00:00:00+00:00\tevent=started\ttask={task}\tpane=w1:p1\n"
            ),
        );
        let (events, _order) = gather_task_events(dir.path());
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Working),
        }];
        let (state, ..) = classify(events.get(task), None, None, None, Some(&live));
        assert_eq!(state, "running");
    }

    /// Card `20261230-b-f84818`. Revert: match by pane id alone in
    /// `TaskEvents::own_agent`, and an unfinished run is listed with the
    /// state of whoever has its old pane id now.
    #[test]
    fn a_run_whose_pane_id_is_another_agents_now_is_not_listed_with_its_state() {
        let dir = mv_core::test_support::private_tempdir();
        let task = "20260101-scout-aaaaaa";
        let log = format!(
            "2026-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\tagent=agent-a\n\
             2026-01-01T00:00:01Z\tevent=started\ttask={task}\tpane=w1:p1\n"
        );
        let later = "2026-01-02T00:00:00Z\tevent=started\ttask=20260102-scout-bbbbbb\tpane=w1:p1\n";
        for (log, name, own) in [
            (log.clone(), Some("agent-a"), true),
            (log.clone(), None, true),
            (log.clone(), Some("agent-b"), false),
            (format!("{log}{later}"), Some("agent-a"), false),
        ] {
            write(&dir.path().join(".multiverse/routing.log"), &log);
            let (events, _order) = gather_task_events(dir.path());
            for status in [AgentState::Working, AgentState::Idle] {
                let live = [LiveAgentStatus {
                    pane_id: "w1:p1".into(),
                    name: name.map(str::to_string),
                    status: Some(status),
                }];
                let listed = |file| classify(events.get(task), file, None, None, Some(&live));
                let (state, _, _, note) = listed(None);
                let shown = match (own, status) {
                    (false, _) => "awaiting",
                    (true, AgentState::Working) => "running",
                    (true, _) => "stalled",
                };
                assert_eq!(state, shown, "{name:?}");
                if !own {
                    let note = note.unwrap();
                    assert!(note.contains("another agent's now"), "{note}");
                }
                let (_, _, _, note) = listed(Some(TaskStatus::Done));
                let note = note.unwrap();
                assert_eq!(note.contains("its pane is gone"), !own, "{note}");
            }
        }
    }

    /// Card `20261118-b-c328a3` M2: the same crash window
    /// `close_stranded_leaves_a_live_pane_alone_when_only_event_pane_was_recorded`
    /// (`mv_state::tasks`) covers for `close_stranded` — a kill between
    /// pane creation and `agent start` leaves only `event=pane`, no
    /// `event=started` — must also classify `running`, not `awaiting`, in
    /// this listing's own `gather_task_events`/`classify` pipeline.
    /// Revert check: drop the `"pane"` arm in `gather_task_events` (or its
    /// fallback in `classify`) and this fails (`awaiting`, not `running`).
    #[test]
    fn a_pane_only_dispatch_classifies_running_not_awaiting() {
        let root = temp_dir("pane-only-classifies-running");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-paneonl\t\
             branch=multiverse/20260101-fixer-paneonl\trole=fixer\tagent=agent-a\n\
             2026-01-01T00:00:30+00:00\tevent=pane\ttask=20260101-fixer-paneonl\tpane=w1:p1\n",
        );
        let (events, _order) = gather_task_events(&root);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some("agent-a".into()),
            status: Some(AgentState::Working),
        }];
        let (state, _suffix, flagged, note) = classify(
            events.get("20260101-fixer-paneonl"),
            None,
            None,
            None,
            Some(&live),
        );
        assert_eq!(state, "running");
        assert!(flagged);
        assert!(note.is_none());
    }

    #[test]
    fn a_supersede_event_overrides_the_result_it_corrects_status_and_line() {
        // Card 20261102-b-28afef: `event=supersede` fell into the `_ => {}`
        // catch-all, so a closer's correction of a wrong `result` record
        // (e.g. `failed` corrected to `done`) never reached this listing —
        // it kept showing the pre-correction status and routing-log line.
        let root = temp_dir("superseded");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=fixer\taccount=old-seat\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T01:00:00+00:00\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=failed\n\
             2020-01-02T00:00:00+00:00\tevent=supersede\ttask=20250101-fixer-aaaaaa\tsupersedes=3\tstatus=done\tstate=reconciled-by-merge\treason=lane merged\n",
        );
        let (events, _order) = gather_task_events(&root);
        let (state, suffix, flagged, note) = classify(
            events.get("20250101-fixer-aaaaaa"),
            Some(TaskStatus::Done),
            None,
            None,
            Some(&[]),
        );
        assert_eq!(state, "recorded");
        assert_eq!(suffix, "done #4");
        assert!(!flagged);
        assert!(note.is_none());
    }

    #[test]
    fn a_redispatch_reusing_a_task_id_does_not_inherit_the_earlier_rounds_pane_or_outcome() {
        // Card 20261102-b-a5782d: a new `event=dispatch` for a reused task
        // id used to leave the previous round's `started`/`result` fields
        // in place (only `role`/`account` got overwritten), so a second
        // round still live would wrongly show as `recorded`/`unrecorded`
        // off the first round's own result line.
        let root = temp_dir("redispatch-reset");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\trole=fixer\taccount=old-seat\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\tpane=w1:p1\n\
             2026-01-01T00:02:00+00:00\tevent=result\ttask=20260101-fixer-aaaaaa\tstatus=done\n\
             2026-01-02T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\trole=fixer\taccount=new-seat\n\
             2026-01-02T00:01:00+00:00\tevent=started\ttask=20260101-fixer-aaaaaa\tpane=w2:p2\n",
        );
        let (events, _order) = gather_task_events(&root);
        let entry = events.get("20260101-fixer-aaaaaa").unwrap();
        assert_eq!(entry.account, "new-seat");
        assert_eq!(entry.started_pane.as_deref(), Some("w2:p2"));
        assert!(
            entry.result_status.is_none(),
            "the new round has no result of its own yet, and must not keep the old round's"
        );
    }

    #[test]
    fn a_running_row_is_marked_and_names_its_dispatch_age() {
        let root = temp_dir("running-note");
        let stamp = mv_core::time::format_seconds_utc(
            mv_core::time::now_utc() - time::Duration::minutes(2),
        );
        write(&root.join(".multiverse/routing.log"), &format!(
            "{stamp}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=builder\n{stamp}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n"));
        let args = matches(&["tasks"]);
        let live = live_ids(&["w1:p1"]);
        let (rows, count) = listing_rows(&root, &args, Some(&live));
        assert_eq!(count, 1);
        assert!(rows[0].flagged);
        assert_eq!(rows[0].note.as_deref(), Some("dispatched 2 min ago, still running as '' — and still spending. Nothing here will stop it."));
    }

    /// Frozen-pane rework (Scout 342332 finding 4): a healthy *working*
    /// agent is never "possibly frozen" on age alone, however long it
    /// runs — the bug the original, age-only version of this change had
    /// (every healthy multi-hour Builder lane flagged). Four hours old,
    /// still `working`: plain RUNNING note, unchanged.
    #[test]
    fn a_working_row_four_hours_old_is_not_flagged_possibly_frozen() {
        let root = temp_dir("running-working");
        let stamp =
            mv_core::time::format_seconds_utc(mv_core::time::now_utc() - time::Duration::hours(4));
        write(&root.join(".multiverse/routing.log"), &format!(
            "{stamp}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=builder\tagent=sb-buil-cx\n{stamp}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n"));
        let args = matches(&["tasks"]);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Working),
        }];
        let (rows, count) = listing_rows(&root, &args, Some(&live));
        assert_eq!(rows[0].state, "running");
        assert_eq!(count, 1);
        assert_eq!(
            rows[0].note.as_deref(),
            Some(
                "dispatched 4 hr ago, still running as 'sb-buil-cx' — and still spending. \
                 Nothing here will stop it."
            )
        );
    }

    /// Signal (a) of the frozen-pane rework: Herdr reports the agent
    /// idle/done (ready for input, not working) while no terminal status
    /// file exists — the host-sleep shape seen on 2026-11-17 (idle
    /// prompt, no status, hours old). Past the shared stall threshold,
    /// this is "possibly frozen", naming the signal. Revert check: drop
    /// the `is_ready_for_input()` gate above and keep only the elapsed
    /// check, and this test still passes — the gate must be checked
    /// against `a_working_row_four_hours_old_is_not_flagged_possibly_frozen`
    /// instead, which would then fail.
    #[test]
    fn an_idle_row_four_hours_old_is_marked_possibly_frozen() {
        let root = temp_dir("stalled-idle-frozen");
        let stamp =
            mv_core::time::format_seconds_utc(mv_core::time::now_utc() - time::Duration::hours(4));
        write(&root.join(".multiverse/routing.log"), &format!(
            "{stamp}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=builder\tagent=sb-buil-cx\n{stamp}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n"));
        let args = matches(&["tasks"]);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Idle),
        }];
        let (rows, count) = listing_rows(&root, &args, Some(&live));
        assert_eq!(rows[0].state, "stalled");
        assert_eq!(count, 1);
        assert!(rows[0].flagged);
        assert_eq!(
            rows[0].note.as_deref(),
            Some(
                "possibly frozen: agent reports idle with no status file for 4 hr \u{2014} not \
                 acted on; try `herdr agent prompt sb-buil-cx` or `dispatch --into \
                 20250101-fixer-aaaaaa`."
            )
        );
    }

    /// Card `20261118-b-9226e1`: the same frozen-pane note, but for a task
    /// killed between pane creation and `agent start` — `routing.log`
    /// holds only `event=pane`, never `event=started`, so `started_pane`
    /// is `None` and the note builder must fall back to
    /// `TaskEvents::effective_pane` the same way `classify` already does.
    /// Revert check: read `events.started_pane.as_deref()` directly in the
    /// "stalled" branch's live-status lookup instead of
    /// `events.effective_pane()`, and this fails — no live agent ever
    /// matches `None`, so the note stays the plain `classify` stalled note
    /// instead of "possibly frozen".
    #[test]
    fn an_idle_row_four_hours_old_via_pane_event_only_is_marked_possibly_frozen() {
        let root = temp_dir("stalled-idle-frozen-pane-event");
        let stamp =
            mv_core::time::format_seconds_utc(mv_core::time::now_utc() - time::Duration::hours(4));
        write(&root.join(".multiverse/routing.log"), &format!(
            "{stamp}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=builder\tagent=sb-buil-cx\n{stamp}\tevent=pane\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n"));
        let args = matches(&["tasks"]);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Idle),
        }];
        let (rows, count) = listing_rows(&root, &args, Some(&live));
        assert_eq!(rows[0].state, "stalled");
        assert_eq!(count, 1);
        assert!(rows[0].flagged);
        assert_eq!(
            rows[0].note.as_deref(),
            Some(
                "possibly frozen: agent reports idle with no status file for 4 hr \u{2014} not \
                 acted on; try `herdr agent prompt sb-buil-cx` or `dispatch --into \
                 20250101-fixer-aaaaaa`."
            )
        );
    }

    /// The threshold side of signal (a): the same idle, no-status-file
    /// pane, but still under the stall threshold, is not yet "possibly
    /// frozen" — it keeps `classify`'s plain stalled note, same as every
    /// idle/done/blocked/unknown pane always has.
    #[test]
    fn an_idle_row_under_the_stall_threshold_is_not_flagged_possibly_frozen() {
        let root = temp_dir("stalled-idle-fresh");
        let stamp = mv_core::time::format_seconds_utc(
            mv_core::time::now_utc() - time::Duration::minutes(2),
        );
        write(&root.join(".multiverse/routing.log"), &format!(
            "{stamp}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=builder\tagent=sb-buil-cx\n{stamp}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n"));
        let args = matches(&["tasks"]);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Idle),
        }];
        let (rows, count) = listing_rows(&root, &args, Some(&live));
        assert_eq!(rows[0].state, "stalled");
        assert_eq!(count, 1);
        assert_eq!(
            rows[0].note.as_deref(),
            Some(
                "live in pane 'w1:p1' but agent is live but not working (idle): not dead and \
                 not still spending — go look at the pane."
            )
        );
    }

    /// Card `20261204-b-967102`: a four-hour-old Antigravity pane Herdr
    /// reports `done` with no status file whose screen still shows a
    /// running background task is `running` (`waiting-on-task`), not
    /// possibly frozen. Without that screen, the existing frozen warning
    /// stays. Revert check: drop `apply_agy_busy_overrides` from `list`
    /// and both cases stay `stalled` with the possibly-frozen note.
    #[test]
    fn an_agy_row_with_a_running_background_task_is_running_not_possibly_frozen() {
        let running =
            include_str!("../../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
        let idle = include_str!("../../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");
        let (state, note) = agy_stalled_row_after_override("agy-busy-running", running);
        assert_eq!(state, "running");
        assert!(
            note.as_deref()
                .is_some_and(|note| note.starts_with("waiting-on-task")),
            "{note:?}"
        );
        let (state, note) = agy_stalled_row_after_override("agy-busy-idle", idle);
        assert_eq!(state, "stalled");
        assert_eq!(
            note.as_deref(),
            Some(
                "possibly frozen: agent reports done with no status file for 4 hr \u{2014} not \
                 acted on; try `herdr agent prompt sb-buil-ag` or `dispatch --into \
                 20250101-fixer-aaaaaa`."
            )
        );
    }

    fn agy_stalled_row_after_override(tag: &str, pane_text: &str) -> (String, Option<String>) {
        let root = temp_dir(tag);
        let stamp =
            mv_core::time::format_seconds_utc(mv_core::time::now_utc() - time::Duration::hours(4));
        write(
            &root.join(".multiverse/routing.log"),
            &format!(
                "{stamp}\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=builder\taccount=seat\tagent=sb-buil-ag\n\
                 {stamp}\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n"
            ),
        );
        let args = matches(&["tasks"]);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Done),
        }];
        let (events, order) = gather_task_events(&root);
        let (mut rows, _) = build_rows(&root, &args, Some(&live), &events, &order, None);
        let toml = format!(
            "[accounts.seat]\nkind = \"antigravity\"\nshort = \"ag\"\nconfig_dir_var = \"ANTIGRAVITY_HOME\"\nconfig_dir = \"/tmp\"\npool = \"antigravity\"\n\
             [projects.x]\npath = {:?}\n",
            root.display()
        );
        let config = crate::commands::load_config_str(&toml, &root.join("config.toml")).unwrap();
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Done)
            .with_visible("w1:p1", pane_text);
        apply_agy_busy_overrides(&mut rows, Some(&live), Some(&config), &mut agents, &events);
        let row = &rows[0];
        (row.state.to_string(), row.note.clone())
    }

    #[test]
    fn a_settled_unrecorded_task_uses_the_python_finished_note() {
        let events = TaskEvents {
            started_pane: Some("w1:p1".into()),
            ..Default::default()
        };
        for status in [AgentState::Idle, AgentState::Done, AgentState::Unknown] {
            let live = [LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: None,
                status: Some(status),
            }];
            let (_, _, _, note) = classify(
                Some(&events),
                Some(TaskStatus::Done),
                None,
                None,
                Some(&live),
            );
            assert_eq!(
                note.as_deref(),
                Some("finished as 'done' after its dispatch gave up. `--reconcile` records it.")
            );
        }
    }

    #[test]
    fn status_flag_is_supersede_only_and_never_filters_the_plain_listing() {
        // Python's `--status` (`cli.py:966-971`) is read only by
        // `_cmd_tasks_supersede` (`cli.py:7803,7835,7864,7882`) — a plain
        // `tasks --status done` never reaches that function and so never
        // filters anything; `args.status` is simply unused on that path.
        // Found via `conformance/diff_fuzz.py` seed 50000.
        let root = temp_dir("status-filter");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=done\trole=builder\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=done\tstatus=done\n\
             2020-01-01T00:00:00Z\tevent=dispatch\ttask=blocked\trole=builder\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=blocked\tstatus=blocked\n\
             2020-01-01T00:00:00Z\tevent=dispatch\ttask=unfinished\trole=builder\n",
        );
        let args = matches(&["tasks", "--status", "done"]);
        let (rows, needs_look) = listing_rows(&root, &args, Some(&[]));
        assert_eq!(
            rows.iter()
                .map(|row| row.task_id.as_str())
                .collect::<Vec<_>>(),
            ["done", "blocked", "unfinished"]
        );
        assert_eq!(needs_look, 2);
    }

    #[test]
    fn attention_count_tracks_unreviewed_outcome_records() {
        let root = temp_dir("attention-count");
        let log = root.join(".multiverse/routing.log");
        let history = "2020-01-01T00:00:00Z\tevent=dispatch\ttask=task\trole=builder\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=task\tstatus=blocked\n";
        write(&log, history);
        let args = matches(&["tasks"]);
        let (rows, needs_look) = listing_rows(&root, &args, Some(&[]));
        assert!(rows[0].flagged);
        assert_eq!(needs_look, 1);
        write(
            &log,
            &format!(
                "{history}2020-01-01T00:00:00Z\tevent=acknowledged\ttask=task\tacknowledges=2\n"
            ),
        );
        assert_eq!(listing_rows(&root, &args, Some(&[])).1, 0);
        write(&log, &format!("{history}2020-01-01T00:00:00Z\tevent=supersede\ttask=task\tstatus=failed\tsupersedes=2\treason=reviewed\n"));
        assert_eq!(listing_rows(&root, &args, Some(&[])).1, 0);
        // Corrected to `blocked`: still its Nexus's to look at, as on the
        // board. Revert: drop `|| status == "blocked"` in `classify`.
        write(&log, &format!("{history}2020-01-01T00:00:00Z\tevent=supersede\ttask=task\tstatus=blocked\tsupersedes=2\treason=reviewed\n"));
        assert_eq!(listing_rows(&root, &args, Some(&[])).1, 1);
    }

    /// Card `20261229-b-2849eb`: `--acknowledged` lists the outcomes the
    /// board counts, and writes nothing. Revert: drop the `rows.retain` in
    /// `list` and every task is listed; drop `acknowledged_only` from
    /// `read_only` and the finished task is recorded.
    #[test]
    fn acknowledged_lists_only_what_the_board_counts_and_writes_nothing() {
        let root = temp_dir("acknowledged-only");
        let log = root.join(".multiverse/routing.log");
        let history = "2026-01-01T00:00:00Z\tevent=dispatch\ttask=seen\trole=scout\n\
             2026-01-01T00:00:00Z\tevent=result\ttask=seen\tstatus=blocked\n\
             2026-01-01T00:00:00Z\tevent=acknowledged\ttask=seen\tacknowledges=2\n\
             2026-01-01T00:00:00Z\tevent=dispatch\ttask=new\trole=scout\n\
             2026-01-01T00:00:00Z\tevent=result\ttask=new\tstatus=blocked\n\
             2026-01-01T00:00:00Z\tevent=dispatch\ttask=finished\trole=scout\n";
        write(&log, history);
        write(&root.join(".multiverse/tasks/finished/status"), "done\n");
        reset_listing_counters();
        let args = matches(&["tasks", "--acknowledged"]);
        list(&root, None, &args, &mut FakeAgents::new(&[]), None).unwrap();
        assert_eq!(last_list_states(), [("seen".to_string(), "recorded")]);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), history);
    }

    #[test]
    fn rows_are_listed_in_dispatch_order_not_alphabetically() {
        // Card 20261102-b-a5782d: `build_rows` used to sort task ids
        // alphabetically, reordering every listing relative to Python's
        // own `cmd_tasks`, which preserves routing-log dispatch order.
        let root = temp_dir("dispatch-order");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-zzzzzz\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=dispatch\ttask=20260101-fixer-aaaaaa\trole=fixer\n",
        );
        let args = matches(&["tasks"]);
        let (rows, _needs_look) = listing_rows(&root, &args, Some(&[]));
        let ids: Vec<&str> = rows.iter().map(|row| row.task_id.as_str()).collect();
        assert_eq!(ids, vec!["20260101-fixer-zzzzzz", "20260101-fixer-aaaaaa"]);
    }

    #[test]
    fn a_terminal_status_with_no_result_event_is_unrecorded_and_flagged() {
        let events = TaskEvents {
            role: "oracle".into(),
            account: "old-seat".into(),
            started_pane: Some("w2:p1".into()),
            ..Default::default()
        };
        let (state, suffix, flagged, note) =
            classify(Some(&events), Some(TaskStatus::Done), None, None, Some(&[]));
        assert_eq!(state, "unrecorded");
        assert_eq!(suffix, "done");
        assert!(flagged);
        assert_eq!(
            note.unwrap(),
            "status file says 'done' and its pane is gone (pane gone, status done) — \
             `--reconcile` records it."
        );
    }

    /// Card `20261229-b-b74759`: a `done` lane `git` could not read says so,
    /// and is not told to commit changes nobody saw. Revert: drop the
    /// `UnreadableLane` arm in `classify`.
    #[test]
    fn an_unreadable_done_lane_note_says_it_could_not_be_read() {
        let events = TaskEvents {
            role: "builder".into(),
            started_pane: Some("w1:p1".into()),
            ..Default::default()
        };
        let skip = TasksReconcileSkip::UnreadableLane("git status could not be read".into());
        let (state, _, flagged, note) = classify(
            Some(&events),
            Some(TaskStatus::Done),
            None,
            Some(&skip),
            Some(&[]),
        );
        assert_eq!(state, "unrecorded");
        assert!(flagged);
        assert_eq!(
            note.as_deref(),
            Some(
                "status file says 'done', but its lane could not be read (git status could not \
                 be read) — `--reconcile` leaves it unrecorded until git can. Run `git status` \
                 in the lane to see why, then `--reconcile`."
            )
        );
    }

    /// Card `20261219-b-c5c71a`: `is_tasks_reconcile_candidate` refuses an
    /// unrecorded writing-role `done` only for a Working pane or a dirty
    /// lane, never for a gone pane — so the note must name the dirty lane
    /// whatever the pane is doing (gone, or live and settled), and never
    /// blame "until the pane settles". Revert check: drop the
    /// `DirtyLane` arm in `classify` and the gone-pane case reads
    /// "`--reconcile` records it", which reconcile then does not do.
    #[test]
    fn a_dirty_done_lane_note_names_the_uncommitted_changes_not_the_pane() {
        let events = TaskEvents {
            role: "builder".into(),
            started_pane: Some("w1:p1".into()),
            ..Default::default()
        };
        let detail = TasksReconcileSkip::DirtyLane("0 modified + 1 untracked: notes.txt".into());
        let settled = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Idle),
        }];
        for live in [&[][..], &settled[..]] {
            let (state, _, flagged, note) = classify(
                Some(&events),
                Some(TaskStatus::Done),
                None,
                Some(&detail),
                Some(live),
            );
            assert_eq!(state, "unrecorded");
            assert!(flagged);
            assert_eq!(
                note.as_deref(),
                Some(
                    "status file says 'done', but its lane has uncommitted changes (0 modified \
                     + 1 untracked: notes.txt) — `--reconcile` will not record a 'done' its \
                     tree disagrees with. Commit or remove them, then `--reconcile`."
                )
            );
        }
        // A pane that really is still working keeps its own note, dirty or
        // not: that is the one case the gate waits on the pane for.
        let working = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Working),
        }];
        let (_, _, _, note) = classify(
            Some(&events),
            Some(TaskStatus::Done),
            None,
            Some(&detail),
            Some(&working),
        );
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("but pane is still working")),
            "{note:?}"
        );
    }

    /// A Builder lane `git status --porcelain` reads at
    /// `.multiverse/worktrees/<task>` — its own repository, so the main
    /// checkout's `.multiverse/` (where this test's status and result
    /// live) never shows up in it — plus a routing log saying the task
    /// was dispatched to pane `w1:p1` with no outcome recorded yet.
    fn done_builder_lane_with_a_gone_pane(root: &Path, task: &str) -> PathBuf {
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task}\t\
                 branch=multiverse/{task}\trole=builder\taccount=seat\tagent=sb-buil-cl"
            ))
            .unwrap();
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:05+00:00\tevent=started\ttask={task}\tpane=w1:p1"
            ))
            .unwrap();
        let task_dir = root.join(".multiverse/tasks").join(task);
        write(&task_dir.join("status"), "done\n");
        write(&task_dir.join("result.md"), "# Result\nmerged.\n");
        init_clean_lane(&root.join(".multiverse/worktrees").join(task))
    }

    /// Card `20261219-b-c5c71a`, reproduced through the real listing and
    /// write path: a clean, `done` Builder lane whose pane is gone (Herdr
    /// lists nothing) is recorded by `tasks --reconcile --yes --task`,
    /// and its note says so rather than "until the pane settles".
    #[test]
    fn reconcile_records_a_clean_done_lane_whose_pane_is_gone() {
        let root = temp_dir("reconcile-clean-gone-pane");
        let task = "20261101-builder-c1ea00";
        done_builder_lane_with_a_gone_pane(&root, task);

        let (rows, _) = listing_rows(&root, &matches(&["tasks", "--no-reconcile"]), Some(&[]));
        assert_eq!(rows[0].state, "unrecorded");
        let note = rows[0].note.as_deref().unwrap_or_default();
        assert!(note.ends_with("`--reconcile` records it."), "{note:?}");
        assert!(!note.contains("settles"), "{note:?}");

        let args = matches(&["tasks", "--reconcile", "--yes", "--task", task]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(&format!(
                "event=result\ttask={task}\tstatus=done\tstate=reconciled"
            )),
            "a clean done lane with a gone pane must be recorded: {log:?}"
        );
    }

    /// The same lane holding one untracked file stays unrecorded — the
    /// deliberate contradiction guard — and the listing names that file
    /// as the reason, never the pane.
    #[test]
    fn reconcile_leaves_a_dirty_done_lane_unrecorded_and_the_note_names_why() {
        let root = temp_dir("reconcile-dirty-gone-pane");
        let task = "20261101-builder-d1e700";
        let lane = done_builder_lane_with_a_gone_pane(&root, task);
        std::fs::write(lane.join("notes.txt"), "scratch\n").unwrap();

        let args = matches(&["tasks", "--reconcile", "--yes"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            !log.contains("event=result"),
            "a dirty done lane must not be silently recorded: {log:?}"
        );

        let (rows, _) = listing_rows(&root, &matches(&["tasks", "--no-reconcile"]), Some(&[]));
        assert_eq!(rows[0].state, "unrecorded");
        let note = rows[0].note.as_deref().unwrap_or_default();
        assert!(
            note.contains("its lane has uncommitted changes (0 modified + 1 untracked: notes.txt)"),
            "{note:?}"
        );
        assert!(!note.contains("settles"), "{note:?}");
    }

    /// The lane's own brief, result and status under
    /// `.multiverse/tasks/<task>/` inside the worktree, with no ignore rule
    /// for `.multiverse/` anywhere — the production shape of every done
    /// writer lane in a project whose `.gitignore` lacks it.
    fn write_lane_own_state(lane: &Path, task: &str) {
        let state = lane.join(".multiverse/tasks").join(task);
        write(&state.join("brief.md"), "# Task\n");
        write(&state.join("result.md"), "# Result\nmerged.\n");
        write(&state.join("status"), "done\n");
    }

    /// Card `20261219-b-1288cd`: a done lane whose only untracked entry is
    /// its own `.multiverse/` state is clean — the note says
    /// `--reconcile` records it, and it does.
    #[test]
    fn reconcile_records_a_done_lane_holding_only_its_own_multiverse_state() {
        let root = temp_dir("reconcile-lane-own-state");
        let task = "20261101-builder-5ta7e0";
        let lane = done_builder_lane_with_a_gone_pane(&root, task);
        write_lane_own_state(&lane, task);

        let (rows, _) = listing_rows(&root, &matches(&["tasks", "--no-reconcile"]), Some(&[]));
        let note = rows[0].note.as_deref().unwrap_or_default();
        assert!(note.ends_with("`--reconcile` records it."), "{note:?}");
        assert!(!note.contains(".multiverse"), "{note:?}");

        let args = matches(&["tasks", "--reconcile", "--yes", "--task", task]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(&format!(
                "event=result\ttask={task}\tstatus=done\tstate=reconciled"
            )),
            "a lane holding only its own state must be recorded: {log:?}"
        );
    }

    /// The same lane plus one untracked `notes.txt` stays unrecorded, and
    /// the note names `notes.txt` but never `.multiverse`.
    #[test]
    fn reconcile_names_only_real_work_beside_the_lanes_own_state() {
        let root = temp_dir("reconcile-lane-own-state-dirty");
        let task = "20261101-builder-5ta7e1";
        let lane = done_builder_lane_with_a_gone_pane(&root, task);
        write_lane_own_state(&lane, task);
        std::fs::write(lane.join("notes.txt"), "scratch\n").unwrap();

        let args = matches(&["tasks", "--reconcile", "--yes"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("event=result"), "{log:?}");

        let (rows, _) = listing_rows(&root, &matches(&["tasks", "--no-reconcile"]), Some(&[]));
        let note = rows[0].note.as_deref().unwrap_or_default();
        assert!(
            note.contains("its lane has uncommitted changes (0 modified + 1 untracked: notes.txt)"),
            "{note:?}"
        );
        assert!(!note.contains(".multiverse"), "{note:?}");
    }

    /// Card `20261219-b-c5c71a` round 2, the reporter's real shape: task
    /// `task` dispatched `--into` lane owner `owner`. `owner` has its own
    /// lane and pane `w1:p1` and an outcome already recorded. `task`'s
    /// dispatch names `owner`'s branch (`Worktrees::adopt` returns the
    /// owner's lane), so `lane_task_id(task)` is `owner`; `task` still runs
    /// in its own fresh pane `w1:p2` (dispatch's `--into` path closes the
    /// owner's settled panes through `reclaim_into_lane`, never reuses
    /// one); and `task`'s status and result live in `owner`'s worktree
    /// under `.multiverse/tasks/<task>/`. The lane is a real, clean git
    /// checkout that ignores `.multiverse/`, as a project's lanes do.
    /// Returns the lane directory.
    fn done_into_task_in_a_clean_shared_lane(root: &Path, owner: &str, task: &str) -> PathBuf {
        let log = mv_state::log::ProjectLog::new(root);
        for line in [
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={owner}\t\
                 branch=multiverse/{owner}\trole=builder\taccount=seat\tagent=sb-buil-cl"
            ),
            format!("2026-11-01T00:00:05+00:00\tevent=started\ttask={owner}\tpane=w1:p1"),
            format!(
                "2026-11-01T00:30:00+00:00\tevent=result\ttask={owner}\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1"
            ),
            format!(
                "2026-11-01T01:00:00+00:00\tevent=dispatch\ttask={task}\t\
                 branch=multiverse/{owner}\trole=builder\taccount=seat\tagent=sb-buil-cl-2"
            ),
            format!("2026-11-01T01:00:01+00:00\tevent=pane\ttask={task}\tpane=w1:p2"),
            format!("2026-11-01T01:00:05+00:00\tevent=started\ttask={task}\tpane=w1:p2"),
        ] {
            log.append(&line).unwrap();
        }
        let lane = init_clean_lane(&root.join(".multiverse/worktrees").join(owner));
        std::fs::create_dir_all(lane.join(".git/info")).unwrap();
        std::fs::write(lane.join(".git/info/exclude"), ".multiverse/\n").unwrap();
        let task_dir = lane.join(".multiverse/tasks").join(task);
        write(&task_dir.join("status"), "done\n");
        write(
            &task_dir.join("result.md"),
            "# Result\ndone in the shared lane.\n",
        );
        lane
    }

    fn recorded_line(task: &str) -> String {
        format!("event=result\ttask={task}\tstatus=done\tstate=reconciled")
    }

    /// The reporter's case: a CLEAN, `done` `--into` task whose own pane is
    /// gone is recorded by `tasks --reconcile --yes`, with or without
    /// `--task`, whatever the lane owner's pane is doing — gone, live and
    /// idle, or live and Working. Only the task's own pane can hold it
    /// back: `--into` never runs the task in its owner's pane. The
    /// listing's note agrees beforehand. Revert check: key the status
    /// read by the lane owner (`lane_task_id`) instead of the task and
    /// every leg stays unrecorded; key the pane check by the owner and the
    /// `working` leg does.
    #[test]
    fn reconcile_records_a_clean_done_into_task_whatever_its_lane_owners_pane_does() {
        let owner = "20261101-builder-0ec460";
        let task = "20261101-builder-346c5b";
        let owner_panes: [(&str, Option<AgentState>); 3] = [
            ("gone", None),
            ("idle", Some(AgentState::Idle)),
            ("working", Some(AgentState::Working)),
        ];
        for (leg, owner_pane) in owner_panes {
            for narrowed in [false, true] {
                let root = temp_dir(&format!("reconcile-into-{leg}-{narrowed}"));
                done_into_task_in_a_clean_shared_lane(&root, owner, task);
                let fake = || match owner_pane {
                    Some(status) => FakeAgents::new(&[]).with_status("w1:p1", status),
                    None => FakeAgents::new(&[]),
                };
                let live = fake().list_checked().unwrap();

                let (rows, _) = listing_rows(
                    &root,
                    &matches(&["tasks", "--no-reconcile"]),
                    Some(live.as_slice()),
                );
                let row = rows.iter().find(|row| row.task_id == task).unwrap();
                assert_eq!(row.state, "unrecorded", "{leg}");
                let note = row.note.as_deref().unwrap_or_default();
                assert!(
                    note.ends_with("`--reconcile` records it."),
                    "{leg}: {note:?}"
                );

                let mut words = vec!["tasks", "--reconcile", "--yes"];
                if narrowed {
                    words.extend(["--task", task]);
                }
                assert!(list(&root, None, &matches(&words), &mut fake(), None).is_ok());
                let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
                assert!(
                    log.contains(&recorded_line(task)),
                    "{leg}, --task {narrowed}: a clean done --into task must be recorded: {log:?}"
                );
                assert!(
                    !log.contains(&recorded_line(owner)),
                    "{leg}: the lane owner was already recorded: {log:?}"
                );
            }
        }
    }

    /// The two things that may still hold an `--into` task back, each named
    /// by the listing exactly as the write leg skips it: its *own* pane
    /// live and Working, or uncommitted changes in its *owner's* lane
    /// (`lane_task_id`). A dirty check keyed by the task's own id would
    /// look for a lane that does not exist and record it anyway.
    #[test]
    fn an_into_task_waits_only_on_its_own_pane_or_its_owners_dirty_lane() {
        let owner = "20261101-builder-0ec461";
        let task = "20261101-builder-b25285";

        let root = temp_dir("reconcile-into-own-pane-working");
        done_into_task_in_a_clean_shared_lane(&root, owner, task);
        let fake = || FakeAgents::new(&[]).with_status("w1:p2", AgentState::Working);
        let live = fake().list_checked().unwrap();
        let (rows, _) = listing_rows(
            &root,
            &matches(&["tasks", "--no-reconcile"]),
            Some(live.as_slice()),
        );
        let row = rows.iter().find(|row| row.task_id == task).unwrap();
        let note = row.note.as_deref().unwrap_or_default();
        assert!(note.contains("but pane is still working"), "{note:?}");
        assert!(list(
            &root,
            None,
            &matches(&["tasks", "--reconcile", "--yes"]),
            &mut fake(),
            None
        )
        .is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains(&recorded_line(task)), "{log:?}");

        let root = temp_dir("reconcile-into-owner-lane-dirty");
        let lane = done_into_task_in_a_clean_shared_lane(&root, owner, task);
        std::fs::write(lane.join("shot.png"), "png\n").unwrap();
        let (rows, _) = listing_rows(&root, &matches(&["tasks", "--no-reconcile"]), Some(&[]));
        let row = rows.iter().find(|row| row.task_id == task).unwrap();
        let note = row.note.as_deref().unwrap_or_default();
        assert!(
            note.contains("its lane has uncommitted changes (0 modified + 1 untracked: shot.png)"),
            "{note:?}"
        );
        let args = matches(&["tasks", "--reconcile", "--yes", "--task", task]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains(&recorded_line(task)), "{log:?}");

        // Committing (here: removing) the stray file is all it takes.
        std::fs::remove_file(lane.join("shot.png")).unwrap();
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains(&recorded_line(task)), "{log:?}");
    }

    /// The note is built from the write leg's own skip reason, so a reason
    /// the listing's own fold cannot see still stops it promising a write.
    #[test]
    fn an_unrecorded_note_never_promises_a_write_the_gate_skips() {
        let events = TaskEvents {
            role: "builder".into(),
            started_pane: Some("w1:p1".into()),
            ..Default::default()
        };
        for skip in [TasksReconcileSkip::Recorded, TasksReconcileSkip::NoStatus] {
            let (state, _, flagged, note) = classify(
                Some(&events),
                Some(TaskStatus::Done),
                None,
                Some(&skip),
                Some(&[]),
            );
            assert_eq!(state, "unrecorded");
            assert!(flagged);
            let note = note.unwrap();
            assert!(note.contains("`--reconcile` skips it"), "{skip:?}: {note}");
            assert!(!note.contains("records it"), "{skip:?}: {note}");
        }
        // The gate's `PaneWorking` wins even when this listing's own view
        // of the pane is unavailable.
        let (_, _, _, note) = classify(
            Some(&events),
            Some(TaskStatus::Done),
            None,
            Some(&TasksReconcileSkip::PaneWorking),
            None,
        );
        assert!(note.unwrap().contains("but pane is still working"));
    }

    /// Card `20261219-b-ed12f0`: a failed batched append is printed in
    /// sweep's own wording, never left to a stderr warning alone.
    #[test]
    fn reconcile_reports_outcomes_it_could_not_append() {
        let failed = mv_state::tasks::ReconcileOutcome {
            append_failed: vec!["task-a".to_string(), "task-b".to_string()],
            ..Default::default()
        };
        assert_eq!(
            reconcile_report_lines(&failed),
            vec![
                "  degraded: routing append failed; 2 outcomes not recorded (task-a, task-b); \
                 retry pending"
                    .to_string()
            ]
        );
        let adopted = mv_state::tasks::ReconcileOutcome {
            adopted: vec!["task-a".to_string()],
            ..Default::default()
        };
        assert_eq!(
            reconcile_report_lines(&adopted),
            ["  adopted 1 lane(s) recorded failed-to-start but running: task-a"]
        );
        let recorded = mv_state::tasks::ReconcileOutcome {
            recorded: vec!["task-c".to_string()],
            ..Default::default()
        };
        assert_eq!(
            reconcile_report_lines(&recorded),
            vec!["  recorded 1 outcome(s) that were finished but unlogged".to_string()]
        );
        assert!(reconcile_report_lines(&mv_state::tasks::ReconcileOutcome::default()).is_empty());
    }

    #[test]
    fn a_missing_recorded_pane_uses_the_python_awaiting_note() {
        let events = TaskEvents {
            started_pane: Some("w1:p3".into()),
            ..Default::default()
        };
        let (state, suffix, flagged, note) = classify(Some(&events), None, None, None, Some(&[]));
        assert_eq!(state, "awaiting");
        assert_eq!(suffix, DASH);
        assert!(flagged);
        assert_eq!(note.as_deref(), Some(
            "no status file and recorded pane is not among live panes: uncertain, not dead. The result, if any, is in its pane."
        ));
    }

    #[test]
    fn a_bare_dispatch_with_nothing_else_is_awaiting_and_flagged() {
        let events = TaskEvents {
            role: "reviewer".into(),
            account: "old-seat".into(),
            ..Default::default()
        };
        let (state, suffix, flagged, note) = classify(Some(&events), None, None, None, Some(&[]));
        assert_eq!(state, "awaiting");
        assert_eq!(suffix, DASH);
        assert!(flagged);
        assert_eq!(
            note.unwrap(),
            "no status file and no agent recorded for this dispatch: uncertain, not dead. The \
             result, if any, is in its pane."
        );
    }

    #[test]
    fn a_live_pane_with_nothing_terminal_yet_is_running_and_flagged() {
        let events = TaskEvents {
            role: "fixer".into(),
            account: "old-seat".into(),
            started_pane: Some("w1:p1".into()),
            ..Default::default()
        };
        let live = live_ids(&["w1:p1"]);
        let (state, suffix, flagged, note) = classify(Some(&events), None, None, None, Some(&live));
        assert_eq!(state, "running");
        assert_eq!(suffix, DASH);
        assert!(flagged);
        assert!(note.is_none());
    }

    #[test]
    fn a_failed_agent_list_leaves_an_unfinished_task_running() {
        let events = TaskEvents {
            role: "fixer".into(),
            account: "old-seat".into(),
            started_pane: Some("w1:p1".into()),
            ..Default::default()
        };
        let (state, suffix, flagged, note) = classify(Some(&events), None, None, None, None);
        assert_eq!(state, "running");
        assert_eq!(suffix, DASH);
        assert!(flagged);
        assert!(note.is_none());
    }

    #[test]
    fn parse_seat_out_takes_the_earliest_separator() {
        assert_eq!(
            parse_seat_out("SEAT OUT: codex:default — rolling 429"),
            Some(("codex:default".into(), "rolling 429".into()))
        );
        assert_eq!(
            parse_seat_out("SEAT OUT: grok:fast - banner"),
            Some(("grok:fast".into(), "banner".into()))
        );
        assert_eq!(
            parse_seat_out("SEAT OUT: pool — detail with - hyphen"),
            Some(("pool".into(), "detail with - hyphen".into()))
        );
        assert!(parse_seat_out("chatter mentioning SEAT OUT: later").is_none());
        assert!(parse_seat_out("SEAT OUT: nosep").is_none());
    }

    fn seed_started(root: &Path, task: &str, pane: &str) {
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tbranch=\trole=builder\t\
                 agent=ag-{pane}\taccount=seat"
            ))
            .unwrap();
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:01:00+00:00\tevent=started\ttask={task}\tpane={pane}"
            ))
            .unwrap();
    }

    fn seed_unrecorded_done(root: &Path, task: &str) {
        mv_state::log::ProjectLog::new(root)
            .append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tbranch=\trole=explorer"
            ))
            .unwrap();
        std::fs::create_dir_all(root.join(".multiverse/tasks").join(task)).unwrap();
        std::fs::write(
            root.join(".multiverse/tasks").join(task).join("status"),
            "done",
        )
        .unwrap();
        std::fs::write(
            root.join(".multiverse/tasks").join(task).join("result.md"),
            "# Result\ndone.\n",
        )
        .unwrap();
    }

    #[test]
    fn a_failed_probe_keeps_an_unfinished_listed_task_running() {
        let root = temp_dir("probe-failed-running");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-rrrrrr\t\
                 branch=\trole=fixer\taccount=test-seat",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=started\ttask=20261101-fixer-rrrrrr\tpane=w1:p1",
            )
            .unwrap();
        let args = matches(&["tasks", "--no-reconcile"]);
        let mut agents = FakeAgents::new(&[]).fail_next(1);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        let (rows, _) = listing_rows(&root, &args, None);
        assert_eq!(rows[0].state, "running");
    }

    #[test]
    fn writer_status_in_the_listing_prefers_the_lane_worktree() {
        let root = temp_dir("list-writer-status");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-wwwwww\t\
                 branch=multiverse/20261101-fixer-wwwwww\trole=fixer\taccount=test-seat",
            )
            .unwrap();
        write(
            &root.join(".multiverse/tasks/20261101-fixer-wwwwww/status"),
            "blocked",
        );
        write(
            &root
                .join(".multiverse/worktrees/20261101-fixer-wwwwww")
                .join(".multiverse/tasks/20261101-fixer-wwwwww/status"),
            "done",
        );
        let args = matches(&["tasks", "--no-reconcile"]);
        let (rows, _) = listing_rows(&root, &args, Some(&[]));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "unrecorded");
        assert_eq!(rows[0].suffix, "done");
    }

    #[test]
    fn a_garbled_status_token_is_never_shown_as_running_even_with_a_live_pane() {
        // Card 20261117-b-437eeb (Scout 9c0832 rank 5): a corrupted status
        // write ("donedone") must never render the same as "running" just
        // because Herdr still reports the pane live and working — that is
        // exactly the case this listing most needs to flag, since neither
        // `--reconcile` nor (pre-fix) `--close-stranded` could ever force
        // a terminal recording for it.
        let root = temp_dir("list-garbled-status");
        write(
            &root.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00+00:00\tevent=dispatch\ttask=20260101-fixer-garbld\t\
             branch=multiverse/20260101-fixer-garbld\trole=fixer\n\
             2026-01-01T00:01:00+00:00\tevent=started\ttask=20260101-fixer-garbld\tpane=w1:p1\n",
        );
        write(
            &root.join(".multiverse/tasks/20260101-fixer-garbld/status"),
            "donedone",
        );
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Working),
        }];
        let args = matches(&["tasks", "--no-reconcile"]);
        let (rows, needs_look) = listing_rows(&root, &args, Some(&live));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "garbled");
        assert!(rows[0].flagged);
        assert_eq!(needs_look, 1);
        let note = rows[0]
            .note
            .as_deref()
            .expect("a garbled row always has a note");
        assert!(note.contains("donedone"), "note was: {note}");
    }

    #[test]
    fn named_unknown_project_is_a_config_error() {
        let dir = temp_dir("named-unknown");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config = write_config(&dir, &project, "sandbox");
        let args = matches_cfg(&["tasks", "nope"], &config);
        let err = run_with(&args, &mut FakeAgents::new(&[])).unwrap_err();
        assert_eq!(err.code(), 3);
        let message = err.to_string();
        assert!(message.contains("no such project: nope"));
        assert!(message.contains("configured: sandbox"));
        assert!(message.contains("see `multiverse projects`"));
    }

    /// Two configured projects, `a` and `b`, each a real directory under
    /// `dir` so a path token has something on disk to resolve against —
    /// mirrors `backlog`'s own `two_project_config` test fixture.
    fn two_project_config(dir: &Path) -> (mv_config::load::Config, PathBuf, PathBuf) {
        let project_a = dir.join("project-a");
        let project_b = dir.join("project-b");
        std::fs::create_dir_all(&project_a).unwrap();
        std::fs::create_dir_all(&project_b).unwrap();
        let toml = format!(
            "[projects.a]\npath = {:?}\n[projects.b]\npath = {:?}\n",
            project_a.display(),
            project_b.display(),
        );
        let config = crate::commands::load_config_str(&toml, &dir.join("config.toml")).unwrap();
        (config, project_a, project_b)
    }

    #[test]
    fn resolve_requested_projects_matches_a_literal_configured_name() {
        let dir = temp_dir("resolve-requested-literal");
        let (config, _a, _b) = two_project_config(&dir);
        let requested = vec!["a".to_string()];
        let (resolved, unknown) = resolve_requested_projects(&config, None, &requested);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "a");
        assert!(unknown.is_empty());
    }

    /// Card `20261117-b-486a55`: `tasks .` used to fail with "no such
    /// project: ." because this lookup was a bare `contains_key` match
    /// with no path handling at all — the revert check for this task ran
    /// with `resolve_requested_projects` stubbed back down to that bare
    /// check, and this test failed exactly as expected before the real
    /// fix was restored.
    #[test]
    fn resolve_requested_projects_resolves_dot_to_the_cwd_project() {
        let dir = temp_dir("resolve-requested-dot");
        let (config, project_a, _b) = two_project_config(&dir);
        let requested = vec![".".to_string()];
        let (resolved, unknown) = resolve_requested_projects(&config, Some(&project_a), &requested);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "a");
        assert!(unknown.is_empty());
    }

    #[test]
    fn resolve_requested_projects_resolves_a_relative_path() {
        let dir = temp_dir("resolve-requested-relative");
        let (config, _a, _b) = two_project_config(&dir);
        let requested = vec!["project-b".to_string()];
        let (resolved, unknown) = resolve_requested_projects(&config, Some(&dir), &requested);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "b");
        assert!(unknown.is_empty());
    }

    #[test]
    fn resolve_requested_projects_resolves_an_absolute_path() {
        let dir = temp_dir("resolve-requested-absolute");
        let (config, project_a, _b) = two_project_config(&dir);
        let requested = vec![project_a.display().to_string()];
        let (resolved, unknown) = resolve_requested_projects(&config, Some(&dir), &requested);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "a");
        assert!(unknown.is_empty());
    }

    #[test]
    fn resolve_requested_projects_reports_an_unknown_token() {
        let dir = temp_dir("resolve-requested-unknown");
        let (config, _a, _b) = two_project_config(&dir);
        let requested = vec!["no-such-project".to_string()];
        let (resolved, unknown) = resolve_requested_projects(&config, Some(&dir), &requested);
        assert!(resolved.is_empty());
        assert_eq!(unknown, vec![&requested[0]]);
    }

    /// End-to-end through `run_with` itself (not just the resolver): `tasks
    /// .` from inside a configured project's own directory must list that
    /// project, the same as naming it literally would. Uses [`CwdGuard`]
    /// like `bare_tasks_in_a_sandboxed_nested_lane_never_writes_the_real_
    /// project_it_sits_inside` above — two tests in this file now change
    /// cwd, and both go through the same process-global lock.
    #[test]
    fn tasks_dot_lists_the_cwd_project() {
        let dir = temp_dir("tasks-dot-lists-cwd-project");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        seed_unrecorded_done(&project, "20261101-explorer-cccccc");
        let config = write_config(&dir, &project, "sandbox");
        let guard = CwdGuard::set(&project);
        let args = matches_cfg(&["tasks", ".", "--reconcile"], &config);
        let result = run_with(&args, &mut FakeAgents::new(&[]));
        drop(guard);
        assert!(result.is_ok(), "{:?}", result.err());
        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("state=reconciled"), "{log}");
    }

    #[test]
    fn named_projects_are_the_listing_scope() {
        let dir = temp_dir("named-scope");
        let alpha = dir.join("alpha");
        let beta = dir.join("beta");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        seed_unrecorded_done(&alpha, "20261101-explorer-aaaaaa");
        seed_unrecorded_done(&beta, "20261101-explorer-bbbbbb");
        let config_path = dir.join("config.toml");
        write(
            &config_path,
            &minimal_config(&format!(
                "[projects.alpha]\npath = {:?}\n\n[projects.alpha.chains]\nscout = [\"seat\"]\n\n\
                 [projects.beta]\npath = {:?}\n\n[projects.beta.chains]\nscout = [\"seat\"]\n",
                alpha.to_str().unwrap(),
                beta.to_str().unwrap()
            )),
        );
        let args = matches_cfg(&["tasks", "alpha", "--reconcile"], &config_path);
        run_with(&args, &mut FakeAgents::new(&[])).unwrap();
        let alpha_log = std::fs::read_to_string(alpha.join(".multiverse/routing.log")).unwrap();
        let beta_log = std::fs::read_to_string(beta.join(".multiverse/routing.log")).unwrap();
        assert!(alpha_log.contains("state=reconciled"));
        assert!(!beta_log.contains("state=reconciled"));
    }

    #[test]
    fn plain_tasks_records_an_unrecorded_done_task() {
        let root = temp_dir("auto-reconcile");
        seed_unrecorded_done(&root, "20261101-explorer-aaaaaa");
        let args = matches(&["tasks"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains(
                "event=result\ttask=20261101-explorer-aaaaaa\tstatus=done\tstate=reconciled"
            ),
            "plain tasks must auto-reconcile: {log:?}"
        );
    }

    #[test]
    fn reused_observation_does_not_replace_the_fresh_teardown_probe() {
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Working);
        let initial = vec![LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: None,
            status: Some(AgentState::Idle),
        }];
        let mut observed = ObservedAgents::new(&mut agents, Some(&initial));
        assert_eq!(
            observed.list_checked().unwrap()[0].status,
            Some(AgentState::Idle)
        );
        assert_eq!(
            observed.list_checked().unwrap()[0].status,
            Some(AgentState::Working)
        );
        assert_eq!(agents.probes, 1);
    }

    /// Card `20261221-b-75433e`: a routing log that exists but cannot be
    /// read (a directory, a symlink to a file or a directory, mode 000)
    /// fails `tasks` and `tasks --reconcile` with exit 1 naming the file,
    /// before any Herdr probe or write — never the empty listing a project
    /// with no history would print.
    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn unreadable_routing_history_fails_tasks_and_reconcile_naming_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/mv-cli-tests")
            .join(format!("unreadable-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join(".multiverse")).unwrap();
        let root = TempDir(base);
        let log = root.join(".multiverse/routing.log");
        let target = root.join("elsewhere.log");
        std::fs::write(
            &target,
            "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-aaaaaa\tbranch=\trole=explorer\n",
        )
        .unwrap();
        let target_before = std::fs::read(&target).unwrap();
        let other_dir = root.join("elsewhere");
        std::fs::create_dir(&other_dir).unwrap();
        for shape in [
            "directory",
            "symlink-to-file",
            "symlink-to-directory",
            "mode-000",
        ] {
            let _ = std::fs::remove_file(&log);
            let _ = std::fs::remove_dir(&log);
            match shape {
                "directory" => std::fs::create_dir(&log).unwrap(),
                "symlink-to-file" => std::os::unix::fs::symlink(&target, &log).unwrap(),
                "symlink-to-directory" => std::os::unix::fs::symlink(&other_dir, &log).unwrap(),
                _ => {
                    std::fs::copy(&target, &log).unwrap();
                    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).unwrap();
                    if std::fs::File::open(&log).is_ok() {
                        eprintln!("skipping mode-000 case: running with read override");
                        continue;
                    }
                }
            }
            for words in [&["tasks"][..], &["tasks", "--reconcile"][..]] {
                let args = matches(words);
                let mut agents = FakeAgents::new(&[]);
                let failure = list(&root, None, &args, &mut agents, None).unwrap_err();
                assert_eq!(failure.code(), 1, "{shape} {words:?}");
                let Failure::Operation(message) = &failure else {
                    panic!("{shape} {words:?}: {failure:?}");
                };
                assert!(
                    message.contains("routing history unreadable")
                        && message.contains(&log.display().to_string()),
                    "{shape} {words:?}: {message}"
                );
                assert_eq!(agents.probes, 0, "{shape}: failed before probing Herdr");
            }
            assert_eq!(std::fs::read(&target).unwrap(), target_before, "{shape}");
        }
        let _ = std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600));
    }

    #[test]
    fn failed_listing_never_closes_stranded_or_reclaimable_tasks() {
        for flag in ["--close-stranded", "--reclaimable"] {
            let root = temp_dir("failed-write-listing");
            write_dispatch_log(&root, "20261101-fixer-aaaaaa");
            let log = root.join(".multiverse/routing.log");
            let before = std::fs::read(&log).unwrap();
            let args = matches(&["tasks", flag, "--yes"]);
            let mut agents = FakeAgents::new(&[]).fail_next(1);
            list(&root, None, &args, &mut agents, None).unwrap();
            assert_eq!(std::fs::read(&log).unwrap(), before);
            assert_eq!(agents.probes, 1);
        }
    }

    #[test]
    fn close_stranded_reuses_the_listings_single_herdr_probe() {
        let root = temp_dir("close-stranded-probes");
        write_dispatch_log(&root, "20261101-fixer-aaaaaa");
        let args = matches(&["tasks", "--close-stranded", "--yes"]);
        let mut agents = FakeAgents::new(&[]);
        list(&root, None, &args, &mut agents, None).unwrap();
        assert_eq!(agents.probes, 1);
    }

    // Unix only: Windows closes no pane.
    #[cfg(unix)]
    #[test]
    fn close_stranded_confirms_a_recorded_pane_idle_with_a_fresh_probe_before_closing() {
        // Card `20261106-b-6b25fd`: the doc comment on `ObservedAgents`
        // ("later probes still reach Herdr") and on `close_settled_panes`
        // ("Close each just-recorded pane only when a *second* listing
        // still shows it idle/done") both claim a genuine fresh Herdr
        // round-trip immediately before the close, mirroring Python's
        // `_close_settled_panes` re-check. `FakeAgents::probes` counts
        // every `list`/`list_checked` call that actually reaches the
        // scripted agent — including a second one that only repeats the
        // first's own answer — so a regression that let `ObservedAgents`
        // hand back its cached first snapshot a second time would drop
        // this to 1 while still closing the pane.
        let root = temp_dir("close-stranded-settle-probe");
        seed_unrecorded_done(&root, "20261101-explorer-aaaaaa");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=started\ttask=20261101-explorer-aaaaaa\t\
                 pane=w1:p1",
            )
            .unwrap();
        let args = matches(&["tasks", "--close-stranded", "--yes"]);
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Idle);
        list(&root, None, &args, &mut agents, None).unwrap();
        assert_eq!(
            agents.probes, 2,
            "the top listing, reused once, plus one genuinely fresh re-check before the close"
        );
        assert!(
            agents.panes.is_empty(),
            "the settled pane must actually close"
        );
    }

    #[test]
    fn reclaimable_never_closes_a_pane_without_matching_dispatch_name() {
        let root = temp_dir("reclaim-no-name");
        write(
            &root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-fixer-aaaaaa\trole=scout\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-fixer-aaaaaa\tpane=w1:p1\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=20250101-fixer-aaaaaa\tstatus=done\n",
        );
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Done);
        agents.panes[0].name = Some("sandbox-worker-cx".into());
        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        list(&root, None, &args, &mut agents, None).unwrap();
        assert_eq!(agents.panes.len(), 1);
        // Card 20261108-b-37df85: the name mismatch is now caught while
        // `reclaimable_panes` builds its candidate list (the pane falls
        // to `stale`, never `reclaimable`), so there is no longer a
        // confirmation re-probe to skip a close with — just the one
        // top-level listing.
        assert_eq!(agents.probes, 1);
    }

    #[test]
    fn reclaimable_never_closes_a_pane_reused_by_a_different_live_agent() {
        // Card 20261108-b-37df85 (the mail-reported incident): task T was
        // dispatched under agent `x-fix-cl` at pane `w1:p1`. Herdr now
        // reports a different agent, `y-buil-cl`, answering at that same
        // pane id — a reuse after restart, not T's own session. `--yes`
        // must never issue a pane-close for it, and the listing must not
        // offer it as something that would close.
        let root = temp_dir("reclaim-reused-pane");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261108-fixer-111111\t\
                 branch=main\trole=fixer\tagent=x-fix-cl",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask=20261108-fixer-111111\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1",
            )
            .unwrap();
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Idle);
        agents.panes[0].name = Some("y-buil-cl".into());
        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        list(&root, None, &args, &mut agents, None).unwrap();
        assert_eq!(
            agents.panes.len(),
            1,
            "a pane id reused by a different live agent must never be closed"
        );
    }

    #[test]
    fn reclaimable_closes_a_pane_when_the_recorded_agent_still_matches() {
        let root = temp_dir("reclaim-matching-agent");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261108-fixer-222222\t\
                 branch=main\trole=fixer\tagent=x-fix-cl",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask=20261108-fixer-222222\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1",
            )
            .unwrap();
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_label("w1:p1", "fixer · 20261108-fixer-222222");
        agents.panes[0].name = Some("x-fix-cl".into());
        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        list(&root, None, &args, &mut agents, None).unwrap();
        assert!(
            agents.panes.is_empty(),
            "a pane still hosting the task's own dispatched agent must still be closed"
        );
    }

    /// Card `20261122-b-4ad223` / `20261122-b-e98304`: a recorded, clean
    /// Claude lane whose pane is live and done but whose footer still
    /// shows a running background shell is kept, never closed, even with
    /// `--yes`; the same pane with the footer segment gone is closed as
    /// before. Revert check: make `reclaimable_and_report`'s
    /// `shell_checks` always `Clear` and the first pane closes.
    #[test]
    fn reclaimable_keeps_a_claude_pane_still_waiting_on_its_shell() {
        let shell_footer = include_str!(
            "../../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt"
        );
        for (footer, closes) in [
            (shell_footer.to_string(), false),
            (shell_footer.replace(" · 1 shell", ""), true),
        ] {
            let root = temp_dir("reclaim-waiting-on-shell");
            mv_state::log::ProjectLog::new(&root)
                .append(
                    "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261122-builder-333333\t\
                     branch=main\trole=builder\tagent=x-buil-cl\taccount=claude-a",
                )
                .unwrap();
            mv_state::log::ProjectLog::new(&root)
                .append(
                    "2026-11-01T00:01:00+00:00\tevent=result\ttask=20261122-builder-333333\t\
                     status=done\tstate=done\trevisions=0\tpane=w1:p1",
                )
                .unwrap();
            let toml = format!(
                "[accounts.claude-a]\nkind = \"claude\"\nshort = \"cl\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"/tmp\"\npool = \"claude:a\"\n\
                 [projects.x]\npath = {:?}\n",
                root.display()
            );
            let config =
                crate::commands::load_config_str(&toml, &root.join("config.toml")).unwrap();
            let mut agents = FakeAgents::new(&["w1:p1"])
                .with_status("w1:p1", AgentState::Done)
                .with_label("w1:p1", "builder · 20261122-builder-333333")
                .with_visible("w1:p1", &footer);
            agents.panes[0].name = Some("x-buil-cl".into());
            let args = matches(&["tasks", "--no-reconcile", "--reclaimable", "--yes"]);
            list(&root, None, &args, &mut agents, Some(&config)).unwrap();
            assert_eq!(
                agents.panes.is_empty(),
                closes,
                "footer {footer:?}: a pane still running its shell must be kept"
            );
        }
    }

    #[test]
    fn no_reconcile_leaves_an_unrecorded_done_task_unlogged() {
        let root = temp_dir("no-reconcile");
        seed_unrecorded_done(&root, "20261101-explorer-bbbbbb");
        let args = matches(&["tasks", "--no-reconcile"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("state=reconciled"));
    }

    #[test]
    fn auto_reconcile_skips_when_herdr_is_down() {
        let root = temp_dir("auto-herdr-down");
        seed_unrecorded_done(&root, "20261101-explorer-cccccc");
        let args = matches(&["tasks"]);
        let mut agents = FakeAgents::new(&[]).fail_next(1);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(!log.contains("state=reconciled"));
    }

    #[test]
    fn listing_with_reconcile_gathers_task_events_once() {
        let root = temp_dir("gather-once-reconcile");
        for (task, pane) in [
            ("20261211-builder-run00a", "w1:p1"),
            ("20261211-builder-run00b", "w1:p2"),
            ("20261211-builder-run00c", "w1:p3"),
            ("20261211-builder-run00d", "w1:p4"),
            ("20261211-builder-run00e", "w1:p5"),
        ] {
            seed_started(&root, task, pane);
        }
        seed_unrecorded_done(&root, "20261211-builder-unrec1");
        seed_unrecorded_done(&root, "20261211-builder-unrec2");
        seed_unrecorded_done(&root, "20261211-builder-unrec3");
        let mut agents = FakeAgents::new(&["w1:p1", "w1:p2", "w1:p3", "w1:p4", "w1:p5"])
            .with_status("w1:p1", AgentState::Working)
            .with_status("w1:p2", AgentState::Working)
            .with_status("w1:p3", AgentState::Working)
            .with_status("w1:p4", AgentState::Idle)
            .with_status("w1:p5", AgentState::Idle);
        reset_listing_counters();
        let args = matches(&["tasks", "--reconcile"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert_eq!(
            gather_count(),
            1,
            "five running/stalled rows plus three unrecorded under --reconcile must fold once"
        );
        let states = last_list_states();
        assert_eq!(
            states
                .iter()
                .filter(|(_, state)| matches!(*state, "running" | "stalled"))
                .count(),
            5
        );
        assert_eq!(
            states
                .iter()
                .filter(|(_, state)| *state == "unrecorded")
                .count(),
            3
        );
    }

    #[test]
    fn listing_skips_the_agy_busy_fold_when_no_row_is_stalled() {
        let root = temp_dir("agy-fold-skipped");
        seed_started(&root, "20261211-builder-run00a", "w1:p1");
        seed_started(&root, "20261211-builder-run00b", "w1:p2");
        let mut agents = FakeAgents::new(&["w1:p1", "w1:p2"])
            .with_status("w1:p1", AgentState::Working)
            .with_status("w1:p2", AgentState::Working);
        reset_listing_counters();
        let args = matches(&["tasks", "--no-reconcile"]);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert_eq!(agy_fold_count(), 0);
        assert!(last_list_states()
            .iter()
            .all(|(_, state)| *state == "running"));
    }

    #[test]
    fn auto_reconcile_listing_shows_the_task_as_recorded() {
        let root = temp_dir("auto-reconcile-same-run-recorded");
        seed_unrecorded_done(&root, "20261101-explorer-aaaaaa");
        reset_listing_counters();
        let args = matches(&["tasks"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        assert_eq!(
            last_list_states(),
            vec![("20261101-explorer-aaaaaa".into(), "recorded")]
        );
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=result\ttask=20261101-explorer-aaaaaa"),
            "auto-reconcile must record before the listing gathers: {log}"
        );
    }

    #[test]
    fn reclaimable_yes_never_closes_a_working_pane() {
        let root = temp_dir("reclaimable-working");
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-ffffff\t\
                 branch=main\trole=fixer",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&root)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=result\ttask=20261101-fixer-ffffff\tstatus=done\t\
                 state=done\trevisions=0\tpane=w1:p1",
            )
            .unwrap();
        let args = matches(&["tasks", "--reclaimable", "--yes"]);
        let mut agents = FakeAgents::new(&["w1:p1"]).with_status("w1:p1", AgentState::Working);
        assert!(list(&root, None, &args, &mut agents, None).is_ok());
        assert_eq!(
            agents.list(),
            vec![mv_state::tasks::LiveAgent {
                pane_id: "w1:p1".to_string()
            }],
        );
    }

    #[test]
    fn blocking_prompt_trips_the_pool_and_records_event_limit() {
        let _state = StateDirEnvGuard::new();
        let dir = temp_dir("blocking-prompt");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        mv_state::log::ProjectLog::new(&project)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-llllll\t\
                 branch=\trole=fixer\taccount=seat\tagent=codex-1",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&project)
            .append(
                "2026-11-01T00:01:00+00:00\tevent=started\ttask=20261101-fixer-llllll\tpane=w1:p1",
            )
            .unwrap();
        let config_path = dir.join("config.toml");
        write(
            &config_path,
            &minimal_config(&format!(
                "[projects.sandbox]\npath = {:?}\n\n[projects.sandbox.chains]\nscout = [\"seat\"]\n",
                project.to_str().unwrap()
            )),
        );
        let args = matches_cfg(&["tasks", "sandbox", "--no-reconcile"], &config_path);
        let config = super::super::load_config(&args).unwrap();
        let rolling = "exceeded retry limit, last status: 429 Too Many Requests";
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_visible("w1:p1", rolling);
        assert!(list(&project, Some("sandbox"), &args, &mut agents, Some(&config)).is_ok());
        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=limit\ttask=20261101-fixer-llllll\trule="),
            "expected event=limit: {log:?}"
        );
    }

    /// A project with one started lane on the `codex:test` pool, its config,
    /// and a listing of it whose pane is idle and shows `screen`.
    struct LimitedLane {
        _dir: TempDir,
        project: PathBuf,
        config: mv_config::load::Config,
        args: ArgMatches,
    }

    impl LimitedLane {
        const TASK: &'static str = "20261101-fixer-llllll";

        fn new(name: &str) -> Self {
            let dir = temp_dir(name);
            let project = dir.join("project");
            std::fs::create_dir_all(&project).unwrap();
            let config_path = dir.join("config.toml");
            write(
                &config_path,
                &minimal_config(&format!(
                    "[projects.sandbox]\npath = {:?}\n\n[projects.sandbox.chains]\nscout = [\"seat\"]\n",
                    project.to_str().unwrap()
                )),
            );
            let args = matches_cfg(&["tasks", "sandbox", "--no-reconcile"], &config_path);
            let config = super::super::load_config(&args).unwrap();
            let lane = Self {
                _dir: dir,
                project,
                config,
                args,
            };
            lane.append(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={}\tbranch=\trole=fixer\t\
                 account=seat\tagent=codex-1",
                Self::TASK
            ));
            lane.start();
            lane
        }

        fn append(&self, line: &str) {
            mv_state::log::ProjectLog::new(&self.project)
                .append(line)
                .unwrap();
        }

        fn start(&self) {
            self.append(&format!(
                "2026-11-01T00:01:00+00:00\tevent=started\ttask={}\tpane=w1:p1",
                Self::TASK
            ));
        }

        fn list(&self, screen: &str) {
            let mut agents = FakeAgents::new(&["w1:p1"])
                .with_status("w1:p1", AgentState::Idle)
                .with_visible("w1:p1", screen);
            assert!(list(
                &self.project,
                Some("sandbox"),
                &self.args,
                &mut agents,
                Some(&self.config)
            )
            .is_ok());
        }

        fn state_dir(&self) -> PathBuf {
            state_dir_from_config(&self.config.source_path)
        }

        fn entry(&self) -> mv_state::breaker_store::BreakerEntry {
            mv_state::breaker_store::load(&self.state_dir()).unwrap()["codex:test"].clone()
        }

        fn limit_lines(&self) -> usize {
            std::fs::read_to_string(self.project.join(".multiverse/routing.log"))
                .unwrap()
                .matches("event=limit")
                .count()
        }
    }

    const RETRY_LIMIT_SCREEN: &str = "Ran the suite\n\
        exceeded retry limit, last status: 429 Too Many Requests\n";

    // Revert: drop the banner_already_tripped check and the second listing
    // logs again, and the third fences the pool a person just reset.
    #[test]
    fn listing_again_never_retrips_or_relogs_the_same_banner() {
        let _state = StateDirEnvGuard::new();
        let lane = LimitedLane::new("limit-banner-relisted");
        lane.list(RETRY_LIMIT_SCREEN);
        let first = lane.entry();
        assert_eq!(first.trip_count, Some(1));
        let evidence = first.evidence_path.as_deref().unwrap();
        assert!(
            evidence.ends_with(&format!("+{}+1.txt", LimitedLane::TASK)),
            "{evidence}"
        );
        assert_eq!(lane.limit_lines(), 1);

        // A footer that moved is still the same banner.
        lane.list(&format!("{RETRY_LIMIT_SCREEN}\n› composer   3m idle\n"));
        assert_eq!(lane.entry(), first);
        assert_eq!(lane.limit_lines(), 1);

        breaker::manual_reset(&lane.state_dir(), "codex:test").unwrap();
        lane.list(RETRY_LIMIT_SCREEN);
        assert_eq!(lane.entry().open, Some(false));
        assert_eq!(lane.limit_lines(), 1);
        let evidence = std::fs::read_dir(lane.project.join(".multiverse/evidence")).unwrap();
        assert_eq!(evidence.count(), 1);
    }

    // Revert: skip on the recorded rule alone, without the screen or the
    // pane start, and a lane that runs into the limit again goes unnoticed.
    #[test]
    fn listing_trips_again_on_a_new_banner_or_a_relaunched_pane() {
        let _state = StateDirEnvGuard::new();
        let lane = LimitedLane::new("limit-banner-new");
        lane.list(RETRY_LIMIT_SCREEN);
        breaker::manual_reset(&lane.state_dir(), "codex:test").unwrap();
        let worked_on = format!("{RETRY_LIMIT_SCREEN}Resumed, ran it again\n{RETRY_LIMIT_SCREEN}");
        lane.list(&worked_on);
        assert_eq!(lane.entry().open, None);
        assert_eq!(lane.limit_lines(), 2);

        breaker::manual_reset(&lane.state_dir(), "codex:test").unwrap();
        lane.start();
        lane.list(&worked_on);
        assert_eq!(lane.entry().open, None);
        assert_eq!(lane.limit_lines(), 3);
    }

    // Revert: count a banner as handled without asking the store, and the
    // trip that failed on the damaged store is never made.
    #[test]
    fn a_banner_whose_trip_failed_is_tripped_once_the_store_is_fixed() {
        let _state = StateDirEnvGuard::new();
        let lane = LimitedLane::new("limit-banner-store-damaged");
        let store = mv_state::breaker_store::store_path(&lane.state_dir());
        std::fs::create_dir_all(lane.state_dir()).unwrap();
        std::fs::write(&store, "not json").unwrap();
        lane.list(RETRY_LIMIT_SCREEN);
        assert_eq!(lane.limit_lines(), 1);
        std::fs::remove_file(&store).unwrap();
        lane.list(RETRY_LIMIT_SCREEN);
        assert_eq!(lane.entry().trip_count, Some(1));
    }

    // Revert: classify with no clock, or drop the verdict's reset_at from
    // the TripRequest, and this 90-second throttle fences the pool for hours.
    #[test]
    fn blocking_prompt_trip_honours_the_vendors_stated_reset() {
        let _state = StateDirEnvGuard::new();
        let dir = temp_dir("blocking-prompt-stated-reset");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        for line in [
            "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-llllll\t\
             branch=\trole=fixer\taccount=seat\tagent=claude-1",
            "2026-11-01T00:01:00+00:00\tevent=started\ttask=20261101-fixer-llllll\tpane=w1:p1",
        ] {
            mv_state::log::ProjectLog::new(&project)
                .append(line)
                .unwrap();
        }
        let config_path = dir.join("config.toml");
        let toml = minimal_config(&format!(
            "[projects.sandbox]\npath = {:?}\n\n[projects.sandbox.chains]\nscout = [\"seat\"]\n",
            project.to_str().unwrap()
        ))
        .replace("kind = \"codex\"", "kind = \"claude\"")
        .replace("CODEX_HOME", "CLAUDE_CONFIG_DIR")
        .replace("codex:test", "claude:test")
        .replace("codex = ", "claude = ");
        write(&config_path, &toml);
        let args = matches_cfg(&["tasks", "sandbox", "--no-reconcile"], &config_path);
        let config = super::super::load_config(&args).unwrap();
        let banner = r#"{"type": "rate_limit_error", "message": "Retry in 90s."}"#;
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_visible("w1:p1", banner);
        let wait = time::Duration::seconds(90);
        // The store keeps whole seconds.
        let earliest = mv_core::time::now_utc() + wait - time::Duration::seconds(1);
        assert!(list(&project, Some("sandbox"), &args, &mut agents, Some(&config)).is_ok());
        let latest = mv_core::time::now_utc() + wait;
        let state_dir = state_dir_from_config(&config.source_path);
        let stored = mv_state::breaker_store::load(&state_dir).unwrap();
        let reset_at = stored["claude:test"]
            .reset_at
            .as_deref()
            .and_then(breaker::parse_stored_timestamp)
            .unwrap();
        assert!((earliest..=latest).contains(&reset_at), "{reset_at}");
    }

    /// Card `20261118-b-9226e1`: the same probe, but for a task killed
    /// between pane creation and `agent start` — `routing.log` holds only
    /// `event=pane`, never `event=started`. `probe_blocking_prompt` must
    /// fall back to `TaskEvents::effective_pane` the same way `classify`
    /// does, or it reads `None` and returns before ever looking at the
    /// pane. Revert check: read `events.started_pane.as_deref()` directly
    /// at the top of `probe_blocking_prompt` instead of
    /// `events.effective_pane()`, and this fails — the probe returns
    /// early and no `event=limit` is ever recorded.
    #[test]
    fn blocking_prompt_reads_the_pane_event_pane_when_started_never_landed() {
        let _state = StateDirEnvGuard::new();
        let dir = temp_dir("blocking-prompt-pane-event");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        mv_state::log::ProjectLog::new(&project)
            .append(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=20261101-fixer-llllll\t\
                 branch=\trole=fixer\taccount=seat\tagent=codex-1",
            )
            .unwrap();
        mv_state::log::ProjectLog::new(&project)
            .append("2026-11-01T00:00:30+00:00\tevent=pane\ttask=20261101-fixer-llllll\tpane=w1:p1")
            .unwrap();
        let config_path = dir.join("config.toml");
        write(
            &config_path,
            &minimal_config(&format!(
                "[projects.sandbox]\npath = {:?}\n\n[projects.sandbox.chains]\nscout = [\"seat\"]\n",
                project.to_str().unwrap()
            )),
        );
        let args = matches_cfg(&["tasks", "sandbox", "--no-reconcile"], &config_path);
        let config = super::super::load_config(&args).unwrap();
        let rolling = "exceeded retry limit, last status: 429 Too Many Requests";
        let mut agents = FakeAgents::new(&["w1:p1"])
            .with_status("w1:p1", AgentState::Idle)
            .with_visible("w1:p1", rolling);
        assert!(list(&project, Some("sandbox"), &args, &mut agents, Some(&config)).is_ok());
        let log = std::fs::read_to_string(project.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=limit\ttask=20261101-fixer-llllll\trule="),
            "expected event=limit: {log:?}"
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = mv_state::worktrees::test_support::git()
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {dir:?}");
    }

    #[test]
    fn listing_closes_a_backlog_item_whose_linked_writer_merged() {
        let root = temp_dir("close-merged-cli");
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

        let args = matches(&["tasks"]);
        assert!(list(&root, None, &args, &mut FakeAgents::new(&[]), None).is_ok());
        let items = mv_state::backlog::read_items(&root, false);
        let reread = items.iter().find(|i| i.item == item.item).unwrap();
        assert_eq!(reread.state, "done");
    }

    #[test]
    fn long_account_names_keep_a_separator_before_the_task_state() {
        let row = Row {
            task_id: "20250101-fixer-aaaaaa".into(),
            role: "fixer".into(),
            account: "explorer-seat".into(),
            state: "recorded",
            suffix: "done #3".into(),
            flagged: false,
            note: None,
        };
        assert_eq!(
            display_row(&row).0,
            format!(
                "    {:26} {:10} {:10} {:11} done #3",
                row.task_id, row.role, row.account, row.state
            )
        );
    }

    #[test]
    fn display_row_strips_osc_52_from_role_account_suffix_and_note() {
        let row = Row {
            task_id: "20261102-fixer-abc123".into(),
            role: "Build\u{1b}]52;c;EVIL\u{07}er".into(),
            account: "clau\u{1b}]0;pwned\u{07}de".into(),
            state: "running",
            suffix: "\u{1b}[2Jok".into(),
            flagged: true,
            note: Some("see pane\u{1b}]52;c;EVIL\u{07}".into()),
        };
        let (line, note) = display_row(&row);
        assert!(!line.contains('\u{1b}'));
        assert!(!line.contains('\u{07}'));
        assert!(!line.contains("[2J"));
        assert!(line.contains("Builder"));
        assert!(line.contains("claude"));
        let note = note.expect("note");
        assert!(!note.contains('\u{1b}'));
        assert!(!note.contains("]52;"));
        assert!(note.contains("see pane"));
    }
}
