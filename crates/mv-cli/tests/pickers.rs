//! Card `20261226-b-a5a25c` Step 1: `multiverse pickers` lists panes with
//! an open picker (Herdr `blocked`, or a visible AskUserQuestion / menu
//! footer including `done`+menu) and `--focus` runs `herdr agent focus`
//! only. Never `agent prompt`, never send-keys, never dismisses the
//! picker. Driven against the repository's `fake-herdr`.
//!
//! Card `20261229-b-7049ce`: `--decisions` lists every project's `asked`
//! cards and `--answer` records a confirmed answer on one. The answering
//! tests run the real binary on a pseudo-terminal, since it refuses to
//! answer anywhere else. That they can is why the terminal is a guard
//! against accidents and not proof that a person answered.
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

/// Runs `argv[1]` with the arguments after the steps on a pseudo-terminal.
/// Steps: `expect` output, `type` keys, `run` another command meanwhile.
/// Prints what the terminal showed and exits with the child's exit code.
const TERMINAL: &str = r#"
import json, os, pty, select, subprocess, sys, time
binary, steps, args = sys.argv[1], json.loads(sys.argv[2]), sys.argv[3:]
master, slave = pty.openpty()
proc = subprocess.Popen([binary, *args], stdin=slave, stdout=slave, stderr=slave)
seen, at, deadline = b'', 0, time.monotonic() + 60
def pump(timeout):
    global seen
    ready = select.select([master], [], [], timeout)[0]
    if ready:
        seen += os.read(master, 65536)
    return bool(ready)
try:
    for kind, value in steps:
        if kind == 'expect':
            while value.encode() not in seen[at:]:
                ended = proc.poll() is not None
                if not pump(0.05) and ended:
                    sys.exit('exited before %r: %r' % (value, seen))
                if time.monotonic() > deadline:
                    sys.exit('never showed %r: %r' % (value, seen))
            at = seen.index(value.encode(), at) + len(value.encode())
        elif kind == 'type':
            os.write(master, value.encode())
        else:
            subprocess.run([binary, *value], check=True, stdout=subprocess.DEVNULL)
    while proc.poll() is None:
        pump(0.05)
        if time.monotonic() > deadline:
            sys.exit('never exited: %r' % seen)
    while pump(0):
        pass
finally:
    if proc.poll() is None:
        proc.kill()
    proc.wait()
sys.stdout.write(seen.decode().replace('\r\n', '\n'))
sys.exit(proc.returncode)
"#;

const ASKED: &str = "empty cancels: ";
const CONFIRM: &str = "anything else cancels: ";

fn on_a_terminal(
    sandbox: &Sandbox,
    envs: &[(&str, &str)],
    steps: Value,
    args: &[&str],
) -> std::process::Output {
    on_a_terminal_in(&sandbox.project, sandbox, envs, steps, args)
}

fn on_a_terminal_in(
    cwd: &Path,
    sandbox: &Sandbox,
    envs: &[(&str, &str)],
    steps: Value,
    args: &[&str],
) -> std::process::Output {
    let binary = Path::new(env!("CARGO_BIN_EXE_multiverse"));
    run_on_a_terminal(binary, cwd, sandbox, envs, steps, args)
}

fn run_on_a_terminal(
    program: &Path,
    cwd: &Path,
    sandbox: &Sandbox,
    envs: &[(&str, &str)],
    steps: Value,
    args: &[&str],
) -> std::process::Output {
    sandbox
        .command("python3")
        .current_dir(cwd)
        .envs(envs.iter().copied())
        .args(["-c", TERMINAL])
        .arg(program)
        .arg(steps.to_string())
        .args(args)
        .output()
        .expect("run the terminal driver with python3")
}

/// Answer `card` with `text` and confirm it.
fn answer(sandbox: &Sandbox, card: &str, text: &str) -> std::process::Output {
    on_a_terminal(
        sandbox,
        &[],
        json!([
            ["expect", ASKED],
            ["type", format!("{text}\n")],
            ["expect", CONFIRM],
            ["type", "y\n"],
        ]),
        &["pickers", "--answer", card],
    )
}

fn file_card(root: &Path, project: &str, question: &str, when: OffsetDateTime) -> BacklogItem {
    let options = ["the parser".to_string(), "the tests".to_string()];
    backlog::ask(
        root,
        question,
        &options,
        2,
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

fn human_notes(root: &Path, id: &str) -> Vec<String> {
    card_now(root, id)
        .annotations
        .into_iter()
        .filter(|annotation| annotation.by == "human")
        .map(|annotation| annotation.note)
        .collect()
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

/// `--answer` where no question may be shown: nothing is typed.
fn answer_unasked(sandbox: &Sandbox, card: &str) -> std::process::Output {
    on_a_terminal(sandbox, &[], json!([]), &["pickers", "--answer", card])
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

#[test]
fn an_option_number_is_confirmed_recorded_and_left_for_a_hub_that_is_down() {
    let sandbox = Sandbox::new();
    let (hub, claim) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let calls_path = sandbox.root.join("calls.jsonl");

    let output = on_a_terminal(
        &sandbox,
        &[
            ("MV_FAKE_HERDR_CALLS", calls_path.to_str().unwrap()),
            // Even a pane that inherited the hub's own token must not sign.
            (mv_state::nexus_claim::TOKEN_ENV, claim.token.as_str()),
        ],
        json!([
            ["expect", "Which fix?"],
            ["expect", "2. the tests (recommended)"],
            ["expect", ASKED],
            ["type", "2\n"],
            ["expect", "option 2: the tests"],
            ["expect", CONFIRM],
            ["type", "y\n"],
        ]),
        &["pickers", "--answer", &card.item],
    );
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("the hub is down"),
        "{}",
        stdout(&output)
    );

    assert_eq!(human_notes(&sandbox.project, &card.item), ["2"]);
    assert_eq!(card_now(&sandbox.project, &card.item).state, "asked");

    // The hub finds a pointer in its inbox, not a signed answer.
    let inbox = ProjectLog::open(HUB_PROJECT_NAME, &hub)
        .inbox_messages()
        .unwrap();
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    assert!(!inbox[0].nexus_verified);
    assert!(!inbox[0].ask);
    // It gives the exact line to send, with no answer in it.
    let answered_at = card_now(&sandbox.project, &card.item).annotations[0]
        .when
        .clone();
    let form = format!(
        "`HUMAN (verbatim, via hub) {answered_at} {}: \"<answer>\"`",
        card.item
    );
    assert!(inbox[0].body.contains(&form), "{}", inbox[0].body);
    assert!(inbox[0].body.contains("unverified"), "{}", inbox[0].body);
    assert!(!inbox[0].body.contains("\"2\""), "{}", inbox[0].body);
    // The project is sent nothing: that is the hub's to do.
    assert!(ProjectLog::open("sandbox", &sandbox.project)
        .inbox_messages()
        .unwrap()
        .is_empty());

    // Herdr is only ever asked who is there.
    let calls = read_calls(&calls_path);
    assert!(!calls.is_empty());
    assert!(
        calls.iter().all(|call| call[..2] == ["agent", "list"]),
        "{calls:?}"
    );

    let report = decisions(&sandbox);
    assert_eq!(report["hub"], "down");
    assert_eq!(report["decisions"][0]["state"], "waiting");
    assert_eq!(report["decisions"][0]["answer"], "2");
    let listed = stdout(&sandbox.cli(&["pickers", "--decisions"]));
    assert!(listed.contains("  waiting  "), "{listed}");
    assert!(listed.contains("the hub is down"), "{listed}");
}

#[test]
fn free_text_is_recorded_exactly() {
    let sandbox = Sandbox::new();
    claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let text = "neither:  wait for \"Friday\" & ask caf\u{e9} $HOME \\n";
    assert_code(&answer(&sandbox, &card.item, text), 0);
    assert_eq!(human_notes(&sandbox.project, &card.item), [text]);
}

#[test]
fn what_looks_like_a_secret_is_stored_nowhere_and_asked_again() {
    let sandbox = Sandbox::new();
    claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let output = on_a_terminal(
        &sandbox,
        &[],
        json!([
            ["expect", ASKED],
            ["type", "use password=topsecretvalue\n"],
            ["expect", "looks like it holds a secret"],
            ["expect", ASKED],
            ["type", "ask the admin\n"],
            ["expect", CONFIRM],
            ["type", "y\n"],
        ]),
        &["pickers", "--answer", &card.item],
    );
    assert_code(&output, 0);
    assert_eq!(human_notes(&sandbox.project, &card.item), ["ask the admin"]);
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(!log.contains("password"), "{log}");
}

#[test]
fn without_a_yes_nothing_is_written() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    for steps in [
        json!([["expect", ASKED], ["type", "\n"]]),
        json!([
            ["expect", ASKED],
            ["type", "2\n"],
            ["expect", CONFIRM],
            ["type", "n\n"]
        ]),
    ] {
        let output = on_a_terminal(&sandbox, &[], steps, &["pickers", "--answer", &card.item]);
        assert_code(&output, 0);
        assert!(stdout(&output).contains("nothing was written"));
    }
    assert_eq!(card_now(&sandbox.project, &card.item), card);
    assert!(ProjectLog::open(HUB_PROJECT_NAME, &hub)
        .inbox_messages()
        .unwrap()
        .is_empty());
}

#[test]
fn a_yes_typed_before_the_confirmation_is_shown_does_not_count() {
    let sandbox = Sandbox::new();
    claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let output = on_a_terminal(
        &sandbox,
        &[],
        // One paste: the answer and a `y` arrive together.
        json!([
            ["expect", ASKED],
            ["type", "2\ny\n"],
            ["expect", CONFIRM],
            ["type", "n\n"]
        ]),
        &["pickers", "--answer", &card.item],
    );
    assert_code(&output, 0);
    assert_eq!(card_now(&sandbox.project, &card.item), card);
}

#[test]
fn an_answer_that_lost_a_race_is_refused_and_changes_nothing() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let id = "CARD";
    let done = json!(["backlog", "done", id, "--evidence", "decided elsewhere"]);
    for (meanwhile, refusal, notes) in [
        (
            json!([["backlog", "answer", id, "--note", "the other one"]]),
            "already answered",
            vec!["the other one"],
        ),
        (json!([done]), "is 'done', not asked", vec![]),
        // The very same question again is still not the one that was shown.
        (
            json!([
                done,
                ["backlog", "reopen", id],
                [
                    "backlog",
                    "mark-asked",
                    id,
                    "--option",
                    "the parser",
                    "--option",
                    "the tests",
                    "--recommend",
                    "2"
                ],
            ]),
            "changed after it was shown",
            vec![],
        ),
    ] {
        let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
        let mut steps = vec![
            json!(["expect", ASKED]),
            json!(["type", "1\n"]),
            json!(["expect", CONFIRM]),
        ];
        let meanwhile: Value =
            serde_json::from_str(&meanwhile.to_string().replace(id, &card.item)).unwrap();
        for command in meanwhile.as_array().unwrap() {
            steps.push(json!(["run", command]));
        }
        steps.push(json!(["type", "y\n"]));
        let output = on_a_terminal(
            &sandbox,
            &[],
            Value::from(steps),
            &["pickers", "--answer", &card.item],
        );
        assert_code(&output, 1);
        assert!(stdout(&output).contains(refusal), "{}", stdout(&output));
        assert!(stdout(&output).contains("nothing was written"));
        assert_eq!(human_notes(&sandbox.project, &card.item), notes);
    }
    assert!(hub_inbox(&hub).is_empty());

    // And from a list printed before the card was closed.
    let closed = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    backlog::done(&sandbox.project, &closed.item, "", None).unwrap();
    let late = answer_unasked(&sandbox, &closed.item);
    assert_code(&late, 1);
    assert!(
        stdout(&late).contains("nothing was written"),
        "{}",
        stdout(&late)
    );
}

#[test]
fn a_note_added_while_the_question_is_on_screen_refuses_the_answer() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let note = "the parser fix landed meanwhile";
    let output = on_a_terminal(
        &sandbox,
        &[],
        json!([
            ["expect", ASKED],
            ["run", ["backlog", "annotate", card.item, "--note", note]],
            ["type", "1\n"],
            ["expect", CONFIRM],
            ["type", "y\n"],
        ]),
        &["pickers", "--answer", &card.item],
    );
    assert_code(&output, 1);
    let shown = stdout(&output);
    assert!(shown.contains("changed after it was shown"), "{shown}");
    assert!(shown.contains("nothing was written"), "{shown}");

    let now = card_now(&sandbox.project, &card.item);
    assert_eq!(now.annotations.len(), 1, "{now:?}");
    assert_eq!(now.annotations[0].note, note);
    assert_ne!(now.annotations[0].by, "human");
    assert!(hub_inbox(&hub).is_empty());
}

#[test]
fn a_lost_hub_notice_is_written_again_once_and_no_new_answer_is_taken() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");

    // The answer reached the card and the process died before the notice.
    let lost = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    backlog::answer(&sandbox.project, &lost, "2", Some(LATE)).unwrap();
    assert!(hub_inbox(&hub).is_empty());

    let repaired = answer_unasked(&sandbox, &lost.item);
    assert_code(&repaired, 0);
    let shown = stdout(&repaired);
    assert!(shown.contains("no new answer was taken"), "{shown}");
    assert!(shown.contains("written again"), "{shown}");
    assert!(!shown.contains(ASKED), "{shown}");
    let inbox = hub_inbox(&hub);
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    assert!(inbox[0].body.contains(&lost.item), "{}", inbox[0].body);
    assert!(!inbox[0].nexus_verified);

    // The usual path leaves the same notice, and a later note on the card
    // does not make it look like another one.
    let told = file_card(&sandbox.project, "sandbox", "And then?", EARLY);
    assert_code(&answer(&sandbox, &told.item, "1"), 0);
    for card in [&lost, &told] {
        backlog::append_annotation_if_absent(
            &sandbox.project,
            &card.item,
            "sandbox",
            "seen",
            Some(LATE + time::Duration::days(1)),
        )
        .unwrap();
        let again = answer_unasked(&sandbox, &card.item);
        assert_code(&again, 0);
        assert!(
            stdout(&again).contains("already has the notice"),
            "{}",
            stdout(&again)
        );
    }
    assert_eq!(hub_inbox(&hub).len(), 2);
    assert_eq!(human_notes(&sandbox.project, &lost.item), ["2"]);
    assert_eq!(human_notes(&sandbox.project, &told.item), ["1"]);
}

#[test]
fn an_answer_from_before_the_card_was_reopened_is_not_pointed_at_again() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    backlog::answer(&sandbox.project, &card, "2", Some(LATE)).unwrap();
    backlog::done(&sandbox.project, &card.item, "", None).unwrap();
    backlog::reopen(&sandbox.project, &card.item, "sandbox", None).unwrap();
    backlog::mark_asked(&sandbox.project, &card.item, &card.options, 2, None).unwrap();
    let output = answer_unasked(&sandbox, &card.item);
    assert_code(&output, 1);
    assert!(
        stdout(&output).contains("before it was reopened; nothing was written"),
        "{}",
        stdout(&output)
    );
    assert!(hub_inbox(&hub).is_empty());
}

#[test]
fn an_agent_is_refused_before_it_sees_the_question() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let agent_pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    let lane = sandbox
        .project
        .join(".multiverse/worktrees/20261229-builder-abc123/src");
    fs::create_dir_all(&lane).unwrap();
    let failing = failing_herdr(&sandbox);
    let project = sandbox.project.as_path();

    for (cwd, env, reason) in [
        (
            project,
            ("MULTIVERSE_TASK_ID", "20261229-builder-abc123"),
            "MULTIVERSE_TASK_ID is set",
        ),
        (
            lane.as_path(),
            ("HERDR_PANE_ID", "w52:p1"),
            "inside .multiverse/worktrees",
        ),
        (
            project,
            ("HERDR_PANE_ID", agent_pane.as_str()),
            "Herdr lists an agent in this pane",
        ),
        (
            project,
            ("HERDR_BIN_PATH", failing.to_str().unwrap()),
            "could not check whether this pane",
        ),
    ] {
        let output = on_a_terminal_in(
            cwd,
            &sandbox,
            &[env],
            json!([]),
            &["pickers", "--answer", &card.item],
        );
        assert_code(&output, 1);
        let shown = stdout(&output);
        assert!(shown.contains(reason), "{reason}: {shown}");
        assert!(shown.contains("nothing was written"), "{shown}");
        assert!(!shown.contains("Which fix?"), "{shown}");
    }
    assert_eq!(card_now(&sandbox.project, &card.item), card);
    assert!(hub_inbox(&hub).is_empty());

    // The same pane list lets a pane without an agent through.
    assert_code(&answer(&sandbox, &card.item, "1"), 0);
}

/// The `multiverse-pickers` action, as Herdr runs it: the pane it opened.
fn open_pickers_pane(sandbox: &Sandbox, plugin: &Path) -> String {
    let output = sandbox
        .command(plugin.join("scripts/open-pickers.sh"))
        .current_dir(plugin)
        .output()
        .unwrap();
    assert_code(&output, 0);
    let shown = stdout(&output);
    let reply = shown.lines().last().expect("Herdr's reply");
    let reply: Value = serde_json::from_str(reply).expect("JSON reply");
    assert_eq!(reply["result"]["entrypoint"], "pickers");
    reply["result"]["pane"]["pane_id"]
        .as_str()
        .expect("plugin pane open returns a pane id")
        .to_string()
}

/// Herdr can give a new pane the id of a closed one. What an agent did under
/// that id must not keep a person from answering in the pane that has it now.
#[test]
fn the_pickers_pane_answers_under_a_pane_id_an_agent_used_before() {
    let sandbox = Sandbox::new();
    let (hub, _) = claimed_hub(&sandbox, "w9:p9");
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);

    // A linked plugin checkout whose bin/ is the real binary.
    let plugin = sandbox.root.join("plugin");
    fs::create_dir_all(plugin.join("scripts")).unwrap();
    fs::create_dir_all(plugin.join("bin")).unwrap();
    let scripts = support::manifest_dir().join("../../scripts");
    for script in ["open-pickers.sh", "pickers-pane.sh", "plugin-action.sh"] {
        fs::copy(scripts.join(script), plugin.join("scripts").join(script)).unwrap();
    }
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_multiverse"),
        plugin.join("bin/multiverse"),
    )
    .unwrap();
    // The shell the pane leaves behind ends at once.
    let shell = sandbox.root.join("shell.sh");
    fs::write(&shell, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();

    let pane = open_pickers_pane(&sandbox, &plugin);
    let in_pane = [
        ("HERDR_PANE_ID", pane.as_str()),
        ("SHELL", shell.to_str().unwrap()),
    ];

    // While an agent holds the id, the command refuses.
    sandbox.herdr(&[
        "agent",
        "start",
        "sandbox-buil-ts",
        "--pane",
        &pane,
        "--kind",
        "codex",
    ]);
    let held = on_a_terminal(
        &sandbox,
        &in_pane,
        json!([]),
        &["pickers", "--answer", &card.item],
    );
    assert_code(&held, 1);
    assert!(
        stdout(&held).contains("Herdr lists an agent in this pane"),
        "{}",
        stdout(&held)
    );

    // The agent's pane closes and the action opens another under its id. The
    // fake counts ids up, so step it back to the one it gave last.
    sandbox.herdr(&["pane", "close", &pane]);
    let mut state = read_fake_state(&sandbox);
    state["next_pane"] = json!(state["next_pane"].as_u64().unwrap() - 1);
    write_fake_state(&sandbox, &state);
    assert_eq!(open_pickers_pane(&sandbox, &plugin), pane);

    let output = run_on_a_terminal(
        &plugin.join("scripts/pickers-pane.sh"),
        &plugin,
        &sandbox,
        &in_pane,
        json!([
            ["expect", "or q to quit: "],
            ["type", "d1\n"],
            ["expect", "Which fix?"],
            ["expect", ASKED],
            ["type", "1\n"],
            ["expect", CONFIRM],
            ["type", "y\n"],
            ["expect", "recorded the answer"],
        ]),
        &[],
    );
    assert_code(&output, 0);
    assert_eq!(human_notes(&sandbox.project, &card.item), ["1"]);
    assert_eq!(hub_inbox(&hub).len(), 1);
}

#[test]
fn answering_needs_a_terminal_and_write_access() {
    let sandbox = Sandbox::new();
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    let piped = sandbox.cli(&["pickers", "--answer", &card.item]);
    assert_code(&piped, 1);
    assert!(
        stderr(&piped).contains("needs a terminal"),
        "{}",
        stderr(&piped)
    );
    let read_only = on_a_terminal(
        &sandbox,
        &[("MULTIVERSE_READ_ONLY", "1")],
        json!([]),
        &["pickers", "--answer", &card.item],
    );
    assert_code(&read_only, 1);
    assert!(
        stdout(&read_only).contains("MULTIVERSE_READ_ONLY"),
        "{}",
        stdout(&read_only)
    );
    assert_eq!(card_now(&sandbox.project, &card.item), card);
}

#[test]
fn an_answer_waits_until_the_hub_itself_sends_it() {
    let sandbox = Sandbox::new();
    let pane = start_agent(&sandbox, "hub", "hub-nexus");
    let (hub, claim) = claimed_hub(&sandbox, &pane);
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
    assert_code(&answer(&sandbox, &card.item, "1"), 0);
    let report = decisions(&sandbox);
    assert_eq!(report["hub"], "up");
    assert_eq!(report["decisions"][0]["state"], "waiting");

    let answered_at = report["decisions"][0]["answered_at"].as_str().unwrap();
    let relay = format!(
        "HUMAN (verbatim, via hub) {answered_at} {}: \"1\"",
        card.item
    );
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
    let marker = "HUMAN (verbatim, via hub)";
    send("unsigned", None, &relay);
    send("unmarked", token, &format!("{answered_at} {}", card.item));
    send("untimed", token, &format!("{marker} {}: \"1\"", card.item));
    send(
        "earlier",
        token,
        &format!("{marker} 2026-12-28T09:00:00+00:00 {}: \"wait\"", card.item),
    );
    send("uncarded", token, &format!("{marker} {answered_at}: \"1\""));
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
        &format!("{marker} {} {answered_at}: \"1\"", card.item),
    );
    send("other-answer", token, &relay.replace("\"1\"", "\"2\""));
    send("in-a-sentence", token, &format!("{relay} is not final"));
    assert_eq!(decisions(&sandbox)["decisions"][0]["state"], "waiting");

    send("relay", token, &format!("Decision queue:\n{relay}\nGo."));
    let report = decisions(&sandbox);
    assert_eq!(report["decisions"][0]["state"], "sent");
    assert_eq!(report["hub"], Value::Null);
    let told = hub_inbox(&hub).len();
    let late = answer_unasked(&sandbox, &card.item);
    assert_code(&late, 1);
    assert!(
        stdout(&late).contains("the hub passed it on; nothing was written"),
        "{}",
        stdout(&late)
    );
    assert_eq!(hub_inbox(&hub).len(), told);

    // Only closing the card takes it off the list.
    backlog::done(&sandbox.project, &card.item, "shipped", None).unwrap();
    assert_eq!(decisions(&sandbox)["decisions"], json!([]));

    // The line survives the mail with quotes in the answer. An answer that
    // redaction alters once it is in the line never counts as passed on.
    for (text, state) in [
        ("wait for \"Friday\" \\ caf\u{e9}", "sent"),
        ("use --password ", "waiting"),
    ] {
        let card = file_card(&sandbox.project, "sandbox", "And then?", EARLY);
        assert_code(&answer(&sandbox, &card.item, text), 0);
        let notice = hub_inbox(&hub).pop().unwrap().body;
        assert!(notice.contains(&card.item), "{notice}");
        assert!(!notice.contains(text), "{notice}");
        let row = decisions(&sandbox)["decisions"][0].clone();
        assert_eq!(row["answer"], text);
        let line = format!(
            "{marker} {} {}: \"{text}\"",
            row["answered_at"].as_str().unwrap(),
            card.item
        );
        send(&format!("relay-{}", card.item), token, &line);
        assert_eq!(decisions(&sandbox)["decisions"][0]["state"], state);
        backlog::done(&sandbox.project, &card.item, "", None).unwrap();
    }
}
