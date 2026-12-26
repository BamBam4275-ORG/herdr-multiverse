//! Card `20261226-b-a5a25c` Step 1: `multiverse pickers` lists panes with
//! an open picker (Herdr `blocked`, or a visible AskUserQuestion / menu
//! footer including `done`+menu) and `--focus` runs `herdr agent focus`
//! only. Never `agent prompt`, never send-keys, never dismisses the
//! picker. Driven against the repository's `fake-herdr`.
//!
//! Run with `cargo test -p mv-cli --test pickers --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::Value;
use support::{assert_code, stderr, stdout, Sandbox};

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
