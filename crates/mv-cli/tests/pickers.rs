//! Card `20261226-b-a5a25c` Step 1: `multiverse pickers` lists panes with
//! an open picker (Herdr `blocked`, or a visible AskUserQuestion / menu
//! footer including `done`+menu) and `--focus` runs `herdr agent focus`
//! only. Never `agent prompt`, never send-keys, never dismisses the
//! picker. Driven against the repository's `fake-herdr`.
//!
//! Card `20261229-b-7049ce`: `--decisions` lists every project's `asked`
//! cards and what became of an answer given on the local page. Giving one is
//! tested in `tests/web.rs`.
//!
//! Run with `cargo test -p mv-cli --test pickers --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mv_state::activity::{self, ProjectLog, HUB_PROJECT_NAME};
use mv_state::backlog::{self, BacklogItem};
use mv_state::nexus_claim::Claim;
use serde_json::{json, Value};
use support::{assert_code, stderr, stdout, Sandbox};
use time::macros::datetime;
use time::OffsetDateTime;

const MENU: &str =
    include_str!("../../../tests/fixtures/sandbox-dialog/ask-user-question-menu.txt");

fn start_agent(sandbox: &Sandbox, label: &str, name: &str) -> String {
    let workspace = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        label,
        "--cwd",
        sandbox.project.to_str().unwrap(),
    ]);
    let workspace: Value = serde_json::from_slice(&workspace.stdout).expect("JSON reply");
    let pane = workspace["result"]["root_pane"]["pane_id"]
        .as_str()
        .expect("workspace create returns a root pane id")
        .to_string();
    sandbox.herdr(&["agent", "start", name, "--pane", &pane, "--kind", "codex"]);
    pane
}

fn fake_state_path(sandbox: &Sandbox) -> std::path::PathBuf {
    sandbox.root.join("fake-herdr.json")
}

fn read_fake_state(sandbox: &Sandbox) -> Value {
    serde_json::from_slice(&fs::read(fake_state_path(sandbox)).unwrap())
        .expect("MV_FAKE_HERDR_STATE must be JSON")
}

fn write_fake_state(sandbox: &Sandbox, state: &Value) {
    fs::write(fake_state_path(sandbox), serde_json::to_vec(state).unwrap()).unwrap();
}

fn set_agent_status(sandbox: &Sandbox, agent_name: &str, status: &str) {
    let mut state = read_fake_state(sandbox);
    let agent = state["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|agent| agent["name"].as_str() == Some(agent_name))
        .unwrap_or_else(|| panic!("no agent named {agent_name} in fake Herdr state"));
    agent["agent_status"] = Value::String(status.to_string());
    write_fake_state(sandbox, &state);
}

fn queue_menu(sandbox: &Sandbox) {
    let path = sandbox.root.join("ask-user-question-menu.txt");
    fs::write(&path, MENU).unwrap();
    sandbox.herdr(&["script", "queue-text", "--file", path.to_str().unwrap()]);
}

fn failing_herdr(sandbox: &Sandbox) -> std::path::PathBuf {
    let script = sandbox.root.join("failing-herdr.sh");
    fs::write(&script, "#!/bin/sh\necho 'herdr unavailable' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn read_calls(path: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn empty_list_prints_no_open_pickers() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["pickers"]);
    assert_code(&output, 0);
    assert_eq!(stdout(&output), "no open pickers\n");
}

#[test]
fn blocked_pane_is_listed_without_a_menu() {
    let sandbox = Sandbox::new();
    let pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    set_agent_status(&sandbox, "sandbox-buil-ts", "blocked");
    let output = sandbox.cli(&["pickers"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains(&pane), "{text}");
    assert!(text.contains("sandbox-buil-ts"), "{text}");
    assert!(!text.contains("no open pickers"), "{text}");
}

#[test]
fn done_plus_menu_is_listed() {
    let sandbox = Sandbox::new();
    queue_menu(&sandbox);
    let pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    set_agent_status(&sandbox, "sandbox-buil-ts", "done");
    let output = sandbox.cli(&["pickers"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains(&pane), "{text}");
    assert!(text.contains("Which fix should ship first?"), "{text}");
}

#[test]
fn non_menu_working_pane_is_omitted() {
    let sandbox = Sandbox::new();
    let pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    let output = sandbox.cli(&["pickers"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(!text.contains(&pane), "{text}");
    assert_eq!(text, "no open pickers\n");
}

#[test]
fn focus_runs_agent_focus_and_never_prompts() {
    let sandbox = Sandbox::new();
    let pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    set_agent_status(&sandbox, "sandbox-buil-ts", "blocked");
    let calls_path = sandbox.root.join("calls.jsonl");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", &calls_path)
        .args(["pickers", "--focus", "1"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains(&format!("focusing {pane}")),
        "{}",
        stdout(&output)
    );
    let calls = read_calls(&calls_path);
    assert!(
        calls.iter().any(|call| {
            call.first().map(String::as_str) == Some("agent")
                && call.get(1).map(String::as_str) == Some("focus")
                && call.get(2).map(String::as_str) == Some(pane.as_str())
        }),
        "expected agent focus {pane}: {calls:?}"
    );
    assert!(
        calls.iter().all(|call| {
            !(call.first().map(String::as_str) == Some("pane")
                && call.get(1).map(String::as_str) == Some("focus"))
        }),
        "focus must not use directional pane focus: {calls:?}"
    );
    assert!(
        calls.iter().all(|call| {
            !call
                .iter()
                .any(|part| part == "prompt" || part == "send-keys")
        }),
        "focus must never prompt: {calls:?}"
    );
}

#[test]
fn focus_by_pane_id_matches_the_listed_row() {
    let sandbox = Sandbox::new();
    let pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    set_agent_status(&sandbox, "sandbox-buil-ts", "blocked");
    let output = sandbox.cli(&["pickers", "--focus", &pane]);
    assert_code(&output, 0);
    assert!(stdout(&output).contains(&format!("focusing {pane}")));
}

#[test]
fn json_lists_pickers_without_a_prompt_field() {
    let sandbox = Sandbox::new();
    queue_menu(&sandbox);
    let pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    set_agent_status(&sandbox, "sandbox-buil-ts", "blocked");
    let output = sandbox.cli(&["pickers", "--json"]);
    assert_code(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["pickers"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{report}");
    assert_eq!(rows[0]["pane"], pane);
    assert_eq!(rows[0]["options"], 2);
    assert_eq!(rows[0]["question"], "Which fix should ship first?");
    assert!(!stdout(&output).contains("prompt"));
    assert!(!stdout(&output).contains("send-keys"));
}

#[test]
fn bad_focus_and_herdr_failure_exit_1() {
    let sandbox = Sandbox::new();
    let missing = sandbox.cli(&["pickers", "--focus", "1"]);
    assert_code(&missing, 1);
    assert!(
        stderr(&missing).contains("no open pickers"),
        "{}",
        stderr(&missing)
    );

    start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    set_agent_status(&sandbox, "sandbox-buil-ts", "blocked");
    let bad = sandbox.cli(&["pickers", "--focus", "9"]);
    assert_code(&bad, 1);
    assert!(stderr(&bad).contains("no picker 9"), "{}", stderr(&bad));
    let unknown = sandbox.cli(&["pickers", "--focus", "w9:p9"]);
    assert_code(&unknown, 1);
    assert!(
        stderr(&unknown).contains("has no open picker"),
        "{}",
        stderr(&unknown)
    );

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", failing_herdr(&sandbox))
        .args(["pickers"])
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(
        stderr(&output).contains("herdr agent list"),
        "{}",
        stderr(&output)
    );
}

// --- decisions -------------------------------------------------------------

const EARLY: OffsetDateTime = datetime!(2026-12-28 09:00:00 UTC);
const LATE: OffsetDateTime = datetime!(2026-12-29 09:00:00 UTC);

fn file_card(root: &Path, project: &str, question: &str, when: OffsetDateTime) -> BacklogItem {
    let options = ["the parser".to_string(), "the tests".to_string()];
    backlog::ask(
        root,
        question,
        &options,
        2,
        true,
        project,
        "",
        None,
        None,
        "P2",
        Some(when),
    )
    .unwrap()
}

fn card_now(root: &Path, id: &str) -> BacklogItem {
    backlog::read_items(root, false)
        .into_iter()
        .find(|item| item.item == id)
        .unwrap()
}

/// A configured hub whose claim names `pane`. Nothing is live in it unless
/// the test starts an agent there.
fn claimed_hub(sandbox: &Sandbox, pane: &str) -> (std::path::PathBuf, Claim) {
    let hub = sandbox.root.join("hub");
    fs::create_dir_all(&hub).unwrap();
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[projects.{HUB_PROJECT_NAME}]\npath = '{}'\n",
        hub.display()
    ));
    fs::write(config_path, config).unwrap();
    let claim = Claim::fresh(&hub, "w9", pane, "hub-nexus").unwrap();
    claim.write().unwrap();
    (hub, claim)
}

fn hub_inbox(hub: &Path) -> Vec<activity::MessageRecord> {
    ProjectLog::open(HUB_PROJECT_NAME, hub)
        .inbox_messages()
        .unwrap()
}

fn decisions(sandbox: &Sandbox) -> Value {
    let output = sandbox.cli(&["pickers", "--decisions", "--json"]);
    assert_code(&output, 0);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn decisions_are_listed_oldest_first_across_projects_and_only_on_request() {
    let sandbox = Sandbox::new();
    let empty = sandbox.cli(&["pickers", "--decisions"]);
    assert_code(&empty, 0);
    assert_eq!(stdout(&empty), "no open decisions\n");

    let late = file_card(&sandbox.project, "sandbox", "Second?", LATE);
    let early = file_card(&sandbox.recipient, "recipient", "First?", EARLY);
    let closed = file_card(&sandbox.project, "sandbox", "Closed?", EARLY);
    backlog::done(&sandbox.project, &closed.item, "", None).unwrap();

    let listed = sandbox.cli(&["pickers", "--decisions"]);
    assert_code(&listed, 0);
    assert_eq!(
        stdout(&listed),
        format!(
            "d1  recipient  {}  open  2026-12-28T09:00:00+00:00  First?\n\
             d2  sandbox  {}  open  2026-12-29T09:00:00+00:00  Second?\n",
            early.item, late.item
        )
    );

    // What scripts already read is untouched by an open decision.
    let plain = sandbox.cli(&["pickers"]);
    assert_code(&plain, 0);
    assert_eq!(stdout(&plain), "no open pickers\n");
    let plain = sandbox.cli(&["pickers", "--json"]);
    assert_code(&plain, 0);
    assert_eq!(stdout(&plain), "{\"pickers\":[]}\n");
}

#[test]
fn an_unreadable_backlog_is_reported_and_does_not_hide_the_other_projects() {
    let sandbox = Sandbox::new();
    let card = file_card(&sandbox.recipient, "recipient", "First?", EARLY);
    fs::create_dir_all(sandbox.project.join(".multiverse/routing.log")).unwrap();
    let output = sandbox.cli(&["pickers", "--decisions"]);
    assert_code(&output, 1);
    assert!(stdout(&output).contains(&card.item), "{}", stdout(&output));
    assert!(stderr(&output).contains("sandbox: "), "{}", stderr(&output));
}

/// Record `option` as the local page does, without its notice to the hub.
fn answer(sandbox: &Sandbox, card: &BacklogItem, option: usize) {
    backlog::answer(&sandbox.project, card, option, Some(LATE)).unwrap();
}

#[test]
fn a_page_answer_is_listed_as_waiting_for_a_hub_that_is_down() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    answer(&sandbox, &card, 2);
    assert_eq!(card_now(&sandbox.project, &card.item).state, "asked");

    let report = decisions(&sandbox);
    assert_eq!(report["hub"], "down");
    let row = &report["decisions"][0];
    assert_eq!(row["state"], "waiting");
    assert_eq!(row["answer"], "2");
    assert_eq!(row["answered_by"], "answered on the local page");
    let listed = stdout(&sandbox.cli(&["pickers", "--decisions"]));
    assert!(listed.contains("  waiting  "), "{listed}");
    assert!(listed.contains("answered on the local page"), "{listed}");
    assert!(listed.contains("the hub is down"), "{listed}");
    // The list only shows: it writes no notice either.
    assert!(hub_inbox(&hub).is_empty());
}

#[test]
fn what_the_project_recorded_itself_never_waits_for_the_hub() {
    let sandbox = Sandbox::new();
    claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let noted = sandbox.cli(&["backlog", "answer", &card.item, "--note", "the parser"]);
    assert_code(&noted, 0);
    let row = decisions(&sandbox)["decisions"][0].clone();
    assert_eq!(row["state"], "recorded");
    assert_eq!(row["answered_by"], "recorded by the project");
    let listed = stdout(&sandbox.cli(&["pickers", "--decisions"]));
    assert!(listed.contains("recorded by the project"), "{listed}");
    assert!(!listed.contains("waiting"), "{listed}");
}

#[test]
fn an_answer_from_before_the_card_was_reopened_does_not_wait() {
    let sandbox = Sandbox::new();
    claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    answer(&sandbox, &card, 2);
    backlog::done(&sandbox.project, &card.item, "", None).unwrap();
    backlog::reopen(&sandbox.project, &card.item, "sandbox", None).unwrap();
    backlog::mark_asked(&sandbox.project, &card.item, &card.options, 2, None).unwrap();
    assert_eq!(decisions(&sandbox)["decisions"][0]["state"], "open");
}

#[test]
fn there_is_no_answering_in_the_terminal() {
    let sandbox = Sandbox::new();
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    assert_code(&sandbox.cli(&["pickers", "--answer", &card.item]), 2);
    assert_eq!(card_now(&sandbox.project, &card.item), card);
}

#[test]
fn an_answer_waits_until_the_hub_itself_sends_it() {
    let sandbox = Sandbox::new();
    let pane = start_agent(&sandbox, "hub", "hub-nexus");
    let (hub, claim) = claimed_hub(&sandbox, &pane);
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    answer(&sandbox, &card, 1);
    let report = decisions(&sandbox);
    assert_eq!(report["hub"], "up");
    assert_eq!(report["decisions"][0]["state"], "waiting");

    let answered_at = report["decisions"][0]["answered_at"].as_str().unwrap();
    let relay = format!(
        "ANSWERED ON THE LOCAL PAGE {answered_at} {}: option 1, \"{}\"",
        card.item, card.options[0]
    );
    // The list gives the hub this very line.
    assert_eq!(report["decisions"][0]["pass_on"], relay);
    let send = |id: &str, token: Option<&str>, body: &str| {
        let log = ProjectLog::open("sandbox", &sandbox.project).with_nexus_sender(
            HUB_PROJECT_NAME,
            &hub,
            token,
        );
        activity::send_message(
            &log,
            id,
            HUB_PROJECT_NAME,
            "sandbox",
            body,
            false,
            None,
            true,
            &mv_core::redact::redact_text,
        )
        .unwrap();
    };
    // Not the hub passing this answer on: unsigned mail, and signed mail that
    // lacks the marker, the answer's time, or the card, or that has them all
    // but is not the documented line with this answer.
    let token = Some(claim.token.as_str());
    let marker = "ANSWERED ON THE LOCAL PAGE";
    send("unsigned", None, &relay);
    send("unmarked", token, &format!("{answered_at} {}", card.item));
    send(
        "as-the-human",
        token,
        &relay.replace(marker, "HUMAN (verbatim, via hub)"),
    );
    send(
        "untimed",
        token,
        &relay.replace(&format!("{answered_at} "), ""),
    );
    // The form before the option's text was in it.
    send(
        "number-only",
        token,
        &format!("{marker} {answered_at} {}: \"1\"", card.item),
    );
    send(
        "earlier",
        token,
        &relay.replace(answered_at, "2026-12-28T09:00:00+00:00"),
    );
    send(
        "uncarded",
        token,
        &relay.replace(&format!(" {}", card.item), ""),
    );
    send(
        "prose",
        token,
        &format!(
            "{marker} note about {}; original answer was recorded at {answered_at}",
            card.item
        ),
    );
    send(
        "reordered",
        token,
        &relay.replace(
            &format!("{answered_at} {}", card.item),
            &format!("{} {answered_at}", card.item),
        ),
    );
    send(
        "other-answer",
        token,
        &relay.replace("option 1", "option 2"),
    );
    send("in-a-sentence", token, &format!("{relay} is not final"));
    assert_eq!(decisions(&sandbox)["decisions"][0]["state"], "waiting");

    send("relay", token, &format!("Decision queue:\n{relay}\nGo."));
    let report = decisions(&sandbox);
    assert_eq!(report["decisions"][0]["state"], "sent");
    assert_eq!(report["decisions"][0]["pass_on"], Value::Null);
    assert_eq!(report["hub"], Value::Null);
    // Only closing the card takes it off the list.
    backlog::done(&sandbox.project, &card.item, "shipped", None).unwrap();
    assert_eq!(decisions(&sandbox)["decisions"], json!([]));
}
