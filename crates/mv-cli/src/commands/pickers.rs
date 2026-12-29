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
//! `asked` backlog card of every configured project, oldest first.
//! `--answer CARD` puts one of them on the terminal, takes an option number
//! or a line of text, confirms it, and records it on the card through
//! [`mv_state::backlog::answer`]. It never sends the answer to the project:
//! only the hub's claimed session can sign human words
//! (`mv_state::nexus_claim`), so the answer waits on the card, with an
//! unverified pointer to it in the hub's own inbox, until the hub relays it.
//! The card stays `asked` until its Nexus closes it. On a card whose answer
//! still waits, `--answer` takes no new one and only puts back that pointer
//! if it is missing.
//!
//! The terminal, the confirmation and the refusals in [`agent_caller`] stop
//! accidents: a piped command, a stray key, an agent that runs this without
//! thinking. They are not a security boundary. Any program running as this
//! user can fake a terminal and hide where it runs, so a recorded answer does
//! not prove that a person gave it.

use std::collections::HashMap;
use std::io::{self, BufRead, IsTerminal, Read, Write};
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

/// What the hub's prompt has it put in front of a human's quoted words.
const RELAY_MARKER: &str = "HUMAN (verbatim, via hub)";

/// Where a project keeps its dispatched lanes' worktrees.
const LANES_DIR: &str = ".multiverse/worktrees";

struct LiveAgent {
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

fn fetch_live_agents(binary: &str) -> Result<Vec<LiveAgent>, Failure> {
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
pub(crate) struct DecisionRow {
    pub(crate) project: String,
    root: PathBuf,
    pub(crate) card: BacklogItem,
    /// The hub has already sent this card's answer on.
    sent: bool,
}

/// The latest answer on `card`.
fn recorded_answer(card: &BacklogItem) -> Option<&Annotation> {
    card.annotations
        .iter()
        .rev()
        .find(|annotation| annotation.by == backlog::HUMAN)
}

impl DecisionRow {
    pub(crate) fn answer(&self) -> Option<&Annotation> {
        recorded_answer(&self.card)
    }

    /// The card was closed and reopened after its answer, so that answer was
    /// to the question before this one.
    fn reopened_since_answer(&self) -> bool {
        self.card
            .annotations
            .iter()
            .rev()
            .take_while(|annotation| annotation.by != backlog::HUMAN)
            .any(|annotation| annotation.note == backlog::REOPENED_NOTE)
    }

    pub(crate) fn state(&self) -> &'static str {
        match (self.answer(), self.sent) {
            (None, _) => "open",
            (Some(_), false) => "waiting",
            (Some(_), true) => "sent",
        }
    }
}

/// Whether the one session that may sign human words is there to do it.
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

/// The hub's verified, unrelayed mail to `project` that carries a human's
/// words: the only mail a project's Nexus accepts as the human. An
/// unreadable inbox counts as nothing sent, so an answer is never shown as
/// passed on without proof.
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

/// The line `docs/cheat-sheet.md` gives the hub for passing on an answer.
fn relay_line(answered_at: &str, card: &str, answer: &str) -> String {
    format!("{RELAY_MARKER} {answered_at} {card}: \"{answer}\"")
}

/// Whether `relay`, one of [`hub_relays`], passes on this very answer: it
/// holds the documented line ([`relay_line`]), built from the card and
/// the recorded answer, with nothing else on that line. The answer is compared
/// as recorded, with no escaping, so a body that redaction altered does not
/// count: the project never saw the human's words.
fn passes_on(relay: &str, card: &str, answer: &Annotation) -> bool {
    let line = relay_line(&answer.when, card, &answer.note);
    relay.match_indices(&line).any(|(start, _)| {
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
        let relays = if cards.iter().any(backlog::has_human_annotation) {
            hub_relays(project, &root)
        } else {
            Vec::new()
        };
        rows.extend(cards.into_iter().map(|card| DecisionRow {
            project: project.name.clone(),
            root: root.clone(),
            sent: recorded_answer(&card).is_some_and(|answer| {
                relays
                    .iter()
                    .any(|relay| passes_on(relay, &card.item, answer))
            }),
            card,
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
            let progress = if row.sent {
                "the hub passed it on; the project's Nexus closes the card"
            } else {
                hub.unwrap_or(HubState::Unknown)
                    .waiting_reason(&row.project)
            };
            out.push_str(&format!(
                "  (answered {}: {}; {progress})",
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
                "card": row.card.item,
                "created_at": row.card.created_at,
                "options": row.card.options,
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

/// `card` is a full id: the list prints it, and a prefix that was unique
/// when the list was printed may not be by the time it is answered.
fn find_decision(
    rows: Vec<DecisionRow>,
    unreadable: &[String],
    card: &str,
) -> Result<DecisionRow, Failure> {
    let shown = mv_board::layout::sanitize_field(card);
    let mut matches = rows.into_iter().filter(|row| row.card.item == card);
    let Some(row) = matches.next() else {
        let unread = if unreadable.is_empty() {
            String::new()
        } else {
            format!(" (could not read {})", unreadable.join("; "))
        };
        return Err(Failure::Operation(format!(
            "{shown} is not an open decision, or was closed meanwhile{unread}; nothing was written"
        )));
    };
    if let Some(other) = matches.next() {
        return Err(Failure::Operation(format!(
            "{shown} is a card in both {} and {}; answer it from its project with \
             `backlog answer`; nothing was written",
            row.project, other.project
        )));
    }
    Ok(row)
}

/// What was typed: the text to record and, when it is an option number,
/// which option (1-based) that is.
#[derive(Debug, PartialEq, Eq)]
struct Typed {
    text: String,
    option: Option<usize>,
}

/// A bare number is always an option number, never free text, so a slip of
/// the finger cannot be recorded as an answer nobody can read. Anything else
/// is kept byte for byte, or refused if it could not be: a card write redacts
/// what looks like a secret, and an answer must not change after it was
/// confirmed. `Err` is what to say before asking again.
fn parse_answer(line: &str, options: usize) -> Result<Typed, String> {
    let trimmed = line.trim();
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return match trimmed.parse::<usize>() {
            Ok(number) if (1..=options).contains(&number) => Ok(Typed {
                text: number.to_string(),
                option: Some(number),
            }),
            _ => Err(format!("{trimmed} is not one of the options, 1-{options}.")),
        };
    }
    // The confirmation has to show exactly what will be stored.
    if mv_board::layout::sanitize_field(line) != line {
        return Err(
            "That line holds a tab or control characters (an arrow key?). Type it again."
                .to_owned(),
        );
    }
    if mv_core::redact::redact_text(line) != line {
        return Err(
            "That looks like it holds a secret, so it was not stored. Answer without it."
                .to_owned(),
        );
    }
    Ok(Typed {
        text: line.to_owned(),
        option: None,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum TypedLine {
    /// One finished line, without its terminator.
    Text(String),
    /// Longer than a card can hold. It was read to its end and not kept.
    TooLong,
    /// End of input, even after some text: a line nobody finished is not an
    /// answer.
    Ended,
}

/// Never holds more than the longest line it can return, and its terminator.
fn read_typed_line(input: &mut impl BufRead) -> io::Result<TypedLine> {
    let most = backlog::MAX_BODY_BYTES + b"\r\n".len();
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take(most as u64)
        .read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
        if bytes.len() < most {
            return Ok(TypedLine::Ended);
        }
        input.skip_until(b'\n')?;
        return Ok(TypedLine::TooLong);
    }
    bytes.pop();
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    if bytes.len() > backlog::MAX_BODY_BYTES {
        return Ok(TypedLine::TooLong);
    }
    String::from_utf8(bytes)
        .map(TypedLine::Text)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the line is not UTF-8"))
}

fn render_question(row: &DecisionRow) -> String {
    let clean = mv_board::layout::sanitize_field;
    let mut out = format!(
        "\n{} in {}, asked {}\n{}\n",
        clean(&row.card.item),
        clean(&row.project),
        clean(&row.card.created_at),
        clean(&row.card.title),
    );
    if !row.card.why.is_empty() {
        out.push_str(&format!("why: {}\n", clean(&row.card.why)));
    }
    for (index, option) in row.card.options.iter().enumerate() {
        let number = index + 1;
        let recommended = if row.card.recommendation.map(|n| n as usize) == Some(number) {
            " (recommended)"
        } else {
            ""
        };
        out.push_str(&format!("  {number}. {}{recommended}\n", clean(option)));
    }
    out
}

/// Show the card, take an answer, and have it confirmed. `None` means it was
/// cancelled. `discard_typeahead` runs just before the confirmation is asked
/// for, so only a key pressed after it appears can confirm.
fn ask_human(
    input: &mut impl BufRead,
    out: &mut impl Write,
    row: &DecisionRow,
    discard_typeahead: impl Fn(),
) -> io::Result<Option<String>> {
    let options = row.card.options.len();
    write!(out, "{}", render_question(row))?;
    let typed = loop {
        write!(
            out,
            "Answer with an option number (1-{options}) or one line of text; empty cancels: "
        )?;
        out.flush()?;
        let line = match read_typed_line(input)? {
            TypedLine::Text(line) => line,
            TypedLine::TooLong => {
                writeln!(
                    out,
                    "That line is over the {} bytes a card can hold. Type a shorter one.",
                    backlog::MAX_BODY_BYTES
                )?;
                continue;
            }
            TypedLine::Ended => return Ok(None),
        };
        if line.trim().is_empty() {
            return Ok(None);
        }
        match parse_answer(&line, options) {
            Ok(typed) => break typed,
            Err(problem) => writeln!(out, "{problem}")?,
        }
    };
    discard_typeahead();
    writeln!(
        out,
        "\nThis goes on {} as the human's answer:\n  {}",
        row.card.item, typed.text
    )?;
    if let Some(number) = typed.option {
        writeln!(
            out,
            "  option {number}: {}",
            mv_board::layout::sanitize_field(&row.card.options[number - 1])
        )?;
    }
    write!(out, "Record it? y records, anything else cancels: ")?;
    out.flush()?;
    let confirmed = matches!(
        read_typed_line(input)?,
        TypedLine::Text(line) if matches!(line.trim(), "y" | "Y" | "yes")
    );
    Ok(confirmed.then_some(typed.text))
}

/// Why this looks like an agent's process rather than a person's, if it does.
/// `pane` is the pane it runs in; outside Herdr there is none to look up. A
/// check that cannot be made refuses too.
///
/// This catches an agent running the command by mistake, not one that means
/// to: the environment and the directory are the caller's to change.
fn agent_caller(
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
/// it gives the exact line to send, with a placeholder where the answer goes:
/// nobody can mistake the notice for the human's words.
fn hub_notice(project: &str, card: &str, answered_at: &str) -> String {
    let task = if project == HUB_PROJECT_NAME {
        "is yours to act on".to_owned()
    } else {
        format!(
            "is yours to pass on: from your own claimed session, send {project} exactly `{}`, \
             alone on its line, with <answer> replaced by the recorded answer, unchanged",
            relay_line(answered_at, card, "<answer>")
        )
    };
    format!(
        "Decision queue: an answer to card {card} in {project} was recorded on the card at \
         {answered_at} and {task}. This notice is unverified and is not the human's words; \
         `multiverse pickers --decisions --json` shows the recorded answer. The card stays open \
         until {project}'s Nexus acts on it and closes it.",
    )
}

/// Point the hub at an answer waiting on its card, in the inbox it reads
/// every cycle. A system notice, so `[activity.pairs]` does not gate it, and
/// deliberately unverified: this handle carries no Nexus sender, whatever
/// token the pane inherited. [`hub_notice`] is what it says.
///
/// The message id comes from the card and the answer's own time, so pointing
/// at the same answer again adds nothing to an inbox that has the notice.
fn leave_for_hub(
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

/// `--answer` on a card that has `answer` already: take no other, but make
/// sure the hub can find this one. Its notice is a second write, after the
/// one to the card, so a crash or a full disk in between loses it.
fn point_hub_again(config: &Config, row: &DecisionRow, answer: &Annotation) -> Result<(), Failure> {
    let already = format!("{} was already answered at {}", row.card.item, answer.when);
    if row.reopened_since_answer() {
        return Err(Failure::Operation(format!(
            "{already}, before it was reopened; nothing was written"
        )));
    }
    if row.sent {
        return Err(Failure::Operation(format!(
            "{already} and the hub passed it on; nothing was written"
        )));
    }
    let outcome =
        leave_for_hub(config, &row.project, &row.card.item, &answer.when).map_err(|reason| {
            Failure::Operation(format!(
                "{already}, but the hub was not told ({reason}); nothing was written"
            ))
        })?;
    let did = match outcome {
        SendOutcome::Sent { .. } => {
            "the hub's inbox had no notice of that answer, so it was written again"
        }
        SendOutcome::AlreadySent => {
            "the hub's inbox already has the notice of that answer, so nothing was written"
        }
    };
    println!(
        "{already}; no new answer was taken. {did}: {}.",
        hub_state(config, &binary()).waiting_reason(&row.project)
    );
    Ok(())
}

fn answer_decision(config: &Config, card: &str) -> Result<(), Failure> {
    if std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1") {
        return Err(Failure::Operation(
            "pickers --answer writes to the card; refused under MULTIVERSE_READ_ONLY=1".into(),
        ));
    }
    let (stdin, stdout) = (io::stdin(), io::stdout());
    if !stdin.is_terminal() || !stdout.is_terminal() {
        return Err(Failure::Operation(
            "pickers --answer needs a terminal to show the question and confirm the answer on; \
             nothing was written"
                .into(),
        ));
    }
    if let Some(reason) = agent_caller(
        std::env::var_os("MULTIVERSE_TASK_ID").is_some(),
        std::env::current_dir().and_then(std::fs::canonicalize),
        std::env::var("HERDR_PANE_ID").ok().as_deref(),
        || fetch_live_agents(&binary()),
    ) {
        return Err(Failure::Operation(format!(
            "pickers --answer is not for agents: {reason}; nothing was written"
        )));
    }
    let (rows, unreadable) = collect_decisions(config);
    let row = find_decision(rows, &unreadable, card)?;
    if let Some(answer) = row.answer() {
        return point_hub_again(config, &row, answer);
    }
    // Best effort: a terminal that cannot be flushed can still be answered.
    let discard_typeahead = || {
        let _ = rustix::termios::tcflush(&stdin, rustix::termios::QueueSelector::IFlush);
    };
    let asked = ask_human(
        &mut stdin.lock(),
        &mut stdout.lock(),
        &row,
        discard_typeahead,
    );
    // The rest of a multi-line paste must not reach the pane's shell.
    discard_typeahead();
    let answer = asked.map_err(|error| {
        Failure::Operation(format!(
            "could not ask for the answer: {error}; nothing was written"
        ))
    })?;
    let Some(text) = answer else {
        println!("cancelled; nothing was written.");
        return Ok(());
    };
    let recorded = backlog::answer(&row.root, &row.card, &text, None)
        .map_err(|error| Failure::Operation(error.to_string()))?;
    println!(
        "recorded the answer on {}. The card stays open until {}'s Nexus acts on it and closes it.",
        recorded.item, row.project
    );
    // The recorded answer was the last thing to touch the card.
    leave_for_hub(config, &row.project, &recorded.item, &recorded.updated_at).map_err(
        |reason| {
            Failure::Operation(format!(
                "the answer is on {0}, but the hub was not told ({reason}); \
                 `multiverse pickers --answer {0}` tries that again",
                recorded.item
            ))
        },
    )?;
    println!(
        "left for the hub: {}.",
        hub_state(config, &binary()).waiting_reason(&row.project)
    );
    Ok(())
}

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let config = super::load_config(args)?;
    if let Some(card) = args.get_one::<String>("answer") {
        return answer_decision(&config, card);
    }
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
                title: "Which fix ships first?".into(),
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
            },
        }
    }

    /// The typed lines, what came back, and everything the human was shown.
    fn ask_with(typed: &str) -> (Option<String>, String) {
        let mut out = Vec::new();
        let answer = ask_human(&mut typed.as_bytes(), &mut out, &decision(), || {}).unwrap();
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_confirmed_answer_is_returned_exactly_as_typed() {
        let (answer, shown) = ask_with("2\ny\n");
        assert_eq!(answer.as_deref(), Some("2"));
        assert!(shown.contains("  2. the tests (recommended)\n"), "{shown}");
        assert!(shown.contains("  option 2: the tests\n"), "{shown}");

        let (answer, shown) = ask_with("  neither, wait for \"Friday\"  \ny\n");
        assert_eq!(answer.as_deref(), Some("  neither, wait for \"Friday\"  "));
        assert!(!shown.contains("  option "), "{shown}");
    }

    #[test]
    fn anything_but_a_finished_yes_cancels() {
        for typed in [
            "", "\n", "  \n", "2", "2\n", "2\n\n", "2\nn\n", "2\ny", "2\n2\n",
        ] {
            assert_eq!(ask_with(typed).0, None, "{typed:?}");
        }
    }

    #[test]
    fn a_number_that_is_no_option_and_a_line_that_would_not_show_are_asked_again() {
        let long = "x".repeat(backlog::MAX_BODY_BYTES + 1);
        let longer = "x".repeat(3 * backlog::MAX_BODY_BYTES);
        for bad in [
            "0",
            "3",
            "99999999999999999999999",
            "the \u{1b}[Dtests",
            "a\tb",
            &long,
            &longer,
        ] {
            let (answer, shown) = ask_with(&format!("{bad}\n1\ny\n"));
            assert_eq!(answer.as_deref(), Some("1"), "{bad:?}: {shown}");
            assert_eq!(
                shown.matches("empty cancels").count(),
                2,
                "{bad:?}: {shown}"
            );
        }
    }

    #[test]
    fn a_line_is_kept_up_to_what_a_card_holds_and_dropped_whole_past_it() {
        let fits = "x".repeat(backlog::MAX_BODY_BYTES);
        for end in ["\n", "\r\n"] {
            let typed = format!("{fits}{end}{fits}x{end}{fits}{fits}{end}next{end}{fits}{fits}");
            let mut input = typed.as_bytes();
            let mut read = || read_typed_line(&mut input).unwrap();
            assert_eq!(read(), TypedLine::Text(fits.clone()));
            assert_eq!(read(), TypedLine::TooLong);
            assert_eq!(read(), TypedLine::TooLong);
            assert_eq!(read(), TypedLine::Text("next".into()));
            assert_eq!(read(), TypedLine::TooLong);
            assert_eq!(read(), TypedLine::Ended);
        }
    }

    /// The limit counts bytes, so it can fall inside a character. That line is
    /// dropped whole, and the one after it is still read from its start.
    #[test]
    fn a_character_may_end_at_the_limit_but_not_cross_it() {
        let next = "caf\u{e9} \u{1f980}";
        for end in ["\n", "\r\n"] {
            // The last is also cut in half where the bounded read stops.
            for last in ["\u{e9}", "\u{20ac}", "\u{1f980}"] {
                let read_two = |line: &str| {
                    let typed = format!("{line}{end}{next}{end}");
                    let mut input = typed.as_bytes();
                    let first = read_typed_line(&mut input).unwrap();
                    (first, read_typed_line(&mut input).unwrap())
                };
                let next = || TypedLine::Text(next.into());

                let ends_at = "x".repeat(backlog::MAX_BODY_BYTES - last.len()) + last;
                assert_eq!(ends_at.len(), backlog::MAX_BODY_BYTES);
                assert_eq!(read_two(&ends_at), (TypedLine::Text(ends_at), next()));

                let crosses = "x".repeat(backlog::MAX_BODY_BYTES - 1) + last;
                assert!(!crosses.is_char_boundary(backlog::MAX_BODY_BYTES));
                assert_eq!(read_two(&crosses), (TypedLine::TooLong, next()));
            }
        }
    }

    #[test]
    fn what_looks_like_a_secret_is_asked_again_and_never_offered_for_confirmation() {
        let secret = format!("use sk-ant-{}", "a1B2c3D4e5".repeat(5));
        assert_ne!(
            mv_core::redact::redact_text(&secret),
            secret,
            "the fixture must look like a secret"
        );
        let (answer, shown) = ask_with(&format!("{secret}\nask the admin\ny\n"));
        assert_eq!(answer.as_deref(), Some("ask the admin"));
        assert!(shown.contains("looks like it holds a secret"), "{shown}");
        assert!(!shown.contains("sk-ant-"), "{shown}");
        assert_eq!(shown.matches("Record it?").count(), 1, "{shown}");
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
        let line = "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: \
                    \"<answer>\"";
        assert!(notice.contains(&format!("`{line}`")), "{notice}");
        assert!(notice.contains("is unverified and is not the human's words"));
        // The form it gives is the one that counts, once the answer is in it.
        let sent = line.replace("<answer>", "2");
        assert!(passes_on(&sent, card, &recorded("2")));
        // The notice never counts itself, not even for that very text.
        assert!(!passes_on(&notice, card, &recorded("<answer>")));

        // The hub's own card is not passed on to anyone.
        let own = hub_notice(HUB_PROJECT_NAME, card, when);
        assert!(own.contains("is yours to act on"), "{own}");
        assert!(!own.contains(RELAY_MARKER), "{own}");
    }

    fn recorded(note: &str) -> Annotation {
        Annotation {
            note: note.into(),
            by: backlog::HUMAN.into(),
            when: "2026-12-29T10:05:00+00:00".into(),
        }
    }

    #[test]
    fn only_the_documented_line_with_this_very_answer_passes_it_on() {
        let answer = recorded("2");
        let passed = |relay: &str| passes_on(relay, "20261229-b-abc123", &answer);
        let line = "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: \"2\"";
        for relay in [
            line.to_owned(),
            format!("{line}\n"),
            format!("From the decision queue:\n{line}\nHub note: go ahead."),
            // One message may pass on several answers, or name the line first.
            format!("{} \n{line}", line.replace("\"2\"", "\"1\"")),
            format!("not yet: {line}\n{line}"),
        ] {
            assert!(passed(&relay), "{relay:?}");
        }
        for relay in [
            // Every field, in another order or with words in between.
            "HUMAN (verbatim, via hub) 20261229-b-abc123 2026-12-29T10:05:00+00:00: \"2\"",
            "HUMAN (verbatim, via hub) note about 20261229-b-abc123; original answer was \
             recorded at 2026-12-29T10:05:00+00:00: \"2\"",
            "HUMAN (verbatim, via hub) at 2026-12-29T10:05:00+00:00 20261229-b-abc123: \"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 on 20261229-b-abc123: \"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: says \"2\"",
            "HUMAN (verbatim, via hub)\n2026-12-29T10:05:00+00:00 20261229-b-abc123: \"2\"",
            // Another answer, time or card.
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: \"1\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: \"2.\"",
            "HUMAN (verbatim, via hub) 2026-12-29T09:00:00+00:00 20261229-b-abc123: \"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-def456: \"2\"",
            // A part or a separator missing.
            "HUMAN (verbatim, via hub) 20261229-b-abc123: \"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00: \"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123 \"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123:\"2\"",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: 2",
            "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123",
        ] {
            assert!(!passed(relay), "{relay:?}");
        }
        // The line itself, but not alone on its line.
        for relay in [
            format!("Not decided: {line}"),
            format!(" {line}"),
            format!("> {line}"),
            format!("{line} or \"1\""),
            format!("{line}."),
        ] {
            assert!(!passed(&relay), "{relay:?}");
        }
    }

    #[test]
    fn an_answer_is_passed_on_as_recorded_or_not_at_all() {
        let line = |note: &str| {
            format!(
                "HUMAN (verbatim, via hub) 2026-12-29T10:05:00+00:00 20261229-b-abc123: \"{note}\""
            )
        };
        let passed =
            |relay: &str, note: &str| passes_on(relay, "20261229-b-abc123", &recorded(note));

        // Quotes and backslashes are not escaped, and nothing is trimmed.
        for (note, altered) in [
            ("wait for \"Friday\"", "wait for \\\"Friday\\\""),
            ("it's C:\\new", "it's C:\\\\new"),
            ("  neither  ", "neither"),
            ("caf\u{e9} & $HOME `x`", "caf\\u00e9 & $HOME `x`"),
            // `backlog answer` can record more than one line.
            ("the parser\nthen the tests", "the parser\\nthen the tests"),
        ] {
            assert!(passed(&line(note), note), "{note:?}");
            assert!(!passed(&line(altered), note), "{altered:?}");
        }
        // A longer answer that starts or ends like this one is another answer.
        assert!(!passed(&line("2\" or \"1"), "2"));
        assert!(!passed(&line("1\" or \"2"), "2"));

        // Redaction leaves this answer alone, but not the line around it: the
        // closing quote reads as the option's value.
        let note = "use --password ";
        assert_eq!(mv_core::redact::redact_text(note), note);
        let stored = mv_core::redact::redact_text(&line(note));
        assert_ne!(stored, line(note));
        assert!(!passed(&stored, note), "{stored:?}");
    }

    #[test]
    fn keys_typed_before_the_confirmation_is_shown_are_discarded_first() {
        struct Shared<'a>(&'a std::cell::RefCell<Vec<u8>>);
        impl Write for Shared<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let shown = std::cell::RefCell::new(Vec::new());
        let at_discard = std::cell::RefCell::new(Vec::new());
        ask_human(
            &mut "2\ny\n".as_bytes(),
            &mut Shared(&shown),
            &decision(),
            || {
                at_discard
                    .borrow_mut()
                    .push(String::from_utf8(shown.borrow().clone()).unwrap());
            },
        )
        .unwrap();
        let at_discard = at_discard.into_inner();
        assert_eq!(at_discard.len(), 1);
        assert!(at_discard[0].contains("empty cancels"));
        assert!(!at_discard[0].contains("Record it?"));
    }

    #[test]
    fn a_waiting_answer_says_what_it_waits_for() {
        let mut row = decision();
        assert!(render_decisions(&[decision()], None)
            .starts_with("d1  sandbox  20261229-b-abc123  open  "));
        row.card.annotations.push(Annotation {
            note: "2".into(),
            by: backlog::HUMAN.into(),
            when: "2026-12-29T11:00:00+00:00".into(),
        });
        for (hub, reason) in [
            (HubState::Up, "has not passed it on yet"),
            (HubState::Down, "the hub is down"),
            (HubState::Unknown, "state is unknown"),
            (HubState::NotConfigured, "no hub project"),
        ] {
            let text = render_decisions(std::slice::from_ref(&row), Some(hub));
            assert!(text.contains("  waiting  "), "{text}");
            assert!(text.contains(reason), "{text}");
        }
        row.sent = true;
        let text = render_decisions(&[row], None);
        assert!(text.contains("  sent  "), "{text}");
    }
}
