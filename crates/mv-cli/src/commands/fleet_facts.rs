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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use mv_config::load::{Config, Project};
use mv_state::activity::{self, ActivityError, CloseRecord, MessageRecord, ProjectLog};

/// Marker that a cached activity fold could not be trusted — a damaged
/// `event=update`/`event=close` (owed-asks) or `event=message` (inbox).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DamagedFold;

/// Log-derived mail folds for one project, shared by the board frame cache
/// and [`owed_asks_from`]. `Err` on `closes` is today's `is_closed`
/// damage path: treat the ask as still owed.
#[derive(Debug, Clone)]
pub(super) struct ProjectMailFold {
    pub(super) inbox: Result<Vec<MessageRecord>, DamagedFold>,
    pub(super) closes: Result<Vec<CloseRecord>, DamagedFold>,
}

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

/// Shared cap snapshot over the board's already-fetched live agents.
pub(super) fn cap_counts(
    config: &Config,
    agents: &[LiveAgent],
    now: time::OffsetDateTime,
) -> HashMap<String, u32> {
    let agents: Vec<_> = agents
        .iter()
        .map(|agent| {
            serde_json::json!({
                "name": agent.name, "pane_id": agent.pane_id, "agent_status": agent.status,
            })
        })
        .collect();
    mv_engine::seatstate::cap_counts_from_payload(
        config,
        &serde_json::json!({"result": {"agents": agents}}),
        now,
    )
    .expect("constructed a valid agents array")
}

/// Informational session total for the status feed, never cap admission.
/// Includes idle/done panes matched by short before a numeric instance suffix,
/// like `mv_engine::seatstate::open_count_from_payload`. Board cap counts
/// use [`cap_counts`] instead.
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
    let mut live_statuses = HashMap::new();
    let mut working = HashMap::new();
    for agent in agents {
        if !agent.name.is_empty() {
            live_statuses.insert(agent.name.clone(), agent.status.clone());
            if agent.status == "working" {
                working.insert(agent.name.clone(), agent.status.clone());
            }
        }
        // Pane-only history rows look this map up by `task.pane` when
        // `task.agent` is None (`dispatch::live_status_for_task`).
        if !agent.pane_id.is_empty() {
            live_statuses.insert(agent.pane_id.clone(), agent.status.clone());
            if agent.status == "working" {
                working.insert(agent.pane_id.clone(), agent.status.clone());
            }
        }
    }
    WorkerCounts {
        live: super::dispatch::fleet_open_counts(config, "", Some(&live_statuses)).0,
        working: super::dispatch::fleet_working_count(config, &working),
    }
}

/// Whether `agent_name` is a live Nexus pane for `project`.
///
/// Shared by board ([`cycling_and_parked`]), workers, and check so the
/// dormant/parked label cannot disagree (card `20261207-b-245feb` item
/// (a)). Union of the signals those surfaces were already right to trust:
///
/// - the agent name equals the project name (a project's own session
///   identity; workers' `is_nexus_session_name` uses the same first check)
/// - the current (`nexu`) or Python-era (`orch`) Nexus agent name on the
///   project's configured Nexus seat ([`Config::nexus_account`]: its
///   `seat` pin, else the interactive account)
///
/// History readers accept the retired `orch` slot; new launches write
/// `nexu`. A pane named for some other account is not this project's
/// Nexus. Routing-log role is not a live-pane signal: `multiverse start`
/// occupies a workspace without a dispatch row, and a Nexus-role history
/// row can outlive its pane.
pub(super) fn is_live_nexus_name(config: &Config, project: &Project, agent_name: &str) -> bool {
    if agent_name == project.name {
        return true;
    }
    let Some(seat) = config.nexus_account(&project.name) else {
        return false;
    };
    let short = project.short.as_deref().unwrap_or("");
    [
        mv_engine::fleet_start::nexus_agent_name(&project.name, &seat.short, short),
        mv_engine::fleet_start::nexus_legacy_agent_name(&project.name, &seat.short, short),
    ]
    .into_iter()
    .flatten()
    .any(|nexus| nexus == agent_name)
}

/// `cli.cmd_board`'s cycling/parked sets: a project is cycling only when
/// Herdr answered and [`is_live_nexus_name`] matches a live pane. Parked
/// when that pane's `agent_status` is `blocked`.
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
        let Some(agent) = agents
            .iter()
            .find(|agent| is_live_nexus_name(config, project, &agent.name))
        else {
            continue;
        };
        cycling.push(project);
        if agent.status == "blocked" {
            parked.insert(project.name.clone());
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

/// [`mail_state`] against already-folded inbox bytes and high-water, so the
/// board does not re-read `routing.log`. The cursor file is still read;
/// it is not log-derived. A damaged inbox fold is unread 0, matching
/// `inbox_messages().unwrap_or_default()`.
pub(super) fn mail_state_from(root: &Path, inbox: &[MessageRecord], high_water: u64) -> MailState {
    match read_cursor_number(&root.join(".multiverse")) {
        Err(_) => MailState::Unreadable,
        Ok(cursor) if cursor > high_water => MailState::CursorAhead { cursor, high_water },
        Ok(cursor) => MailState::Unread(inbox.iter().filter(|m| m.seq > cursor).count() as u32),
    }
}

fn read_cursor_number(state_dir: &Path) -> Result<u64, ActivityError> {
    let path = state_dir.join("activity.cursor");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(ActivityError::from(error)),
    };
    text.trim()
        .parse()
        .map_err(|_| ActivityError::CursorCorrupt)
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

/// [`owed_asks`] from cached inbox/closes folds. A damaged `closes` fold
/// is still-owed (`is_closed(..).unwrap_or(false)`). A damaged `inbox`
/// fold skips that project, matching `if let Ok(messages) = log.inbox_messages()`.
pub(super) fn owed_asks_from(
    config: &Config,
    view: &[Project],
    folds: &HashMap<String, ProjectMailFold>,
) -> Vec<OwedAsk> {
    let view_names: HashSet<String> = view.iter().map(|p| p.name.clone()).collect();
    let canonical = |name: &str| -> String {
        config
            .canonical_project_name(name)
            .unwrap_or(name)
            .to_string()
    };
    let mut replied: HashSet<(String, String, u64)> = HashSet::new();
    for (name, fold) in folds {
        let Ok(messages) = &fold.inbox else {
            continue;
        };
        for message in messages {
            if let Some(re_seq) = message.reply_to {
                replied.insert((canonical(&message.from_project), name.clone(), re_seq));
            }
        }
    }
    let mut owed = Vec::new();
    for (name, fold) in folds {
        if !view_names.contains(name) {
            continue;
        }
        let Ok(messages) = &fold.inbox else {
            continue;
        };
        for message in messages {
            if !message.ask {
                continue;
            }
            let closed = match &fold.closes {
                Err(_) => false,
                Ok(closes) => closes.iter().any(|close| close.reply_to == message.seq),
            };
            if closed {
                continue;
            }
            let from_canonical = canonical(&message.from_project);
            if replied.contains(&(name.clone(), from_canonical.clone(), message.seq)) {
                continue;
            }
            owed.push(OwedAsk {
                project: name.clone(),
                from_project: from_canonical,
                seq: message.seq,
                when: message.when.clone(),
            });
        }
    }
    owed.sort_by(|a, b| a.when.cmp(&b.when));
    owed
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_config::load::load_config_str;
    use std::path::Path;

    /// Same fixture the workers and check surface tests use: `demo` with
    /// `autostart = false`, interactive seat `cx`, live name `demo-nexu-cx`.
    const SURFACE_TOML: &str = "\
[accounts.seat]
kind = \"codex\"
short = \"cx\"
config_dir_var = \"CODEX_HOME\"
config_dir = \"/tmp\"
pool = \"codex:t\"
interactive = true

[projects.demo]
path = \"/tmp\"
autostart = false
";

    fn surface_config() -> Config {
        load_config_str(SURFACE_TOML, Path::new("config.toml")).unwrap()
    }

    fn live(name: &str, status: &str) -> LiveAgent {
        LiveAgent {
            pane_id: "w1:p1".into(),
            name: name.into(),
            status: status.into(),
        }
    }

    fn signal_config() -> Config {
        load_config_str(
            "\
[accounts.home]
kind = \"codex\"
short = \"cx\"
config_dir_var = \"CODEX_HOME\"
config_dir = \"/tmp\"
pool = \"codex:home\"
interactive = true

[accounts.other]
kind = \"codex\"
short = \"ot\"
config_dir_var = \"CODEX_HOME\"
config_dir = \"/tmp\"
pool = \"codex:other\"

[projects.demo]
path = \"/tmp/demo\"
autostart = false

[projects.shorted]
path = \"/tmp/shorted\"
short = \"dm\"
autostart = false

[projects.pinned]
path = \"/tmp/pinned\"
seat = \"other\"
autostart = false
",
            Path::new("config.toml"),
        )
        .unwrap()
    }

    #[test]
    fn is_live_nexus_name_table_covers_each_signal() {
        let config = signal_config();
        assert_eq!(
            mv_engine::fleet_start::nexus_agent_name("demo", "cx", "").unwrap(),
            "demo-nexu-cx"
        );
        assert_eq!(
            mv_engine::fleet_start::nexus_legacy_agent_name("demo", "cx", "").unwrap(),
            "demo-orch-cx"
        );
        assert_eq!(
            mv_engine::fleet_start::nexus_agent_name("shorted", "cx", "dm").unwrap(),
            "dm-nexu-cx"
        );
        assert_eq!(
            mv_engine::fleet_start::nexus_agent_name("pinned", "ot", "").unwrap(),
            "pinned-nexu-ot"
        );

        let cases = [
            ("demo", "demo-nexu-cx", true, "current nexu on home seat"),
            ("demo", "demo-orch-cx", true, "legacy orch on home seat"),
            ("demo", "demo", true, "agent name equals project name"),
            ("demo", "demo-scou-cx", false, "worker role on home seat"),
            (
                "demo",
                "demo-nexu-ot",
                false,
                "nexu on a non-home seat is not this project's Nexus",
            ),
            (
                "demo",
                "shorted",
                false,
                "another project's name is not this project's Nexus",
            ),
            (
                "shorted",
                "dm-nexu-cx",
                true,
                "current name uses the configured project short",
            ),
            (
                "shorted",
                "shorted-nexu-cx",
                false,
                "full project-name prefix is not the constructed name when short is set",
            ),
            (
                "shorted",
                "shorted",
                true,
                "project name still matches when short is set",
            ),
            (
                "pinned",
                "pinned-nexu-ot",
                true,
                "constructed name on the pinned Nexus seat",
            ),
            (
                "pinned",
                "pinned-nexu-cx",
                false,
                "interactive seat is not the Nexus account when a seat is pinned",
            ),
        ];
        for (project, agent, live, reason) in cases {
            assert_eq!(
                is_live_nexus_name(&config, &config.projects[project], agent),
                live,
                "{project} / {agent} ({reason})"
            );
        }
    }

    #[test]
    fn cycling_and_parked_marks_demo_the_same_way_as_workers_and_check() {
        let config = surface_config();
        let demo = config.projects["demo"].clone();
        let view = [demo];
        let nexu = live("demo-nexu-cx", "idle");
        let (cycling, parked) = cycling_and_parked(&config, &view, Some(&[nexu]));
        assert_eq!(cycling.len(), 1, "live nexu pane must put demo in cycling");
        assert_eq!(cycling[0].name, "demo");
        assert!(parked.is_empty());
        assert!(is_live_nexus_name(&config, &view[0], "demo-nexu-cx"));

        let (cycling, parked) = cycling_and_parked(&config, &view, Some(&[]));
        assert!(
            cycling.is_empty(),
            "no live pane must leave demo out of cycling"
        );
        assert!(parked.is_empty());
        assert!(!is_live_nexus_name(&config, &view[0], "demo-scou-cx"));

        let blocked = live("demo-nexu-cx", "blocked");
        let (cycling, parked) = cycling_and_parked(&config, &view, Some(&[blocked]));
        assert_eq!(cycling[0].name, "demo");
        assert!(parked.contains("demo"));
    }
}
