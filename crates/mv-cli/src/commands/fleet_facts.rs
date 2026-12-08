//! Writer-free fleet facts shared by `multiverse board`
//! ([`super::board_data::LiveSource`]) and `multiverse status --json`
//! ([`super::status`]): per-seat open counts, recognized-worker counts, the
//! live Nexus (cycling/parked) sets, unread mail, the last-cycle stamps,
//! and owed replies.
//!
//! Lifted out of `LiveSource` for card `20261204-b-b04f14` (status feed
//! slice 1, `docs/proposals/status-feed.md` §6 row 1). Every function here
//! returns raw facts — counts, stamps, names — and leaves wording, ages and
//! card layout to its caller, so the board keeps rendering exactly what it
//! rendered before the lift while `status` serializes the same facts.
//!
//! Nothing in this module writes: no reconcile, no marker stamp, no cursor
//! or `activity.lastseen` update (`activity::read_inbox` is never called),
//! no token cache, and no subprocess. Herdr is never called here either;
//! callers pass in the one `herdr agent list` reply they already fetched,
//! or `None` when it failed — which every helper below keeps distinct from
//! an empty fleet.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use mv_config::load::{Config, Project};
use mv_state::activity::{self, ActivityError, ProjectLog};

/// One agent from `herdr agent list`, reduced to the three fields every
/// reader in this crate uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LiveAgent {
    pub(super) pane_id: String,
    pub(super) name: String,
    pub(super) status: String,
}

/// A project's abbreviation for a merged board, derived the same way a
/// missing `short` reads as "nothing configured yet" everywhere else in
/// `board.py` / `cli.cmd_board`: `project.short or project.name`. An
/// unconfigured short must not invent a four-character slug — MAIL,
/// LAST CYCLE, and merged-view footers all print this label, and the
/// fuzz config has no `short` so Python shows the full project name.
pub(super) fn project_short(project: &Project) -> String {
    match &project.short {
        Some(short) if !short.is_empty() => short.clone(),
        _ => project.name.clone(),
    }
}

/// Every configured project, in `config.toml`'s own declaration order
/// rather than `config.projects`' alphabetical `BTreeMap` order — mirrors
/// `commands::backlog`'s own `projects_in_declaration_order` (card
/// `20261102-b-624f17`) and `commands::tasks`'s copy of the same fix: the
/// `--all` board used to list every project alphabetically instead of
/// matching Python's board, which iterates `config.projects` in file
/// order. `project_order` already guarantees every key in `projects`
/// appears exactly once (`mv_config::load::Config::project_order`'s own
/// doc comment), so the lookup below cannot miss.
pub(super) fn projects_in_declaration_order(config: &Config) -> Vec<Project> {
    config
        .project_order
        .iter()
        .filter_map(|name| config.projects.get(name).cloned())
        .collect()
}

/// Every configured project with a filled `path`, sorted by name.
pub(super) fn configured_projects(config: &Config) -> Vec<(&Project, PathBuf)> {
    let mut projects: Vec<&Project> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    projects
        .into_iter()
        .filter_map(|project| {
            let path = project.path.value()?.to_owned();
            Some((project, PathBuf::from(path)))
        })
        .collect()
}

/// Counts all open sessions attributed to `short` by name, including
/// idle/done ones — the same "ends with `-{short}`, before a numeric
/// dedup suffix" rule `mv_engine::seatstate::open_count_from_payload`
/// applies to a `serde_json::Value` payload, re-expressed here over
/// [`LiveAgent`] so board and status share one copy.
pub(super) fn seat_open_count(agents: &[LiveAgent], short: &str) -> u32 {
    let suffix = format!("-{short}");
    agents
        .iter()
        .filter(|agent| {
            let base = agent
                .name
                .rsplit_once('-')
                .filter(|(_, tail)| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
                .map_or(agent.name.as_str(), |(base, _)| base);
            agent.name.ends_with(&suffix) || base.ends_with(&suffix)
        })
        .count() as u32
}

/// Fleet workers holding capacity, excluding own queues, and how many
/// Herdr reports `working` — the SEATS card's `held` and
/// `working` counts, and `status`'s `fleet.workers`/`fleet.working`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WorkerCounts {
    pub(super) live: u32,
    pub(super) working: u32,
}

pub(super) fn worker_counts(config: &Config, agents: &[LiveAgent]) -> WorkerCounts {
    let live_statuses = agents
        .iter()
        .map(|agent| (agent.name.clone(), agent.status.clone()))
        .collect();
    let working: std::collections::HashMap<String, String> = agents
        .iter()
        .filter(|agent| agent.status == "working")
        .map(|agent| (agent.name.clone(), agent.status.clone()))
        .collect();
    WorkerCounts {
        live: super::dispatch::fleet_open_counts(config, "", Some(&live_statuses)).0,
        working: super::dispatch::fleet_working_count(config, &working),
    }
}

/// `cli.cmd_board`'s cycling/parked sets: a project is cycling only when
/// Herdr answered, the project has a Nexus seat ([`Config::nexus_account`]:
/// its `seat` pin, else the interactive account), and exactly one
/// orchestrator pane (`-orch-` / `-nexu-`) for that project is live on it.
/// Parked when that pane's `agent_status` is `blocked`.
pub(super) fn cycling_and_parked<'a>(
    config: &Config,
    view: &'a [Project],
    agents: Option<&[LiveAgent]>,
) -> (Vec<&'a Project>, HashSet<String>) {
    let mut cycling = Vec::new();
    let mut parked = HashSet::new();
    let Some(agents) = agents else {
        return (cycling, parked);
    };
    for project in view {
        let Some(seat) = config.nexus_account(&project.name) else {
            continue;
        };
        let short = project_short(project);
        let found = agents.iter().find(|agent| {
            let name = agent.name.as_str();
            let is_orch = name.contains("-orch-") || name.contains("-nexu-");
            is_orch
                && (name.starts_with(&format!("{short}-"))
                    || name.starts_with(&format!("{}-", project.name)))
                && name.ends_with(&format!("-{}", seat.short))
        });
        if let Some(agent) = found {
            cycling.push(project);
            if agent.status == "blocked" {
                parked.insert(project.name.clone());
            }
        }
    }
    (cycling, parked)
}

/// A project's unread-mail reading: its inbox past `activity.cursor`, or
/// why that cursor could not be trusted. Read through
/// [`activity::read_cursor`], never `read_inbox`, which writes
/// `activity.lastseen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MailState {
    Unread(u32),
    /// The stored cursor is past the log's high-water `seq` — the log was
    /// reset or replaced, not emptied.
    CursorAhead {
        cursor: u64,
        high_water: u64,
    },
    Unreadable,
}

pub(super) fn mail_state(project: &Project, root: &Path) -> MailState {
    let log = ProjectLog::open_with_aliases(project.name.clone(), &project.previous_names, root);
    match activity::read_cursor(&root.join(".multiverse"), &log) {
        Err(ActivityError::CursorAheadOfLog { cursor, high_water }) => {
            MailState::CursorAhead { cursor, high_water }
        }
        Err(_) => MailState::Unreadable,
        Ok(cursor) => MailState::Unread(
            log.inbox_messages()
                .unwrap_or_default()
                .iter()
                .filter(|m| m.seq > cursor)
                .count() as u32,
        ),
    }
}

/// When the project's Nexus last looked at its mail (`activity.lastseen`),
/// as stored.
pub(super) fn last_mail_look(root: &Path) -> Option<String> {
    activity::read_marker(&root.join(".multiverse")).map(|(_, when)| when)
}

/// The three legs of a Nexus cycle, as stored: the mail look
/// (`activity.lastseen`) and the reconcile/backlog stamps in
/// `.multiverse/orchestrator-pass`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CycleStamps {
    pub(super) mail: Option<String>,
    pub(super) reconcile: Option<String>,
    pub(super) backlog: Option<String>,
}

pub(super) fn cycle_stamps(root: &Path) -> CycleStamps {
    let (reconcile, backlog) = read_orchestrator_pass(&root.join(".multiverse"));
    CycleStamps {
        mail: last_mail_look(root),
        reconcile,
        backlog,
    }
}

pub(super) fn read_orchestrator_pass(state_dir: &Path) -> (Option<String>, Option<String>) {
    let text = std::fs::read_to_string(state_dir.join("orchestrator-pass")).ok();
    let Some(text) = text else {
        return (None, None);
    };
    let mut reconcile = None;
    let mut backlog = None;
    for field in text.split_whitespace() {
        if let Some((key, value)) = field.split_once('=') {
            if value.is_empty() {
                continue;
            }
            match key {
                "reconcile" => reconcile = Some(value.to_string()),
                "backlog" => backlog = Some(value.to_string()),
                _ => {}
            }
        }
    }
    (reconcile, backlog)
}

/// One open `--ask` a project in view has not answered yet: not closed,
/// and no reply from it back to the asker names this `seq`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwedAsk {
    /// The project that owes the reply (the ask's recipient).
    pub(super) project: String,
    /// The project that asked.
    pub(super) from_project: String,
    pub(super) seq: u64,
    /// The ask's own stamp, as stored.
    pub(super) when: String,
}

/// Every owed ask across `view`, oldest first. Replies are collected from
/// every configured project, not only `view`, since an answer lands in the
/// asker's log.
pub(super) fn owed_asks(config: &Config, view: &[Project]) -> Vec<OwedAsk> {
    let all_projects: Vec<(&Project, PathBuf)> = configured_projects(config);
    let view_names: HashSet<String> = view.iter().map(|p| p.name.clone()).collect();
    let canonical = |name: &str| -> String {
        config
            .canonical_project_name(name)
            .unwrap_or(name)
            .to_string()
    };
    let mut replied: HashSet<(String, String, u64)> = HashSet::new();
    for (project, root) in &all_projects {
        let log =
            ProjectLog::open_with_aliases(project.name.clone(), &project.previous_names, root);
        if let Ok(messages) = log.inbox_messages() {
            for message in messages {
                if let Some(re_seq) = message.reply_to {
                    replied.insert((
                        canonical(&message.from_project),
                        project.name.clone(),
                        re_seq,
                    ));
                }
            }
        }
    }
    let mut owed = Vec::new();
    for (project, root) in &all_projects {
        if !view_names.contains(&project.name) {
            continue;
        }
        let log =
            ProjectLog::open_with_aliases(project.name.clone(), &project.previous_names, root);
        let Ok(messages) = log.inbox_messages() else {
            continue;
        };
        for message in messages {
            if !message.ask {
                continue;
            }
            if activity::is_closed(&log, message.seq).unwrap_or(false) {
                continue;
            }
            let from_canonical = canonical(&message.from_project);
            if replied.contains(&(project.name.clone(), from_canonical.clone(), message.seq)) {
                continue;
            }
            owed.push(OwedAsk {
                project: project.name.clone(),
                from_project: from_canonical,
                seq: message.seq,
                when: message.when.clone(),
            });
        }
    }
    owed.sort_by(|a, b| a.when.cmp(&b.when));
    owed
}
