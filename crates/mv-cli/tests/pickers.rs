//! Card `20261226-b-a5a25c` Step 1: `multiverse pickers` lists panes with
//! an open picker (Herdr `blocked`, or a visible AskUserQuestion / menu
//! footer including `done`+menu) and `--focus` runs `herdr agent focus`
//! only. Never `agent prompt`, never send-keys, never dismisses the
//! picker. Driven against the repository's `fake-herdr`.
//!
//! Card `20261229-b-7049ce`: `--decisions` lists every project's `asked`
//! cards and `--answer` records a confirmed answer on one. The answering
//! tests run the real binary on a pseudo-terminal, since it refuses to
//! answer anywhere else.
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
    sandbox
        .command("python3")
        .current_dir(&sandbox.project)
        .envs(envs.iter().copied())
        .args(["-c", TERMINAL, env!("CARGO_BIN_EXE_multiverse")])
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
    assert!(inbox[0].body.contains(&card.item), "{}", inbox[0].body);
    assert!(!inbox[0].body.contains("HUMAN ("), "{}", inbox[0].body);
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
    for (meanwhile, refusal, notes) in [
        (
            vec!["backlog", "answer", "--note", "the other one"],
            "already answered",
            vec!["the other one"],
        ),
        (
            vec!["backlog", "done", "--evidence", "decided elsewhere"],
            "is 'done', not asked",
            vec![],
        ),
    ] {
        let card = file_card(&sandbox.project, "sandbox", "Which fix?", EARLY);
        let mut meanwhile = meanwhile;
        meanwhile.insert(2, &card.item);
        let output = on_a_terminal(
            &sandbox,
            &[],
            json!([
                ["expect", ASKED],
                ["type", "1\n"],
                ["expect", CONFIRM],
                ["run", meanwhile],
                ["type", "y\n"],
            ]),
            &["pickers", "--answer", &card.item],
        );
        assert_code(&output, 1);
        assert!(stdout(&output).contains(refusal), "{}", stdout(&output));
        assert!(stdout(&output).contains("nothing was written"));
        assert_eq!(human_notes(&sandbox.project, &card.item), notes);

        // And from a list printed before the card moved on.
        let late = on_a_terminal(
            &sandbox,
            &[],
            json!([]),
            &["pickers", "--answer", &card.item],
        );
        assert_code(&late, 1);
        assert!(
            stdout(&late).contains("nothing was written"),
            "{}",
            stdout(&late)
        );
    }
    assert!(ProjectLog::open(HUB_PROJECT_NAME, &hub)
        .inbox_messages()
        .unwrap()
        .is_empty());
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

    let relay = format!("HUMAN (verbatim, via hub) \"1\". Hub note: {}", card.item);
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
            &|text: &str| text.to_string(),
        )
        .unwrap();
    };
    // Neither unsigned mail nor a signed mention is the hub passing it on.
    send("unsigned", None, &relay);
    send("mention", Some(claim.token.as_str()), &card.item);
    assert_eq!(decisions(&sandbox)["decisions"][0]["state"], "waiting");

    send("relay", Some(claim.token.as_str()), &relay);
    let report = decisions(&sandbox);
    assert_eq!(report["decisions"][0]["state"], "sent");
    assert_eq!(report["hub"], Value::Null);

    // Only closing the card takes it off the list.
    backlog::done(&sandbox.project, &card.item, "shipped", None).unwrap();
    assert_eq!(decisions(&sandbox)["decisions"], json!([]));
}
