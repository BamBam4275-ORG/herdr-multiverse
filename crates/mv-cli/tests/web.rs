//! Card `20261229-b-7049ce`: `multiverse web` shows the open decision cards
//! on a local page and changes nothing. These tests drive the built binary
//! over a loopback socket with `--no-open`, so no browser is ever started.
//! The rules of the server itself have their tests beside it, in
//! `src/commands/web.rs`.
//!
//! Run with `cargo test -p mv-cli --test web --locked`.

#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Stdio};

use mv_state::activity::HUB_PROJECT_NAME;
use mv_state::backlog::{self, BacklogItem};
use mv_state::nexus_claim::Claim;
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use support::{assert_code, Sandbox, HANG_GUARD};
use time::macros::datetime;
use time::OffsetDateTime;

const EARLY: OffsetDateTime = datetime!(2026-12-28 09:00:00 UTC);
const LATE: OffsetDateTime = datetime!(2026-12-29 09:00:00 UTC);

/// The running program, killed if a test ends without stopping it.
struct Web {
    child: Child,
    output: BufReader<ChildStdout>,
    /// What it printed up to and including the link.
    printed: String,
    port: u16,
    code: String,
}

impl Web {
    fn start(sandbox: &Sandbox, calls: &Path) -> Self {
        let mut child = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("MV_FAKE_HERDR_CALLS", calls)
            .args(["web", "--no-open"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run built multiverse binary");
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut printed = String::new();
        let link = loop {
            let mut line = String::new();
            let length = output.read_line(&mut line).unwrap();
            assert_ne!(length, 0, "it ended before it printed a link: {printed}");
            printed.push_str(&line);
            if let Some(link) = line.trim().strip_prefix("http://127.0.0.1:") {
                break link.to_owned();
            }
        };
        let (port, code) = link.split_once("/#").expect("a code in the fragment");
        Self {
            child,
            output,
            printed,
            port: port.parse().unwrap(),
            code: code.to_owned(),
        }
    }

    /// The status and the body of the reply.
    fn send(&self, line: &str, headers: &str, body: &str) -> (String, String) {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        write!(
            stream,
            "{line} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            self.port,
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").expect("a whole reply");
        let status = head.split(' ').nth(1).unwrap();
        (status.to_owned(), body.to_owned())
    }

    fn session(&self) -> String {
        let (status, token) = self.send("POST /session", "", &self.code);
        assert_eq!(status, "200");
        token
    }

    fn cards(&self, token: &str) -> (String, Value) {
        let session = format!("X-Multiverse-Session: {token}\r\n");
        let (status, body) = self.send("GET /cards", &session, "");
        assert_eq!(status, "200", "{body}");
        let report = serde_json::from_str(&body).unwrap();
        (body, report)
    }

    /// Ctrl-C, then the exit code and everything printed after the link.
    fn interrupt(mut self) -> (Option<i32>, String) {
        kill_process(Pid::from_child(&self.child), Signal::INT).unwrap();
        let mut printed = String::new();
        self.output.read_to_string(&mut printed).unwrap();
        let mut errors = self.child.stderr.take().unwrap();
        errors.read_to_string(&mut printed).unwrap();
        (self.child.wait().unwrap().code(), printed)
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn file_card(
    root: &Path,
    project: &str,
    question: &str,
    why: &str,
    when: OffsetDateTime,
) -> BacklogItem {
    let options = ["the parser".to_string(), "<b>the tests</b>".to_string()];
    backlog::ask(
        root,
        question,
        &options,
        2,
        project,
        why,
        None,
        None,
        "P2",
        Some(when),
    )
    .unwrap()
}

/// A configured hub whose claim names a pane nothing runs in.
fn hub_that_is_down(sandbox: &Sandbox) {
    let hub = sandbox.root.join("hub");
    fs::create_dir_all(&hub).unwrap();
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[projects.{HUB_PROJECT_NAME}]\npath = '{}'\n",
        hub.display()
    ));
    fs::write(config_path, config).unwrap();
    let claim = Claim::fresh(&hub, "w9", "w9:p9", "hub-nexus").unwrap();
    claim.write().unwrap();
}

/// Every file under `directory` with its bytes.
fn files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![directory.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                waiting.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                found.insert(path, bytes);
            }
        }
    }
    found
}

#[test]
fn the_page_shows_every_projects_cards_and_changes_nothing() {
    let sandbox = Sandbox::new();
    hub_that_is_down(&sandbox);
    let answered = file_card(&sandbox.project, "sandbox", "Answered?", "", EARLY);
    backlog::answer(&sandbox.project, &answered, "2", Some(LATE)).unwrap();
    let hostile = "<script>alert(1)</script>\u{1b}[31m red\u{7}\nnext <img src=x onerror=a()>";
    let home = sandbox.root.join("home");
    let why = format!("see {}/notes.txt", home.display());
    let late = file_card(&sandbox.project, "sandbox", hostile, &why, LATE);
    let early = file_card(&sandbox.recipient, "recipient", "First?", "", EARLY);

    let calls = sandbox.root.join("calls.jsonl");
    // Herdr's fake writes its own two files.
    let watched = [
        "project with spaces",
        "recipient",
        "hub",
        "config",
        "runtime",
    ]
    .map(|name| sandbox.root.join(name));
    let state = || watched.iter().map(|path| files(path)).collect::<Vec<_>>();
    let before = state();
    let web = Web::start(&sandbox, &calls);
    assert!(web.printed.contains("Press Ctrl-C"), "{}", web.printed);
    assert!(web.printed.contains("15 minutes"), "{}", web.printed);

    let (status, page) = web.send("GET /", "", "");
    assert_eq!(status, "200");
    assert!(page.contains("Open decisions"));
    assert!(!page.contains("First?"));
    assert_eq!(web.send("GET /cards", "", "").0, "403");

    let token = web.session();
    assert_eq!(web.send("POST /session", "", &web.code).0, "403");
    let (body, report) = web.cards(&token);
    let card = |card: &BacklogItem, project: &str, question: &str, why: &str, state: &str| {
        json!({
            "answered": state != "waiting for you",
            "asked_at": card.created_at,
            "id": card.item,
            "options": ["the parser", "<b>the tests</b>"],
            "project": project,
            "question": question,
            "recommended": 2,
            "state": state,
            "why": why,
        })
    };
    assert_eq!(
        report,
        json!({
            // Unanswered first, oldest first, whatever the project.
            "cards": [
                card(&early, "recipient", "First?", "", "waiting for you"),
                card(
                    &late,
                    "sandbox",
                    "<script>alert(1)</script> red \\nnext <img src=x onerror=a()>",
                    "see ~/notes.txt",
                    "waiting for you",
                ),
                card(
                    &answered,
                    "sandbox",
                    "Answered?",
                    "",
                    "answered, the hub has not passed it on yet",
                ),
            ],
            "hub": "The hub is not running. Answers wait until it is back.",
            "unreadable": [],
        })
    );
    assert!(!body.contains(sandbox.root.to_str().unwrap()), "{body}");

    // The next look is a fresh one.
    backlog::done(&sandbox.recipient, &early.item, "", None).unwrap();
    assert_eq!(web.cards(&token).1["cards"].as_array().unwrap().len(), 2);

    let code = web.code.clone();
    let (exit, printed) = web.interrupt();
    assert_eq!(exit, Some(0), "{printed}");
    assert!(printed.contains("stopped."), "{printed}");
    for secret in [code.as_str(), token.as_str(), "First?", "alert"] {
        assert!(!printed.contains(secret), "{printed}");
    }

    // Closing the card above is the only change, and Herdr was only asked
    // who is there.
    let after = state();
    assert_eq!(after[0], before[0]);
    assert_eq!(after[2..], before[2..]);
    let calls = fs::read_to_string(calls).unwrap();
    assert!(!calls.is_empty());
    for call in calls.lines() {
        let call: Vec<String> = serde_json::from_str(call).unwrap();
        assert_eq!(call[..2], ["agent", "list"], "{call:?}");
    }
}

#[test]
fn an_unreadable_project_is_named_without_its_path() {
    let sandbox = Sandbox::new();
    let card = file_card(&sandbox.recipient, "recipient", "First?", "", EARLY);
    fs::create_dir_all(sandbox.project.join(".multiverse/routing.log")).unwrap();
    let web = Web::start(&sandbox, &sandbox.root.join("calls.jsonl"));
    let (body, report) = web.cards(&web.session());
    assert_eq!(report["unreadable"], json!(["sandbox"]));
    assert_eq!(report["cards"][0]["id"], card.item);
    assert_eq!(
        report["hub"],
        "No hub is set up, so nothing passes answers on."
    );
    assert!(!body.contains(sandbox.root.to_str().unwrap()), "{body}");
}

#[test]
fn without_a_config_no_page_is_started() {
    let sandbox = Sandbox::new();
    let missing = sandbox.root.join("missing.toml");
    let output = sandbox.cli(&["web", "--no-open", "--config", missing.to_str().unwrap()]);
    assert_code(&output, 3);
    assert!(output.stdout.is_empty());
}
