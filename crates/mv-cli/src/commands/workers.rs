//! `multiverse workers`: one live listing joined to project routing history.
//! Task metadata supplies project, task, seat, role, and age. The table follows
//! live sessions, including idle/done panes; the seats line follows Python's
//! `open_agent_counts` (working/blocked, plus unrecorded startup grace).
//! Unreachable Herdr renders unknown counts and still exits successfully.
//! Active grants are a separate reservation snapshot; they never inflate
//! live occupancy or configured caps. Projection reads do not expire grants.
//! Historical role names remain readable while current live role labels use
//! the current vocabulary.
//!
//! The STATUS column can also show `stalled`, overriding Herdr's own
//! `agent_status` display-only: Herdr cannot tell a lane quietly waiting on
//! its own background job from a dead one, since both can report the same
//! status indefinitely. Herdr's `revision`/`state_change_seq` cannot stand
//! in for that either — they sit still for the whole length of a long
//! build even though the agent is genuinely working, which would flag a
//! busy lane as stalled (card `20261115-b-59e017`). [`stalled_panes`]
//! instead watches a hash of each pane's own content (`herdr pane read
//! <pane> --lines` [`STALL_CONTENT_LINES`], via
//! [`mv_state::pane_watch_store`]) and flags one only once that hash has
//! gone unchanged for [`STALL_THRESHOLD`]. Seat and project occupancy
//! still read Herdr's raw status exactly as before — only the printed
//! STATUS cell changes.
//!
//! The same pane read also yields `waiting-on-shell` (card
//! `20261122-b-e98304`): a Claude seat's pane Herdr reports idle/done whose
//! footer below the prompt still shows `N shell(s)`/`N monitor` running
//! ([`mv_engine::sweep_nudges::waiting_on_shell`]). The lane is waiting on
//! its own background job, not finished; display only, like `stalled`, and
//! shown in preference to it. Antigravity panes showing their own running
//! background task similarly display `working` even when Herdr says idle/done.
//!
//! It also yields `parked-on-prompt` (an unanswered permission, tool-approval
//! or trust prompt) and `dead-launch` (a bare shell, an unfinished shell line
//! or an empty pane) for a running lane launched more than
//! `liveness_check_after_minutes` ago, from the same
//! [`mv_engine::health::classify_lane_screen`] `sweep` mails about. Both
//! replace `stalled`, are display only, and leave occupancy alone. A lane
//! whose agent exited has no row here, since Herdr no longer lists it;
//! `sweep` still reports it.
//!
//! Before printing, `workers` records settled-but-unrecorded outcomes
//! through [`mv_state::tasks::reconcile_project`] (same pass `tasks` uses
//! on a plain listing), so a first-run user does not see
//! "needs --reconcile". `--read-only` skips that write. The live listing
//! already fetched for the table is reused (`CachedAgents`); this command
//! does not make a second `agent list` call. Panes are not closed and
//! stale AWAITING tasks are not expired here.
//!
//! The dispatch-health line ([`DispatchHealth`]) counts failed starts and
//! `-N` retries recorded in the last 24 hours, by seat, from the same one
//! read of each project's routing log. It is a report only: nothing about
//! admission, retry, or queueing reads it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_config::load::{Config, Project};
use mv_config::roles::Role;
use sha2::{Digest, Sha256};

use super::board_data::{parse_herdr_listing, HerdrListing, NeedsCwd};
use super::doctor::{project_path, resolve_config_path, state_dir_from_config};
use super::{herdr_command, run_herdr};
use crate::exit::Failure;
use mv_state::index::{IndexedRecord, Selector};
use mv_state::tasks::{AgentPanes, ReconcileRequest};

// --- Herdr access -----------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LiveAgent {
    name: String,
    status: String,
    pane: String,
    cwd: String,
}

/// `$HERDR_BIN_PATH` when set and non-blank, else the bare `herdr` token —
/// identical semantics to `doctor::herdr_binary` (duplicated locally since
/// that one is private to `doctor.rs` and this task's write scope does not
/// include editing `doctor.rs` to share it).
#[cfg(not(test))]
fn herdr_binary() -> String {
    match std::env::var("HERDR_BIN_PATH") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => "herdr".to_string(),
    }
}

/// Never resolves to a real binary under `cargo test`, for the same reason
/// `doctor.rs` isolates its own test build this way.
#[cfg(test)]
fn herdr_binary() -> String {
    "mv-cli-test-herdr-stub-should-never-exist".to_string()
}

/// One `herdr agent list` call, through the shared runner
/// ([`super::run_herdr`]) so a transient spawn failure is retried rather
/// than read as an unreachable Herdr. `None` means "could not get a
/// trustworthy reply" (spawn failure, nonzero exit, or a reply
/// [`parse_herdr_listing`] rejects: non-JSON, no `result.agents` array, a
/// record without a string `pane_id`, or a nameless record — the one kind
/// whose occupancy is joined through its directory — without a string
/// `cwd`) — every caller renders that as `?`, never as zero.
fn fetch_live_agents(binary: &str) -> Option<Vec<LiveAgent>> {
    let output = run_herdr(mv_engine::mv_herdr::argv::agent_list(), binary).ok()?;
    if output.returncode != 0 {
        return None;
    }
    let records =
        parse_herdr_listing(&output.stdout, HerdrListing::Agents, NeedsCwd::WhenUnnamed).ok()?;
    Some(
        records
            .into_iter()
            .map(|record| LiveAgent {
                name: record.name.unwrap_or_default(),
                status: record.agent_status.unwrap_or_else(|| "unknown".to_owned()),
                pane: record.pane_id,
                cwd: record.foreground_cwd.or(record.cwd).unwrap_or_default(),
            })
            .collect(),
    )
}

/// How many trailing lines of a pane's own content [`stalled_panes`] reads
/// to decide whether it has moved. A named const rather than a magic
/// number, since it is the one knob that trades a longer read for less
/// sensitivity to a pane that is merely scrolling the same handful of
/// lines (a spinner, a progress bar) without ever truly going quiet.
const STALL_CONTENT_LINES: u32 = 200;

/// Identical semantics to `mv_herdr::argv`'s own private `looks_like_flag`
/// (duplicated locally for the same reason `herdr_binary` above is: that
/// one is private to `argv.rs`, and `mv_herdr::argv::pane_read` itself
/// cannot be reused here without also taking on its `--source` flag,
/// which `fetch_pane_content`'s own conformance fixture pins the exact
/// absence of).
fn looks_like_flag(value: &str) -> bool {
    value.starts_with('-') && value != "-"
}

/// `pane read <pane_id> --lines` [`STALL_CONTENT_LINES`], with the
/// positional guard split out so it is testable without spawning a
/// process: flags before `--` so a dash-leading pane id cannot be parsed
/// as `--lines`/`--help` — the same guard `mv_herdr::argv::pane_read`
/// carries for its own callers, restated here (rather than reused)
/// because that function always appends `--source`, a call shape this
/// one's conformance fixture does not expect.
fn pane_read_args(pane_id: &str) -> Vec<String> {
    let mut args = vec!["pane".to_string(), "read".to_string()];
    if looks_like_flag(pane_id) {
        args.push("--lines".to_string());
        args.push(STALL_CONTENT_LINES.to_string());
        args.push("--".to_string());
        args.push(pane_id.to_string());
    } else {
        args.push(pane_id.to_string());
        args.push("--lines".to_string());
        args.push(STALL_CONTENT_LINES.to_string());
    }
    args
}

/// One [`pane_read_args`] call, through the shared runner
/// ([`super::run_herdr`]). `None` means Herdr could not be asked (spawn
/// failure or nonzero exit) — callers must treat that the same as "no
/// signal this cycle," never as "the pane is empty," so a fetch hiccup
/// never looks like content that vanished.
fn fetch_pane_content(binary: &str, pane_id: &str) -> Option<String> {
    let output = run_herdr(herdr_command(&pane_read_args(pane_id)), binary).ok()?;
    (output.returncode == 0).then_some(output.stdout)
}

/// A stable digest of one pane read, so the store never has to hold a
/// whole screen's worth of text just to notice it has not moved.
fn content_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// --- recognition and rendering -----------------------------------------

/// `<project>-<role_short>-<seat_short>`: split off the last two
/// dash-separated segments so a dashed project name still resolves.
fn split_dispatched_name(name: &str) -> Option<(&str, &str, &str)> {
    let seat_dash = name.rfind('-')?;
    let (head, seat_short) = (&name[..seat_dash], &name[seat_dash + 1..]);
    let role_dash = head.rfind('-')?;
    let (project, role_short) = (&head[..role_dash], &head[role_dash + 1..]);
    if project.is_empty() || role_short.is_empty() || seat_short.is_empty() {
        return None;
    }
    Some((project, role_short, seat_short))
}

pub(super) struct Recognized<'c> {
    pub(super) role: Role,
    pub(super) seat: &'c str,
}

/// Every configured worker's base agent name — the writer's own naming
/// algorithm ([`mv_engine::runner::naming::agent_name`]) over each project,
/// chain role (current and retired config key) and chain seat — keyed once
/// so recognizing a live agent is a lookup, not a scan of every project,
/// role and seat (`workers` used to repeat that scan, twice, per live
/// agent). Each base keeps the first configuration that produced it, in
/// the order the scan visited them, so the earliest match still wins.
pub(super) struct WorkerNames<'c> {
    config: &'c Config,
    bases: HashMap<String, (usize, &'c str, Role, &'c str)>,
}

impl<'c> WorkerNames<'c> {
    pub(super) fn new(config: &'c Config) -> Self {
        #[cfg(test)]
        NAME_INDEX_BUILDS.with(|count| count.set(count.get() + 1));
        let mut bases = HashMap::new();
        for project in config.projects.values() {
            for (role, accounts) in &project.chains {
                for account_name in accounts {
                    let Some(account) = config.accounts.get(account_name) else {
                        continue;
                    };
                    for key in [role.config_key(), role.legacy_config_key()] {
                        let code = &key[..key.len().min(4)];
                        let Ok(base) = mv_engine::runner::naming::agent_name(
                            &project.name,
                            code,
                            None,
                            &account.short,
                            project.short.as_deref().unwrap_or(""),
                        ) else {
                            continue;
                        };
                        let order = bases.len();
                        bases.entry(base).or_insert((
                            order,
                            project.name.as_str(),
                            *role,
                            account.name.as_str(),
                        ));
                    }
                }
            }
        }
        Self { config, bases }
    }

    /// Resolve `name`'s role/seat short codes against `project`'s
    /// configured chains — a role is recognized when its current *or* its
    /// retired (pre-rename) config key starts with the name's role-short
    /// token (case-insensitively), and a seat is recognized when some
    /// account assigned to that chain entry has a matching `short`.
    ///
    /// The legacy fallback matters for a live agent: Herdr may still be
    /// running one named before the role rename landed (`sandbox-expl-sb`,
    /// `expl` being Python's short code for what is now `scout`), and this
    /// command must still show it rather than silently dropping it from
    /// the table, the same way a history reader keeps accepting an old
    /// on-disk role name.
    pub(super) fn recognize(&self, name: &str) -> Option<(&'c str, Recognized<'c>)> {
        // Names may use a configured project short or a truncated/hashed
        // slug, and repeated sessions append a numeric instance (`-2`).
        // Reuse the writer's naming algorithm before accepting the
        // historical plain-name shape.
        let numbered = name
            .rsplit_once('-')
            .filter(|(_, suffix)| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
            })
            .and_then(|(base, _)| self.bases.get(base));
        if let Some(&(_, project, role, seat)) = [self.bases.get(name), numbered]
            .into_iter()
            .flatten()
            .min_by_key(|(order, ..)| *order)
        {
            return Some((project, Recognized { role, seat }));
        }
        recognize_plain(self.config, name)
    }

    /// See [`is_dispatched_name`].
    pub(super) fn is_dispatched(&self, name: &str) -> bool {
        self.recognize(name)
            .is_some_and(|(_, worker)| worker.role != Role::Nexus)
    }
}

// Counts `WorkerNames` builds — a thread-local, like `board_data`'s probe
// counters, so parallel tests never see each other's — proving a `workers`
// report builds its lookup once, not once per live agent.
#[cfg(test)]
thread_local! {
    static NAME_INDEX_BUILDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// [`WorkerNames::recognize`] for a single name, as a scan that stops at
/// the first match instead of building the whole lookup; a caller with
/// many names to recognize builds one [`WorkerNames`] instead.
pub(super) fn recognize<'c>(config: &'c Config, name: &str) -> Option<(&'c str, Recognized<'c>)> {
    for project in config.projects.values() {
        for (role, accounts) in &project.chains {
            for account_name in accounts {
                let Some(account) = config.accounts.get(account_name) else {
                    continue;
                };
                for key in [role.config_key(), role.legacy_config_key()] {
                    let code = &key[..key.len().min(4)];
                    let Ok(base) = mv_engine::runner::naming::agent_name(
                        &project.name,
                        code,
                        None,
                        &account.short,
                        project.short.as_deref().unwrap_or(""),
                    ) else {
                        continue;
                    };
                    if name == base
                        || name
                            .strip_prefix(&base)
                            .and_then(|suffix| suffix.strip_prefix('-'))
                            .is_some_and(|suffix| {
                                !suffix.is_empty()
                                    && suffix.bytes().all(|byte| byte.is_ascii_digit())
                            })
                    {
                        return Some((
                            &project.name,
                            Recognized {
                                role: *role,
                                seat: &account.name,
                            },
                        ));
                    }
                }
            }
        }
    }
    recognize_plain(config, name)
}

/// The historical `<project>-<role_short>-<seat_short>` shape, matched
/// against `project`'s own chains once the writer's naming found nothing.
fn recognize_plain<'c>(config: &'c Config, name: &str) -> Option<(&'c str, Recognized<'c>)> {
    let (project_name, role_short, seat_short) = split_dispatched_name(name)?;
    let project = config.projects.get(project_name)?;
    let role_short = role_short.to_ascii_lowercase();
    for (role, accounts) in &project.chains {
        let recognized_role = role.config_key().starts_with(&role_short)
            || role.legacy_config_key().starts_with(&role_short);
        if !recognized_role {
            continue;
        }
        for account_name in accounts {
            if let Some(account) = config.accounts.get(account_name) {
                if account.short.eq_ignore_ascii_case(seat_short) {
                    return Some((
                        project.name.as_str(),
                        Recognized {
                            role: *role,
                            seat: account.name.as_str(),
                        },
                    ));
                }
            }
        }
    }
    None
}

/// The same worker recognition used by the table and backlog authority checks.
pub(super) fn is_dispatched_name(config: &Config, name: &str) -> bool {
    recognize(config, name).is_some_and(|(_, worker)| worker.role != Role::Nexus)
}

/// Every Nexus session name, each mapped to the projects it is the Nexus
/// for: a project's own name, and the (current or legacy) Nexus agent name
/// its Nexus seat hosts for it ([`Config::nexus_account`]: the `seat` pin,
/// else the interactive seat) — [`is_nexus_session_name`]'s and
/// [`super::fleet_facts::is_live_nexus_name`]'s rule, keyed once per report
/// instead of re-derived per live agent.
pub(super) struct NexusNames<'c> {
    names: HashMap<String, Vec<&'c str>>,
}

impl<'c> NexusNames<'c> {
    pub(super) fn new(config: &'c Config) -> Self {
        let mut names: HashMap<String, Vec<&'c str>> = HashMap::new();
        for project in config.projects.values() {
            names
                .entry(project.name.clone())
                .or_default()
                .push(&project.name);
            let Some(account) = config.nexus_account(&project.name) else {
                continue;
            };
            let short = project.short.as_deref().unwrap_or("");
            for nexus in [
                mv_engine::fleet_start::nexus_agent_name(&project.name, &account.short, short),
                mv_engine::fleet_start::nexus_legacy_agent_name(
                    &project.name,
                    &account.short,
                    short,
                ),
            ]
            .into_iter()
            .flatten()
            {
                names.entry(nexus).or_default().push(&project.name);
            }
        }
        Self { names }
    }

    /// See [`is_nexus_session_name`].
    pub(super) fn contains(&self, name: &str) -> bool {
        self.names.contains_key(name)
    }

    /// Projects with a live Nexus pane among `agents` — the same predicate
    /// board and check use, for every project in one pass.
    fn live_projects(&self, agents: &[LiveAgent]) -> HashSet<&'c str> {
        agents
            .iter()
            .filter_map(|agent| self.names.get(agent.name.as_str()))
            .flatten()
            .copied()
            .collect()
    }
}

/// Whether `name` is a Nexus session — a project's own name, or the
/// (current or legacy) Nexus agent name its Nexus seat hosts for it
/// ([`Config::nexus_account`]: the `seat` pin, else the interactive seat).
/// Such a pane is reported on the `nexus sessions` line and never holds a
/// `max_concurrent` slot; `commands::dispatch::fleet_worker_count` uses
/// this same test so the two exclude the same panes.
pub(super) fn is_nexus_session_name(config: &Config, name: &str) -> bool {
    if config.projects.contains_key(name) {
        return true;
    }
    config.projects.values().any(|project| {
        config
            .nexus_account(&project.name)
            .into_iter()
            .any(|account| {
                [
                    mv_engine::fleet_start::nexus_agent_name(
                        &project.name,
                        &account.short,
                        project.short.as_deref().unwrap_or(""),
                    ),
                    mv_engine::fleet_start::nexus_legacy_agent_name(
                        &project.name,
                        &account.short,
                        project.short.as_deref().unwrap_or(""),
                    ),
                ]
                .into_iter()
                .filter_map(Result::ok)
                .any(|nexus| nexus == name)
            })
    })
}

const DASH: &str = "\u{2014}";

/// A pane whose own content has not moved in this long is shown `stalled`
/// regardless of what Herdr's own `agent_status` claims — an operator rule.
/// Herdr alone cannot tell a lane quietly waiting on its own background
/// job from a dead one, since both can report the same status
/// indefinitely; a pane that has produced no new content for this long is
/// worth a human's look either way. Display only: this never closes or
/// signals the pane, it only changes what this table prints.
const STALL_THRESHOLD: time::Duration = time::Duration::minutes(30);

/// One `herdr pane read` per live agent with a pane id — the one read both
/// [`pane_hashes`] (for [`stalled_panes`]) and [`build_report_with_histories`] consume, so
/// background-work checks cost no second Herdr call.
/// `None` (a failed read) is kept as `None` rather than dropped, so that
/// pane still fails open to "just changed" instead of silently vanishing
/// from this cycle's observation.
fn fetch_pane_texts(binary: &str, agents: &[LiveAgent]) -> HashMap<String, Option<String>> {
    agents
        .iter()
        .filter(|agent| !agent.pane.is_empty())
        .map(|agent| (agent.pane.clone(), fetch_pane_content(binary, &agent.pane)))
        .collect()
}

/// Each pane read hashed via [`content_hash`] — the per-pane signal
/// [`stalled_panes`] persists; a failed read stays `None`.
fn pane_hashes(pane_texts: &HashMap<String, Option<String>>) -> HashMap<String, Option<String>> {
    pane_texts
        .iter()
        .map(|(pane, text)| (pane.clone(), text.as_deref().map(content_hash)))
        .collect()
}

/// Persist this cycle's content hash for every pane in `pane_hashes` (via
/// [`mv_state::pane_watch_store`]), and return the `pane_id` of every one
/// that has gone unchanged for at least [`STALL_THRESHOLD`]. A lock
/// timeout or other store error fails open — an empty set, so a transient
/// store problem costs this cycle's staleness signal, never the table
/// itself.
fn stalled_panes(
    state_dir: &Path,
    pane_hashes: &HashMap<String, Option<String>>,
    now: time::OffsetDateTime,
) -> HashSet<String> {
    if pane_hashes.is_empty() {
        return HashSet::new();
    }
    let signals: Vec<_> = pane_hashes
        .iter()
        .map(|(pane_id, hash)| mv_state::pane_watch_store::PaneSignal {
            pane_id,
            content_hash: hash.clone(),
        })
        .collect();
    let Ok(last_changed) = mv_state::pane_watch_store::observe(state_dir, &signals, now) else {
        return HashSet::new();
    };
    last_changed
        .into_iter()
        .filter(|(_, changed_at)| now - *changed_at >= STALL_THRESHOLD)
        .map(|(pane_id, _)| pane_id)
        .collect()
}

#[derive(Default)]
struct WorkerRow {
    project: String,
    task: String,
    age: String,
    role: String,
    seat: String,
    status: String,
    outcome: String,
    /// Where this row's joined task keeps its lane — `None` for a row
    /// recognized by name alone, which has no task to look up.
    lane: Option<LaneRef>,
    /// `--json` only: [`lane_last_activity`] formatted as RFC 3339 UTC, or
    /// `None` (JSON `null`) when nothing is known. Filled by `run` just
    /// before [`render_json`], so the text table never pays for the reads.
    last_activity: Option<String>,
}

/// One joined task's project root plus the ids that name its status files
/// (`task_id`) and its worktree/branch (`lane_id`, which differs from
/// `task_id` for a task dispatched `--into` another task's lane).
struct LaneRef {
    root: PathBuf,
    task_id: String,
    lane_id: String,
}

/// The most recent sign of life for one lane, read without Herdr and
/// without writing anything: the commit time of `multiverse/<lane_id>`
/// (one `git log -1` call), and the mtimes of the task's `status` and
/// `result.md` (lane and main checkout copies) and of the lane worktree's
/// own `HEAD`/`index`. Herdr's `agent list` carries no last-output or
/// updated timestamp (`fixtures/herdr/agent-list*.json`), so the pane
/// contributes nothing here. `None` when no source answers; an instant at
/// or before the Unix epoch is discarded rather than reported, so a
/// zeroed mtime never reads as activity in 1970.
fn lane_last_activity(lane: &LaneRef) -> Option<time::OffsetDateTime> {
    if !mv_core::id::is_valid_identifier(&lane.task_id) {
        return None;
    }
    let lane_root = mv_state::tasks::safe_lane_root(&lane.root, &lane.lane_id);
    let mut files = Vec::new();
    for parent in lane_root.iter().chain(std::iter::once(&lane.root)) {
        let task_dir = mv_core::path::join(parent, ".multiverse/tasks").join(&lane.task_id);
        files.push(task_dir.join("status"));
        files.push(task_dir.join("result.md"));
    }
    if let Some(git_dir) = lane_root.as_deref().and_then(worktree_git_dir) {
        files.push(git_dir.join("HEAD"));
        files.push(git_dir.join("index"));
    }
    let commit = lane_root
        .is_some()
        .then(|| lane_branch_commit_time(&lane.root, &lane.lane_id))
        .flatten();
    files
        .iter()
        .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
        .map(time::OffsetDateTime::from)
        .chain(commit)
        .filter(|instant| instant.unix_timestamp() > 0)
        .max()
}

/// The git directory behind a lane worktree: `<lane>/.git` itself when it
/// is a directory, else the `gitdir:` its `.git` file points at (relative
/// paths resolve against the lane).
fn worktree_git_dir(lane_root: &Path) -> Option<PathBuf> {
    let dot_git = lane_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = Path::new(
        text.lines()
            .find_map(|line| line.strip_prefix("gitdir:"))?
            .trim(),
    );
    Some(lane_root.join(gitdir))
}

/// Committer time of the tip of `refs/heads/multiverse/<lane_id>` in the
/// project repo: one `git log -1 --format=%ct` call. `None` when the branch
/// does not exist or git cannot answer. The fully qualified ref keeps a
/// lane id from ever being read as an option or an ambiguous revision.
fn lane_branch_commit_time(root: &Path, lane_id: &str) -> Option<time::OffsetDateTime> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%ct"])
        .arg(format!("refs/heads/multiverse/{lane_id}"))
        .arg("--")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let seconds = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<i64>()
        .ok()?;
    time::OffsetDateTime::from_unix_timestamp(seconds).ok()
}

/// Fills every joined row's `last_activity` for `--json`.
fn fill_last_activity(report: &mut WorkersReport) {
    for row in report.rows.iter_mut().flatten() {
        row.last_activity = row
            .lane
            .as_ref()
            .and_then(lane_last_activity)
            .map(mv_core::time::format_seconds_utc);
    }
}

fn render_table(rows: &[WorkerRow]) -> String {
    let header = [
        "PROJECT", "TASK", "ROLE", "SEAT", "STATUS", "OUTCOME", "AGE",
    ];
    let cells: Vec<_> = rows
        .iter()
        .map(|row| {
            [
                &row.project,
                &row.task,
                &row.role,
                &row.seat,
                &row.status,
                &row.outcome,
                &row.age,
            ]
            .map(|cell| {
                // Keep each sanitized cell a single whitespace-delimited field,
                // including elapsed ages such as "2 min" and empty metadata.
                let cell = mv_board::layout::sanitize_field(cell)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join("-");
                if cell.is_empty() {
                    DASH.into()
                } else {
                    cell
                }
            })
        })
        .collect();
    let mut widths = header.map(str::len);
    for row in &cells {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let format_row = |row: [&str; 7]| {
        row.iter()
            .enumerate()
            .map(|(index, cell)| {
                if index + 1 == row.len() {
                    (*cell).to_owned()
                } else {
                    format!("{cell:width$}", width = widths[index])
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut out = format_row(header);
    if rows.is_empty() {
        // Python `format_workers_table`: an ok empty `agent list` is a
        // live fleet of zero, so the header is followed by `(none)` rather
        // than a blank body (`tests/test_cli.py` test_workers_command_
        // prints_none_table_when_fleet_is_empty). Found via
        // `conformance/diff_fuzz.py` seed 9000.
        out.push('\n');
        out.push_str("(none)");
        return out;
    }
    for row in &cells {
        out.push('\n');
        out.push_str(&format_row(row.each_ref().map(String::as_str)));
    }
    out
}

/// Whether a Herdr `agent_status` holds a seat — Python's
/// `_OPEN_AGENT_STATES` (`accounts.py:623-624`): only `working`/`blocked`.
fn is_open_agent_status(status: &str) -> bool {
    matches!(status, "working" | "blocked")
}

/// Agent-status map keyed the way [`super::dispatch::live_status_for_task`]
/// looks a task up: agent name, and also `pane_id` so a pane-only history
/// row still joins (card `20261211-b-28f68b`).
fn occupancy_statuses(agents: &[LiveAgent]) -> HashMap<String, String> {
    let mut statuses = HashMap::new();
    for agent in agents {
        if !agent.name.is_empty() {
            statuses.insert(agent.name.clone(), agent.status.clone());
        }
        if !agent.pane.is_empty() {
            statuses.insert(agent.pane.clone(), agent.status.clone());
        }
    }
    statuses
}

/// Python `accounts.open_agent_counts` (`accounts.py:686-861`), keyed by
/// today's config account name so the seats line can look up
/// `sorted(config.accounts)` the same way `board.workers_snapshot` does.
///
/// A recorded `event=result` frees the seat even if Herdr still lists the
/// pane. An unrecorded task occupies when Herdr reports working/blocked, or
/// for the account's startup grace after `started` (or `dispatch` when
/// `started` has not landed yet). Idle/done past that grace do not occupy.
fn open_seat_counts<'a>(
    config: &'a Config,
    history: &[(&'a Project, &'a mv_state::tasks::SweepTask)],
    agents: &[LiveAgent],
) -> BTreeMap<&'a str, u32> {
    let statuses = occupancy_statuses(agents);
    let mut project_root_status = HashMap::new();
    for agent in agents {
        if !agent.name.is_empty() || agent.cwd.is_empty() {
            continue;
        }
        project_root_status.insert(
            mv_core::path::one_spelling(&agent.cwd),
            agent.status.as_str(),
        );
    }

    let mut latest: HashMap<&str, usize> = HashMap::new();
    for (index, (_, task)) in history.iter().enumerate() {
        let Some(key) = super::dispatch::occupancy_join_key(task) else {
            continue;
        };
        let keep_existing = latest
            .get(key)
            .copied()
            .is_some_and(|existing| history[existing].1.dispatch_ordinal >= task.dispatch_ordinal);
        if !keep_existing {
            latest.insert(key, index);
        }
    }

    let now = mv_core::time::now_utc();
    let mut nameless_root_claimed = HashSet::new();
    let mut counts = BTreeMap::<&str, u32>::new();
    for &index in latest.values() {
        let (project, task) = history[index];
        if task.recorded {
            continue;
        }
        let Some(account) = super::dispatch::resolve_task_account(task, config) else {
            continue;
        };
        let mut status = super::dispatch::live_status_for_task(task, &statuses).unwrap_or("");
        let mut root_fallback = false;
        let write_scope_none = Role::from_any_config_key(&task.role)
            .ok()
            .and_then(|role| config.roles.get(&role))
            .is_some_and(|settings| settings.write_scope == "none");
        if status.is_empty() && task.branch.is_empty() && write_scope_none {
            if let Some(root) = project_path(project).and_then(Path::to_str) {
                if let Some(fallback) = project_root_status
                    .get(&mv_core::path::one_spelling(root))
                    .copied()
                {
                    status = fallback;
                    root_fallback = !fallback.is_empty();
                }
            }
        }
        let grace_secs = task
            .account
            .as_deref()
            .and_then(|name| config.accounts.get(name))
            .and_then(|account| account.startup_grace_seconds)
            .unwrap_or(600);
        let grace = time::Duration::seconds(grace_secs.into());
        let started_open = match task.started_at {
            Some(started_at) => now - started_at <= grace,
            None => task
                .dispatched_at
                .is_some_and(|dispatched_at| now - dispatched_at <= grace),
        };
        if !is_open_agent_status(status) && !started_open {
            continue;
        }
        if root_fallback {
            let Some(root) = project_path(project).and_then(Path::to_str) else {
                continue;
            };
            if !nameless_root_claimed.insert(mv_core::path::one_spelling(root)) {
                continue;
            }
        }
        *counts.entry(account.name.as_str()).or_default() += 1;
    }
    counts
}

/// [`render_with_stalled`] with no pane known to be stalled — every
/// existing test that has no notion of pane staleness. `run` always goes
/// through `render_with_stalled` directly, so this wrapper is test-only.
#[cfg(test)]
fn render(config: &Config, agents: Option<&[LiveAgent]>) -> String {
    render_with_stalled(config, agents, &HashSet::new())
}

/// Time-aware reservation projection shared by worker and account reports.
/// It contains only authoritative active grants, never inferred live capacity.
/// [`Self::load`] reads a lock-free snapshot, so a dispatch holding the fleet
/// lock never stalls a report and a read never creates `dispatch.lock`.
#[derive(Default)]
pub(super) struct GrantReservations {
    grants: Vec<mv_state::grant_store::Grant>,
}

impl GrantReservations {
    pub(super) fn load(state_dir: &Path, now: i64) -> Result<Self, Failure> {
        let state = mv_state::grant_store::load_snapshot(state_dir).map_err(|error| {
            Failure::Operation(format!("cannot read grant reservations: {error}"))
        })?;
        Ok(Self::from_state(&state, now))
    }

    /// The same projection over a snapshot the caller already loaded.
    pub(super) fn from_state(state: &mv_state::grant_store::GrantState, now: i64) -> Self {
        Self {
            grants: state.active_at(now).cloned().collect(),
        }
    }

    /// An untargeted grant belongs to the project, not to every account.
    pub(super) fn for_seat(&self, seat: Option<&str>) -> Self {
        Self {
            grants: self
                .grants
                .iter()
                .filter(|grant| grant.seat.as_deref() == seat)
                .cloned()
                .collect(),
        }
    }

    pub(super) fn reserved_lanes(&self) -> u64 {
        self.grants
            .iter()
            .map(|grant| u64::from(grant.remaining_lanes))
            .sum()
    }

    pub(super) fn text_lines(&self) -> Vec<String> {
        if self.grants.is_empty() {
            return Vec::new();
        }
        let mut lines = vec![format!(
            "grants: {} active, {} reserved lanes remaining",
            self.grants.len(),
            self.reserved_lanes()
        )];
        for grant in &self.grants {
            let expiry = time::OffsetDateTime::from_unix_timestamp(grant.expires_at)
                .map(mv_core::time::format_seconds_utc)
                .unwrap_or_else(|_| grant.expires_at.to_string());
            lines.push(mv_board::layout::sanitize_field(&format!(
                "  grant {}: project {}, remaining {}, used {}/{}, expires {}, seat {}, role {} (active)",
                grant.id, grant.project, grant.remaining_lanes, grant.consumed_lanes,
                grant.total_lanes, expiry, grant.seat.as_deref().unwrap_or("any"),
                grant.role.as_deref().unwrap_or("any")
            )));
        }
        lines
    }

    /// Public capacity fields only: no operator, reason, or notice payload.
    /// Stable ID order comes from the store's BTreeMap; keys are alphabetical.
    pub(super) fn json(&self) -> String {
        let grants = self.grants.iter().map(|grant| format!(
            "{{\"consumed_lanes\": {}, \"expires_at\": {}, \"id\": {}, \"project\": {}, \"remaining_lanes\": {}, \"role\": {}, \"seat\": {}, \"status\": \"active\", \"total_lanes\": {}}}",
            grant.consumed_lanes, grant.expires_at, json_escape(&grant.id),
            json_escape(&grant.project), grant.remaining_lanes,
            grant.role.as_deref().map_or_else(|| "null".to_owned(), json_escape),
            grant.seat.as_deref().map_or_else(|| "null".to_owned(), json_escape),
            grant.total_lanes
        )).collect::<Vec<_>>();
        format!(
            "{{\"active_count\": {}, \"reservations\": [{}], \"reserved_lanes\": {}}}",
            self.grants.len(),
            grants.join(", "),
            self.reserved_lanes()
        )
    }
}

/// Structured form of `workers`' report: the live table rows (`None` only
/// when Herdr was unreachable — an empty, reachable fleet is `Some(vec![])`
/// and still renders a table) plus the four summary lines' own numbers.
/// Shared by the text renderer and `--json` so the seat/project occupancy
/// computation below (the heavily-tested part of this module) is derived
/// exactly once — the same split `mv_engine::health`'s `HealthReport` /
/// `problems_json` uses between computing and rendering.
struct WorkersReport {
    rows: Option<Vec<WorkerRow>>,
    worker_count: Option<u32>,
    max_concurrent: u32,
    /// `(seat name, open count)`; `open` is `None` only when Herdr was
    /// unreachable.
    seats: Vec<(String, Option<u32>)>,
    /// `(project name, open count, ceiling, dormant)`; `open` is `None` only
    /// when Herdr was unreachable. `dormant` is true only when Herdr answered,
    /// `project.autostart` is false, and the project has no live Nexus pane.
    projects: Vec<(String, Option<u32>, u32, bool)>,
    orchestrator_count: Option<u32>,
    grants: GrantReservations,
    /// Seat caps and own queues (card `20261207-b-540d0a`); `None` unless
    /// the config uses `[seats.<seat>]`, a project `seat`, `queue = "own"`,
    /// or `seat_caps`, so a config without them reads exactly as before.
    placement: Option<PlacementReport>,
    /// Short GitHub freshness label per project, from the cache only.
    github: BTreeMap<String, String>,
    /// Failed starts and retries over [`HEALTH_WINDOW`], fleet-wide.
    dispatch_health: DispatchHealth,
}

/// `workers`' seat-cap and own-queue sections (card `20261207-b-540d0a`).
#[derive(Debug, Default, PartialEq, Eq)]
struct PlacementReport {
    degraded: Vec<String>,
    /// `(seat, open across every project, fleet-wide cap)` for every seat
    /// with a cap: the lower of `accounts limit` and `[seats.<seat>]
    /// max_lanes`. `open` is `None` only when Herdr was unreachable.
    seat_caps: Vec<(String, Option<u32>, u32)>,
    /// `(project, seat, this project's lanes on it, project cap, pinned)`
    /// for each `seat_caps` entry and each pinned seat.
    project_seats: Vec<(String, String, u32, Option<u32>, bool)>,
    /// `(project, own lanes, max_lanes, pinned seat)` for each own queue.
    own_queues: Vec<(String, u32, u32, Option<String>)>,
}

/// Builds [`PlacementReport`] from the same per-project histories the rest
/// of the report used; per-project lanes are counted the way dispatch
/// enforces `seat_caps` and `max_lanes`, on the same listing (`agents`).
fn placement_report(
    config: &Config,
    state_dir: Option<&Path>,
    agents: Option<&[LiveAgent]>,
    seats: &[(String, Option<u32>)],
    histories: &[ProjectHistory<'_>],
) -> Option<PlacementReport> {
    let mut report = PlacementReport::default();
    if let Some(error) = state_dir.and_then(|dir| mv_state::seatstate_store::load(dir).err()) {
        report
            .degraded
            .push(super::board_data::admission_degraded_line(&error));
    }
    if !config.has_seat_placement() {
        return (!report.degraded.is_empty()).then_some(report);
    }
    for (name, open) in seats {
        let state_cap = match state_dir
            .map(|dir| mv_engine::seatstate::get_cap(dir, name))
            .transpose()
        {
            Ok(cap) => cap.flatten(),
            Err(error) => {
                let note = super::board_data::admission_degraded_line(&error);
                if !report.degraded.contains(&note) {
                    report.degraded.push(note);
                }
                continue;
            }
        };
        if let Some(cap) = mv_engine::dispatch::seat_limit(state_cap, config.seat_max_lanes(name)) {
            report.seat_caps.push((name.clone(), *open, cap));
        }
    }
    let statuses = agents.map(occupancy_statuses);
    let mut names: Vec<&String> = config.projects.keys().collect();
    names.sort();
    for name in names {
        let placement = config.placement(name);
        let history = histories.iter().find(|entry| &entry.project.name == name);
        let root = history.map_or(Path::new(""), |entry| entry.root);
        let tasks: &[mv_state::tasks::SweepTask] =
            history.map_or(&[], |entry| entry.tasks.as_slice());
        let lanes = super::dispatch::project_seat_lanes(root, config, tasks, statuses.as_ref());
        let mut seats: Vec<&String> = placement.seat_caps.keys().collect();
        if let Some(pinned) = &placement.seat {
            if !seats.contains(&pinned) {
                seats.push(pinned);
            }
        }
        seats.sort();
        for seat in seats {
            report.project_seats.push((
                name.clone(),
                seat.clone(),
                lanes.get(seat).copied().unwrap_or(0),
                placement.seat_caps.get(seat).copied(),
                placement.seat.as_ref() == Some(seat),
            ));
        }
        if let Some(max_lanes) = placement.max_lanes {
            report.own_queues.push((
                name.clone(),
                super::dispatch::worker_lane_count(root, config, tasks, statuses.as_ref()),
                max_lanes,
                placement.seat.clone(),
            ));
        }
    }
    Some(report)
}

/// [`PlacementReport`]'s text lines, appended after the summary lines.
fn placement_lines(report: &PlacementReport) -> Vec<String> {
    let mut lines = report.degraded.clone();
    if !report.seat_caps.is_empty() {
        lines.push(format!(
            "seat caps (all projects): {}",
            report
                .seat_caps
                .iter()
                .map(|(seat, open, cap)| format!(
                    "{seat} {}/{cap}",
                    open.map_or("?".to_string(), |n| n.to_string())
                ))
                .collect::<Vec<_>>()
                .join("  ")
        ));
    }
    if !report.project_seats.is_empty() {
        lines.push(format!(
            "project seat caps: {}",
            report
                .project_seats
                .iter()
                .map(|(project, seat, open, cap, pinned)| {
                    let cap = cap.map_or("-".to_string(), |n| n.to_string());
                    let pin = if *pinned { " (pinned)" } else { "" };
                    format!("{project} on {seat} {open}/{cap}{pin}")
                })
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if !report.own_queues.is_empty() {
        lines.push(format!(
            "own queues (not counted in workers/max_concurrent): {}",
            report
                .own_queues
                .iter()
                .map(|(project, open, max_lanes, seat)| match seat {
                    Some(seat) => format!("{project} {open}/{max_lanes} on {seat}"),
                    None => format!("{project} {open}/{max_lanes}"),
                })
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    lines
        .into_iter()
        .map(|line| mv_board::layout::sanitize_field(&line))
        .collect()
}

/// [`PlacementReport`]'s three top-level `--json` keys, each preceded by
/// `, ` so it splices into [`render_json`]'s alphabetical key order.
fn placement_json(report: &PlacementReport) -> (String, String, String) {
    let own_queues: Vec<String> = report
        .own_queues
        .iter()
        .map(|(project, open, max_lanes, seat)| {
            format!(
                "{{\"max_lanes\": {max_lanes}, \"name\": {}, \"open\": {open}, \"seat\": {}}}",
                json_escape(project),
                seat.as_deref()
                    .map_or_else(|| "null".to_owned(), json_escape)
            )
        })
        .collect();
    let project_seats: Vec<String> = report
        .project_seats
        .iter()
        .map(|(project, seat, open, cap, pinned)| {
            format!(
                "{{\"cap\": {}, \"open\": {open}, \"pinned\": {pinned}, \"project\": {}, \"seat\": {}}}",
                json_opt_u32(*cap),
                json_escape(project),
                json_escape(seat)
            )
        })
        .collect();
    let seat_caps: Vec<String> = report
        .seat_caps
        .iter()
        .map(|(seat, open, cap)| {
            format!(
                "{{\"cap\": {cap}, \"name\": {}, \"open\": {}}}",
                json_escape(seat),
                json_opt_u32(*open)
            )
        })
        .collect();
    (
        format!(", \"own_queues\": [{}]", own_queues.join(", ")),
        format!(", \"project_seat_caps\": [{}]", project_seats.join(", ")),
        format!(
            ", \"seat_caps\": [{}]{}",
            seat_caps.join(", "),
            if report.degraded.is_empty() {
                String::new()
            } else {
                format!(
                    ", \"degraded\": [{}]",
                    report
                        .degraded
                        .iter()
                        .map(|note| json_escape(note))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ),
    )
}

/// One invocation's folded task history for one configured project, shared
/// across auto-reconcile, report construction (including the fleet-cap count),
/// and the plain-text unrecorded-outcomes note so `workers` folds each
/// project's routing log once per run.
struct ProjectHistory<'c> {
    project: &'c Project,
    root: &'c Path,
    tasks: Vec<mv_state::tasks::SweepTask>,
    health: DispatchHealth,
}

/// What one read of a project's routing log yields: the folded tasks, and
/// the dispatch-health counts taken from the raw records, which the fold
/// does not keep (a later `supersede` or re-dispatch replaces an outcome).
#[derive(Default)]
struct HistoryFold {
    tasks: Vec<mv_state::tasks::SweepTask>,
    health: DispatchHealth,
}

/// The production history loader. Like `mv_state::tasks::sweep_tasks`, an
/// unreadable log yields no tasks, but it is counted in
/// [`DispatchHealth::unreadable_logs`] so the health line never passes a
/// log it could not read off as a clean one.
fn load_history(root: &Path) -> HistoryFold {
    let Ok((_, snapshot)) = mv_state::log::read_history_for_root(root) else {
        return HistoryFold {
            tasks: Vec::new(),
            health: DispatchHealth {
                unreadable_logs: u32::from(root.is_dir()),
                ..Default::default()
            },
        };
    };
    let records = snapshot.records(Selector::Tasks);
    HistoryFold {
        tasks: mv_state::tasks::sweep_tasks_from(root, &records),
        health: DispatchHealth::from_records(&records, mv_core::time::now_utc()),
    }
}

fn load_project_histories<'c>(
    config: &'c Config,
    load: &mut impl FnMut(&Path) -> HistoryFold,
) -> Vec<ProjectHistory<'c>> {
    config
        .projects
        .values()
        .filter_map(|project| {
            let root = project_path(project)?;
            let HistoryFold { tasks, health } = load(root);
            Some(ProjectHistory {
                project,
                root,
                tasks,
                health,
            })
        })
        .collect()
}

/// How far back the dispatch-health line looks.
const HEALTH_WINDOW: time::Duration = time::Duration::hours(24);

/// Seat shown for a failed start whose log has no dispatch record naming
/// one.
const UNKNOWN_SEAT: &str = "unknown";

/// One seat's dispatch-health counts. Each lane counts once per column.
#[derive(Debug, Default, PartialEq, Eq)]
struct SeatHealth {
    /// Lanes with a `state=failed-to-start` result record.
    failed_to_start: u32,
    /// Lanes dispatched under a `-N` task id ([`is_retry_id`]).
    retries: u32,
}

/// Failed starts and retries recorded within [`HEALTH_WINDOW`], by seat.
#[derive(Debug, Default, PartialEq, Eq)]
struct DispatchHealth {
    /// Whether the window holds any dispatch or failed start. A quiet
    /// window prints no text line, so output without recent history reads
    /// as it always has.
    active: bool,
    /// Only seats with a nonzero count, named as the log recorded them.
    seats: BTreeMap<String, SeatHealth>,
    /// Project logs that exist but could not be read.
    unreadable_logs: u32,
}

impl DispatchHealth {
    /// Counts one project's records. Each record is placed by its own
    /// timestamp, so a lane dispatched before the window whose start
    /// failed inside it still counts. A failed start stays counted when a
    /// later record corrects that lane's outcome. Damaged records and
    /// unreadable timestamps are skipped, as every history fold does.
    fn from_records(records: &[IndexedRecord], now: time::OffsetDateTime) -> Self {
        let mut health = Self::default();
        let mut seat_of: HashMap<String, String> = HashMap::new();
        let mut failed: HashSet<String> = HashSet::new();
        let mut retried: HashSet<String> = HashSet::new();
        for record in records {
            if !matches!(record.entry.event.as_str(), "dispatch" | "result") {
                continue;
            }
            let Ok(parsed) = record.parse() else {
                continue;
            };
            let Some(task) = parsed.fields.get("task") else {
                continue;
            };
            let recent = mv_core::time::parse_flexible(&parsed.when)
                .is_ok_and(|when| now - when <= HEALTH_WINDOW);
            if parsed.event() == "dispatch" {
                let seat = parsed
                    .fields
                    .get("account")
                    .filter(|seat| !seat.is_empty())
                    .map_or(UNKNOWN_SEAT, String::as_str);
                seat_of.insert(task.clone(), seat.to_owned());
                if recent {
                    health.active = true;
                    if is_retry_id(task) && retried.insert(task.clone()) {
                        health.seats.entry(seat.to_owned()).or_default().retries += 1;
                    }
                }
            } else if recent
                && parsed
                    .fields
                    .get("state")
                    .is_some_and(|state| state == "failed-to-start")
            {
                health.active = true;
                if failed.insert(task.clone()) {
                    let seat = seat_of.get(task).map_or(UNKNOWN_SEAT, String::as_str);
                    health
                        .seats
                        .entry(seat.to_owned())
                        .or_default()
                        .failed_to_start += 1;
                }
            }
        }
        health
    }

    /// Sums every project's counts. Config loading refuses two projects
    /// that resolve to one path, so no log is summed twice.
    fn fleet(histories: &[ProjectHistory<'_>]) -> Self {
        let mut fleet = Self::default();
        for entry in histories {
            fleet.active |= entry.health.active;
            fleet.unreadable_logs += entry.health.unreadable_logs;
            for (seat, counts) in &entry.health.seats {
                let total = fleet.seats.entry(seat.clone()).or_default();
                total.failed_to_start += counts.failed_to_start;
                total.retries += counts.retries;
            }
        }
        fleet
    }

    /// The text line, or `None` when the window is quiet and every log
    /// was readable.
    fn text_line(&self) -> Option<String> {
        if !self.active && self.unreadable_logs == 0 {
            return None;
        }
        let column = |label: &str, count: fn(&SeatHealth) -> u32| {
            let total: u32 = self.seats.values().map(count).sum();
            let by_seat: Vec<String> = self
                .seats
                .iter()
                .filter(|(_, counts)| count(counts) > 0)
                .map(|(seat, counts)| format!("{seat} {}", count(counts)))
                .collect();
            if by_seat.is_empty() {
                format!("{label} {total}")
            } else {
                format!("{label} {total} ({})", by_seat.join(", "))
            }
        };
        let mut line = format!(
            "dispatch health (last {} h): {}; {}",
            HEALTH_WINDOW.whole_hours(),
            column("failed to start", |counts| counts.failed_to_start),
            column("retries", |counts| counts.retries),
        );
        if self.unreadable_logs > 0 {
            line.push_str(&format!(
                "; {} project log(s) unreadable",
                self.unreadable_logs
            ));
        }
        Some(line)
    }

    /// The `dispatch_health` value in `--json`, always present there.
    fn json(&self) -> String {
        let seats: Vec<String> = self
            .seats
            .iter()
            .map(|(seat, counts)| {
                format!(
                    "{{\"failed_to_start\": {}, \"name\": {}, \"retries\": {}}}",
                    counts.failed_to_start,
                    json_escape(seat),
                    counts.retries
                )
            })
            .collect();
        format!(
            "{{\"failed_to_start\": {}, \"retries\": {}, \"seats\": [{}], \"unreadable_logs\": {}, \"window_hours\": {}}}",
            self.seats
                .values()
                .map(|counts| counts.failed_to_start)
                .sum::<u32>(),
            self.seats.values().map(|counts| counts.retries).sum::<u32>(),
            seats.join(", "),
            self.unreadable_logs,
            HEALTH_WINDOW.whole_hours()
        )
    }
}

/// Whether `task_id` is a `<base>-N` id minted because `<base>` was already
/// taken: `N` is 2 to 99, the range dispatch tries, and `<base>` ends in the
/// usual six-hex digest. The digest check keeps an all-digit digest
/// (`...-builder-123456`) from reading as a suffix.
fn is_retry_id(task_id: &str) -> bool {
    let Some((base, suffix)) = task_id.rsplit_once('-') else {
        return false;
    };
    let numbered = matches!(
        suffix.as_bytes(),
        [b'2'..=b'9'] | [b'1'..=b'9', b'0'..=b'9']
    );
    numbered
        && base.rsplit_once('-').is_some_and(|(_, digest)| {
            digest.len() == 6 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Builds the full `workers` report. Takes already-fetched live agents
/// (`None` means Herdr was unreachable or unparseable) so this stays unit
/// testable without a subprocess; see the module docs for why a live
/// fetch's output can only be compared to the recorded conformance
/// scenarios once the config-loading gap they both hit is fixed elsewhere.
///
/// `stalled_panes` (pane ids, from [`stalled_panes`]) overrides only the
/// STATUS column's displayed text — never seat/project occupancy, which
/// still reads `agent.status` exactly as Herdr reported it, so a pane
/// shown `stalled` here still occupies its seat precisely as before.
///
/// `pane_texts` supplies the same cached reads used by the stall check.
/// Idle/done Claude panes with running shells display `waiting-on-shell`;
/// Antigravity panes with running tasks display `working`. A joined lane past
/// `liveness_check_after_minutes` can display `parked-on-prompt` or
/// `dead-launch`. All take precedence over `stalled`, in that order. These
/// overrides only change the displayed status.
#[cfg(test)]
fn build_report(
    config: &Config,
    agents: Option<&[LiveAgent]>,
    stalled_panes: &HashSet<String>,
    pane_texts: &HashMap<String, Option<String>>,
) -> WorkersReport {
    let histories = load_project_histories(config, &mut load_history);
    build_report_with_histories(config, agents, stalled_panes, pane_texts, &histories)
}

fn build_report_with_histories(
    config: &Config,
    agents: Option<&[LiveAgent]>,
    stalled_panes: &HashSet<String>,
    pane_texts: &HashMap<String, Option<String>>,
    histories: &[ProjectHistory<'_>],
) -> WorkersReport {
    let now = mv_core::time::now_utc();
    let screen_check_after =
        time::Duration::minutes(i64::from(config.liveness_check_after_minutes));
    let display_status =
        |agent: &LiveAgent, seat: &str, task: Option<&mv_state::tasks::SweepTask>| {
            let kind = config
                .accounts
                .get(seat)
                .map(|account| account.kind.as_str());
            let text = pane_texts.get(&agent.pane).and_then(Option::as_deref);
            let busy = kind.zip(text).is_some_and(|(kind, text)| {
                mv_engine::dispatch::pane_busy_with_background_work(kind, text)
            });
            let screen_label = text
                .filter(|_| {
                    !busy
                        && task.is_some_and(|task| {
                            mv_engine::health::lane_screen_due(task, screen_check_after, now)
                        })
                })
                .and_then(|text| {
                    mv_engine::health::classify_lane_screen(
                        text,
                        kind.unwrap_or(""),
                        agent.status == "working",
                    )
                    .label()
                });
            if busy && matches!(agent.status.as_str(), "idle" | "done") {
                if kind == Some("antigravity") {
                    "working".to_string()
                } else {
                    "waiting-on-shell".to_string()
                }
            } else if let Some(label) = screen_label {
                label.to_string()
            } else if !agent.pane.is_empty() && stalled_panes.contains(&agent.pane) {
                "stalled".to_string()
            } else {
                agent.status.clone()
            }
        };
    let mut projects: Vec<&String> = config.projects.keys().collect();
    projects.sort();
    let mut accounts: Vec<&String> = config.accounts.keys().collect();
    accounts.sort();

    let history: Vec<(&Project, &mv_state::tasks::SweepTask)> = histories
        .iter()
        .flat_map(|entry| entry.tasks.iter().map(move |task| (entry.project, task)))
        .collect();
    let mut seat_counts = BTreeMap::<&str, u32>::new();
    let mut project_counts = BTreeMap::<&str, u32>::new();
    // Built once per report: per-agent recognition used to rescan every
    // configured project, role and seat for each live agent.
    let worker_names = WorkerNames::new(config);
    let nexus_names = NexusNames::new(config);

    let (rows, worker_count, orchestrator_count) = match agents {
        Some(agents) => {
            seat_counts = open_seat_counts(config, &history, agents);
            let mut latest_by_agent: HashMap<&str, (&Project, &mv_state::tasks::SweepTask)> =
                HashMap::new();
            for &(project, task) in &history {
                let Some(key) = super::dispatch::occupancy_join_key(task) else {
                    continue;
                };
                // `>=` preserves `Iterator::max_by_key`'s last-wins tie-break.
                let replace = latest_by_agent
                    .get(key)
                    .is_none_or(|(_, existing)| task.dispatch_ordinal >= existing.dispatch_ordinal);
                if replace {
                    latest_by_agent.insert(key, (project, task));
                }
            }
            let mut rows = Vec::new();
            let mut orchestrators = 0u32;
            // A recorded task's row still prints (still-open panes worth a
            // human's look stay visible), but the `workers N/CAP` count
            // below never includes it — it is
            // `commands::dispatch::fleet_worker_count`, the number dispatch
            // enforces (cards `20261116-b-ed6d3c`, `20261123-b-a80bc1`).
            for agent in agents {
                if nexus_names.contains(&agent.name) {
                    orchestrators += 1;
                    continue;
                }
                if !worker_names.is_dispatched(&agent.name) {
                    continue;
                }
                let joined = latest_by_agent
                    .get(agent.name.as_str())
                    .or_else(|| latest_by_agent.get(agent.pane.as_str()))
                    .copied();
                if let Some((project, task)) = joined {
                    let seat = task.account.as_deref().unwrap_or(DASH);
                    *project_counts.entry(&project.name).or_default() += 1;
                    let age = task
                        .dispatched_at
                        .map(|stamp| {
                            mv_state::tasks::format_elapsed(mv_core::time::now_utc() - stamp)
                        })
                        .unwrap_or_default();
                    rows.push(WorkerRow {
                        project: project.name.clone(),
                        task: task.task_id.clone(),
                        age,
                        role: Role::from_any_config_key(&task.role)
                            .map_or_else(|_| task.role.clone(), |role| role.config_key().into()),
                        lane: project_path(project).map(|root| LaneRef {
                            root: root.to_path_buf(),
                            task_id: task.task_id.clone(),
                            lane_id: mv_state::tasks::lane_task_id(task).to_owned(),
                        }),
                        last_activity: None,
                        seat: seat.into(),
                        status: display_status(agent, seat, Some(task)),
                        outcome: task.status.map_or_else(
                            || {
                                if task.file_status.is_some() {
                                    "done-unrecorded"
                                } else {
                                    "running"
                                }
                                .into()
                            },
                            |status| status.as_str().into(),
                        ),
                    });
                } else if let Some((_project, recognized)) = worker_names.recognize(&agent.name) {
                    rows.push(WorkerRow {
                        role: recognized.role.config_key().into(),
                        seat: recognized.seat.into(),
                        status: display_status(agent, recognized.seat, None),
                        ..Default::default()
                    });
                } else if !agent.cwd.is_empty() {
                    // Lost leases retain project occupancy through cwd even when
                    // the agent no longer carries a dispatched name.
                    if let Some(project) = config
                        .projects
                        .values()
                        .filter(|project| {
                            project_path(project)
                                .is_some_and(|root| Path::new(&agent.cwd).starts_with(root))
                        })
                        .max_by_key(|project| {
                            project_path(project).map(|root| root.components().count())
                        })
                    {
                        if agent.name.is_empty() {
                            *project_counts.entry(&project.name).or_default() += 1;
                        }
                    }
                }
            }
            rows.sort_by(|a, b| {
                (&a.project, &a.task, &a.role, &a.seat)
                    .cmp(&(&b.project, &b.task, &b.role, &b.seat))
            });
            // Card 20261123-b-a80bc1: the `workers N/CAP` count is the
            // one dispatch enforces, computed by the same function from
            // the same listing — never a second tally kept here.
            // Deduplicate by canonical root the same way `dispatch::fleet_histories`
            // does, reusing `histories` instead of folding every log again.
            let statuses = occupancy_statuses(agents);
            let mut seen_roots: HashSet<PathBuf> = HashSet::new();
            // Card 20261207-b-540d0a: an own-queue project's on-pin lanes
            // are shown in their own section, never in `workers N/CAP`.
            // The shared counter refines this per-root tag per task, so
            // off-pin lanes (foreign councillors, a borrowed Critic) and a
            // pinned project's lanes on an unknown seat do count.
            let unique_tasks = histories
                .iter()
                .filter(|entry| {
                    crate::commands::canonical(entry.root)
                        .ok()
                        .is_some_and(|root| seen_roots.insert(root))
                })
                .flat_map(|entry| {
                    let counts = !config.placement(&entry.project.name).is_own_queue();
                    entry
                        .tasks
                        .iter()
                        .map(move |task| (entry.root, task, counts))
                });
            let cap_count = super::dispatch::fleet_worker_count_from_tagged(
                config,
                unique_tasks,
                Some(&statuses),
            );
            (Some(rows), Some(cap_count), Some(orchestrators))
        }
        None => (None, None, None),
    };

    let seats = accounts
        .iter()
        .map(|name| {
            let open = agents.map(|_| seat_counts.get(name.as_str()).copied().unwrap_or(0));
            (name.to_string(), open)
        })
        .collect();

    let live_nexus = agents.map(|live| nexus_names.live_projects(live));
    let projects = projects
        .iter()
        .map(|name| {
            let project = &config.projects[*name];
            let ceiling = project.max_slots.unwrap_or(config.max_concurrent);
            let open = agents.map(|_| project_counts.get(name.as_str()).copied().unwrap_or(0));
            let dormant = live_nexus
                .as_ref()
                .is_some_and(|live| !project.autostart && !live.contains(project.name.as_str()));
            (name.to_string(), open, ceiling, dormant)
        })
        .collect();

    WorkersReport {
        rows,
        worker_count,
        max_concurrent: config.max_concurrent,
        seats,
        projects,
        orchestrator_count,
        grants: GrantReservations::default(),
        placement: None,
        github: BTreeMap::new(),
        dispatch_health: DispatchHealth::fleet(histories),
    }
}

/// Renders [`WorkersReport`] exactly as `workers`' plain-text output has
/// always read: `render_table`'s block (only when Herdr was reachable),
/// a blank line, then the four `workers`/`seats`/`projects`/`nexus
/// sessions` summary lines, each number a bare `?` for "unknown" (Herdr
/// unreachable) — never the `--json` renderer's `null`. Active grants append
/// a separate section, leaving the historical output unchanged when absent;
/// so does the dispatch-health line after `nexus sessions`.
fn render_text(report: &WorkersReport) -> String {
    let mut sections = Vec::new();
    if let Some(rows) = &report.rows {
        sections.push(render_table(rows));
    }

    let worker_line = format!(
        "workers {}/{}",
        report
            .worker_count
            .map_or("?".to_string(), |n| n.to_string()),
        report.max_concurrent
    );

    let seat_line = format!(
        "seats: {}",
        report
            .seats
            .iter()
            .map(|(name, open)| format!(
                "{name} {}",
                open.map_or("?".to_string(), |n| n.to_string())
            ))
            .collect::<Vec<_>>()
            .join("  ")
    );

    let project_line = format!(
        "projects: {}",
        report
            .projects
            .iter()
            .map(|(name, open, ceiling, dormant)| {
                let open_text = open.map_or_else(|| "?".to_string(), |n| n.to_string());
                let dormant_text = if *dormant {
                    ", dormant (manual start)"
                } else {
                    ""
                };
                let github_text = report
                    .github
                    .get(name)
                    .map(|label| format!(", github: {label}"))
                    .unwrap_or_default();
                if name == mv_state::activity::HUB_PROJECT_NAME {
                    format!(
                        "{name} {open_text} open, ceiling {ceiling}{dormant_text}{github_text} (home hub)"
                    )
                } else {
                    format!("{name} {open_text} open, ceiling {ceiling}{dormant_text}{github_text}")
                }
            })
            .collect::<Vec<_>>()
            // Each project already contains a comma (`0 open, ceiling N`);
            // Python joins them with `"; "` (`board.format_workers_totals`).
            .join("; ")
    );

    let orchestrator_line = format!(
        "nexus sessions {} (excluded from workers; they do not count against max_concurrent)",
        report
            .orchestrator_count
            .map_or("?".to_string(), |n| n.to_string())
    );

    let mut summary = format!(
        "{worker_line}\n{}\n{}\n{orchestrator_line}",
        mv_board::layout::sanitize_field(&seat_line),
        mv_board::layout::sanitize_field(&project_line),
    );
    if let Some(line) = report.dispatch_health.text_line() {
        summary.push('\n');
        summary.push_str(&mv_board::layout::sanitize_field(&line));
    }
    sections.push(summary);
    if let Some(placement) = &report.placement {
        let lines = placement_lines(placement);
        if !lines.is_empty() {
            sections.push(lines.join("\n"));
        }
    }
    let grants = report.grants.text_lines();
    if !grants.is_empty() {
        sections.push(grants.join("\n"));
    }
    sections.join("\n\n")
}

/// [`build_report`] followed by [`render_text`] — test-only now that
/// `run` calls both directly so it can branch to [`render_json`] on
/// `--json` without re-running the whole computation.
#[cfg(test)]
fn render_with_stalled(
    config: &Config,
    agents: Option<&[LiveAgent]>,
    stalled_panes: &HashSet<String>,
) -> String {
    render_text(&build_report(
        config,
        agents,
        stalled_panes,
        &HashMap::new(),
    ))
}

/// Minimal ASCII-only JSON string escaper (`ensure_ascii=True` style),
/// duplicated from `mv_state::halt`'s own private `json_escape` — that one
/// is out of this task's write scope to make `pub(crate)`, and `mv-cli`
/// carries no runtime `serde_json` dependency (`Cargo.toml`: dev-dependency
/// only), so every `--json` renderer in this crate hand-builds its output
/// (`commands::presence`, `mv_engine::seatstate::show_json`'s string
/// splice). `pub(super)` so `commands::accounts`'s own `--json` renderer
/// (same task, `20261117-builder-0cbb48`) reuses it instead of a second copy.
pub(super) fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        let code = ch as u32;
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            _ if (0x20..=0x7e).contains(&code) => out.push(ch),
            _ if code <= 0xffff => out.push_str(&format!("\\u{code:04x}")),
            _ => {
                let v = code - 0x10000;
                let high = 0xd800 + (v >> 10);
                let low = 0xdc00 + (v & 0x3ff);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
    out.push('"');
    out
}

/// `WorkerRow`'s own empty-string convention (no data joined — rendered as
/// [`DASH`] in the table) becomes JSON `null`, not `""`.
fn json_string_or_null(value: &str) -> String {
    if value.is_empty() {
        "null".to_owned()
    } else {
        json_escape(value)
    }
}

fn json_opt_u32(value: Option<u32>) -> String {
    value.map_or_else(|| "null".to_owned(), |n| n.to_string())
}

/// Renders [`WorkersReport`] as one line of JSON, with `halt`'s state
/// folded into a top-level `halted` key (`null` when the fleet is not
/// halted) rather than `render_text`'s separate banner line — stdout must
/// stay one parseable JSON value, so no non-JSON line can precede it.
/// Object keys are alphabetical throughout, matching
/// `mv_engine::seatstate::show_json`'s own convention.
fn render_json(report: &WorkersReport, halt: &mv_state::halt::HaltState) -> String {
    let workers = match &report.rows {
        Some(rows) => {
            let items: Vec<String> = rows
                .iter()
                .map(|row| {
                    format!(
                        "{{\"age\": {}, \"last_activity\": {}, \"outcome\": {}, \"project\": {}, \"role\": {}, \"seat\": {}, \"status\": {}, \"task\": {}}}",
                        json_string_or_null(&row.age),
                        row.last_activity
                            .as_deref()
                            .map_or_else(|| "null".to_owned(), json_escape),
                        json_string_or_null(&row.outcome),
                        json_string_or_null(&row.project),
                        json_string_or_null(&row.role),
                        json_string_or_null(&row.seat),
                        json_string_or_null(&row.status),
                        json_string_or_null(&row.task),
                    )
                })
                .collect();
            format!("[{}]", items.join(", "))
        }
        None => "null".to_owned(),
    };
    let seats: Vec<String> = report
        .seats
        .iter()
        .map(|(name, open)| {
            format!(
                "{{\"name\": {}, \"open\": {}}}",
                json_escape(name),
                json_opt_u32(*open)
            )
        })
        .collect();
    let projects: Vec<String> = report
        .projects
        .iter()
        .map(|(name, open, ceiling, _dormant)| {
            let github = report
                .github
                .get(name)
                .map(|label| format!(", \"github\": {}", json_escape(label)))
                .unwrap_or_default();
            format!(
                "{{\"ceiling\": {ceiling}{github}, \"name\": {}, \"open\": {}}}",
                json_escape(name),
                json_opt_u32(*open)
            )
        })
        .collect();
    let halted = if halt.halted {
        format!(
            "{{\"at\": {}, \"reason\": {}}}",
            halt.at
                .as_deref()
                .map_or_else(|| "null".to_owned(), json_escape),
            halt.reason
                .as_deref()
                .map_or_else(|| "null".to_owned(), json_escape),
        )
    } else {
        "null".to_owned()
    };
    let (own_queues, project_seat_caps, seat_caps) = report
        .placement
        .as_ref()
        .map(placement_json)
        .unwrap_or_default();
    format!(
        "{{\"dispatch_health\": {}, \"grants\": {}, \"halted\": {halted}, \"max_concurrent\": {}, \"nexus_sessions\": {}{own_queues}{project_seat_caps}, \"projects\": [{}]{seat_caps}, \"seats\": [{}], \"worker_count\": {}, \"workers\": {workers}}}",
        report.dispatch_health.json(),
        report.grants.json(),
        report.max_concurrent,
        json_opt_u32(report.orchestrator_count),
        projects.join(", "),
        seats.join(", "),
        json_opt_u32(report.worker_count),
    )
}

/// Python `cmd_workers` (`cli.py:8808-8810`) prints the fleet-halt line
/// before the table when a halt is on disk. Found via
/// `conformance/diff_fuzz.py` seed 9004.
fn halt_banner(state: &mv_state::halt::HaltState) -> Option<String> {
    if state.halted {
        Some(mv_board::layout::sanitize_field(
            &mv_state::halt::format_halt_line(state),
        ))
    } else {
        None
    }
}

/// Reuses the live listing `run` already fetched so auto-reconcile does
/// not make a second `agent list` call. `close` is a no-op: this command
/// records outcomes, it does not tear panes down (`close_panes: false`).
struct CachedAgents {
    live: Option<Vec<mv_state::tasks::LiveAgentStatus>>,
}

impl CachedAgents {
    fn from_listing(agents: &[LiveAgent]) -> Self {
        Self {
            live: Some(agents.iter().map(to_live_status).collect()),
        }
    }
}

fn to_live_status(agent: &LiveAgent) -> mv_state::tasks::LiveAgentStatus {
    mv_state::tasks::LiveAgentStatus {
        pane_id: agent.pane.clone(),
        name: (!agent.name.is_empty()).then(|| agent.name.clone()),
        status: agent.status.parse().ok(),
    }
}

impl AgentPanes for CachedAgents {
    fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
        self.list_checked()
            .unwrap_or_default()
            .into_iter()
            .map(|agent| mv_state::tasks::LiveAgent {
                pane_id: agent.pane_id,
            })
            .collect()
    }

    fn list_checked(&mut self) -> Option<Vec<mv_state::tasks::LiveAgentStatus>> {
        self.live.clone()
    }

    fn close(&mut self, _pane_id: &str) -> bool {
        false
    }
}

fn read_only_mode(args: &ArgMatches) -> bool {
    args.get_flag("read-only") || std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1")
}

/// Records settled-but-unrecorded outcomes on every configured project,
/// using the listing and folded histories already in hand and updating
/// newly recorded tasks in place. Skipped when Herdr was unreachable
/// (`require_live`): guessing without a live listing is `tasks --reconcile`'s
/// job, not an automatic listing's.
fn auto_reconcile_unrecorded(
    config: &Config,
    agents: Option<&[LiveAgent]>,
    histories: &mut [ProjectHistory<'_>],
) {
    let Some(agents) = agents else {
        return;
    };
    let overrides: HashMap<String, u32> = config
        .accounts
        .iter()
        .filter_map(|(name, account)| {
            account
                .awaiting_lease_minutes_override
                .map(|minutes| (name.clone(), minutes))
        })
        .collect();
    let mut cached = CachedAgents::from_listing(agents);
    for entry in histories {
        let _ = mv_state::tasks::reconcile_project_with_tasks(
            entry.root,
            ReconcileRequest {
                only_task: None,
                close_panes: false,
                expire_stale: false,
                lease_minutes: config.awaiting_lease_minutes,
                lease_overrides: &overrides,
                now: mv_core::time::now_utc(),
                require_live: true,
            },
            &mut cached,
            &mut entry.tasks,
            |_, _| true,
        );
    }
}

fn remaining_unrecorded(histories: &[ProjectHistory<'_>]) -> usize {
    histories
        .iter()
        .flat_map(|entry| &entry.tasks)
        .filter(|task| !task.recorded && task.file_status.is_some())
        .count()
}

fn unrecorded_note(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} unrecorded outcome(s), needs --reconcile"))
}

fn github_labels(
    state_dir: &Path,
    projects: &[(String, Option<u32>, u32, bool)],
    now: time::OffsetDateTime,
) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    for (name, _, _, _) in projects {
        if let Some(entry) = mv_state::github_freshness::load(state_dir, name) {
            labels.insert(
                name.clone(),
                mv_state::github_freshness::status_label(&entry, now),
            );
        }
    }
    labels
}

struct WorkersOutputRequest<'a> {
    config: &'a Config,
    agents: Option<&'a [LiveAgent]>,
    stalled: &'a HashSet<String>,
    pane_texts: &'a HashMap<String, Option<String>>,
    grants: GrantReservations,
    halt_state: &'a mv_state::halt::HaltState,
    /// The fleet state dir, for `accounts limit` caps in the seat-cap
    /// section (card `20261207-b-540d0a`); `None` reads every state cap as
    /// unset.
    state_dir: Option<&'a Path>,
    read_only: bool,
    json: bool,
    ascii: bool,
}

/// Executes the post-Herdr `workers` pipeline (optional auto-reconcile,
/// report construction, `last_activity` for `--json`, and plain-text
/// unrecorded-outcomes note) from one `load` call per project.
fn render_output_with_loader(
    req: WorkersOutputRequest<'_>,
    load: &mut impl FnMut(&Path) -> HistoryFold,
) -> String {
    let mut histories = load_project_histories(req.config, load);
    if !req.read_only {
        auto_reconcile_unrecorded(req.config, req.agents, &mut histories);
    }
    let mut report = build_report_with_histories(
        req.config,
        req.agents,
        req.stalled,
        req.pane_texts,
        &histories,
    );
    report.grants = req.grants;
    report.placement = placement_report(
        req.config,
        req.state_dir,
        req.agents,
        &report.seats,
        &histories,
    );
    if let Some(state_dir) = req.state_dir {
        let now = mv_core::time::now_utc();
        report.github = github_labels(state_dir, &report.projects, now);
    }
    if req.json {
        fill_last_activity(&mut report);
        render_json(&report, req.halt_state)
    } else {
        let mut out = String::new();
        if let Some(line) = halt_banner(req.halt_state) {
            out.push_str(&line);
            out.push('\n');
        }
        let text = render_text(&report);
        if req.ascii {
            out.push_str(&mv_board::layout::to_ascii_plain(&text));
        } else {
            out.push_str(&text);
        }
        if let Some(note) = unrecorded_note(remaining_unrecorded(&histories)) {
            out.push_str("\n\n");
            out.push_str(&note);
        }
        out
    }
}

/// `multiverse workers`'s entry point: loads config, fetches live agents
/// from Herdr (best-effort — an unreachable fleet still renders, with `?`
/// where live counts would go), auto-reconciles unrecorded outcomes unless
/// `--read-only`, and prints the report. Plain text prints the fleet-halt
/// banner line first, then [`render_text`]'s report; `--json` folds the
/// halt state into the single JSON line's `halted` key instead, so stdout
/// stays one parseable value (card for this task, `20261117-builder-0cbb48`).
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        return Err(Failure::Config(format!(
            "no config file found at {}; run `multiverse doctor`",
            mv_board::layout::sanitize_field(&config_path.display().to_string())
        )));
    }
    let config = mv_config::load::load_config(&config_path)
        .map_err(|error| Failure::Config(mv_board::layout::sanitize_field(&error.to_string())))?;

    let state_dir = state_dir_from_config(&config_path);
    let halt_state = mv_state::halt::read_halt_state(&state_dir);
    let grants = GrantReservations::load(&state_dir, mv_core::time::now_utc().unix_timestamp())?;

    let binary = herdr_binary();
    let agents = fetch_live_agents(&binary);
    let (stalled, pane_texts) = agents
        .as_deref()
        .map(|agents| {
            let pane_texts = fetch_pane_texts(&binary, agents);
            (
                stalled_panes(
                    &state_dir,
                    &pane_hashes(&pane_texts),
                    mv_core::time::now_utc(),
                ),
                pane_texts,
            )
        })
        .unwrap_or_default();
    let output = render_output_with_loader(
        WorkersOutputRequest {
            config: &config,
            agents: agents.as_deref(),
            stalled: &stalled,
            pane_texts: &pane_texts,
            grants,
            halt_state: &halt_state,
            state_dir: Some(&state_dir),
            read_only: read_only_mode(args),
            json: args.get_flag("json"),
            ascii: mv_board::layout::ascii_requested(),
        },
        &mut load_history,
    );
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args;
    use crate::commands::load_config_str;
    use std::path::Path;

    fn config() -> Config {
        load_config_str(
            "[accounts.seat-b]\n\
             kind = \"codex\"\n\
             short = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:b\"\n\n\
             [projects.sandbox]\n\
             path = \"/tmp\"\n\n\
             [projects.sandbox.chains]\n\
             scout = [\"seat-b\"]\n\n\
             [roles.scout]\n\
             write_scope = \"none\"\n\
             effort = \"low\"\n\
             on_exhausted = \"degrade\"\n\
             skills = []\n\n\
             [roles.scout.models]\n\
             codex = \"gpt-test\"\n",
            Path::new("config.toml"),
        )
        .unwrap()
    }

    #[test]
    fn terminal_safety_workers_plain_and_json() {
        let dirty = "visible\x1b]52;c;secret\x07\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\x1b[2J\x1b[4A\x07\u{9b}2J\0\nnext";
        let mut report = build_report(&config(), Some(&[]), &HashSet::new(), &HashMap::new());
        report.seats = vec![(dirty.into(), Some(0))];
        report.projects = vec![(dirty.into(), Some(0), 3, false)];
        report.github.insert(dirty.into(), dirty.into());
        report.placement = Some(PlacementReport {
            degraded: Vec::new(),
            seat_caps: vec![(dirty.into(), Some(0), 3)],
            project_seats: vec![(dirty.into(), dirty.into(), 0, Some(3), true)],
            own_queues: vec![(dirty.into(), 0, 3, Some(dirty.into()))],
        });
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let json_before = render_json(&report, &halt);
        let plain = render_text(&report);
        assert!(
            plain.chars().all(|c| !c.is_control() || c == '\n'),
            "{plain:?}"
        );
        for line in plain.lines().filter(|line| line.contains("visible")) {
            assert!(line.contains("visiblelink"), "{line:?}");
            assert!(line.contains("\\nnext"), "{line:?}");
        }
        assert!(!plain.contains("secret"), "{plain:?}");
        assert_eq!(plain.matches("\\nnext").count(), 8, "{plain:?}");
        assert_eq!(render_json(&report, &halt), json_before);
        let value: serde_json::Value = serde_json::from_str(&json_before).unwrap();
        assert!(json_before.contains("\\u001b"));
        assert_eq!(value["seats"][0]["name"], dirty);
        assert_eq!(value["projects"][0]["name"], dirty);
        assert_eq!(value["projects"][0]["github"], dirty);
        let rows = [WorkerRow {
            project: dirty.into(),
            task: dirty.into(),
            role: dirty.into(),
            seat: dirty.into(),
            status: dirty.into(),
            outcome: dirty.into(),
            age: dirty.into(),
            ..Default::default()
        }];
        let table = render_table(&rows);
        assert!(
            table.chars().all(|c| !c.is_control() || c == '\n'),
            "{table:?}"
        );
        assert_eq!(table.lines().count(), 2, "{table:?}");
        assert_eq!(table.matches("\\nnext").count(), 7, "{table:?}");
        let banner = halt_banner(&mv_state::halt::HaltState {
            halted: true,
            at: Some(dirty.into()),
            reason: Some(dirty.into()),
        })
        .unwrap();
        assert!(banner.chars().all(|c| !c.is_control()), "{banner:?}");
        assert!(banner.contains("visiblelink"), "{banner:?}");
        assert!(banner.contains("\\nnext"), "{banner:?}");
    }

    #[test]
    fn regression_long_project_keeps_a_column_gap_and_the_header_field_count() {
        let rows = [WorkerRow {
            project: "LongExampleProjectNameXYZ".into(),
            task: "20261110-builder-f04153".into(),
            role: "builder".into(),
            seat: "seat-with-a-long-account-name".into(),
            status: "working".into(),
            age: "2 min".into(),
            ..Default::default()
        }];
        let output = render_table(&rows);
        let mut lines = output.lines();
        let header = lines.next().unwrap();
        let row = lines.next().unwrap();
        let gap = row
            .strip_prefix("LongExampleProjectNameXYZ")
            .unwrap()
            .split("20261110-builder-f04153")
            .next()
            .unwrap();
        assert!(
            !gap.is_empty() && gap.chars().all(|ch| ch == ' '),
            "{output}"
        );
        assert_eq!(
            row.split_whitespace().count(),
            header.split_whitespace().count(),
            "{output}"
        );
    }

    #[test]
    fn regression_herdr_done_without_a_task_status_file_still_has_a_running_outcome() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        std::fs::write(root.path().join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20261110-builder-f04153\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n"
        ).unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "done".into(),
            ..Default::default()
        }];
        let output = render(&config, Some(&agents));
        let mut lines = output.lines();
        let header: Vec<_> = lines.next().unwrap().split_whitespace().collect();
        let row: Vec<_> = lines.next().unwrap().split_whitespace().collect();
        let status = header.iter().position(|cell| *cell == "STATUS").unwrap();
        assert_eq!(row[status], "done", "{output}");
        let outcome = header
            .iter()
            .position(|cell| *cell == "OUTCOME")
            .expect("OUTCOME column");
        assert_eq!(row[outcome], "running", "{output}");
        assert_eq!(row.len(), header.len(), "{output}");
    }

    #[test]
    fn task_file_completion_and_recorded_outcomes_are_distinct() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        let task = "20261110-builder-f04153";
        let task_dir = root.path().join(".multiverse/tasks").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        let log = root.path().join(".multiverse/routing.log");
        let dispatch = format!(
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n"
        );
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "working".into(),
            ..Default::default()
        }];
        for status in ["done", "blocked", "failed"] {
            std::fs::write(&log, &dispatch).unwrap();
            std::fs::write(task_dir.join("status"), status).unwrap();
            let output = render(&config, Some(&agents));
            let row: Vec<_> = output.lines().nth(1).unwrap().split_whitespace().collect();
            assert_eq!(row[4], "working", "{output}");
            assert_eq!(row[5], "done-unrecorded", "{output}");

            // A recorded result remains authoritative after its lane is pruned.
            std::fs::remove_file(task_dir.join("status")).unwrap();
            std::fs::write(
                &log,
                format!(
                    "{dispatch}2020-01-01T00:00:01Z\tevent=result\ttask={task}\tstatus={status}\n"
                ),
            )
            .unwrap();
            let output = render(&config, Some(&agents));
            let row: Vec<_> = output.lines().nth(1).unwrap().split_whitespace().collect();
            assert_eq!(row[4], "working", "{output}");
            assert_eq!(row[5], status, "{output}");
        }
    }

    #[test]
    fn table_sizes_all_columns_and_sanitizes_every_cell_before_measuring() {
        let rows = [
            WorkerRow {
                project: "project with spaces".into(),
                task: "a-longer-task-than-the-header".into(),
                role: "a-long-role".into(),
                seat: "a-long-seat".into(),
                status: "a-long-status".into(),
                outcome: "done-unrecorded".into(),
                age: "100 hours".into(),
                ..Default::default()
            },
            WorkerRow {
                status: "\u{1b}]52;c;EVIL\u{07}   ".into(),
                ..Default::default()
            },
        ];
        let output = render_table(&rows);
        let lines: Vec<_> = output.lines().collect();
        let column_starts = |line: &str| {
            let mut in_cell = false;
            line.chars()
                .enumerate()
                .filter_map(|(index, ch)| {
                    let start = !ch.is_whitespace() && !in_cell;
                    in_cell = !ch.is_whitespace();
                    start.then_some(index)
                })
                .collect::<Vec<_>>()
        };
        for line in &lines[1..] {
            assert_eq!(column_starts(line), column_starts(lines[0]), "{output}");
        }
        assert!(lines[1].contains("project-with-spaces"), "{output}");
        assert!(lines[1].ends_with("100-hours"), "{output}");
        assert!(!output.contains("EVIL"), "{output}");
    }

    #[test]
    fn split_dispatched_name_takes_the_last_two_segments() {
        assert_eq!(
            split_dispatched_name("sandbox-scou-sb"),
            Some(("sandbox", "scou", "sb"))
        );
        assert_eq!(
            split_dispatched_name("multi-word-scou-sb"),
            Some(("multi-word", "scou", "sb"))
        );
        assert_eq!(split_dispatched_name("just-one"), None);
        assert_eq!(split_dispatched_name("none"), None);
    }

    #[test]
    fn recognize_matches_a_role_prefix_and_an_account_short() {
        let config = config();
        let (project, recognized) = recognize(&config, "sandbox-scou-sb").unwrap();
        assert_eq!(project, "sandbox");
        assert_eq!(recognized.role, Role::Scout);
        assert_eq!(recognized.seat, "seat-b");
        assert!(recognize(&config, "sandbox-scou-zz").is_none());
        assert!(recognize(&config, "unknown-scou-sb").is_none());
    }

    #[test]
    fn recognize_also_matches_a_live_agent_s_legacy_short_code() {
        // `expl` is Python's retired short code for the role now spelled
        // `scout` — a live Herdr agent dispatched before the rename landed
        // must still resolve, per `workers-herdr-shape-fidelity.json`.
        let config = config();
        let (project, recognized) = recognize(&config, "sandbox-expl-sb").unwrap();
        assert_eq!(project, "sandbox");
        assert_eq!(recognized.role, Role::Scout);
        assert_eq!(recognized.seat, "seat-b");
    }

    #[test]
    fn render_matches_the_conformance_shape_for_a_recognized_worker() {
        let config = config();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".to_string(),
            status: "working".to_string(),
            ..Default::default()
        }];
        let output = render(&config, Some(&agents));
        let expected = "\
PROJECT TASK ROLE  SEAT   STATUS  OUTCOME AGE\n\
\u{2014}       \u{2014}    scout seat-b working \u{2014}       \u{2014}\n\
\n\
workers 1/3\n\
seats: seat-b 0\n\
projects: sandbox 0 open, ceiling 3\n\
nexus sessions 0 (excluded from workers; they do not count against max_concurrent)";
        assert_eq!(output, expected);
    }

    #[test]
    fn render_matches_the_conformance_shape_for_a_legacy_short_coded_worker() {
        let config = config();
        let agents = [LiveAgent {
            name: "sandbox-expl-sb".to_string(),
            status: "working".to_string(),
            ..Default::default()
        }];
        let output = render(&config, Some(&agents));
        let expected = "\
PROJECT TASK ROLE  SEAT   STATUS  OUTCOME AGE\n\
\u{2014}       \u{2014}    scout seat-b working \u{2014}       \u{2014}\n\
\n\
workers 1/3\n\
seats: seat-b 0\n\
projects: sandbox 0 open, ceiling 3\n\
nexus sessions 0 (excluded from workers; they do not count against max_concurrent)";
        assert_eq!(output, expected);
    }

    /// `n` projects under `root`, every other one with a configured short,
    /// each with a Scout and a Builder chain over two seats; the
    /// interactive `seat-n` hosts every project's Nexus.
    fn many_projects_config(n: usize, root: &Path) -> Config {
        let mut text = String::from(
            "[accounts.seat-n]\nkind = \"codex\"\nshort = \"sn\"\ninteractive = true\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:n\"\n\n\
             [accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\n\
             [accounts.seat-c]\nkind = \"codex\"\nshort = \"sc\"\n\
             config_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:c\"\n\n\
             [roles.scout]\nwrite_scope = \"none\"\neffort = \"low\"\n\
             on_exhausted = \"degrade\"\nskills = []\n\n[roles.scout.models]\ncodex = \"gpt-test\"\n\n\
             [roles.builder]\nwrite_scope = \"none\"\neffort = \"low\"\n\
             on_exhausted = \"degrade\"\nskills = []\n\n[roles.builder.models]\ncodex = \"gpt-test\"\n\n",
        );
        for p in 0..n {
            let dir = root.join(format!("proj-{p:03}"));
            std::fs::create_dir_all(&dir).unwrap();
            text.push_str(&format!(
                "[projects.proj-{p:03}]\npath = {:?}\n",
                dir.to_str().unwrap()
            ));
            if p % 2 == 0 {
                text.push_str(&format!("short = \"p{p}\"\n"));
            }
            text.push_str(&format!(
                "\n[projects.proj-{p:03}.chains]\nscout = [\"seat-b\", \"seat-c\"]\nbuilder = [\"seat-c\"]\n\n"
            ));
        }
        load_config_str(&text, Path::new("config.toml")).unwrap()
    }

    #[test]
    fn indexed_worker_names_recognize_exactly_what_the_scan_did() {
        let root = tempfile::tempdir().unwrap();
        let config = many_projects_config(12, root.path());
        let names = WorkerNames::new(&config);
        let mut probes = vec![
            String::new(),
            "-".into(),
            "-2".into(),
            "nobody".into(),
            "proj-001-scou-zz".into(),
            "proj-001-SCOU-SB".into(),
            "proj-001-scout-sb".into(),
            "proj-001-nexu-sb".into(),
        ];
        for p in 0..12 {
            for project in [format!("proj-{p:03}"), format!("p{p}")] {
                for role in ["scou", "expl", "buil", "fixe", "nexu", "crit"] {
                    for seat in ["sb", "sc", "sn", "SB", "zz"] {
                        let base = format!("{project}-{role}-{seat}");
                        for suffix in ["", "-2", "-10", "-", "-x", "-2-3"] {
                            probes.push(format!("{base}{suffix}"));
                        }
                    }
                }
            }
        }
        for name in &probes {
            let indexed = names
                .recognize(name)
                .map(|(project, worker)| (project, worker.role, worker.seat));
            let scanned = recognize(&config, name)
                .map(|(project, worker)| (project, worker.role, worker.seat));
            assert_eq!(indexed, scanned, "{name:?}");
            assert_eq!(
                names.is_dispatched(name),
                is_dispatched_name(&config, name),
                "{name:?}"
            );
        }
    }

    #[test]
    fn nexus_names_match_the_shared_live_nexus_rule_for_every_project() {
        let root = tempfile::tempdir().unwrap();
        let config = many_projects_config(6, root.path());
        let nexus = NexusNames::new(&config);
        let mut probes: Vec<String> = vec!["nobody".into(), "proj-000-scou-sb".into()];
        for project in config.projects.values() {
            probes.push(project.name.clone());
            let account = config.nexus_account(&project.name).unwrap();
            let short = project.short.as_deref().unwrap_or("");
            probes.extend(
                [
                    mv_engine::fleet_start::nexus_agent_name(&project.name, &account.short, short),
                    mv_engine::fleet_start::nexus_legacy_agent_name(
                        &project.name,
                        &account.short,
                        short,
                    ),
                ]
                .into_iter()
                .flatten(),
            );
        }
        for name in &probes {
            let agents = [LiveAgent {
                name: name.clone(),
                ..Default::default()
            }];
            let live = nexus.live_projects(&agents);
            let mut any = false;
            for project in config.projects.values() {
                let shared = super::super::fleet_facts::is_live_nexus_name(&config, project, name);
                any |= shared;
                assert_eq!(live.contains(project.name.as_str()), shared, "{name:?}");
            }
            assert_eq!(nexus.contains(name), any, "{name:?}");
            assert_eq!(
                nexus.contains(name),
                is_nexus_session_name(&config, name),
                "{name:?}"
            );
        }
    }

    /// 200 projects and 1000 live agents (Scouts, numbered instances, and
    /// each project's Nexus): one row per worker, every Nexus counted, and
    /// two constant worker-name index builds: one in the report and one
    /// in dispatch's shared fleet occupancy count, never once per agent.
    /// The time bound is a hang guard only.
    #[test]
    fn large_fleet_report_builds_name_lookups_once_and_lists_every_worker() {
        let root = tempfile::tempdir().unwrap();
        let config = many_projects_config(200, root.path());
        let mut agents = Vec::new();
        for project in config.projects.values() {
            let account = config.nexus_account(&project.name).unwrap();
            let short = project.short.as_deref().unwrap_or("");
            agents.push(LiveAgent {
                name: mv_engine::fleet_start::nexus_agent_name(
                    &project.name,
                    &account.short,
                    short,
                )
                .unwrap(),
                status: "idle".into(),
                ..Default::default()
            });
            let prefix = if short.is_empty() {
                project.name.as_str()
            } else {
                short
            };
            for i in 0..4 {
                let instance = if i == 0 {
                    String::new()
                } else {
                    format!("-{i}")
                };
                agents.push(LiveAgent {
                    name: format!("{prefix}-scou-sc{instance}"),
                    pane: format!("w{}:p{i}", project.name),
                    status: "working".into(),
                    ..Default::default()
                });
            }
        }
        assert_eq!(agents.len(), 1000);
        let started = std::time::Instant::now();
        NAME_INDEX_BUILDS.with(|count| count.set(0));
        let report = build_report(&config, Some(&agents), &HashSet::new(), &HashMap::new());
        assert_eq!(NAME_INDEX_BUILDS.with(std::cell::Cell::get), 2);
        assert_eq!(report.orchestrator_count, Some(200));
        let rows = report.rows.as_ref().unwrap();
        assert_eq!(rows.len(), 800);
        assert!(rows
            .iter()
            .all(|row| row.role == "scout" && row.seat == "seat-c"));
        assert!(report.projects.iter().all(|(_, _, _, dormant)| !dormant));
        let text = render_text(&report);
        // Table header and rows, a blank line, then the four summary lines.
        assert_eq!(text.lines().count(), 1 + rows.len() + 1 + 4, "{text}");
        assert!(text.contains("nexus sessions 200 "), "{text}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(120),
            "report over 1000 agents took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn recognizes_short_project_names_and_numbered_worker_instances() {
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().short = Some("sand".into());
        assert!(is_dispatched_name(&config, "sand-scou-sb-2"));
        assert!(is_dispatched_name(&config, "sand-expl-sb-2"));
        assert!(!is_dispatched_name(&config, "sand-nexu-sb"));
    }

    #[test]
    fn pane_history_does_not_turn_unrecognized_names_into_workers() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        std::fs::write(root.path().join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-fixer-100001\trole=fixer\taccount=seat-b\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-fixer-100001\tpane=w1:p1\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=20250101-fixer-100001\tstatus=done\n"
        ).unwrap();
        let agents = [LiveAgent {
            name: "sandbox-worker-cx".into(),
            pane: "w1:p1".into(),
            cwd: root.path().display().to_string(),
            status: "done".into(),
        }];
        assert_eq!(render(&config, Some(&agents)), render(&config, Some(&[])));
    }

    #[test]
    fn recognized_name_joins_its_own_history_instead_of_another_tasks_pane() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        std::fs::write(root.path().join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-fixer-100001\trole=fixer\taccount=seat-b\tagent=sandbox-other-cx\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-fixer-100001\tpane=w1:p1\n"
        ).unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            pane: "w1:p1".into(),
            status: "working".into(),
            ..Default::default()
        }];
        let output = render(&config, Some(&agents));
        assert!(!output.contains("20250101-fixer-100001"), "{output}");
        assert!(output.contains("scout"), "{output}");
    }

    #[test]
    fn workers_join_task_history_and_count_live_occupancy() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let task = "20261105-builder-abcdef";
        let stamp = mv_core::time::format_seconds_utc(
            mv_core::time::now_utc() - time::Duration::minutes(2),
        );
        std::fs::write(root.path().join(".multiverse/routing.log"), format!(
            "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n{stamp}\tevent=started\ttask={task}\tpane=w1:p1\n"
        )).unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "idle".into(),
            ..Default::default()
        }];
        let text = render(&config, Some(&agents));
        assert!(text.contains(task), "{text}");
        // Idle + unrecorded + started 2 min ago is still inside Python's
        // 600s startup grace (`accounts.open_agent_counts`), so the seat
        // stays occupied even though Herdr already reports idle.
        assert!(text.contains("seats: seat-b 1"), "{text}");
        assert!(text.contains("sandbox 1 open"), "{text}");
        // Python's `format_elapsed` (`tasks.py:335-349`, ported as
        // `mv_state::tasks::format_elapsed`) spells out the unit — "2 min",
        // rendered as one field, "2-min", in the workers table.
        assert!(text.contains("2-min"), "{text}");
        // A recorded result does not mean the session is closed: project
        // occupancy still follows the live pane. Seat occupancy does not —
        // `open_agent_counts` skips RECORDED (`accounts.py:794-795`).
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(root.path().join(".multiverse/routing.log"))
            .unwrap()
            .write_all(
                format!("{stamp}\tevent=result\ttask={task}\tstatus=done\tstate=done\n").as_bytes(),
            )
            .unwrap();
        let after = render(&config, Some(&agents));
        assert!(after.contains("sandbox 1 open"), "{after}");
        assert!(after.contains("seats: seat-b 0"), "{after}");
        assert!(render(&config, Some(&[])).contains("sandbox 0 open"));
    }

    #[test]
    fn recorded_done_task_does_not_occupy_its_seat_while_the_pane_is_still_listed() {
        // Failing observation from `conformance/diff_fuzz.py` seed 60033:
        // after a dispatched task finishes (`event=result` status=done),
        // Python's seats line is 0 even when Herdr still lists the pane
        // working. Counting every joined live session overcounted.
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let task = "20261105-builder-abcdef";
        let stamp = mv_core::time::format_seconds_utc(mv_core::time::now_utc());
        std::fs::write(
            root.path().join(".multiverse/routing.log"),
            format!(
                "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n\
                 {stamp}\tevent=started\ttask={task}\tpane=w1:p1\n\
                 {stamp}\tevent=result\ttask={task}\tstatus=done\tstate=done\n"
            ),
        )
        .unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "working".into(),
            ..Default::default()
        }];
        let text = render(&config, Some(&agents));
        assert!(text.contains(task), "{text}");
        assert!(text.contains("seats: seat-b 0"), "{text}");
        assert!(text.contains("sandbox 1 open"), "{text}");
    }

    /// A session without a name is joined to its task by the project's folder.
    /// Fails if that takes one spelling of the folder only; on Unix all three
    /// texts are the same.
    #[test]
    fn a_nameless_session_occupies_its_seat_in_each_spelling_of_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20200101-scout-abcdef\tproject=sandbox\trole=scout\taccount=seat-b\tagent=sandbox-scou-sb\n",
        )
        .unwrap();
        let native = root.display().to_string();
        let spellings = [
            native.clone(),
            if cfg!(windows) {
                native.replace('\\', "/")
            } else {
                native
            },
            format!("{}/project", dir.path().display()),
        ];
        for configured in &spellings {
            let mut config = config();
            config.projects.get_mut("sandbox").unwrap().path =
                mv_config::placeholder::MaybePlaceholder::parse(configured);
            for cwd in &spellings {
                let agents = [LiveAgent {
                    pane: "w1:p1".into(),
                    cwd: cwd.clone(),
                    status: "working".into(),
                    ..Default::default()
                }];
                let text = render(&config, Some(&agents));
                assert!(
                    text.contains("seats: seat-b 1"),
                    "{cwd} for {configured}: {text}"
                );
            }
        }
    }

    #[test]
    fn working_unrecorded_task_occupies_its_seat() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let task = "20261105-builder-abcdef";
        let stamp = "2020-01-01T00:00:00Z";
        std::fs::write(
            root.path().join(".multiverse/routing.log"),
            format!(
                "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n\
                 {stamp}\tevent=started\ttask={task}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "working".into(),
            ..Default::default()
        }];
        let text = render(&config, Some(&agents));
        assert!(text.contains("seats: seat-b 1"), "{text}");
        assert!(text.contains("sandbox 1 open"), "{text}");
    }

    /// Card `20261211-b-28f68b`: a pane-only routing-log task (no `agent=`)
    /// whose pane is listed `working` occupies the workers seats line, the
    /// same count dispatch holds against that seat's cap. Revert check:
    /// restore `open_seat_counts` / `latest_by_agent` to skip
    /// `task.agent` None and this seats line is 0.
    #[test]
    fn pane_only_working_task_occupies_its_seat() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let task = "20261105-builder-abcdef";
        let stamp = "2020-01-01T00:00:00Z";
        std::fs::write(
            root.path().join(".multiverse/routing.log"),
            format!(
                "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\taccount=seat-b\tbranch=main\n\
                 {stamp}\tevent=started\ttask={task}\tpane=w1:p9\n"
            ),
        )
        .unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "working".into(),
            pane: "w1:p9".into(),
            ..Default::default()
        }];
        let text = render(&config, Some(&agents));
        assert!(
            text.contains("seats: seat-b 1"),
            "a pane-only working task must occupy its dispatch seat: {text}"
        );
        assert!(
            text.contains(task),
            "latest_by_agent must join the live pane to the pane-only row: {text}"
        );
        assert!(text.contains("sandbox 1 open"), "{text}");
    }

    #[test]
    fn idle_unrecorded_task_past_grace_does_not_occupy_its_seat() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let task = "20261105-builder-abcdef";
        let stamp = "2020-01-01T00:00:00Z";
        std::fs::write(
            root.path().join(".multiverse/routing.log"),
            format!(
                "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n\
                 {stamp}\tevent=started\ttask={task}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "idle".into(),
            ..Default::default()
        }];
        let text = render(&config, Some(&agents));
        assert!(text.contains("seats: seat-b 0"), "{text}");
        assert!(text.contains("sandbox 1 open"), "{text}");
    }

    /// `workers`'s own printed `workers N/CAP` line must stay equal to the
    /// number [`super::dispatch::fleet_open_counts`] actually feeds
    /// `check_fleet_capacity` — otherwise an operator can read `workers`
    /// as "there's room" the instant before dispatch refuses with "N
    /// agent(s) already running" against a different N (field report on
    /// 0.1.6: dispatch refused at 17 while `workers` showed 15/17). Card
    /// `20261116-b-ed6d3c`.
    ///
    /// One mixed fleet, across two projects, exercises every shape that
    /// could make the two drift apart: a busy and an idle Nexus pane (must
    /// cost neither count a slot — card `20261115-b-65fe80`), two running
    /// workers, a finished worker whose `event=result` is already recorded
    /// but whose pane Herdr has not reaped yet (must cost neither count a
    /// slot — card `20261110-b-fa4365`'s same reasoning applied to the
    /// live side, not only the status-file side it already covers), a
    /// task already closed out as stranded (recorded, pane long gone), and
    /// a live pane `workers` never dispatched at all — the last two must
    /// cost neither side anything.
    #[test]
    fn fleet_cap_count_agrees_with_the_workers_table_count_across_a_mixed_fleet() {
        let alpha = tempfile::tempdir().unwrap();
        let bravo = tempfile::tempdir().unwrap();
        std::fs::create_dir(alpha.path().join(".multiverse")).unwrap();
        std::fs::create_dir(bravo.path().join(".multiverse")).unwrap();

        // alpha: one running worker, one busy Nexus, one task already
        // closed out as stranded (`close_stranded`-shaped: recorded, pane
        // long gone — must cost nothing on either side).
        std::fs::write(
            alpha.path().join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-a00001\tproject=alpha\trole=builder\taccount=seat-b\tagent=alpha-buil-sb\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-a00001\tpane=w1:p1\n\
             2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-nexus-a00002\tproject=alpha\trole=nexus\taccount=nex\tagent=alpha-nexu-nx\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-nexus-a00002\tpane=w1:p2\n\
             2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-a00003\tproject=alpha\trole=builder\taccount=seat-b\tagent=alpha-buil-sb-2\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-a00003\tpane=w1:p3\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=20250101-builder-a00003\tstatus=failed\tstate=stranded-uncommitted-work\n",
        )
        .unwrap();

        // bravo: one idle Nexus, one worker already recorded done whose
        // pane Herdr still lists, one running worker.
        std::fs::write(
            bravo.path().join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-nexus-b00001\tproject=bravo\trole=nexus\taccount=nex\tagent=bravo-nexu-nx\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-nexus-b00001\tpane=w2:p1\n\
             2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-b00002\tproject=bravo\trole=builder\taccount=seat-b\tagent=bravo-buil-sb\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-b00002\tpane=w2:p2\n\
             2020-01-01T00:00:00Z\tevent=result\ttask=20250101-builder-b00002\tstatus=done\tstate=done\n\
             2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-b00003\tproject=bravo\trole=builder\taccount=seat-b\tagent=bravo-buil-sb-2\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-b00003\tpane=w2:p3\n",
        )
        .unwrap();

        let toml = format!(
            "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\n\
             [accounts.nex]\nkind = \"codex\"\nshort = \"nx\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:nex\"\ninteractive = true\n\n\
             [projects.alpha]\npath = {alpha:?}\n\n\
             [projects.alpha.chains]\nbuilder = [\"seat-b\"]\n\n\
             [projects.bravo]\npath = {bravo:?}\n\n\
             [projects.bravo.chains]\nbuilder = [\"seat-b\"]\n\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n",
            alpha = alpha.path().display(),
            bravo = bravo.path().display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();

        // Herdr's own listing: alpha's stranded task's pane (`w1:p3`) is
        // gone, matching its own already-recorded closure, and
        // `random-human-pane` was never dispatched by multiverse at all.
        let agents = [
            LiveAgent {
                name: "alpha-buil-sb".into(),
                status: "working".into(),
                pane: "w1:p1".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "alpha-nexu-nx".into(),
                status: "working".into(),
                pane: "w1:p2".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "bravo-nexu-nx".into(),
                status: "idle".into(),
                pane: "w2:p1".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "bravo-buil-sb".into(),
                status: "idle".into(),
                pane: "w2:p2".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "bravo-buil-sb-2".into(),
                status: "working".into(),
                pane: "w2:p3".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "random-human-pane".into(),
                status: "working".into(),
                pane: "w3:p1".into(),
                cwd: "/home/human/scratch".into(),
            },
        ];

        let live_statuses = live_statuses_from(&agents);
        let (dispatch_open, _) =
            crate::commands::dispatch::fleet_open_counts(&config, "", Some(&live_statuses))
                .unwrap();

        let text = render(&config, Some(&agents));
        let workers_line = text
            .lines()
            .find(|line| line.starts_with("workers "))
            .unwrap_or_else(|| panic!("no 'workers N/CAP' line in: {text}"));
        let workers_open: u32 = workers_line
            .strip_prefix("workers ")
            .and_then(|rest| rest.split('/').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("could not parse {workers_line:?}"));

        assert_eq!(
            dispatch_open, workers_open,
            "dispatch's fleet cap ({dispatch_open}) must equal the workers table's own \
             count ({workers_open}); mismatched text:\n{text}"
        );
    }

    const SHELL_STILL_RUNNING_IDLE: &str =
        include_str!("../../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");

    /// Card `20261122-b-e98304`: three working lanes, two Claude lanes
    /// parked at their prompt with a background shell still running (Herdr
    /// says `done`), and one lane that wrote its status but is not yet
    /// recorded, at `max_concurrent = 6`. The two parked lanes print
    /// `waiting-on-shell`, and all six lanes remain visible. Only the
    /// five unsettled lanes hold fleet capacity.
    /// Revert check: drop the `waiting-on-shell` arm of `build_report`'s
    /// `display_status` and the two rows read `done` again.
    #[test]
    fn waiting_on_shell_lanes_hold_capacity_but_terminal_non_working_lanes_do_not() {
        let delta = tempfile::tempdir().unwrap();
        std::fs::create_dir(delta.path().join(".multiverse")).unwrap();
        let ids: Vec<String> = (1..=6)
            .map(|n| format!("20261122-builder-d0000{n}"))
            .collect();
        let names: Vec<String> = (1..=6)
            .map(|n| {
                if n == 1 {
                    "delta-buil-cl".to_string()
                } else {
                    format!("delta-buil-cl-{n}")
                }
            })
            .collect();
        let log: String = ids
            .iter()
            .zip(&names)
            .enumerate()
            .map(|(index, (id, name))| {
                format!(
                    "2020-01-01T00:00:00Z\tevent=dispatch\ttask={id}\tproject=delta\trole=builder\taccount=claude-a\tagent={name}\n\
                     2020-01-01T00:00:00Z\tevent=started\ttask={id}\tpane=w1:p{}\n",
                    index + 1
                )
            })
            .collect();
        std::fs::write(delta.path().join(".multiverse/routing.log"), log).unwrap();
        // The sixth lane wrote `done` but nobody has recorded it yet.
        let status_dir = delta.path().join(".multiverse/tasks").join(&ids[5]);
        std::fs::create_dir_all(&status_dir).unwrap();
        std::fs::write(status_dir.join("status"), "done\n").unwrap();

        let toml = format!(
            "max_concurrent = 6\n\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"cl\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"/tmp\"\npool = \"claude:a\"\n\n\
             [projects.delta]\npath = {delta:?}\n\n\
             [projects.delta.chains]\nbuilder = [\"claude-a\"]\n\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\n\
             [roles.builder.models]\nclaude = \"claude-test\"\n",
            delta = delta.path().display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();

        let statuses = ["working", "working", "working", "done", "done", "done"];
        let agents: Vec<LiveAgent> = names
            .iter()
            .zip(statuses)
            .enumerate()
            .map(|(index, (name, status))| LiveAgent {
                name: name.clone(),
                status: status.into(),
                pane: format!("w1:p{}", index + 1),
                ..Default::default()
            })
            .collect();
        // Panes 4 and 5 show the running-shell footer; pane 6 (the
        // done-unrecorded lane) and the working panes do not.
        let finished = SHELL_STILL_RUNNING_IDLE.replace(" · 1 shell", "");
        let pane_texts: HashMap<String, Option<String>> = (1..=6)
            .map(|n| {
                let text = if n == 4 || n == 5 {
                    SHELL_STILL_RUNNING_IDLE.to_string()
                } else {
                    finished.clone()
                };
                (format!("w1:p{n}"), Some(text))
            })
            .collect();
        let text = render_text(&build_report(
            &config,
            Some(&agents),
            &HashSet::new(),
            &pane_texts,
        ));
        let status_of = |id: &str| {
            text.lines()
                .find(|line| line.contains(id))
                .and_then(|line| line.split_whitespace().nth(4))
                .unwrap_or_else(|| panic!("no row for {id} in:\n{text}"))
                .to_string()
        };
        assert_eq!(status_of(&ids[0]), "working", "{text}");
        assert_eq!(status_of(&ids[3]), "waiting-on-shell", "{text}");
        assert_eq!(status_of(&ids[4]), "waiting-on-shell", "{text}");
        assert_eq!(status_of(&ids[5]), "done", "{text}");
        assert!(text.contains("done-unrecorded"), "{text}");
        assert!(text.contains("workers 5/6"), "{text}");
        // The dispatch gate enforces the same five unsettled lanes.
        assert_eq!(
            crate::commands::dispatch::fleet_open_counts(
                &config,
                "",
                Some(&live_statuses_from(&agents))
            )
            .unwrap()
            .0,
            5
        );

        // A working pane is never relabelled, footer or not.
        let mut working = agents.clone();
        working[3].status = "working".into();
        let text = render_text(&build_report(
            &config,
            Some(&working),
            &HashSet::new(),
            &pane_texts,
        ));
        assert_eq!(
            text.matches("waiting-on-shell").count(),
            1,
            "only the still-done pane: {text}"
        );
    }

    /// Card `20261123-b-a80bc1`: `workers N/CAP` and the count dispatch
    /// admits against are one number for one fleet, including the rows
    /// the two separate joins used to disagree on — a live pane under a
    /// dispatched worker name with no task history (`workers` counted it,
    /// dispatch did not), a live lane dispatched on a since-renamed seat
    /// (same), and a lane inside its startup grace Herdr does not list yet
    /// (dispatch counted it, `workers` did not). A working lane counts. A
    /// `done-unrecorded` lane remains visible but holds no capacity;
    /// neither does a recorded lane or a Nexus pane. At `max_concurrent = 4`
    /// the fleet is full and dispatch says so
    /// with the count `workers` prints. Revert check: give `build_report`
    /// back its own row tally and the header disagrees with admission.
    #[test]
    fn workers_header_is_the_count_dispatch_admits_against() {
        let echo = tempfile::tempdir().unwrap();
        std::fs::create_dir(echo.path().join(".multiverse")).unwrap();
        let now = mv_core::time::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        std::fs::write(
            echo.path().join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-e00001\tproject=echo\trole=builder\taccount=seat-b\tagent=echo-buil-sb\n\
                 2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-e00001\tpane=w1:p1\n\
                 2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-e00002\tproject=echo\trole=builder\taccount=seat-b\tagent=echo-buil-sb-2\n\
                 2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-e00002\tpane=w1:p2\n\
                 2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-e00003\tproject=echo\trole=builder\taccount=retired-seat\tagent=echo-buil-zz\n\
                 2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-e00003\tpane=w1:p3\n\
                 2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-e00004\tproject=echo\trole=builder\taccount=seat-b\tagent=echo-buil-sb-4\n\
                 2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-e00004\tpane=w1:p4\n\
                 2020-01-01T00:00:00Z\tevent=result\ttask=20250101-builder-e00004\tstatus=done\tstate=done\n\
                 {now}\tevent=dispatch\ttask=20250101-builder-e00005\tproject=echo\trole=builder\taccount=seat-b\tagent=echo-buil-sb-5\n",
            ),
        )
        .unwrap();
        let status_dir = echo
            .path()
            .join(".multiverse/tasks/20250101-builder-e00002");
        std::fs::create_dir_all(&status_dir).unwrap();
        std::fs::write(status_dir.join("status"), "done\n").unwrap();

        let toml = format!(
            "max_concurrent = 4\n\n\
             [accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\n\
             [accounts.nex]\nkind = \"codex\"\nshort = \"nx\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:nex\"\ninteractive = true\n\n\
             [projects.echo]\npath = {echo:?}\n\n\
             [projects.echo.chains]\nbuilder = [\"seat-b\"]\n\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n",
            echo = echo.path().display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();

        let live = |name: &str, status: &str, pane: &str| LiveAgent {
            name: name.into(),
            status: status.into(),
            pane: pane.into(),
            ..Default::default()
        };
        let agents = [
            live("echo-buil-sb", "working", "w1:p1"),
            live("echo-buil-sb-2", "done", "w1:p2"),
            live("echo-buil-zz", "idle", "w1:p3"),
            live("echo-buil-sb-4", "idle", "w1:p4"),
            live("echo-buil-sb-3", "working", "w1:p6"),
            live("echo-nexu-nx", "working", "w1:p7"),
        ];

        let text = render(&config, Some(&agents));
        let workers_open: u32 = text
            .lines()
            .find_map(|line| line.strip_prefix("workers "))
            .and_then(|rest| rest.split('/').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no 'workers N/CAP' line in: {text}"));
        let (dispatch_open, _) = crate::commands::dispatch::fleet_open_counts(
            &config,
            "",
            Some(&live_statuses_from(&agents)),
        )
        .unwrap();
        assert_eq!(workers_open, dispatch_open, "{text}");
        assert_eq!(workers_open, 4, "{text}");
        assert!(text.contains("workers 4/4"), "{text}");
        assert!(text.contains("done-unrecorded"), "{text}");
        assert!(text.contains("nexus sessions 1"), "{text}");

        let refusal =
            mv_engine::dispatch::check_fleet_capacity(&mv_engine::dispatch::FleetCapacityInputs {
                max_concurrent: config.max_concurrent,
                fleet_open: dispatch_open,
                project_open: 0,
                project_min_slots: 0,
                project_max_slots: None,
                other_floor_gaps: Vec::new(),
                occupied: mv_engine::dispatch::OccupiedList::default(),
                batch_count: 1,
            })
            .unwrap_err();
        assert!(
            refusal
                .to_string()
                .starts_with("workers 4/4: 4 agent(s) already running and max_concurrent is 4"),
            "{refusal}"
        );
    }

    /// [`occupancy_statuses`]: [`crate::commands::dispatch::fleet_open_counts`]
    /// joins a task to Herdr's listing by agent name, else pane, the same
    /// map `render`/[`open_seat_counts`] already see — so every
    /// `fleet_cap_count_*` test feeds it the identical listing instead of
    /// re-deriving a second shape of the same fixture.
    fn live_statuses_from(agents: &[LiveAgent]) -> HashMap<String, String> {
        occupancy_statuses(agents)
    }

    /// Card `20261116-b-8b5b22`: a non-recorded, still-status-file-less
    /// task whose pane Herdr's own `agent list` no longer carries at all
    /// (not merely idle — genuinely absent, long past its account's
    /// startup grace) must not go on costing
    /// [`crate::commands::dispatch::fleet_open_counts`] a fleet slot,
    /// exactly as `workers`'s own `workers N/CAP` line already excludes
    /// it. Before this card, the two disagreed: `fleet_open_counts` kept
    /// counting the dead task until a Nexus's reconcile finally closed it
    /// out, blocking dispatch in the meantime even though `workers` showed
    /// room.
    #[test]
    fn fleet_cap_count_excludes_an_unrecorded_task_whose_pane_is_gone() {
        let charlie = tempfile::tempdir().unwrap();
        std::fs::create_dir(charlie.path().join(".multiverse")).unwrap();
        std::fs::write(
            charlie.path().join(".multiverse/routing.log"),
            "2020-01-01T00:00:00Z\tevent=dispatch\ttask=20250101-builder-c00001\tproject=charlie\trole=builder\taccount=seat-b\tagent=charlie-buil-sb\n\
             2020-01-01T00:00:00Z\tevent=started\ttask=20250101-builder-c00001\tpane=w4:p1\n",
        )
        .unwrap();

        let toml = format!(
            "[accounts.seat-b]\nkind = \"codex\"\nshort = \"sb\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:b\"\n\n\
             [projects.charlie]\npath = {charlie:?}\n\n\
             [projects.charlie.chains]\nbuilder = [\"seat-b\"]\n\n\
             [roles.builder]\nwrite_scope = \"declared\"\neffort = \"low\"\non_exhausted = \"degrade\"\nskills = []\n\n\
             [roles.builder.models]\ncodex = \"gpt-test\"\n",
            charlie = charlie.path().display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();

        // Herdr's live listing is reachable and confirmed empty — the
        // stranded task's agent (`charlie-buil-sb`) is simply gone, not
        // merely idle.
        let agents: [LiveAgent; 0] = [];

        let live_statuses = live_statuses_from(&agents);
        let (dispatch_open, _) =
            crate::commands::dispatch::fleet_open_counts(&config, "", Some(&live_statuses))
                .unwrap();
        assert_eq!(
            dispatch_open, 0,
            "a stranded task's pane is gone from Herdr's own listing; it must not hold a fleet slot"
        );

        let text = render(&config, Some(&agents));
        let workers_line = text
            .lines()
            .find(|line| line.starts_with("workers "))
            .unwrap_or_else(|| panic!("no 'workers N/CAP' line in: {text}"));
        let workers_open: u32 = workers_line
            .strip_prefix("workers ")
            .and_then(|rest| rest.split('/').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("could not parse {workers_line:?}"));

        assert_eq!(
            dispatch_open, workers_open,
            "dispatch's fleet cap ({dispatch_open}) must equal the workers table's own \
             count ({workers_open}); mismatched text:\n{text}"
        );
    }

    #[test]
    fn halt_banner_matches_python_when_the_fleet_is_halted() {
        let halted = mv_state::halt::HaltState {
            halted: true,
            reason: Some("fuzz maintenance".into()),
            at: Some("2026-11-03T00:00:00+00:00".into()),
        };
        assert_eq!(
            halt_banner(&halted).as_deref(),
            Some("fleet halted since 2026-11-03T00:00:00+00:00: fuzz maintenance")
        );
        let clear = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        assert!(halt_banner(&clear).is_none());
    }

    #[test]
    fn render_empty_live_fleet_prints_none_row_and_joins_projects_with_semicolons() {
        // Failing observation from `conformance/diff_fuzz.py` seed 9000:
        // Python's empty table is a `(none)` body, and two projects are
        // joined with `"; "` because each entry already contains commas.
        let root = tempfile::tempdir().unwrap();
        let config = load_config_str(
            &format!(
                "[accounts.seat-b]\n\
             kind = \"codex\"\n\
             short = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:b\"\n\n\
             [projects.sandbox]\n\
             path = '{}/a'\n\n\
             [projects.sandbox2]\n\
             path = '{}/b'\n",
                root.path().display(),
                root.path().display(),
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let output = render(&config, Some(&[]));
        assert!(
            output.contains("(none)"),
            "empty live fleet must render a (none) table body: {output}"
        );
        assert!(
            output.contains("projects: sandbox 0 open, ceiling 3; sandbox2 0 open, ceiling 3"),
            "multi-project totals must use '; ' not ', ': {output}"
        );
    }

    #[test]
    fn render_fails_open_to_question_marks_with_no_table_when_herdr_is_unreachable() {
        let config = config();
        let output = render(&config, None);
        let expected = "\
workers ?/3\n\
seats: seat-b ?\n\
projects: sandbox ? open, ceiling 3\n\
nexus sessions ? (excluded from workers; they do not count against max_concurrent)";
        assert_eq!(output, expected);
    }

    #[test]
    fn hub_project_is_labelled_home_hub_on_the_projects_line() {
        let root = tempfile::tempdir().unwrap();
        let config = load_config_str(
            &format!(
                "[accounts.seat-b]\n\
             kind = \"codex\"\n\
             short = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:b\"\n\n\
             [projects.sandbox]\n\
             path = '{}/a'\n\n\
             [projects.multiverse]\n\
             path = '{}/hub'\n\
             short = \"mv\"\n",
                root.path().display(),
                root.path().display(),
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let output = render(&config, Some(&[]));
        assert!(
            output.contains("multiverse 0 open, ceiling 3 (home hub)"),
            "{output}"
        );
        assert!(output.contains("sandbox 0 open, ceiling 3"), "{output}");
        assert!(
            !output.contains("sandbox 0 open, ceiling 3 (home hub)"),
            "{output}"
        );
    }

    #[test]
    fn render_table_strips_osc_52_from_a_herdr_status_string() {
        let rows = [WorkerRow {
            role: "scout".into(),
            seat: "seat-b".into(),
            status: "work\u{1b}]52;c;EVIL\u{07}ing".into(),
            ..Default::default()
        }];
        let output = render_table(&rows);
        assert!(!output.contains('\u{1b}'));
        assert!(!output.contains('\u{07}'));
        assert!(!output.contains("]52;"));
        assert!(output.contains("working"));
    }

    /// Card `20261115-b-59e017`'s three-state proof: a pane's content hash
    /// unchanged past [`STALL_THRESHOLD`] is `stalled`; a pane whose
    /// content changed is not; a pane seen for the first time is never
    /// `stalled`, regardless of how far in the past `now` is handed in
    /// (there is no prior observation to compare against yet).
    ///
    /// The second case is also this card's revert check: `4e8d178`'s
    /// detector keyed solely on Herdr's `revision`/`state_change_seq`,
    /// which sit still for the whole length of a long-running command even
    /// though the agent is genuinely busy — "status working, revision
    /// unchanged, content changed" would still have read as stalled to
    /// that detector once those two counters stopped moving, which is
    /// exactly the false positive the card reports. This call site cannot
    /// reproduce that failure even by construction: `pane_hashes` is built
    /// from pane content alone ([`pane_hashes`]), and [`LiveAgent`]
    /// no longer carries a `revision` or `state_change_seq` field for
    /// anything to key on — a changed hash is the only way the age here
    /// ever resets. The store-level half of the same proof is
    /// `pane_watch_store::a_changed_hash_resets_the_last_changed_instant_even_with_other_fields_held_constant`.
    #[test]
    fn stalled_panes_matches_the_cards_three_state_proof() {
        let dir = tempfile::tempdir().unwrap();
        let pane_hash = |hash: &str| HashMap::from([("w1:p1".to_string(), Some(hash.to_string()))]);

        let first_seen = mv_core::time::now_utc();
        assert!(
            stalled_panes(dir.path(), &pane_hash("hash-a"), first_seen).is_empty(),
            "first observation must never be stalled"
        );

        let past_threshold = first_seen + STALL_THRESHOLD + time::Duration::seconds(1);
        assert_eq!(
            stalled_panes(dir.path(), &pane_hash("hash-a"), past_threshold),
            HashSet::from(["w1:p1".to_string()]),
            "unchanged content past the threshold must be stalled"
        );

        assert!(
            stalled_panes(dir.path(), &pane_hash("hash-b"), past_threshold).is_empty(),
            "a pane whose content changed since its last observation must not be stalled"
        );
    }

    #[test]
    fn stalled_panes_fails_open_to_empty_when_no_pane_carries_a_change_signal() {
        let dir = tempfile::tempdir().unwrap();
        let pane_hashes = HashMap::from([("w1:p1".to_string(), None)]);
        assert!(stalled_panes(dir.path(), &pane_hashes, mv_core::time::now_utc()).is_empty());
    }

    #[test]
    fn fetch_pane_texts_keeps_a_failed_read_as_a_missing_signal_not_a_dropped_pane() {
        // `herdr_binary()` never resolves to a real executable under
        // `cargo test`, so this exercises the same fail-open path a real
        // spawn failure would: the pane is still a key in the map, just
        // with no hash to compare — never silently absent from the cycle.
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            pane: "w1:p1".into(),
            ..Default::default()
        }];
        let pane_texts = fetch_pane_texts(&herdr_binary(), &agents);
        assert_eq!(
            pane_hashes(&pane_texts),
            HashMap::from([("w1:p1".to_string(), None)])
        );
        assert_eq!(pane_texts.get("w1:p1"), Some(&None));
    }

    #[test]
    fn pane_read_args_matches_the_conformance_fixture_for_an_ordinary_pane_id() {
        assert_eq!(
            pane_read_args("w1:p1"),
            ["pane", "read", "w1:p1", "--lines", "200"]
        );
    }

    #[test]
    fn pane_read_args_guards_a_flag_looking_pane_id_with_a_double_dash() {
        assert_eq!(
            pane_read_args("--help"),
            ["pane", "read", "--lines", "200", "--", "--help"]
        );
    }

    #[test]
    fn render_with_stalled_overrides_display_only_not_seat_occupancy() {
        // A stalled pane must never read as freed: occupancy still comes
        // from Herdr's own `agent_status` ("working" here), never from the
        // display override — the card's "display only, never signal
        // anything" constraint.
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let task = "20261105-builder-abcdef";
        let stamp = "2020-01-01T00:00:00Z";
        std::fs::write(
            root.path().join(".multiverse/routing.log"),
            format!(
                "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\taccount=seat-b\tagent=sandbox-scou-sb\n\
                 {stamp}\tevent=started\ttask={task}\tpane=w1:p1\n"
            ),
        )
        .unwrap();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "working".into(),
            pane: "w1:p1".into(),
            ..Default::default()
        }];
        let stalled: HashSet<String> = ["w1:p1".to_string()].into_iter().collect();
        let text = render_with_stalled(&config, Some(&agents), &stalled);
        assert!(text.contains("stalled"), "{text}");
        assert!(text.contains("seats: seat-b 1"), "{text}");
    }

    /// A lane on a prompt or a dead shell names that instead of `stalled`,
    /// without freeing its seat; young, finished and working lanes keep the
    /// status they had.
    #[test]
    fn a_parked_or_dead_lane_is_labelled_instead_of_stalled() {
        const PROMPT: &str = "Would you like to run the following command?\n\n› 1. Yes, \
            proceed (y)\n  2. No (esc)\n\n  Press enter to confirm or esc to cancel\n";
        const SHELL: &str = "codex: command not found\nagent@host sandbox % \n";
        const WORKING: &str = "• Working (12s • esc to interrupt)\n\n› \n  gpt-test\n";
        let task = "20261105-builder-abcdef";
        for (minutes, herdr, screen, finished, expected) in [
            (10, "blocked", PROMPT, false, "parked-on-prompt"),
            (10, "working", PROMPT, false, "parked-on-prompt"),
            (10, "idle", SHELL, false, "dead-launch"),
            (10, "idle", "", false, "dead-launch"),
            (10, "working", SHELL, false, "stalled"),
            (10, "working", WORKING, false, "stalled"),
            (1, "blocked", PROMPT, false, "stalled"),
            (10, "idle", SHELL, true, "stalled"),
        ] {
            let root = mv_core::test_support::private_tempdir();
            let mut config = config();
            config.projects.get_mut("sandbox").unwrap().path =
                mv_config::placeholder::MaybePlaceholder::parse(root.path().to_str().unwrap());
            let task_dir = root.path().join(".multiverse/tasks").join(task);
            std::fs::create_dir_all(&task_dir).unwrap();
            if finished {
                std::fs::write(task_dir.join("status"), "done\n").unwrap();
            }
            let stamp = mv_core::time::format_seconds_utc(
                mv_core::time::now_utc() - time::Duration::minutes(minutes),
            );
            std::fs::write(
                root.path().join(".multiverse/routing.log"),
                format!(
                    "{stamp}\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\t\
                     account=seat-b\tagent=sandbox-scou-sb\n\
                     {stamp}\tevent=started\ttask={task}\tpane=w1:p1\n"
                ),
            )
            .unwrap();
            let agents = [LiveAgent {
                name: "sandbox-scou-sb".into(),
                status: herdr.into(),
                pane: "w1:p1".into(),
                ..Default::default()
            }];
            let stalled = HashSet::from(["w1:p1".to_string()]);
            let texts = HashMap::from([("w1:p1".to_string(), Some(screen.to_string()))]);
            let report = build_report(&config, Some(&agents), &stalled, &texts);
            assert_eq!(
                report.rows.as_ref().unwrap()[0].status,
                expected,
                "{minutes} {herdr} {finished}: {screen}"
            );
            let unlabelled = build_report(&config, Some(&agents), &HashSet::new(), &HashMap::new());
            assert_eq!(report.seats, unlabelled.seats, "a label frees no seat");
        }
    }

    #[test]
    fn json_escape_round_trips_quotes_backslashes_and_control_characters() {
        let escaped = json_escape("a\"b\\c\nd\u{7}e");
        let parsed: serde_json::Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(parsed, "a\"b\\c\nd\u{7}e");
    }

    fn reservation_fixture(state_dir: &Path) {
        use mv_state::grant_store::{with_locked, NewGrant};
        with_locked(state_dir, |store| {
            for (id, seat, expiry) in [
                ("grant-z", None, 200),
                ("grant-a", Some("seat-b"), 200),
                ("grant-expired", Some("seat-b"), 100),
                ("grant-revoked", None, 200),
                ("grant-exhausted", None, 200),
            ] {
                store.create(
                    NewGrant {
                        id: id.into(),
                        project: "sandbox".into(),
                        lanes: 5,
                        expires_at: expiry,
                        seat: seat.map(str::to_owned),
                        role: Some("builder".into()),
                        operator: "private-operator".into(),
                        reason: "private-reason".into(),
                        card: None,
                        brief: None,
                    },
                    50,
                )?;
            }
            assert!(store
                .consume("grant-a", "sandbox", Some("seat-b"), Some("builder"), 60)
                .is_some());
            store.revoke("grant-revoked", 60);
            for _ in 0..5 {
                store.consume("grant-exhausted", "sandbox", None, Some("builder"), 60);
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn grant_reservations_preserve_live_counts_and_config_caps() {
        let dir = tempfile::tempdir().unwrap();
        reservation_fixture(dir.path());
        let config = config();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".into(),
            status: "working".into(),
            ..Default::default()
        }];
        let halt = mv_state::halt::HaltState {
            halted: false,
            at: None,
            reason: None,
        };
        for live in [Some(&[][..]), Some(&agents[..]), None] {
            let mut report = build_report(&config, live, &HashSet::new(), &HashMap::new());
            let before: serde_json::Value =
                serde_json::from_str(&render_json(&report, &halt)).unwrap();
            report.grants = GrantReservations::load(dir.path(), 100).unwrap();
            let json = render_json(&report, &halt);
            let after: serde_json::Value = serde_json::from_str(&json).unwrap();
            for key in [
                "worker_count",
                "workers",
                "max_concurrent",
                "seats",
                "projects",
                "nexus_sessions",
            ] {
                assert_eq!(after[key], before[key], "reservation changed {key}");
            }
            assert_eq!(after["max_concurrent"], 3);
            assert_eq!(after["grants"]["reserved_lanes"], 9);
            assert_eq!(after["grants"]["active_count"], 2);
            let reservations = after["grants"]["reservations"].as_array().unwrap();
            assert_eq!(
                reservations[0],
                serde_json::json!({
                    "consumed_lanes": 1, "expires_at": 200, "id": "grant-a",
                    "project": "sandbox", "remaining_lanes": 4, "role": "builder",
                    "seat": "seat-b", "status": "active", "total_lanes": 5
                })
            );
            assert_eq!(reservations[1]["id"], "grant-z");
            assert_eq!(reservations[1]["seat"], serde_json::Value::Null);
            assert!(!json.contains("private-"));
            assert!(!json.contains('\n'));
            let text = render_text(&report);
            assert!(
                text.contains("grants: 2 active, 9 reserved lanes remaining"),
                "{text}"
            );
            assert!(text.contains("remaining 4, used 1/5"), "{text}");
            assert!(!text.contains("grant-expired"));
            assert!(!text.contains("grant-revoked"));
            assert!(!text.contains("grant-exhausted"));
            if live.is_some_and(|agents| agents.is_empty()) {
                assert!(text.contains("workers 0/3"), "{text}");
                assert_eq!(after["workers"], serde_json::json!([]));
            }
        }
    }

    #[test]
    fn grant_projection_excludes_expiry_boundary_without_rewriting_store() {
        let dir = tempfile::tempdir().unwrap();
        reservation_fixture(dir.path());
        let path = mv_state::grant_store::store_path(dir.path());
        let bytes = std::fs::read(&path).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let grants = GrantReservations::load(dir.path(), 200).unwrap();
        assert!(grants.text_lines().is_empty());
        assert_eq!(
            grants.json(),
            "{\"active_count\": 0, \"reservations\": [], \"reserved_lanes\": 0}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
    }

    #[test]
    fn grant_projection_missing_is_empty_but_corrupt_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = mv_state::grant_store::store_path(dir.path());
        assert!(GrantReservations::load(dir.path(), 100)
            .unwrap()
            .text_lines()
            .is_empty());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        for bytes in [
            "{broken",
            r#"{"schema_version":2,"active":{},"history":[]}"#,
        ] {
            std::fs::write(&path, bytes).unwrap();
            let error = GrantReservations::load(dir.path(), 100)
                .err()
                .expect("must not invent zero grants");
            assert_eq!(error.code(), 1);
            assert!(error.to_string().contains("cannot read grant reservations"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }

    /// A dispatch holding the fleet lock must not stall the projection that
    /// `workers`, `accounts`, and every `board` frame read.
    #[test]
    fn grant_projection_does_not_wait_for_a_held_fleet_lock() {
        let dir = tempfile::tempdir().unwrap();
        reservation_fixture(dir.path());
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let lock_path = mv_state::grant_store::lock_path(dir.path());
        let holder = std::thread::spawn(move || {
            let _guard = mv_core::lock::acquire_default(&lock_path, "fleet").unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .unwrap();
        let started = std::time::Instant::now();
        let grants = GrantReservations::load(dir.path(), 100);
        let waited = started.elapsed();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(grants.unwrap().reserved_lanes() > 0);
        // Half of `LOCK_ACQUIRE_TIMEOUT`: a projection that took the held lock
        // would wait the full timeout, while a lock-free read slowed by a
        // loaded host still finishes well inside this.
        assert!(
            waited < mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 2,
            "waited {waited:?}"
        );
    }

    /// Proof for Scout finding `20261117-scout-c950ad`#4: `--json` carries
    /// the same table shape `render_matches_the_conformance_shape_for_a_
    /// recognized_worker` pins for text, every documented key present, and
    /// the "no data joined" fields (`project`/`task`/`outcome`/`age`,
    /// `\u{2014}` in text) read as JSON `null`.
    #[test]
    fn render_json_includes_every_documented_key_for_a_recognized_worker() {
        let config = config();
        let agents = [LiveAgent {
            name: "sandbox-scou-sb".to_string(),
            status: "working".to_string(),
            ..Default::default()
        }];
        let report = build_report(&config, Some(&agents), &HashSet::new(), &HashMap::new());
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let json = render_json(&report, &halt);
        assert!(
            !json.contains('\n'),
            "json output must be a single line: {json}"
        );
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        for key in [
            "halted",
            "max_concurrent",
            "nexus_sessions",
            "projects",
            "seats",
            "worker_count",
            "workers",
        ] {
            assert!(
                value.get(key).is_some(),
                "missing top-level key {key:?}: {json}"
            );
        }
        assert_eq!(value["halted"], serde_json::Value::Null);
        assert_eq!(value["max_concurrent"], 3);
        assert_eq!(value["nexus_sessions"], 0);
        assert_eq!(value["worker_count"], 1);

        let workers = value["workers"].as_array().expect("workers array");
        assert_eq!(workers.len(), 1);
        let row = &workers[0];
        for key in [
            "age",
            "last_activity",
            "outcome",
            "project",
            "role",
            "seat",
            "status",
            "task",
        ] {
            assert!(
                row.get(key).is_some(),
                "missing worker row key {key:?}: {json}"
            );
        }
        assert_eq!(row["role"], "scout");
        assert_eq!(row["seat"], "seat-b");
        assert_eq!(row["status"], "working");
        assert_eq!(row["project"], serde_json::Value::Null);
        assert_eq!(row["task"], serde_json::Value::Null);
        assert_eq!(row["outcome"], serde_json::Value::Null);
        assert_eq!(row["age"], serde_json::Value::Null);
        assert_eq!(row["last_activity"], serde_json::Value::Null);

        let seats = value["seats"].as_array().expect("seats array");
        assert_eq!(seats.len(), 1);
        assert_eq!(seats[0]["name"], "seat-b");
        assert_eq!(seats[0]["open"], 0);

        let projects = value["projects"].as_array().expect("projects array");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["name"], "sandbox");
        assert_eq!(projects[0]["open"], 0);
        assert_eq!(projects[0]["ceiling"], 3);
    }

    #[test]
    fn render_json_fails_open_to_null_when_herdr_is_unreachable() {
        let config = config();
        let report = build_report(&config, None, &HashSet::new(), &HashMap::new());
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let json = render_json(&report, &halt);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["workers"], serde_json::Value::Null);
        assert_eq!(value["worker_count"], serde_json::Value::Null);
        assert_eq!(value["nexus_sessions"], serde_json::Value::Null);
        assert_eq!(value["seats"][0]["open"], serde_json::Value::Null);
        assert_eq!(value["projects"][0]["open"], serde_json::Value::Null);
    }

    /// `run`'s own reason for folding halt state into the JSON object
    /// rather than printing `halt_banner`'s line first: stdout must stay
    /// one parseable value.
    #[test]
    fn render_json_embeds_the_halt_state_instead_of_a_banner_line() {
        let config = config();
        let report = build_report(&config, Some(&[]), &HashSet::new(), &HashMap::new());
        let halt = mv_state::halt::HaltState {
            halted: true,
            reason: Some("fuzz maintenance".into()),
            at: Some("2026-11-03T00:00:00+00:00".into()),
        };
        let json = render_json(&report, &halt);
        assert!(
            !json.contains('\n'),
            "json output must be a single line: {json}"
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["halted"]["reason"], "fuzz maintenance");
        assert_eq!(value["halted"]["at"], "2026-11-03T00:00:00+00:00");
        assert_eq!(value["workers"], serde_json::json!([]));
    }

    /// Card for this task (`20261117-builder-0cbb48`): `--json` must not
    /// change `workers`' plain-text output at all. `json_flag_is_accepted`
    /// below proves the flag parses; every other `render`/`render_with_
    /// stalled` test in this module still asserts the identical literal
    /// text it always has, with no `--json`-aware branch in that path.
    #[test]
    fn json_flag_is_accepted_by_the_parser() {
        let m = args::command()
            .try_get_matches_from(["multiverse", "workers", "--json"])
            .unwrap();
        let workers = m.subcommand_matches("workers").unwrap();
        assert!(workers.get_flag("json"));
    }

    /// Writes `body` as a fake Herdr in `dir`, then holds it open for
    /// writing until the first retryable spawn of it fails — exactly what
    /// makes Linux's `execve` return `ExecutableFileBusy`, the condition
    /// another test thread's `fork()` leaves behind by inheriting its write
    /// fd (see `mv_herdr::run`'s own
    /// `run_retries_past_a_transient_executable_file_busy_and_still_succeeds`).
    /// Closing on that error rather than on a timer means the first attempt
    /// always sees the busy binary and only the runner's retry can succeed,
    /// however loaded the host.
    #[cfg(target_os = "linux")]
    fn busy_fake_herdr(dir: &Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("herdr-fake");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let held_open = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        mv_engine::mv_herdr::run::hold_open_until_spawn_retry(path.to_str().unwrap(), held_open);
        path
    }

    /// Card `20261119-b-5f7cf6`: `workers`' `agent list` must ride out a
    /// transient `ExecutableFileBusy` through the shared runner's retry
    /// rather than render every count as `?`. Linux-only: macOS `exec`
    /// ignores an open write fd, so this would pass vacuously there.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    #[cfg(target_os = "linux")]
    fn agent_list_survives_a_transient_executable_file_busy_on_the_herdr_binary() {
        let dir = tempfile::tempdir().unwrap();
        let fake = busy_fake_herdr(
            dir.path(),
            r#"printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"sandbox-scou-sb","agent_status":"working","cwd":"/tmp/lane"}]}}'"#,
        );

        let agents = fetch_live_agents(fake.to_str().unwrap());

        let agents = agents.expect("agent list must survive ExecutableFileBusy");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].name, "sandbox-scou-sb");
        assert_eq!(agents[0].status, "working");
        assert_eq!(agents[0].pane, "w1:p1");
    }

    /// Card `20261221-b-31fddd`: a parseable but malformed `agent list` is
    /// unreadable (`?` counts), never zero live workers. A nameless record
    /// needs a `cwd`, since lost-lease occupancy is joined through it.
    /// Revert check: let `parse_herdr_listing` default a missing `agents`
    /// to `[]`, skip the `pane_id` check, or pass `NeedsCwd::Never` here,
    /// and the matching shape below reads as `Some`.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn a_malformed_agent_list_is_unreadable_not_zero_workers() {
        for (shape, reply) in [
            ("no agents key", r#"{"result":{}}"#),
            ("agents not an array", r#"{"result":{"agents":{}}}"#),
            ("record not an object", r#"{"result":{"agents":[null]}}"#),
            (
                "record without pane_id",
                r#"{"result":{"agents":[{"name":"sandbox-scou-sb","agent_status":"working","cwd":"/tmp/lane"}]}}"#,
            ),
            (
                "numeric pane_id",
                r#"{"result":{"agents":[{"pane_id":1,"name":"sandbox-scou-sb","cwd":"/tmp/lane"}]}}"#,
            ),
            (
                "record without cwd",
                r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"","agent_status":"working"}]}}"#,
            ),
            (
                "numeric cwd",
                r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"","agent_status":"working","cwd":3}]}}"#,
            ),
        ] {
            let (_dir, fake) = super::super::board_data::fake_herdr_in_target(&format!(
                "printf '%s\\n' '{reply}'"
            ));
            assert_eq!(fetch_live_agents(fake.to_str().unwrap()), None, "{shape}");
        }
    }

    /// Only an explicit empty array is zero live workers; a well-formed
    /// record keeps its `foreground_cwd` in preference to `cwd`, and a
    /// named record needs no `cwd` (`tests/single_seat_projects.rs` relies
    /// on that).
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn an_explicit_empty_agent_list_is_zero_workers() {
        let (_dir, empty) = super::super::board_data::fake_herdr_in_target(
            r#"printf '%s\n' '{"result":{"agents":[]}}'"#,
        );
        assert_eq!(fetch_live_agents(empty.to_str().unwrap()), Some(Vec::new()));

        let (_dir, one) = super::super::board_data::fake_herdr_in_target(
            r#"printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","cwd":"/a","foreground_cwd":"/a/b"}]}}'"#,
        );
        assert_eq!(
            fetch_live_agents(one.to_str().unwrap()),
            Some(vec![LiveAgent {
                name: String::new(),
                status: "unknown".into(),
                pane: "w1:p1".into(),
                cwd: "/a/b".into(),
            }])
        );

        let (_dir, named) = super::super::board_data::fake_herdr_in_target(
            r#"printf '%s\n' '{"result":{"agents":[{"pane_id":"w1:p1","name":"sandbox-scou-sb","agent_status":"working"}]}}'"#,
        );
        assert_eq!(
            fetch_live_agents(named.to_str().unwrap()).map(|agents| agents.len()),
            Some(1)
        );
    }

    /// Same card, for the stall watch's `pane read`: a busy binary must
    /// not read as "no signal this cycle", and the argv reaching Herdr is
    /// unchanged by routing it through the runner.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    #[cfg(target_os = "linux")]
    fn pane_read_survives_a_transient_executable_file_busy_on_the_herdr_binary() {
        let dir = tempfile::tempdir().unwrap();
        let fake = busy_fake_herdr(dir.path(), r#"printf 'argv:%s\n' "$*""#);

        let content = fetch_pane_content(fake.to_str().unwrap(), "w1:p1");

        assert_eq!(
            content.as_deref(),
            Some("argv:pane read w1:p1 --lines 200\n")
        );
    }

    fn seed_unrecorded_done(root: &Path, task: &str) {
        std::fs::create_dir_all(root.join(".multiverse/tasks").join(task)).unwrap();
        std::fs::write(
            root.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\taccount=seat-b\tagent=sandbox-buil-sb\n"
            ),
        )
        .unwrap();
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

    fn project_config(root: &Path) -> Config {
        let toml = format!(
            "[accounts.seat-b]\n\
             kind = \"codex\"\n\
             short = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:b\"\n\n\
             [projects.sandbox]\n\
             path = {:?}\n\n\
             [projects.sandbox.chains]\n\
             builder = [\"seat-b\"]\n\n\
             [roles.builder]\n\
             write_scope = \"declared\"\n\
             effort = \"high\"\n\
             on_exhausted = \"degrade_once\"\n\
             skills = []\n\n\
             [roles.builder.models]\n\
             codex = \"gpt-test\"\n",
            root.display()
        );
        load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    fn render_with_auto_reconcile(
        config: &Config,
        agents: Option<&[LiveAgent]>,
        read_only: bool,
    ) -> String {
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        render_output_with_loader(
            WorkersOutputRequest {
                config,
                agents,
                stalled: &HashSet::new(),
                pane_texts: &HashMap::new(),
                grants: GrantReservations::default(),
                halt_state: &halt,
                state_dir: None,
                read_only,
                json: false,
                ascii: false,
            },
            &mut load_history,
        )
    }

    #[test]
    fn auto_reconcile_records_an_unrecorded_lane_without_the_reconcile_note() {
        let root = tempfile::tempdir().unwrap();
        seed_unrecorded_done(root.path(), "20261101-builder-aaaaaa");
        let config = project_config(root.path());
        let output = render_with_auto_reconcile(&config, Some(&[]), false);
        let log = std::fs::read_to_string(root.path().join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=result\ttask=20261101-builder-aaaaaa"),
            "workers must auto-reconcile an unrecorded done lane: {log}"
        );
        assert!(
            !output.contains("needs --reconcile"),
            "auto-reconcile must clear the unrecorded note: {output}"
        );
        let fresh = load_project_histories(&config, &mut load_history);
        assert_eq!(remaining_unrecorded(&fresh), 0);
    }

    #[test]
    fn read_only_leaves_an_unrecorded_lane_and_notes_it() {
        let root = tempfile::tempdir().unwrap();
        seed_unrecorded_done(root.path(), "20261101-builder-bbbbbb");
        let config = project_config(root.path());
        let before = std::fs::read(root.path().join(".multiverse/routing.log")).unwrap();
        let output = render_with_auto_reconcile(&config, Some(&[]), true);
        let after = std::fs::read(root.path().join(".multiverse/routing.log")).unwrap();
        assert_eq!(before, after, "--read-only must not record an outcome");
        assert!(
            output.contains("1 unrecorded outcome(s), needs --reconcile"),
            "read-only must still name the leftover unrecorded lane: {output}"
        );
    }

    // --- last_activity (card 20261206-b-be9f17) ---------------------------

    const LANE_TASK: &str = "20261206-builder-cafe01";

    /// Git in a temp repo, isolated from the host's own git config so a
    /// global signing or hook setting can never fail or slow a fixture
    /// commit. `date` pins both author and committer time.
    fn fixture_git(dir: &Path, args: &[&str], date: Option<&str>) {
        let mut command = std::process::Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Workers Test",
                "-c",
                "user.email=workers@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn fixture_repo() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fixture_git(root.path(), &["init", "-q", "-b", "main"], None);
        fixture_git(
            root.path(),
            &["commit", "-q", "--allow-empty", "-m", "base"],
            Some("2020-01-01T00:00:00+00:00"),
        );
        root
    }

    fn lane_ref(root: &Path) -> LaneRef {
        LaneRef {
            root: root.to_path_buf(),
            task_id: LANE_TASK.into(),
            lane_id: LANE_TASK.into(),
        }
    }

    fn formatted(lane: &LaneRef) -> Option<String> {
        lane_last_activity(lane).map(mv_core::time::format_seconds_utc)
    }

    #[test]
    fn last_activity_is_the_lane_branch_s_commit_time_in_rfc3339_utc() {
        let root = fixture_repo();
        let branch = format!("multiverse/{LANE_TASK}");
        fixture_git(root.path(), &["checkout", "-q", "-b", &branch], None);
        fixture_git(
            root.path(),
            &["commit", "-q", "--allow-empty", "-m", "lane work"],
            Some("2026-01-02T03:04:05-05:00"),
        );
        fixture_git(root.path(), &["checkout", "-q", "main"], None);

        let stamp = formatted(&lane_ref(root.path())).expect("a branch commit is activity");
        assert_eq!(stamp, "2026-01-02T08:04:05+00:00");
        let parsed = mv_core::time::parse_flexible(&stamp).expect("RFC 3339");
        assert_eq!(parsed.offset(), time::UtcOffset::UTC);
    }

    #[test]
    fn last_activity_is_none_with_no_branch_no_files_and_no_repo() {
        let root = fixture_repo();
        assert_eq!(lane_last_activity(&lane_ref(root.path())), None);
        let not_a_repo = tempfile::tempdir().unwrap();
        assert_eq!(lane_last_activity(&lane_ref(not_a_repo.path())), None);
    }

    #[test]
    fn last_activity_takes_the_newest_of_branch_commit_and_worktree_files() {
        let root = fixture_repo();
        let lane = root.path().join(".multiverse/worktrees").join(LANE_TASK);
        let branch = format!("multiverse/{LANE_TASK}");
        fixture_git(
            root.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                lane.to_str().unwrap(),
            ],
            None,
        );
        // The branch tip is the 2020 base commit; the worktree's own
        // HEAD/index were written just now, so they are the newest signal.
        let before = mv_core::time::now_utc() - time::Duration::seconds(5);
        let newest = lane_last_activity(&lane_ref(root.path())).unwrap();
        assert!(
            newest >= before,
            "worktree HEAD/index mtimes must beat a 2020 commit: {newest}"
        );

        // A lane status file is read too, and a newer one wins.
        let status_dir = lane.join(".multiverse/tasks").join(LANE_TASK);
        std::fs::create_dir_all(&status_dir).unwrap();
        let status = status_dir.join("status");
        std::fs::write(&status, "done\n").unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&status)
            .unwrap()
            .set_modified(future)
            .unwrap();
        assert_eq!(
            lane_last_activity(&lane_ref(root.path())),
            Some(time::OffsetDateTime::from(future))
        );
    }

    #[test]
    fn last_activity_never_reports_an_epoch_mtime() {
        let root = tempfile::tempdir().unwrap();
        let task_dir = root.path().join(".multiverse/tasks").join(LANE_TASK);
        std::fs::create_dir_all(&task_dir).unwrap();
        let result = task_dir.join("result.md");
        std::fs::write(&result, "# Result\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&result)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(lane_last_activity(&lane_ref(root.path())), None);
    }

    #[test]
    fn fill_last_activity_writes_null_for_an_unknown_lane_and_a_name_only_row() {
        let mut report = WorkersReport {
            rows: Some(vec![
                WorkerRow {
                    task: LANE_TASK.into(),
                    lane: Some(lane_ref(Path::new("/nonexistent-mv-workers-root"))),
                    ..Default::default()
                },
                WorkerRow {
                    role: "scout".into(),
                    last_activity: Some("stale".into()),
                    ..Default::default()
                },
            ]),
            worker_count: Some(2),
            max_concurrent: 3,
            seats: Vec::new(),
            projects: Vec::new(),
            orchestrator_count: Some(0),
            grants: GrantReservations::default(),
            placement: None,
            github: BTreeMap::new(),
            dispatch_health: DispatchHealth::default(),
        };
        fill_last_activity(&mut report);
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let value: serde_json::Value = serde_json::from_str(&render_json(&report, &halt)).unwrap();
        assert_eq!(
            value["workers"][0]["last_activity"],
            serde_json::Value::Null
        );
        assert_eq!(
            value["workers"][1]["last_activity"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn workers_render_each_github_kind() {
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let now = time::macros::datetime!(2026-01-02 00:00:00 UTC);
        let kinds = [
            (
                mv_state::github_freshness::GithubKind::Mirror,
                Some(3),
                None,
                "GitHub 3 commits behind local (unpushed; origin/main, pushed 1d ago)",
            ),
            (
                mv_state::github_freshness::GithubKind::Export,
                Some(5),
                None,
                "GitHub export 5 source commits behind local (exported 1d ago)",
            ),
            (
                mv_state::github_freshness::GithubKind::Mirror,
                Some(0),
                None,
                "up to date",
            ),
            (
                mv_state::github_freshness::GithubKind::None,
                None,
                None,
                "no GitHub target",
            ),
            (
                mv_state::github_freshness::GithubKind::Mirror,
                Some(3),
                Some("timed out"),
                "unknown (timed out)",
            ),
        ];
        for (kind, behind, error, want) in kinds {
            let entry = mv_state::github_freshness::GithubFreshness {
                kind,
                target: "origin/main".into(),
                local_sha: None,
                remote_sha: None,
                behind,
                ahead: None,
                last_push_at: Some("2026-01-01T00:00:00+00:00".into()),
                last_export_at: Some("2026-01-01T00:00:00+00:00".into()),
                checked_at: "2026-01-01T00:00:00+00:00".into(),
                error: error.map(str::to_string),
            };
            let label = mv_state::github_freshness::status_label(&entry, now);
            assert_eq!(label, want);
            let mut github = BTreeMap::new();
            github.insert("sandbox".into(), label.clone());
            let report = WorkersReport {
                rows: Some(Vec::new()),
                worker_count: Some(0),
                max_concurrent: 3,
                seats: vec![("seat-b".into(), Some(0))],
                projects: vec![("sandbox".into(), Some(0), 3, false)],
                orchestrator_count: Some(0),
                grants: GrantReservations::default(),
                placement: None,
                github,
                dispatch_health: DispatchHealth::default(),
            };
            let text = render_text(&report);
            assert!(
                text.contains(&format!("sandbox 0 open, ceiling 3, github: {want}")),
                "{text}"
            );
            let value: serde_json::Value =
                serde_json::from_str(&render_json(&report, &halt)).unwrap();
            assert_eq!(value["projects"][0]["github"], want);
        }
        let report = WorkersReport {
            rows: Some(Vec::new()),
            worker_count: Some(0),
            max_concurrent: 3,
            seats: vec![("seat-b".into(), Some(0))],
            projects: vec![("sandbox".into(), Some(0), 3, false)],
            orchestrator_count: Some(0),
            grants: GrantReservations::default(),
            placement: None,
            github: BTreeMap::new(),
            dispatch_health: DispatchHealth::default(),
        };
        let text = render_text(&report);
        assert!(text.contains("sandbox 0 open, ceiling 3"), "{text}");
        assert!(!text.contains("github:"), "{text}");
        let value: serde_json::Value = serde_json::from_str(&render_json(&report, &halt)).unwrap();
        assert!(value["projects"][0].get("github").is_none());
    }

    // --- single-fold history reuse (card 20261206-b-8586fa) ---------------

    fn three_project_config(alpha: &Path, bravo: &Path, charlie: &Path) -> Config {
        let toml = format!(
            "[accounts.seat-b]\n\
             kind = \"codex\"\n\
             short = \"sb\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:b\"\n\n\
             [projects.alpha]\n\
             path = {alpha:?}\n\n\
             [projects.alpha.chains]\n\
             builder = [\"seat-b\"]\n\n\
             [projects.bravo]\n\
             path = \"{bravo}\"\n\n\
             [projects.bravo.chains]\n\
             builder = [\"seat-b\"]\n\n\
             [projects.charlie]\n\
             path = {charlie:?}\n\n\
             [projects.charlie.chains]\n\
             builder = [\"seat-b\"]\n\n\
             [roles.builder]\n\
             write_scope = \"declared\"\n\
             effort = \"high\"\n\
             on_exhausted = \"degrade_once\"\n\
             skills = []\n\n\
             [roles.builder.models]\n\
             codex = \"gpt-test\"\n",
            alpha = alpha.display(),
            bravo = bravo.display(),
            charlie = charlie.display(),
        );
        load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    fn seed_multi_project_fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tempfile::TempDir,
        Config,
        Vec<LiveAgent>,
    ) {
        let alpha = tempfile::tempdir().unwrap();
        let bravo = fixture_repo();
        let charlie = tempfile::tempdir().unwrap();

        // alpha: 1 settled unrecorded done task (idle pane -> auto-reconciles)
        // plus 20 historical recorded tasks.
        let alpha_task = "20261207-builder-a00001";
        let alpha_dir = alpha.path().join(".multiverse/tasks").join(alpha_task);
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::write(alpha_dir.join("status"), "done\n").unwrap();
        std::fs::write(alpha_dir.join("result.md"), "# Result\ndone.\n").unwrap();
        let mut alpha_log = String::new();
        for n in 0..20 {
            let id = format!("20261101-builder-a1{n:04}");
            alpha_log.push_str(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={id}\tproject=alpha\trole=builder\taccount=seat-b\tagent=alpha-hist-{n}\n\
                 2026-11-01T00:01:00+00:00\tevent=result\ttask={id}\tstatus=done\tstate=done\trevisions=0\n"
            ));
        }
        alpha_log.push_str(&format!(
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={alpha_task}\tproject=alpha\trole=builder\taccount=seat-b\tagent=alpha-buil-sb\n\
             2020-01-01T00:00:01+00:00\tevent=started\ttask={alpha_task}\tpane=w1:p1\n"
        ));
        std::fs::write(alpha.path().join(".multiverse/routing.log"), alpha_log).unwrap();

        // bravo: 1 live working task with a pinned lane branch commit so
        // `--json` populates `last_activity`, plus 20 historical recorded tasks.
        let bravo_task = "20261207-builder-b00001";
        let bravo_branch = format!("multiverse/{bravo_task}");
        fixture_git(bravo.path(), &["checkout", "-q", "-b", &bravo_branch], None);
        fixture_git(
            bravo.path(),
            &["commit", "-q", "--allow-empty", "-m", "lane work"],
            Some("2026-01-02T03:04:05-05:00"),
        );
        fixture_git(bravo.path(), &["checkout", "-q", "main"], None);
        std::fs::create_dir_all(bravo.path().join(".multiverse")).unwrap();
        let mut bravo_log = String::new();
        for n in 0..20 {
            let id = format!("20261101-builder-b1{n:04}");
            bravo_log.push_str(&format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={id}\tproject=bravo\trole=builder\taccount=seat-b\tagent=bravo-hist-{n}\n\
                 2026-11-01T00:01:00+00:00\tevent=result\ttask={id}\tstatus=done\tstate=done\trevisions=0\n"
            ));
        }
        bravo_log.push_str(&format!(
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={bravo_task}\tproject=bravo\trole=builder\taccount=seat-b\tagent=bravo-buil-sb\tbranch={bravo_branch}\n\
             2020-01-01T00:00:01+00:00\tevent=started\ttask={bravo_task}\tpane=w1:p2\n"
        ));
        std::fs::write(bravo.path().join(".multiverse/routing.log"), bravo_log).unwrap();

        // charlie: 1 unrecorded done task whose pane is still `working`, so
        // auto-reconcile leaves it unrecorded and plain text notes it.
        let charlie_task = "20261207-builder-c00001";
        let charlie_dir = charlie.path().join(".multiverse/tasks").join(charlie_task);
        std::fs::create_dir_all(&charlie_dir).unwrap();
        std::fs::write(charlie_dir.join("status"), "done\n").unwrap();
        std::fs::write(charlie_dir.join("result.md"), "# Result\ndone.\n").unwrap();
        std::fs::write(
            charlie.path().join(".multiverse/routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={charlie_task}\tproject=charlie\trole=builder\taccount=seat-b\tagent=charlie-buil-sb\n\
                 2020-01-01T00:00:01+00:00\tevent=started\ttask={charlie_task}\tpane=w1:p3\n"
            ),
        )
        .unwrap();

        let config = three_project_config(alpha.path(), bravo.path(), charlie.path());
        let agents = vec![
            LiveAgent {
                name: "alpha-buil-sb".into(),
                status: "idle".into(),
                pane: "w1:p1".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "bravo-buil-sb".into(),
                status: "working".into(),
                pane: "w1:p2".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "charlie-buil-sb".into(),
                status: "working".into(),
                pane: "w1:p3".into(),
                ..Default::default()
            },
        ];
        (alpha, bravo, charlie, config, agents)
    }

    fn run_counted(
        config: &Config,
        agents: Option<&[LiveAgent]>,
        read_only: bool,
        json: bool,
    ) -> (String, BTreeMap<PathBuf, usize>) {
        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let mut counts: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let output = render_output_with_loader(
            WorkersOutputRequest {
                config,
                agents,
                stalled: &HashSet::new(),
                pane_texts: &HashMap::new(),
                grants: GrantReservations::default(),
                halt_state: &halt,
                state_dir: None,
                read_only,
                json,
                ascii: false,
            },
            &mut |root| {
                *counts.entry(root.to_path_buf()).or_default() += 1;
                load_history(root)
            },
        );
        (output, counts)
    }

    fn assert_one_fold_per_project(
        counts: &BTreeMap<PathBuf, usize>,
        roots: [&Path; 3],
        label: &str,
    ) {
        assert_eq!(counts.len(), roots.len(), "{label}: {counts:?}");
        for root in roots {
            assert_eq!(
                counts.get(root).copied(),
                Some(1),
                "{label}: expected 1 history fold for {}, got {:?}",
                root.display(),
                counts
            );
        }
    }

    /// Card `20261206-b-8586fa`: `workers` must fold each project's task
    /// history exactly once per invocation across auto-reconcile, report
    /// construction (including the fleet-cap count), and the plain-text
    /// unrecorded-outcomes note, while keeping plain-text and `--json`
    /// (including `last_activity`) output byte-identical to a fresh read.
    #[test]
    fn workers_folds_each_project_once_across_reconcile_report_and_unrecorded_note() {
        // 1. Read-only text & json, then auto-reconcile text + byte-identical
        //    comparison against a fresh post-reconcile read.
        let (alpha, bravo, charlie, config, agents) = seed_multi_project_fixture();
        let roots = [alpha.path(), bravo.path(), charlie.path()];

        let (ro_text, ro_text_counts) = run_counted(&config, Some(&agents), true, false);
        assert_one_fold_per_project(&ro_text_counts, roots, "read-only text");
        assert!(
            ro_text.contains("2 unrecorded outcome(s), needs --reconcile"),
            "{ro_text}"
        );
        // Card 1f61a3: alpha is settled, so it holds no capacity slot before or after reconcile.
        assert!(ro_text.contains("workers 2/3"), "{ro_text}");

        let (ro_json, ro_json_counts) = run_counted(&config, Some(&agents), true, true);
        assert_one_fold_per_project(&ro_json_counts, roots, "read-only json");
        let parsed_ro: serde_json::Value = serde_json::from_str(&ro_json).unwrap();
        assert_eq!(parsed_ro["worker_count"], 2);
        let bravo_row = parsed_ro["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["project"] == "bravo")
            .unwrap();
        assert_eq!(bravo_row["last_activity"], "2026-01-02T08:04:05+00:00");

        let (reconciled_text, rec_text_counts) = run_counted(&config, Some(&agents), false, false);
        assert_one_fold_per_project(&rec_text_counts, roots, "auto-reconcile text");
        let alpha_log =
            std::fs::read_to_string(alpha.path().join(".multiverse/routing.log")).unwrap();
        assert!(
            alpha_log.contains("event=result\ttask=20261207-builder-a00001"),
            "alpha's settled task must be auto-reconciled: {alpha_log}"
        );
        assert!(
            reconciled_text.contains("1 unrecorded outcome(s), needs --reconcile"),
            "only charlie remains unrecorded: {reconciled_text}"
        );
        assert!(reconciled_text.contains("workers 2/3"), "{reconciled_text}");

        // Byte-identical to a fresh post-reconcile read from disk.
        let (fresh_post_text, fresh_counts) = run_counted(&config, Some(&agents), true, false);
        assert_one_fold_per_project(&fresh_counts, roots, "post-reconcile fresh text");
        assert_eq!(reconciled_text, fresh_post_text);

        // 2. Auto-reconcile `--json` on a fresh fixture: 1 fold per project,
        //    byte-identical to a fresh post-reconcile `--json` read, with
        //    `last_activity` preserved.
        let (alpha2, bravo2, charlie2, config2, agents2) = seed_multi_project_fixture();
        let roots2 = [alpha2.path(), bravo2.path(), charlie2.path()];
        let (reconciled_json, rec_json_counts) = run_counted(&config2, Some(&agents2), false, true);
        assert_one_fold_per_project(&rec_json_counts, roots2, "auto-reconcile json");
        let (fresh_post_json, fresh_json_counts) =
            run_counted(&config2, Some(&agents2), true, true);
        assert_one_fold_per_project(&fresh_json_counts, roots2, "post-reconcile fresh json");
        assert_eq!(reconciled_json, fresh_post_json);
        let parsed_rec: serde_json::Value = serde_json::from_str(&reconciled_json).unwrap();
        assert_eq!(parsed_rec["worker_count"], 2);
        let alpha_row = parsed_rec["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["project"] == "alpha")
            .unwrap();
        assert_eq!(alpha_row["outcome"], "done");
        let bravo_row2 = parsed_rec["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["project"] == "bravo")
            .unwrap();
        assert_eq!(bravo_row2["last_activity"], "2026-01-02T08:04:05+00:00");
    }

    /// Proves that none of auto-reconcile, report construction, the fleet-cap
    /// count, or the plain-text unrecorded note bypasses the single history
    /// loader to call `mv_state::tasks::sweep_tasks` directly.
    #[test]
    fn workers_never_bypasses_injected_history_loader_in_any_stage() {
        let alpha = tempfile::tempdir().unwrap();
        let bravo = tempfile::tempdir().unwrap();
        let charlie = tempfile::tempdir().unwrap();

        // No `routing.log` on disk for any project — only alpha's status and
        // result files exist so `reconcile_project_with_tasks` can verify and
        // record alpha's injected task.
        let alpha_task = "20261207-builder-d00001";
        let alpha_dir = alpha.path().join(".multiverse/tasks").join(alpha_task);
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::write(alpha_dir.join("status"), "done\n").unwrap();
        std::fs::write(alpha_dir.join("result.md"), "# Result\nok.\n").unwrap();

        let config = three_project_config(alpha.path(), bravo.path(), charlie.path());
        let agents = [
            LiveAgent {
                name: "alpha-buil-sb".into(),
                status: "idle".into(),
                pane: "w1:p1".into(),
                ..Default::default()
            },
            LiveAgent {
                name: "bravo-buil-sb".into(),
                status: "working".into(),
                pane: "w1:p2".into(),
                ..Default::default()
            },
        ];

        let alpha_root = alpha.path().to_path_buf();
        let bravo_root = bravo.path().to_path_buf();
        let now = mv_core::time::now_utc();
        let old = mv_core::time::parse_flexible("2020-01-01T00:00:00+00:00").unwrap();

        let halt = mv_state::halt::HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let mut counts: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let output = render_output_with_loader(
            WorkersOutputRequest {
                config: &config,
                agents: Some(&agents),
                stalled: &HashSet::new(),
                pane_texts: &HashMap::new(),
                grants: GrantReservations::default(),
                halt_state: &halt,
                state_dir: None,
                read_only: false,
                json: false,
                ascii: false,
            },
            &mut |root| {
                *counts.entry(root.to_path_buf()).or_default() += 1;
                let tasks = if root == alpha_root {
                    vec![mv_state::tasks::SweepTask {
                        task_id: alpha_task.into(),
                        branch: String::new(),
                        role: "builder".into(),
                        pane: Some("w1:p1".into()),
                        file_status: Some(mv_state::tasks::TaskStatus::Done),
                        unrecognized_status: None,
                        recorded: false,
                        agent: Some("alpha-buil-sb".into()),
                        account: Some("seat-b".into()),
                        launch_id: None,
                        dispatched_at: Some(old),
                        started_at: Some(old),
                        dispatch_ordinal: 1,
                        status: None,
                        outcome_state: None,
                        outcome_ordinal: None,
                        revisions: 0,
                        brief_held: false,
                        pane_reused: false,
                    }]
                } else if root == bravo_root {
                    vec![
                        // Live working task with an unrecorded status file.
                        mv_state::tasks::SweepTask {
                            task_id: "20261207-builder-e00001".into(),
                            branch: String::new(),
                            role: "builder".into(),
                            pane: Some("w1:p2".into()),
                            file_status: Some(mv_state::tasks::TaskStatus::Done),
                            unrecognized_status: None,
                            recorded: false,
                            agent: Some("bravo-buil-sb".into()),
                            account: Some("seat-b".into()),
                            launch_id: None,
                            dispatched_at: Some(old),
                            started_at: Some(old),
                            dispatch_ordinal: 1,
                            status: None,
                            outcome_state: None,
                            outcome_ordinal: None,
                            revisions: 0,
                            brief_held: false,
                            pane_reused: false,
                        },
                        // Unlisted startup-grace task: only counted in
                        // `workers 2/3` when `fleet_worker_count_from_tagged`
                        // consumes the injected snapshot rather than empty disk.
                        mv_state::tasks::SweepTask {
                            task_id: "20261207-builder-e00002".into(),
                            branch: String::new(),
                            role: "builder".into(),
                            pane: None,
                            file_status: None,
                            unrecognized_status: None,
                            recorded: false,
                            agent: Some("bravo-buil-sb-2".into()),
                            account: Some("seat-b".into()),
                            launch_id: None,
                            dispatched_at: Some(now),
                            started_at: None,
                            dispatch_ordinal: 2,
                            status: None,
                            outcome_state: None,
                            outcome_ordinal: None,
                            revisions: 0,
                            brief_held: false,
                            pane_reused: false,
                        },
                    ]
                } else {
                    Vec::new()
                };
                HistoryFold {
                    tasks,
                    ..Default::default()
                }
            },
        );

        assert_one_fold_per_project(
            &counts,
            [alpha.path(), bravo.path(), charlie.path()],
            "no-bypass injected run",
        );
        // 1. Auto-reconcile used the injected task and wrote alpha's result.
        let alpha_log =
            std::fs::read_to_string(alpha.path().join(".multiverse/routing.log")).unwrap();
        assert!(
            alpha_log.contains("event=result\ttask=20261207-builder-d00001"),
            "auto-reconcile must act on the injected snapshot: {alpha_log}"
        );
        // 2. Report used the post-reconcile in-place snapshot.
        let alpha_line = output
            .lines()
            .find(|line| line.contains(alpha_task))
            .unwrap_or_else(|| panic!("missing alpha row: {output}"));
        assert_eq!(
            alpha_line.split_whitespace().nth(5),
            Some("done"),
            "{output}"
        );
        let bravo_line = output
            .lines()
            .find(|line| line.contains("20261207-builder-e00001"))
            .unwrap_or_else(|| panic!("missing bravo row: {output}"));
        assert_eq!(
            bravo_line.split_whitespace().nth(5),
            Some("done-unrecorded"),
            "{output}"
        );
        // 3. Fleet cap used the injected snapshot (bravo live + bravo grace = 2;
        //    alpha was reconciled in place so it does not count).
        assert!(output.contains("workers 2/3"), "{output}");
        // 4. Plain-text unrecorded note used the injected snapshot (only bravo).
        assert!(
            output.contains("1 unrecorded outcome(s), needs --reconcile"),
            "{output}"
        );
    }

    // --- dispatch health (task 20261225-builder-ebcfb7) -------------------

    /// One routing-log line stamped `hours` before now.
    fn health_line(hours: i64, rest: &str) -> String {
        let when = mv_core::time::format_seconds_utc(
            mv_core::time::now_utc() - time::Duration::hours(hours),
        );
        format!("{when}\t{rest}\n")
    }

    fn health_dispatch(hours: i64, task: &str, seat: &str) -> String {
        health_line(
            hours,
            &format!("event=dispatch\ttask={task}\tproject=p\trole=builder\taccount={seat}\tagent=p-buil-x"),
        )
    }

    fn health_result(hours: i64, task: &str, status: &str, state: &str) -> String {
        health_line(
            hours,
            &format!("event=result\ttask={task}\tstatus={status}\tstate={state}\trevisions=0"),
        )
    }

    fn write_routing_log(root: &Path, lines: &[String]) {
        mv_core::test_support::private_dir_all(root.join(".multiverse")).unwrap();
        std::fs::write(root.join(".multiverse/routing.log"), lines.concat()).unwrap();
    }

    /// `alpha`: one failed grok start and its `-2` retry; a claude lane
    /// that failed in the window but was dispatched before it; a lane-setup
    /// failure and a plain failure, neither a failed start; an all-digit
    /// digest, not a retry; and a failure and retry older than the window.
    /// `bravo`: one failed grok start later superseded, plus a `-3` retry.
    fn seed_health_logs(alpha: &Path, bravo: &Path) {
        write_routing_log(
            alpha,
            &[
                health_dispatch(50, "20261223-builder-0ld001", "grok"),
                health_dispatch(49, "20261223-builder-aa0001", "grok"),
                health_result(49, "20261223-builder-aa0001", "failed", "failed-to-start"),
                health_dispatch(48, "20261223-builder-aa0001-2", "grok"),
                health_dispatch(25, "20261224-builder-aa0002", "claude"),
                health_result(23, "20261224-builder-aa0002", "failed", "failed-to-start"),
                health_dispatch(5, "20261225-builder-aa0003", "grok"),
                health_result(5, "20261225-builder-aa0003", "failed", "failed-to-start"),
                health_dispatch(4, "20261225-builder-aa0003-2", "grok"),
                health_result(3, "20261225-builder-aa0003-2", "done", "done"),
                health_dispatch(3, "20261225-builder-aa0004", "claude"),
                health_result(3, "20261225-builder-aa0004", "failed", "lane-setup-failed"),
                health_dispatch(2, "20261225-builder-123456", "claude"),
                health_result(1, "20261225-builder-123456", "failed", "failed"),
            ],
        );
        write_routing_log(
            bravo,
            &[
                health_dispatch(6, "20261225-builder-bb0001", "grok"),
                health_result(6, "20261225-builder-bb0001", "failed", "failed-to-start"),
                health_line(
                    5,
                    "event=supersede\ttask=20261225-builder-bb0001\tstatus=done\tstate=superseded-merged\trevisions=0",
                ),
                health_dispatch(2, "20261225-scout-bb0002-3", "claude"),
            ],
        );
    }

    #[test]
    fn dispatch_health_counts_the_last_day_across_the_fleet_by_seat() {
        let alpha = mv_core::test_support::private_tempdir();
        let bravo = mv_core::test_support::private_tempdir();
        let charlie = mv_core::test_support::private_tempdir();
        seed_health_logs(alpha.path(), bravo.path());
        let config = three_project_config(alpha.path(), bravo.path(), charlie.path());

        let (text, _) = run_counted(&config, Some(&[]), true, false);
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("dispatch health"))
            .collect();
        assert_eq!(
            lines,
            ["dispatch health (last 24 h): failed to start 3 (claude 1, grok 2); retries 2 (claude 1, grok 1)"],
            "{text}"
        );

        let (json, _) = run_counted(&config, Some(&[]), true, true);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["dispatch_health"],
            serde_json::json!({
                "failed_to_start": 3,
                "retries": 2,
                "seats": [
                    {"failed_to_start": 1, "name": "claude", "retries": 1},
                    {"failed_to_start": 2, "name": "grok", "retries": 1},
                ],
                "unreadable_logs": 0,
                "window_hours": 24,
            }),
            "{json}"
        );
        // Additive: every key the schema had before is still there.
        for key in [
            "grants",
            "halted",
            "max_concurrent",
            "nexus_sessions",
            "projects",
            "seats",
            "worker_count",
            "workers",
        ] {
            assert!(value.get(key).is_some(), "{key}: {json}");
        }

        // The counts come from the logs, so an unreachable Herdr keeps them.
        let (unreachable, _) = run_counted(&config, None, true, false);
        assert!(unreachable.contains(lines[0]), "{unreachable}");
    }

    #[test]
    fn dispatch_health_is_silent_without_recent_dispatches_and_zero_with_clean_ones() {
        let alpha = mv_core::test_support::private_tempdir();
        let bravo = mv_core::test_support::private_tempdir();
        let charlie = mv_core::test_support::private_tempdir();
        let config = three_project_config(alpha.path(), bravo.path(), charlie.path());

        write_routing_log(
            alpha.path(),
            &[
                health_dispatch(30, "20261224-builder-dd0001", "grok"),
                health_result(30, "20261224-builder-dd0001", "failed", "failed-to-start"),
            ],
        );
        let (quiet, _) = run_counted(&config, Some(&[]), true, false);
        assert!(!quiet.contains("dispatch health"), "{quiet}");
        let (json, _) = run_counted(&config, Some(&[]), true, true);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["dispatch_health"]["failed_to_start"], 0, "{json}");
        assert_eq!(
            value["dispatch_health"]["seats"],
            serde_json::json!([]),
            "{json}"
        );

        write_routing_log(
            bravo.path(),
            &[health_dispatch(1, "20261225-builder-dd0002", "grok")],
        );
        let (clean, _) = run_counted(&config, Some(&[]), true, false);
        assert!(
            clean
                .lines()
                .any(|line| line == "dispatch health (last 24 h): failed to start 0; retries 0"),
            "{clean}"
        );
    }

    #[test]
    fn dispatch_health_names_an_unreadable_log_and_an_unattributed_failure() {
        let alpha = mv_core::test_support::private_tempdir();
        let bravo = mv_core::test_support::private_tempdir();
        let charlie = mv_core::test_support::private_tempdir();
        // A directory where the log should be: present, but not readable.
        mv_core::test_support::private_dir_all(alpha.path().join(".multiverse/routing.log"))
            .unwrap();
        write_routing_log(
            bravo.path(),
            &[health_result(
                1,
                "20261225-builder-ee0001",
                "failed",
                "failed-to-start",
            )],
        );
        let config = three_project_config(alpha.path(), bravo.path(), charlie.path());
        let (text, _) = run_counted(&config, Some(&[]), true, false);
        assert!(
            text.contains("failed to start 1 (unknown 1); retries 0; 1 project log(s) unreadable"),
            "{text}"
        );
    }

    #[test]
    fn retry_ids_are_numbered_two_to_ninety_nine_after_a_digest() {
        for id in [
            "20261225-builder-ebcfb7-2",
            "20261225-builder-123456-10",
            "20261225-council-cl-1bee5f-99",
        ] {
            assert!(is_retry_id(id), "{id}");
        }
        for id in [
            "20261225-builder-ebcfb7",
            "20261225-builder-123456",
            "20261225-builder-ebcfb7-0",
            "20261225-builder-ebcfb7-1",
            "20261225-builder-ebcfb7-02",
            "20261225-builder-ebcfb7-100",
            "20261225-council-1bee5f-cl",
            "plain",
        ] {
            assert!(!is_retry_id(id), "{id}");
        }
    }

    /// Same `demo` / `demo-nexu-cx` fixture as the board and check
    /// surface tests for card `20261207-b-245feb` item (a).
    #[test]
    fn dormant_label_marks_demo_the_same_way_as_board_and_check() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".multiverse")).unwrap();
        let config = load_config_str(
            &format!(
                "\
[accounts.seat]
kind = \"codex\"
short = \"cx\"
config_dir_var = \"CODEX_HOME\"
config_dir = \"/tmp\"
pool = \"codex:t\"
interactive = true

[projects.demo]
path = {:?}
autostart = false
",
                root.path()
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let live = [LiveAgent {
            name: "demo-nexu-cx".into(),
            status: "idle".into(),
            ..Default::default()
        }];
        let live_text = render(&config, Some(&live));
        assert!(
            live_text
                .lines()
                .any(|line| { line == "projects: demo 0 open, ceiling 3" }),
            "live nexu pane must clear dormant:\n{live_text}"
        );
        assert!(!live_text.contains("dormant (manual start)"), "{live_text}");

        let idle_text = render(&config, Some(&[]));
        assert!(
            idle_text
                .lines()
                .any(|line| { line == "projects: demo 0 open, ceiling 3, dormant (manual start)" }),
            "no live pane must mark demo dormant:\n{idle_text}"
        );
    }
}
