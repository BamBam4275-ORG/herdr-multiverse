//! `multiverse pickers`: one list of panes that currently show an open
//! picker (AskUserQuestion / menu footer, or Herdr `blocked`). Selecting
//! a row focuses that pane. Never answers, never mails, never types into
//! the target pane, never dismisses the picker.
//!
//! One `herdr agent list`, then one `pane read --source visible` per live
//! agent. A pane is listed when its status is `blocked` **or** its tail
//! matches [`mv_engine::runner::pane_has_open_menu`] /
//! [`super::sweep::parse_orchestrator_picker`] (the `done`+menu case).
//! `--focus N` / `--focus PANE` runs [`mv_engine::mv_herdr::argv::pane_focus`]
//! only. `--watch` is not implemented yet.

use std::collections::HashMap;
use std::path::Path;

use clap::ArgMatches;
use mv_config::load::Config;
use mv_engine::mv_herdr::listing::{parse_herdr_listing, HerdrListing, NeedsCwd};
use mv_engine::runner::pane_has_open_menu;

use super::board_data::herdr_binary;
use super::sweep::parse_orchestrator_picker;
use super::{project_for_path, run_herdr};
use crate::exit::Failure;

const QUESTION_MAX_CHARS: usize = 72;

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
    super::project_for_path(config, &canonical)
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
    let output = run_herdr(mv_engine::mv_herdr::argv::pane_focus(pane_id), binary)
        .map_err(|error| Failure::Operation(format!("herdr pane focus failed: {error}")))?;
    if output.returncode != 0 {
        return Err(Failure::Operation(format!(
            "herdr pane focus exited {}",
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

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let config = super::load_config(args)?;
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
mod tests {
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
}
