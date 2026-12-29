//! `multiverse pickers`: one list of panes that currently show an open
//! picker (AskUserQuestion / menu footer, or Herdr `blocked`). Selecting
//! a row focuses that pane. Never types into the target pane, never
//! dismisses or answers the picker.
//!
//! One `herdr agent list`, then one `pane read --source visible` per live
//! agent. A pane is listed when its status is `blocked` **or** its tail
//! matches [`mv_engine::runner::pane_has_open_menu`] /
//! [`super::sweep::parse_orchestrator_picker`] (the `done`+menu case).
//! `--focus N` / `--focus PANE` runs [`mv_engine::mv_herdr::argv::agent_focus`]
//! only. `--watch` is not implemented yet.
//!
//! `--decisions` lists the other thing that waits on a person: every
//! `asked` backlog card of every configured project, oldest first. It only
//! lists them. What it knows about answers is here for [`super::web`] too,
//! the one place that takes them: an answer given there waits on the card,
//! with an unverified pointer to it in the hub's own inbox, until the hub's
//! claimed session (`mv_state::nexus_claim`) passes it on. The card stays
//! `asked` until its Nexus closes it.
//!
//! [`agent_caller`] stops accidents: an agent that starts the page without
//! thinking. It is not a security boundary. Any program running as this user
//! can hide where it runs, so a recorded answer does not prove that a person
//! gave it.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_config::load::{Config, Project};
use mv_engine::mv_herdr::listing::{parse_herdr_listing, HerdrListing, NeedsCwd};
use mv_engine::runner::pane_has_open_menu;
use mv_state::activity::{self, ProjectLog, SendOutcome, HUB_PROJECT_NAME};
use mv_state::backlog::{self, Annotation, BacklogItem};

use super::board_data::herdr_binary;
use super::sweep::parse_orchestrator_picker;
use super::{project_for_path, run_herdr};
use crate::exit::Failure;

const QUESTION_MAX_CHARS: usize = 72;

/// What the hub's prompt has it put in front of an answer from the local
/// page. Never the marker for a human's own words, `HUMAN (verbatim, via hub)`.
const RELAY_MARKER: &str = "ANSWERED ON THE LOCAL PAGE";

/// Where a project keeps its dispatched lanes' worktrees.
const LANES_DIR: &str = ".multiverse/worktrees";

pub(crate) struct LiveAgent {
    name: String,
    status: String,
    pane_id: String,
    cwd: String,
    kind: String,
}

struct PickerRow {
    project: String,
    pane_id: String,
    agent: String,
    question: String,
    option_count: usize,
    status: String,
}

/// `$HERDR_BIN_PATH` when set, else the shared [`herdr_binary`] seam.
fn binary() -> String {
    herdr_binary()
}

fn is_open_picker(status: &str, text: &str, kind: &str) -> bool {
    status.eq_ignore_ascii_case("blocked")
        || pane_has_open_menu(text, kind)
        || parse_orchestrator_picker(text).is_some()
}

fn truncate_question(text: &str) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(QUESTION_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn kinds_by_pane(stdout: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout.trim()) else {
        return map;
    };
    let Some(agents) = value
        .get("result")
        .and_then(|result| result.get("agents"))
        .and_then(|agents| agents.as_array())
    else {
        return map;
    };
    for agent in agents {
        let Some(pane) = agent.get("pane_id").and_then(|value| value.as_str()) else {
            continue;
        };
        if let Some(kind) = agent.get("agent").and_then(|value| value.as_str()) {
            map.insert(pane.to_owned(), kind.to_owned());
        }
    }
    map
}

pub(crate) fn fetch_live_agents(binary: &str) -> Result<Vec<LiveAgent>, Failure> {
    let output = run_herdr(mv_engine::mv_herdr::argv::agent_list(), binary)
        .map_err(|error| Failure::Operation(format!("herdr agent list failed: {error}")))?;
    if output.returncode != 0 {
        return Err(Failure::Operation(format!(
            "herdr agent list exited {}",
            output.returncode
        )));
    }
    let records = parse_herdr_listing(&output.stdout, HerdrListing::Agents, NeedsCwd::Never)
        .map_err(Failure::Operation)?;
    let kinds = kinds_by_pane(&output.stdout);
    Ok(records
        .into_iter()
        .map(|record| {
            let pane_id = record.pane_id;
            let kind = kinds.get(&pane_id).cloned().unwrap_or_default();
            LiveAgent {
                name: record.name.unwrap_or_default(),
                status: record.agent_status.unwrap_or_else(|| "unknown".to_owned()),
                cwd: record.foreground_cwd.or(record.cwd).unwrap_or_default(),
                kind,
                pane_id,
            }
        })
        .collect())
}

fn read_pane(binary: &str, agent: &LiveAgent) -> Option<String> {
    let command = if !agent.pane_id.is_empty() {
        mv_engine::mv_herdr::argv::pane_read(&agent.pane_id, Some("visible"), None)
    } else if !agent.name.is_empty() {
        mv_engine::mv_herdr::argv::agent_read(&agent.name, Some("visible"), None)
    } else {
        return None;
    };
    let output = run_herdr(command, binary).ok()?;
    (output.returncode == 0).then_some(output.stdout)
}

fn project_for_agent(config: &Config, name: &str, cwd: &str) -> String {
    if let Some((project, _)) = super::workers::recognize(config, name) {
        return project.to_owned();
    }
    if cwd.is_empty() {
        return String::new();
    }
    let path = Path::new(cwd);
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    project_for_path(config, &canonical)
        .map(|(name, _)| name.to_owned())
        .unwrap_or_default()
}

fn collect_pickers(config: &Config, binary: &str) -> Result<Vec<PickerRow>, Failure> {
    let agents = fetch_live_agents(binary)?;
    let mut rows = Vec::new();
    for agent in agents {
        let text = read_pane(binary, &agent).unwrap_or_default();
        if !is_open_picker(&agent.status, &text, &agent.kind) {
            continue;
        }
        let parsed = parse_orchestrator_picker(&text);
        let (question, option_count) = match parsed {
            Some((question, options, _)) => (question, options.len()),
            None => (String::new(), 0),
        };
        rows.push(PickerRow {
            project: project_for_agent(config, &agent.name, &agent.cwd),
            pane_id: agent.pane_id,
            agent: agent.name,
            question,
            option_count,
            status: agent.status,
        });
    }
    Ok(rows)
}

fn dash(value: &str) -> String {
    if value.is_empty() {
        "—".to_owned()
    } else {
        mv_board::layout::sanitize_field(value)
    }
}

fn render_text(rows: &[PickerRow]) -> String {
    if rows.is_empty() {
        return "no open pickers\n".to_owned();
    }
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        let n = index + 1;
        let question = if row.question.is_empty() {
            "—".to_owned()
        } else {
            dash(&truncate_question(&row.question))
        };
        out.push_str(&format!(
            "{n}  {}  {}  {}  {}  {question}\n",
            dash(&row.project),
            dash(&row.pane_id),
            dash(&row.agent),
            row.option_count,
        ));
    }
    out
}

fn render_json(rows: &[PickerRow]) -> String {
    let mut body = String::from("{\"pickers\":[");
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            body.push(',');
        }
        let project = if row.project.is_empty() {
            "null".to_owned()
        } else {
            super::workers::json_escape(&row.project)
        };
        body.push_str(&format!(
            "{{\"agent\":{},\"options\":{},\"pane\":{},\"project\":{project},\"question\":{},\"status\":{}}}",
            super::workers::json_escape(&row.agent),
            row.option_count,
            super::workers::json_escape(&row.pane_id),
            super::workers::json_escape(&row.question),
            super::workers::json_escape(&row.status),
        ));
    }
    body.push_str("]}");
    body
}

fn focus_pane(binary: &str, pane_id: &str) -> Result<(), Failure> {
    let output = run_herdr(mv_engine::mv_herdr::argv::agent_focus(pane_id), binary)
        .map_err(|error| Failure::Operation(format!("herdr agent focus failed: {error}")))?;
    if output.returncode != 0 {
        return Err(Failure::Operation(format!(
            "herdr agent focus exited {}",
            output.returncode
        )));
    }
    println!("focusing {pane_id}");
    Ok(())
}

fn resolve_focus<'a>(rows: &'a [PickerRow], token: &str) -> Result<&'a PickerRow, Failure> {
    if rows.is_empty() {
        return Err(Failure::Operation("no open pickers".into()));
    }
    if token.bytes().all(|b| b.is_ascii_digit()) && !token.is_empty() {
        let index: usize = token
            .parse()
            .map_err(|_| Failure::Operation(format!("invalid picker index {token}")))?;
        return rows.get(index.wrapping_sub(1)).ok_or_else(|| {
            Failure::Operation(format!("no picker {token} (1-{} listed)", rows.len()))
        });
    }
    rows.iter()
        .find(|row| row.pane_id == token)
        .ok_or_else(|| Failure::Operation(format!("pane {token} has no open picker")))
}

/// One `asked` card, from whichever configured project filed it.
#[derive(Clone)]
pub(crate) struct DecisionRow {
    pub(crate) project: String,
    pub(crate) root: PathBuf,
    pub(crate) card: BacklogItem,
    /// The hub has already sent this card's answer on.
    sent: bool,
}

/// The latest answer to the question `card` holds now. One from before the
/// card was closed and reopened was to the question before this one.
fn current_answer(card: &BacklogItem) -> Option<&Annotation> {
    card.annotations
        .iter()
        .rev()
        .take_while(|annotation| {
            backlog::is_answer(annotation) || annotation.note != backlog::REOPENED_NOTE
        })
        .find(|annotation| backlog::is_answer(annotation))
}

/// [`current_answer`] if it was given on the local page: the only kind the
/// hub passes on. `backlog answer` is a project's own note.
fn page_answer(card: &BacklogItem) -> Option<&Annotation> {
    current_answer(card).filter(|answer| answer.by == backlog::LOCAL_PAGE)
}

impl DecisionRow {
    pub(crate) fn answer(&self) -> Option<&Annotation> {
        current_answer(&self.card)
    }

    pub(crate) fn state(&self) -> &'static str {
        match self.answer() {
            None => "open",
            Some(answer) if answer.by != backlog::LOCAL_PAGE => "recorded",
            Some(_) if self.sent => "sent",
            Some(_) => "waiting",
        }
    }

    /// The line the hub still has to send to this card's project. The hub
    /// acts on its own cards itself.
    fn pass_on(&self) -> Option<String> {
        (self.state() == "waiting" && self.project != HUB_PROJECT_NAME)
            .then(|| pass_on_line(&self.card))
            .flatten()
    }
}

/// Whether the one session that passes answers on is there to do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HubState {
    Up,
    Down,
    Unknown,
    NotConfigured,
}

impl HubState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Unknown => "unknown",
            Self::NotConfigured => "not-configured",
        }
    }

    /// What an answer that is on `project`'s card is still waiting for.
    fn waiting_reason(self, project: &str) -> &'static str {
        match self {
            Self::Up if project == HUB_PROJECT_NAME => "the hub's own card; it closes it",
            Self::Up => "the hub has not passed it on yet",
            Self::Down => "the hub is down; it waits until the hub is back",
            Self::Unknown => "not passed on yet; the hub's state is unknown",
            Self::NotConfigured => "no hub project is configured to pass it on",
        }
    }
}

fn project_root(project: &Project) -> Option<PathBuf> {
    project.path.value().map(PathBuf::from)
}

/// Up means an agent is live in the pane the hub's current claim names: a
/// hub pane without the claim could not send verified mail.
pub(crate) fn hub_state(config: &Config, binary: &str) -> HubState {
    let Some(root) = config.projects.get(HUB_PROJECT_NAME).and_then(project_root) else {
        return HubState::NotConfigured;
    };
    let claim = match mv_state::nexus_claim::read(&root) {
        Ok(Some(claim)) => claim,
        Ok(None) => return HubState::Down,
        Err(_) => return HubState::Unknown,
    };
    match fetch_live_agents(binary) {
        Ok(agents) if agents.iter().any(|agent| agent.pane_id == claim.pane_id) => HubState::Up,
        Ok(_) => HubState::Down,
        Err(_) => HubState::Unknown,
    }
}

/// The hub's verified, unrelayed mail to `project` that carries an answer
/// from the local page. An unreadable inbox counts as nothing sent, so an
/// answer is never shown as passed on without proof.
fn hub_relays(project: &Project, root: &Path) -> Vec<String> {
    ProjectLog::open_with_aliases(project.name.as_str(), &project.previous_names, root)
        .inbox_messages()
        .unwrap_or_default()
        .into_iter()
        .filter(|message| {
            message.from_project == HUB_PROJECT_NAME
                && message.nexus_verified
                && message.relayed_by.is_none()
                && message.body.contains(RELAY_MARKER)
        })
        .map(|message| message.body)
        .collect()
}

/// The option that `answer`, given on the local page, stands for: the page
/// records its number.
pub(crate) fn chosen_option<'a>(card: &'a BacklogItem, answer: &Annotation) -> Option<&'a str> {
    let index = answer.note.parse::<usize>().ok()?.checked_sub(1)?;
    card.options.get(index).map(String::as_str)
}

/// The line `docs/cheat-sheet.md` gives the hub for passing on an answer. The
/// option's own text comes last, so quotes in it need no escaping: it ends
/// with the line's last quote. The page offers no option with a control
/// character, and one in a card written by hand cannot split the line here.
fn relay_line(answered_at: &str, card: &str, number: &str, option: &str) -> String {
    let option = mv_board::layout::sanitize_field(option);
    format!("{RELAY_MARKER} {answered_at} {card}: option {number}, \"{option}\"")
}

/// [`relay_line`] for the answer that `card` holds from the local page.
fn pass_on_line(card: &BacklogItem) -> Option<String> {
    let answer = page_answer(card)?;
    let option = chosen_option(card, answer)?;
    Some(relay_line(&answer.when, &card.item, &answer.note, option))
}

/// Whether `relay`, one of [`hub_relays`], holds `line`, the one that
/// [`pass_on_line`] builds from the card, with nothing else on that line.
fn passes_on(relay: &str, line: &str) -> bool {
    relay.match_indices(line).any(|(start, _)| {
        let (before, after) = (&relay[..start], &relay[start + line.len()..]);
        (before.is_empty() || before.ends_with('\n'))
            && (after.is_empty() || after.starts_with('\n'))
    })
}

/// Every configured project's `asked` cards, unanswered before answered and
/// oldest first within each, plus one line per project whose backlog could
/// not be read.
pub(crate) fn collect_decisions(config: &Config) -> (Vec<DecisionRow>, Vec<String>) {
    let mut rows = Vec::new();
    let mut unreadable = Vec::new();
    for project in config.projects.values() {
        let Some(root) = project_root(project) else {
            continue;
        };
        let mut cards = match backlog::read_items_checked(&root, false) {
            Ok(items) => items,
            Err(error) => {
                unreadable.push(format!("{}: {error}", project.name));
                continue;
            }
        };
        cards.retain(|card| card.state == "asked");
        let relays = if cards.iter().any(|card| page_answer(card).is_some()) {
            hub_relays(project, &root)
        } else {
            Vec::new()
        };
        rows.extend(cards.into_iter().map(|card| {
            let sent = pass_on_line(&card)
                .is_some_and(|line| relays.iter().any(|relay| passes_on(relay, &line)));
            DecisionRow {
                project: project.name.clone(),
                root: root.clone(),
                card,
                sent,
            }
        }));
    }
    rows.sort_by_cached_key(|row| {
        (
            row.answer().is_some(),
            row.card.created_at.clone(),
            row.card.item.clone(),
        )
    });
    (rows, unreadable)
}

/// `hub` is read only when a row waits on it.
fn render_decisions(rows: &[DecisionRow], hub: Option<HubState>) -> String {
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        out.push_str(&format!(
            "d{}  {}  {}  {}  {}  {}",
            index + 1,
            dash(&row.project),
            dash(&row.card.item),
            row.state(),
            dash(&row.card.created_at),
            dash(&truncate_question(&row.card.title)),
        ));
        if let Some(answer) = row.answer() {
            let (how, progress) = match row.state() {
                "recorded" => ("recorded by the project", "its Nexus closes the card"),
                "sent" => (
                    "answered on the local page",
                    "the hub passed it on; the project's Nexus closes the card",
                ),
                _ => (
                    "answered on the local page",
                    hub.unwrap_or(HubState::Unknown)
                        .waiting_reason(&row.project),
                ),
            };
            out.push_str(&format!(
                "  ({how} {}: {}; {progress})",
                dash(&answer.when),
                dash(&truncate_question(&answer.note)),
            ));
        }
        out.push('\n');
    }
    out
}

fn render_decisions_json(rows: &[DecisionRow], hub: Option<HubState>) -> String {
    let decisions: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let answer = row.answer();
            serde_json::json!({
                "answer": answer.map(|answer| &answer.note),
                "answered_at": answer.map(|answer| &answer.when),
                "answered_by": answer.map(|answer| {
                    if answer.by == backlog::LOCAL_PAGE {
                        "answered on the local page"
                    } else {
                        "recorded by the project"
                    }
                }),
                "card": row.card.item,
                "created_at": row.card.created_at,
                "options": row.card.options,
                "pass_on": row.pass_on(),
                "project": row.project,
                "question": row.card.title,
                "recommendation": row.card.recommendation,
                "state": row.state(),
            })
        })
        .collect();
    serde_json::json!({
        "decisions": decisions,
        "hub": hub.map(HubState::as_str),
    })
    .to_string()
}

fn list_decisions(config: &Config, json: bool) -> Result<(), Failure> {
    let (rows, unreadable) = collect_decisions(config);
    let hub = rows
        .iter()
        .any(|row| row.state() == "waiting")
        .then(|| hub_state(config, &binary()));
    if json {
        println!("{}", render_decisions_json(&rows, hub));
    } else if rows.is_empty() && unreadable.is_empty() {
        println!("no open decisions");
    } else {
        print!("{}", render_decisions(&rows, hub));
    }
    if unreadable.is_empty() {
        Ok(())
    } else {
        Err(Failure::Operation(format!(
            "decisions missing from this list: {}",
            unreadable.join("; ")
        )))
    }
}

/// Why this looks like an agent's process rather than a person's, if it does.
/// `pane` is the pane it runs in; outside Herdr there is none to look up. A
/// check that cannot be made refuses too.
///
/// This catches an agent running the command by mistake, not one that means
/// to: the environment and the directory are the caller's to change.
pub(crate) fn agent_caller(
    in_task: bool,
    cwd: io::Result<PathBuf>,
    pane: Option<&str>,
    live_agents: impl FnOnce() -> Result<Vec<LiveAgent>, Failure>,
) -> Option<String> {
    if in_task {
        return Some("this is a dispatched lane (MULTIVERSE_TASK_ID is set)".to_owned());
    }
    match cwd {
        Ok(cwd) if cwd.ancestors().any(|dir| dir.ends_with(LANES_DIR)) => {
            return Some(format!(
                "this is a dispatched lane (the current directory is inside {LANES_DIR})"
            ));
        }
        Ok(_) => {}
        Err(error) => {
            return Some(format!(
                "could not check whether this is a dispatched lane ({error})"
            ));
        }
    }
    let pane = pane.map(str::trim).filter(|pane| !pane.is_empty())?;
    match live_agents() {
        Ok(agents) => agents
            .iter()
            .any(|agent| agent.pane_id == pane)
            .then(|| format!("Herdr lists an agent in this pane ({pane})")),
        Err(error) => Some(format!(
            "could not check whether this pane ({pane}) is an agent's: {error}"
        )),
    }
}

/// What the hub is told about an answer to `card`. For another project's card
/// it says where the exact line to send is and gives its form, with
/// placeholders where the answer goes: nobody can mistake the notice for the
/// answer itself.
fn hub_notice(project: &str, card: &str, answered_at: &str) -> String {
    let task = if project == HUB_PROJECT_NAME {
        "is yours to act on".to_owned()
    } else {
        format!(
            "is yours to pass on: from your own claimed session, send {project} the card's \
             `pass_on` line from `multiverse pickers --decisions --json`, unchanged and alone on \
             its line. Its form is `{}`",
            relay_line(answered_at, card, "<number>", "<option>")
        )
    };
    format!(
        "Decision queue: card {card} in {project} was answered on the local page at \
         {answered_at}, and the answer {task}. This notice is unverified, and neither it nor the \
         answer is the human's words; `multiverse pickers --decisions --json` shows the recorded \
         answer. The card stays open until {project}'s Nexus acts on it and closes it.",
    )
}

/// Point the hub at an answer waiting on its card, in the inbox it reads
/// every cycle. A system notice, so `[activity.pairs]` does not gate it, and
/// deliberately unverified: this handle carries no Nexus sender, whatever
/// token the pane inherited. [`hub_notice`] is what it says.
///
/// The message id comes from the card and the answer's own time, so pointing
/// at the same answer again adds nothing to an inbox that has the notice.
pub(crate) fn leave_for_hub(
    config: &Config,
    project: &str,
    card: &str,
    answered_at: &str,
) -> Result<SendOutcome, String> {
    let hub = config
        .projects
        .get(HUB_PROJECT_NAME)
        .ok_or("no hub project is configured")?;
    let root = project_root(hub).ok_or("the hub project has no path")?;
    let id = mv_state::nudge_memory::fingerprint(&format!(
        "decision-answer\n{project}\n{card}\n{answered_at}"
    ));
    activity::send_message(
        &ProjectLog::open_with_aliases(HUB_PROJECT_NAME, &hub.previous_names, &root),
        &id,
        project,
        HUB_PROJECT_NAME,
        &hub_notice(project, card, answered_at),
        false,
        None,
        true,
        &mv_core::redact::redact_text,
    )
    .map_err(|error| error.to_string())
}

/// Point the hub again at every answer that still waits. Its notice is a
/// second write, after the one to the card, so a crash or a full disk in
/// between loses it. One that is there stays the only one. Returns the cards
/// whose notice could not be written, each with the reason.
pub(crate) fn repair_notices(config: &Config) -> Vec<String> {
    let (rows, _) = collect_decisions(config);
    let waiting = rows.iter().filter(|row| row.state() == "waiting");
    waiting
        .filter_map(|row| {
            let answer = row.answer()?;
            let told = leave_for_hub(config, &row.project, &row.card.item, &answer.when);
            told.err()
                .map(|reason| format!("{}: {reason}", dash(&row.card.item)))
        })
        .collect()
}

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let config = super::load_config(args)?;
    if args.get_flag("decisions") {
        return list_decisions(&config, args.get_flag("json"));
    }
    let binary = binary();
    let rows = collect_pickers(&config, &binary)?;
    if let Some(token) = args.get_one::<String>("focus") {
        let row = resolve_focus(&rows, token)?;
        return focus_pane(&binary, &row.pane_id);
    }
    if args.get_flag("json") {
        println!("{}", render_json(&rows));
    } else {
        print!("{}", render_text(&rows));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const ASK_USER_QUESTION: &str =
        include_str!("../../../../tests/fixtures/sandbox-dialog/ask-user-question-menu.txt");

    #[test]
    fn ask_user_question_fixture_parses_as_an_open_picker() {
        let (question, options, recommended) =
            parse_orchestrator_picker(ASK_USER_QUESTION).expect("AskUserQuestion fixture");
        assert_eq!(question, "Which fix should ship first?");
        assert_eq!(options.len(), 2);
        assert_eq!(recommended, "Patch the parser");
        assert!(is_open_picker("done", ASK_USER_QUESTION, "claude"));
        assert!(pane_has_open_menu(ASK_USER_QUESTION, ""));
    }

    #[test]
    fn blocked_panes_are_listed_even_without_a_menu() {
        assert!(is_open_picker("blocked", "Ready >", ""));
        assert!(is_open_picker("BLOCKED", "", "codex"));
    }

    #[test]
    fn non_menu_working_panes_are_omitted() {
        assert!(!is_open_picker("working", "Ready >", ""));
        assert!(!is_open_picker("done", "Ready >", ""));
        assert!(!is_open_picker("idle", "", ""));
    }

    #[test]
    fn truncate_question_keeps_short_text_and_ellipsis_long() {
        assert_eq!(truncate_question("short"), "short");
        let long = "x".repeat(QUESTION_MAX_CHARS + 3);
        let truncated = truncate_question(&long);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), QUESTION_MAX_CHARS + 1);
    }

    #[test]
    fn resolve_focus_accepts_one_based_index_and_pane_id() {
        let rows = vec![
            PickerRow {
                project: "sandbox".into(),
                pane_id: "w1:p1".into(),
                agent: "sandbox-buil-ts".into(),
                question: "Q?".into(),
                option_count: 2,
                status: "blocked".into(),
            },
            PickerRow {
                project: "sandbox".into(),
                pane_id: "w1:p2".into(),
                agent: "sandbox-scou-ts".into(),
                question: "R?".into(),
                option_count: 3,
                status: "done".into(),
            },
        ];
        assert_eq!(resolve_focus(&rows, "1").unwrap().pane_id, "w1:p1");
        assert_eq!(resolve_focus(&rows, "2").unwrap().pane_id, "w1:p2");
        assert_eq!(
            resolve_focus(&rows, "w1:p2").unwrap().agent,
            "sandbox-scou-ts"
        );
        assert!(resolve_focus(&rows, "3").is_err());
        assert!(resolve_focus(&rows, "w9:p9").is_err());
        assert!(resolve_focus(&[], "1").is_err());
    }

    #[test]
    fn json_lists_pickers_without_an_agent_prompt_field() {
        let rows = [PickerRow {
            project: "sandbox".into(),
            pane_id: "w1:p1".into(),
            agent: "sandbox-buil-ts".into(),
            question: "Which fix?".into(),
            option_count: 2,
            status: "blocked".into(),
        }];
        let json = render_json(&rows);
        assert!(json.contains("\"pane\":\"w1:p1\""));
        assert!(json.contains("\"options\":2"));
        assert!(!json.contains("prompt"));
        assert!(!json.contains("send-keys"));
    }

    pub(crate) fn decision() -> DecisionRow {
        DecisionRow {
            project: "sandbox".into(),
            root: PathBuf::from("/nonexistent"),
            sent: false,
            card: BacklogItem {
                item: "20261229-b-abc123".into(),
                state: "asked".into(),
                priority: "P2".into(),
                title: "Which fix comes first?".into(),
                why: String::new(),
                due: String::new(),
                role: String::new(),
                source: String::new(),
                by: "sandbox".into(),
                evidence: String::new(),
                created_at: "2026-12-29T10:00:00+00:00".into(),
                updated_at: "2026-12-29T10:00:00+00:00".into(),
                annotations: Vec::new(),
                options: vec!["the parser".into(), "the tests".into()],
                recommendation: Some(2),
                task_id: String::new(),
                covers_card: false,
                ordinary: true,
            },
        }
    }

    #[test]
    fn an_agents_process_is_told_from_a_persons() {
        let agent_in = |pane: &str| {
            Ok(vec![LiveAgent {
                name: "sandbox-nexus".into(),
                status: "idle".into(),
                pane_id: pane.into(),
                cwd: String::new(),
                kind: "claude".into(),
            }])
        };
        let home = || Ok(PathBuf::from("/code/sandbox"));

        assert_eq!(
            agent_caller(false, home(), Some("w1:p1"), || agent_in("w1:p2")),
            None
        );
        // Outside Herdr there is no pane to ask about.
        for pane in [None, Some("")] {
            assert_eq!(
                agent_caller(false, home(), pane, || panic!("asked Herdr")),
                None
            );
        }

        let refused = |in_task, cwd, listing: Result<Vec<LiveAgent>, Failure>| {
            agent_caller(in_task, cwd, Some("w1:p1"), || listing).expect("refused")
        };
        assert!(refused(true, home(), agent_in("w1:p2")).contains("MULTIVERSE_TASK_ID"));
        for lane in [
            "",
            "/20261229-builder-abc123",
            "/20261229-builder-abc123/src",
        ] {
            let cwd = PathBuf::from(format!("/code/sandbox/.multiverse/worktrees{lane}"));
            assert!(refused(false, Ok(cwd), agent_in("w1:p2")).contains(LANES_DIR));
        }
        let gone = io::Error::from(io::ErrorKind::NotFound);
        assert!(refused(false, Err(gone), agent_in("w1:p2")).contains("could not check"));
        assert!(refused(false, home(), agent_in("w1:p1")).contains("lists an agent"));
        let down = Err(Failure::Operation("herdr agent list exited 1".into()));
        assert!(refused(false, home(), down).contains("herdr agent list exited 1"));
    }

    #[test]
    fn the_hub_notice_gives_the_exact_line_but_is_not_one() {
        let (card, when) = ("20261229-b-abc123", "2026-12-29T10:05:00+00:00");
        let notice = hub_notice("sandbox", card, when);
        let line = "ANSWERED ON THE LOCAL PAGE 2026-12-29T10:05:00+00:00 20261229-b-abc123: \
                    option <number>, \"<option>\"";
        assert!(notice.contains(&format!("`{line}`")), "{notice}");
        assert!(notice.contains("unverified, and neither it nor the answer is the human's words"));
        assert!(!notice.contains("HUMAN"), "{notice}");
        // The form it gives is the one that counts, once the answer is in it.
        let sent = line
            .replace("<number>", "2")
            .replace("<option>", "the tests");
        assert_eq!(pass_on_line(&answered_card("2")), Some(sent));
        // The notice never counts itself, not even for that very text.
        assert!(!passes_on(&notice, line));

        // The hub's own card is not passed on to anyone.
        let own = hub_notice(HUB_PROJECT_NAME, card, when);
        assert!(own.contains("is yours to act on"), "{own}");
        assert!(!own.contains(RELAY_MARKER), "{own}");
    }

    fn recorded(note: &str) -> Annotation {
        Annotation {
            note: note.into(),
            by: backlog::LOCAL_PAGE.into(),
            when: "2026-12-29T10:05:00+00:00".into(),
        }
    }

    fn answered_card(number: &str) -> BacklogItem {
        let mut card = decision().card;
        card.annotations.push(recorded(number));
        card
    }

    #[test]
    fn the_line_holds_the_options_own_text_whatever_is_in_it() {
        let start = "ANSWERED ON THE LOCAL PAGE 2026-12-29T10:05:00+00:00 20261229-b-abc123: ";
        let line = |option: &str| {
            let mut card = answered_card("2");
            card.options[1] = option.into();
            pass_on_line(&card).expect("a line")
        };
        for option in [
            "the tests",
            "say \"yes\"",
            "\"",
            "it's `$(this)` \\ 100% {}",
            "a, \"b\": option 1, \"c\"",
            "日本語 \u{1f469}\u{200d}\u{1f4bb} é",
            " spaces around ",
        ] {
            let built = line(option);
            assert_eq!(built, format!("{start}option 2, \"{option}\""));
            assert!(passes_on(&format!("Hub note:\n{built}\nGo."), &built));
            // The number alone, or another option's text, is not this answer.
            assert!(!passes_on(&format!("{start}\"2\""), &built));
            assert!(!passes_on(&line("the parser"), &built));
        }
        // A card written by hand cannot put a second line into it.
        assert_eq!(
            line("a\nb\u{1b}[31m\tc"),
            format!("{start}option 2, \"a\\nb c\"")
        );
        // Nothing to pass on without an option of that number.
        for number in ["0", "3", "the tests", ""] {
            assert_eq!(pass_on_line(&answered_card(number)), None, "{number}");
        }
        assert_eq!(pass_on_line(&decision().card), None);
    }

    #[test]
    fn the_json_list_gives_the_hub_the_line_only_while_it_has_to_send_it() {
        let pass_on = |row: &DecisionRow| {
            let list = render_decisions_json(std::slice::from_ref(row), None);
            let list: serde_json::Value = serde_json::from_str(&list).unwrap();
            list["decisions"][0]["pass_on"].clone()
        };
        let mut row = decision();
        assert_eq!(pass_on(&row), serde_json::Value::Null);
        row.card = answered_card("2");
        assert_eq!(
            pass_on(&row),
            "ANSWERED ON THE LOCAL PAGE 2026-12-29T10:05:00+00:00 20261229-b-abc123: \
             option 2, \"the tests\""
        );
        row.sent = true;
        assert_eq!(pass_on(&row), serde_json::Value::Null);
        // The hub's own card, and an answer the project wrote down itself.
        row.sent = false;
        row.project = HUB_PROJECT_NAME.into();
        assert_eq!(pass_on(&row), serde_json::Value::Null);
        row.project = "sandbox".into();
        row.card.annotations[0].by = backlog::HUMAN.into();
        assert_eq!(pass_on(&row), serde_json::Value::Null);
    }

    #[test]
    fn only_the_documented_line_with_this_very_answer_passes_it_on() {
        let expected = pass_on_line(&answered_card("2")).unwrap();
        let passed = |relay: &str| passes_on(relay, &expected);
        let line = "ANSWERED ON THE LOCAL PAGE 2026-12-29T10:05:00+00:00 20261229-b-abc123: \
                    option 2, \"the tests\"";
        for relay in [
            line.to_owned(),
            format!("{line}\n"),
            format!("From the decision queue:\n{line}\nHub note: go ahead."),
            // One message may pass on several answers, or name the line first.
            format!("{} \n{line}", line.replace("option 2", "option 1")),
            format!("not yet: {line}\n{line}"),
        ] {
            assert!(passed(&relay), "{relay:?}");
        }
        // The words in capitals stand for the parts of the line.
        for form in [
            // Every field, in another order or with words in between.
            "MARK CARD WHEN: OPTION",
            "MARK note about CARD; original answer was recorded at WHEN: OPTION",
            "MARK at WHEN CARD: OPTION",
            "MARK WHEN on CARD: OPTION",
            "MARK WHEN CARD: says OPTION",
            "MARK\nWHEN CARD: OPTION",
            "MARK WHEN CARD: \"the tests\", option 2",
            // Another answer, time or card.
            "MARK WHEN CARD: option 1, \"the parser\"",
            "MARK WHEN CARD: option 1, \"the tests\"",
            "MARK WHEN CARD: option 2, \"the parser\"",
            "MARK WHEN CARD: option 2, \"the tests.\"",
            "MARK 2026-12-29T09:00:00+00:00 CARD: OPTION",
            "MARK WHEN 20261229-b-def456: OPTION",
            // A part or a separator missing.
            "MARK CARD: OPTION",
            "MARK WHEN: OPTION",
            "MARK WHEN CARD OPTION",
            "MARK WHEN CARD:OPTION",
            "MARK WHEN CARD: option 2 \"the tests\"",
            "MARK WHEN CARD: option 2, the tests",
            "MARK WHEN CARD: option 2",
            "MARK WHEN CARD: \"the tests\"",
            "MARK WHEN CARD: \"2\"",
            "MARK WHEN CARD",
            // The marker for a human's own words, or none.
            "HUMAN (verbatim, via hub) WHEN CARD: OPTION",
            "WHEN CARD: OPTION",
        ] {
            let relay = form
                .replace("MARK", RELAY_MARKER)
                .replace("WHEN", "2026-12-29T10:05:00+00:00")
                .replace("CARD", "20261229-b-abc123")
                .replace("OPTION", "option 2, \"the tests\"");
            assert!(!passed(&relay), "{relay:?}");
        }
        // The line itself, but not alone on its line.
        for relay in [
            format!("Not decided: {line}"),
            format!(" {line}"),
            format!("> {line}"),
            format!("{line} or option 1"),
            format!("{line}."),
        ] {
            assert!(!passed(&relay), "{relay:?}");
        }
    }

    #[test]
    fn a_waiting_answer_says_what_it_waits_for() {
        let mut row = decision();
        assert!(render_decisions(&[decision()], None)
            .starts_with("d1  sandbox  20261229-b-abc123  open  "));
        row.card.annotations.push(recorded("2"));
        for (hub, reason) in [
            (HubState::Up, "has not passed it on yet"),
            (HubState::Down, "the hub is down"),
            (HubState::Unknown, "state is unknown"),
            (HubState::NotConfigured, "no hub project"),
        ] {
            let text = render_decisions(std::slice::from_ref(&row), Some(hub));
            assert!(text.contains("  waiting  "), "{text}");
            assert!(text.contains("(answered on the local page "), "{text}");
            assert!(text.contains(reason), "{text}");
        }
        row.sent = true;
        let text = render_decisions(&[row], None);
        assert!(text.contains("  sent  "), "{text}");
        assert!(text.contains("(answered on the local page "), "{text}");
    }

    #[test]
    fn only_a_page_answer_to_the_question_of_now_waits_for_the_hub() {
        let note = |by: &str, note: &str| Annotation {
            by: by.into(),
            ..recorded(note)
        };
        let (page, human) = (backlog::LOCAL_PAGE, backlog::HUMAN);
        for (notes, state) in [
            (vec![], "open"),
            (vec![note("sandbox", "2")], "open"),
            (vec![note(page, "2")], "waiting"),
            (vec![note(page, "2"), note("sandbox", "seen")], "waiting"),
            // What a project wrote itself is its own note, also when it
            // recorded what the human said after the click.
            (vec![note(human, "2")], "recorded"),
            (
                vec![note(page, "2"), note(human, "1 after all")],
                "recorded",
            ),
            // An answer from before the card was reopened.
            (vec![note(page, "2"), note("sandbox", "reopened")], "open"),
            (vec![note(human, "2"), note("sandbox", "reopened")], "open"),
        ] {
            let mut row = decision();
            row.card.annotations = notes;
            assert_eq!(row.state(), state, "{:?}", row.card.annotations);
        }

        let mut row = decision();
        row.card.annotations.push(note(human, "2"));
        let rows = [row];
        let text = render_decisions(&rows, None);
        assert!(text.contains("(recorded by the project "), "{text}");
        let report: serde_json::Value =
            serde_json::from_str(&render_decisions_json(&rows, None)).unwrap();
        assert_eq!(report["decisions"][0]["state"], "recorded");
        assert_eq!(
            report["decisions"][0]["answered_by"],
            "recorded by the project"
        );
    }
}
