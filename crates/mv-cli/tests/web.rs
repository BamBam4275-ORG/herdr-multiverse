//! Card `20261229-b-7049ce`: `multiverse web` shows the open decision cards
//! on a local page and records a click on an ordinary one. These tests drive the built binary
//! over a loopback socket, with `--no-open` or with a fake opener as the only
//! program on its `PATH`, so no browser is ever started.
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
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use mv_state::activity::{MessageRecord, ProjectLog, HUB_PROJECT_NAME};
use mv_state::backlog::{self, BacklogItem};
use mv_state::nexus_claim::{Claim, TOKEN_ENV};
#[cfg(unix)]
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use support::{assert_code, stand_in, Sandbox, HANG_GUARD};
use time::macros::datetime;
use time::OffsetDateTime;

const EARLY: OffsetDateTime = datetime!(2026-12-28 09:00:00 UTC);
const LATE: OffsetDateTime = datetime!(2026-12-29 09:00:00 UTC);

/// The running program, killed if a test ends without stopping it.
struct Web {
    child: Child,
    #[cfg(windows)]
    group: mv_core::test_support::ConsoleGroup,
    output: BufReader<ChildStdout>,
    /// What it printed up to and including the link, or up to the port when
    /// the opener got the link.
    printed: String,
    port: u16,
    code: String,
}

impl Web {
    fn start(sandbox: &Sandbox, calls: &Path) -> Self {
        Self::start_as(sandbox, &[("MV_FAKE_HERDR_CALLS", calls)], &sandbox.project)
    }

    /// As a person starts it, unless `envs` says otherwise.
    fn start_as(sandbox: &Sandbox, envs: &[(&str, &Path)], cwd: &Path) -> Self {
        let mut command = Self::by_a_person(sandbox);
        command
            .envs(envs.iter().copied())
            .current_dir(cwd)
            .args(["web", "--no-open"]);
        let mut web = Self::launch(command);
        let link = web.read_until("  http://127.0.0.1:");
        let (port, code) = link.split_once("/#").expect("a code in the fragment");
        web.port = port.parse().unwrap();
        code.clone_into(&mut web.code);
        web
    }

    /// Outside Herdr: the sandbox's own pane is one that the fake Herdr lists
    /// as an agent's.
    fn by_a_person(sandbox: &Sandbox) -> Command {
        let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
        let programs = sandbox.root.join("web-programs");
        fs::create_dir_all(&programs).unwrap();
        command.env_remove("HERDR_PANE_ID").env("PATH", programs);
        command
    }

    /// Without `--no-open`. A compiled stand-in keeps the exact arguments
    /// and the file's contents before saying it is ready.
    fn start_with_opener(sandbox: &Sandbox) -> (Self, PathBuf) {
        Self::start_with_opener_in(sandbox, &sandbox.root.join("tmp"))
    }

    fn start_with_opener_in(sandbox: &Sandbox, place: &Path) -> (Self, PathBuf) {
        let programs = sandbox.root.join("programs");
        fs::create_dir(&programs).unwrap();
        let noted = sandbox.root.join("opened.json");
        let copied = sandbox.root.join("opened.html");
        let name = if cfg!(windows) {
            "rundll32"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let expected = if cfg!(windows) {
            json!(["url.dll,FileProtocolHandler", "*"])
        } else {
            json!(["*"])
        };
        let program = stand_in(
            &programs,
            name,
            json!([{
                "args": expected,
                "capture_file": {"args": noted, "file": copied},
                // rundll32's exit code does not say whether the file opened.
                "code": if cfg!(windows) { 13 } else { 0 },
            }]),
        );
        assert!(program.is_file(), "the fake opener must exist");
        let mut command = Self::by_a_person(sandbox);
        command
            .env("PATH", &programs)
            .env("DISPLAY", ":nowhere")
            .env("XDG_RUNTIME_DIR", place)
            .arg("web");
        let mut web = Self::launch(command);
        let rest = web.read_until("The open decisions are on a local page at 127.0.0.1:");
        web.port = rest.split_once('.').unwrap().0.parse().unwrap();
        wait_until("the opener kept its arguments and file", || {
            fs::read(&noted)
                .ok()
                .is_some_and(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).is_ok())
        });
        let words: Vec<String> = serde_json::from_slice(&fs::read(noted).unwrap()).unwrap();
        #[cfg(unix)]
        assert_eq!(words.len(), 1, "the opener gets one argument: {words:?}");
        #[cfg(windows)]
        {
            assert_eq!(words.len(), 2, "{words:?}");
            assert_eq!(words[0], "url.dll,FileProtocolHandler");
        }
        let file = PathBuf::from(words.last().unwrap());
        assert!(file.is_absolute());
        let page = fs::read_to_string(copied).unwrap();
        assert_eq!(page, fs::read_to_string(&file).unwrap());
        let link = format!("url=http://127.0.0.1:{}/#", web.port);
        let (_, rest) = page.split_once(&link).expect("a link to this port");
        rest.split('"').next().unwrap().clone_into(&mut web.code);
        for word in &words {
            assert!(!word.contains(&web.code), "{words:?}");
            assert!(!word.contains("127.0.0.1"), "{words:?}");
        }
        (web, file)
    }

    /// It runs, but its port and code are not known yet.
    fn launch(mut command: Command) -> Self {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        let mut child = command.spawn().expect("run built multiverse binary");
        #[cfg(windows)]
        let (mut child, group) = mv_core::test_support::spawn_console_group(&mut command)
            .expect("run built multiverse in its own console group");
        Self {
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            #[cfg(windows)]
            group,
            printed: String::new(),
            port: 0,
            code: String::new(),
        }
    }

    /// Read up to a line that begins with `start`, and return its rest.
    fn read_until(&mut self, start: &str) -> String {
        loop {
            let mut line = String::new();
            let length = self.output.read_line(&mut line).unwrap();
            assert_ne!(length, 0, "it ended before {start:?}: {}", self.printed);
            self.printed.push_str(&line);
            if let Some(rest) = line.trim_end().strip_prefix(start) {
                return rest.to_owned();
            }
        }
    }

    /// What a browser sends when the page asks for `line`, or when a person
    /// opens the page from the private file. The status and the body of the
    /// reply.
    fn send(&self, line: &str, headers: &str, body: &str) -> (String, String) {
        let from = if line == "GET /" {
            "Sec-Fetch-Site: cross-site\r\n".to_owned()
        } else {
            let port = self.port;
            format!("Origin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\n")
        };
        self.send_raw(line, &format!("{from}{headers}"), body)
    }

    fn send_raw(&self, line: &str, headers: &str, body: &str) -> (String, String) {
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
        let (status, body) = self.send("POST /cards", &session, "");
        assert_eq!(status, "200", "{body}");
        let report = serde_json::from_str(&body).unwrap();
        (body, report)
    }

    /// A click on `option` of the card of `ticket`.
    fn click(&self, token: &str, ticket: &Value, option: usize) -> (String, String) {
        let headers =
            format!("X-Multiverse-Session: {token}\r\nContent-Type: application/json\r\n");
        let click = json!({ "ticket": ticket, "option": option }).to_string();
        self.send("POST /answer", &headers, &click)
    }

    /// SIGINT on Unix, Ctrl+Break to the child's own group on Windows.
    /// Both must take the clean shutdown path, including private-file cleanup.
    fn interrupt(mut self) -> (Option<i32>, String) {
        #[cfg(unix)]
        kill_process(Pid::from_child(&self.child), Signal::INT).unwrap();
        #[cfg(windows)]
        self.group.send_break().unwrap();
        wait_until("the server stopped cleanly", || {
            self.child.try_wait().unwrap().is_some()
        });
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

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let guard = Instant::now() + HANG_GUARD;
    while !done() {
        assert!(Instant::now() < guard, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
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
        true,
        project,
        why,
        None,
        None,
        "P2",
        Some(when),
    )
    .unwrap()
}

/// A configured hub whose claim names a pane nothing runs in: its directory
/// and the claim's token.
fn hub_that_is_down(sandbox: &Sandbox) -> (PathBuf, String) {
    let hub = sandbox.root.join("hub");
    fs::create_dir_all(&hub).unwrap();
    let config_path = mv_core::path::join(&sandbox.root, "config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[projects.{HUB_PROJECT_NAME}]\npath = '{}'\n",
        hub.display()
    ));
    fs::write(config_path, config).unwrap();
    let claim = Claim::fresh(&hub, "w9", "w9:p9", "hub-nexus").unwrap();
    claim.write().unwrap();
    (hub, claim.token)
}

fn inbox(root: &Path, project: &str) -> Vec<MessageRecord> {
    ProjectLog::open(project, root).inbox_messages().unwrap()
}

fn only_card(root: &Path) -> BacklogItem {
    let [card] = <[BacklogItem; 1]>::try_from(backlog::read_items(root, false)).unwrap();
    card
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

/// Inspect parsed strings as well as the wire body: JSON doubles Windows
/// backslashes, which could hide a leaked path from a raw substring check.
fn assert_no_project_paths(value: &Value, sandbox: &Sandbox) {
    match value {
        Value::String(text) => {
            let text = mv_core::path::one_spelling(text);
            for path in [&sandbox.root, &sandbox.project, &sandbox.recipient] {
                let plain = mv_core::path::plain(path);
                assert!(!text.contains(plain.to_str().unwrap()), "{text}");
            }
        }
        Value::Array(values) => {
            for value in values {
                assert_no_project_paths(value, sandbox);
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                assert_no_project_paths(value, sandbox);
            }
        }
        _ => {}
    }
}

#[test]
fn the_page_shows_every_projects_cards_and_changes_nothing_by_itself() {
    let sandbox = Sandbox::new();
    hub_that_is_down(&sandbox);
    let answered = file_card(&sandbox.project, "sandbox", "Answered?", "", EARLY);
    backlog::append_annotation_if_absent(
        &sandbox.project,
        &answered.item,
        backlog::HUMAN,
        "2",
        Some(LATE),
    )
    .unwrap();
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
    assert_eq!(web.send("POST /cards", "", "").0, "403");

    let token = web.session();
    // The session alone does not prove that the page asks.
    let session = format!("X-Multiverse-Session: {token}\r\n");
    assert_eq!(web.send_raw("POST /cards", &session, "").0, "403");
    assert_eq!(web.send("POST /session", "", &web.code).0, "403");
    let (body, mut report) = web.cards(&token);
    // One random button key for each card that can be answered: not the one
    // with control characters in its question.
    let tickets: Vec<Value> = report["cards"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .map(|card| card["ticket"].take())
        .collect();
    assert_eq!(tickets[0].as_str().unwrap().len(), 64);
    assert_eq!(tickets[1..], [Value::Null, Value::Null]);
    let refused = report["cards"][1]["refused"].take();
    let why = refused.as_str().unwrap();
    assert!(why.contains("letters or hidden characters"), "{why}");
    let answers = report["answers"].take();
    assert!(answers.as_str().unwrap().contains("8 hours"), "{answers}");
    let card = |card: &BacklogItem, project: &str, question: &str, why: &str, state: &str| {
        let answered = state != "waiting for you";
        json!({
            "answer": answered.then_some("2"),
            "answered": answered,
            "asked_at": card.created_at,
            "id": card.item,
            "options": ["the parser", "<b>the tests</b>"],
            "project": project,
            "question": question,
            "recommended": 2,
            "refused": null,
            "shortened": false,
            "state": state,
            "ticket": null,
            "why": why,
        })
    };
    assert_eq!(
        report,
        json!({
            "answers": null,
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
                    "answered, recorded by the project",
                ),
            ],
            "hub": "The hub is not running. Answers wait until it is back.",
            "left_out": 0,
            "unreadable": [],
        })
    );
    assert!(!body.contains(sandbox.root.to_str().unwrap()), "{body}");
    assert_no_project_paths(&report, &sandbox);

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
fn a_click_is_recorded_as_given_on_the_page_and_the_hub_is_told() {
    let sandbox = Sandbox::new();
    let (hub, hub_token) = hub_that_is_down(&sandbox);
    file_card(&sandbox.project, "sandbox", "Which fix?", "", EARLY);
    let calls = sandbox.root.join("calls.jsonl");
    // Even a pane that inherited the hub's own token must not sign.
    let envs = [
        ("MV_FAKE_HERDR_CALLS", calls.as_path()),
        (TOKEN_ENV, Path::new(&hub_token)),
    ];
    let web = Web::start_as(&sandbox, &envs, &sandbox.project);
    assert!(web.printed.contains("for 8 hours"), "{}", web.printed);
    let token = web.session();
    let ticket = web.cards(&token).1["cards"][0]["ticket"].clone();
    for already in [false, true] {
        let (status, body) = web.click(&token, &ticket, 2);
        assert_eq!(status, "200", "{body}");
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            reply,
            json!({
                "already": already,
                "hub_told": true,
                "option": "<b>the tests</b>",
                "state": "answered on the local page, the hub has not passed it on yet",
            })
        );
    }

    let card = only_card(&sandbox.project);
    assert_eq!(card.state, "asked");
    assert_eq!(card.annotations.len(), 1, "{card:?}");
    assert_eq!(card.annotations[0].note, "2");
    assert_eq!(card.annotations[0].by, backlog::LOCAL_PAGE);
    let choice = card.annotations[0].choice.as_ref().unwrap();
    assert_eq!((choice.number, &*choice.option), (2, "<b>the tests</b>"));
    let shown = &web.cards(&token).1["cards"][0];
    assert_eq!(shown["answer"], "<b>the tests</b>");
    assert_eq!(
        shown["state"],
        "answered on the local page, the hub has not passed it on yet"
    );
    assert_eq!(web.interrupt().0, Some(0));
    // The hub keeps its mail in a folder of its own, so each log names its file.
    for (project, root) in [("sandbox", &sandbox.project), (HUB_PROJECT_NAME, &hub)] {
        let bytes = fs::read(ProjectLog::open(project, root).log_path()).unwrap();
        assert!(bytes.ends_with(b"\n"));
        assert!(!bytes.contains(&b'\r'), "records keep LF line endings");
    }

    // The hub finds a pointer in its inbox, not a signed answer.
    let told = inbox(&hub, HUB_PROJECT_NAME);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(!told[0].nexus_verified && !told[0].ask);
    let command = format!("`multiverse pickers --pass-on {}`", card.item);
    assert!(told[0].body.contains(&command), "{}", told[0].body);
    assert!(!told[0].body.contains("the tests"), "{}", told[0].body);
    // The project is sent nothing: that is the hub's to do.
    assert!(inbox(&sandbox.project, "sandbox").is_empty());
    for call in fs::read_to_string(calls).unwrap().lines() {
        let call: Vec<String> = serde_json::from_str(call).unwrap();
        assert_eq!(call[..2], ["agent", "list"], "{call:?}");
    }
}

#[test]
fn the_next_start_writes_a_lost_hub_notice_once() {
    let sandbox = Sandbox::new();
    let (hub, _) = hub_that_is_down(&sandbox);
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", "", EARLY);
    // The answer reached the card and the program died before the notice.
    backlog::answer(&sandbox.project, &card, 1, Some(LATE)).unwrap();
    assert!(inbox(&hub, HUB_PROJECT_NAME).is_empty());
    for _ in 0..2 {
        let web = Web::start(&sandbox, &sandbox.root.join("calls.jsonl"));
        assert_eq!(web.interrupt().0, Some(0));
        let told = inbox(&hub, HUB_PROJECT_NAME);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].body.contains(&card.item), "{}", told[0].body);
    }
    assert_eq!(only_card(&sandbox.project).annotations.len(), 1);
}

#[test]
fn a_page_started_by_an_agent_or_read_only_takes_no_answer() {
    let sandbox = Sandbox::new();
    let (hub, _) = hub_that_is_down(&sandbox);
    let card = file_card(&sandbox.project, "sandbox", "Which fix?", "", EARLY);
    // An answer whose notice was lost: a page that only shows leaves it so.
    let other = file_card(&sandbox.recipient, "recipient", "First?", "", EARLY);
    backlog::answer(&sandbox.recipient, &other, 1, Some(LATE)).unwrap();

    let lane = mv_core::path::join(
        &sandbox.project,
        ".multiverse/worktrees/20261229-builder-abc123/src",
    );
    fs::create_dir_all(&lane).unwrap();
    let failing = stand_in(&sandbox.root, "failing-herdr", json!([{"code": 1}]));
    let project = sandbox.project.as_path();
    let task = Path::new("20261229-builder-abc123");
    let agents_pane = ("HERDR_PANE_ID", Path::new("w52:p1"));
    let own_pane = ("HERDR_PANE_ID", Path::new("w52:p9"));
    // Each reason alone: nothing else about these starts is an agent's.
    type StartCase<'a> = (&'a Path, &'a [(&'a str, &'a Path)], &'a str);
    let cases: [StartCase<'_>; 5] = [
        (
            project,
            &[("MULTIVERSE_READ_ONLY", Path::new("1"))],
            "MULTIVERSE_READ_ONLY=1 is set",
        ),
        (
            project,
            &[("MULTIVERSE_TASK_ID", task)],
            "MULTIVERSE_TASK_ID is set",
        ),
        (&lane, &[], "inside .multiverse/worktrees"),
        (
            project,
            &[agents_pane],
            "Herdr lists an agent in this pane (w52:p1)",
        ),
        (
            project,
            &[own_pane, ("HERDR_BIN_PATH", &failing)],
            "could not check whether this pane (w52:p9)",
        ),
    ];
    for (cwd, envs, reason) in cases {
        let web = Web::start_as(&sandbox, envs, cwd);
        assert!(
            web.printed.contains("It only shows them"),
            "{}",
            web.printed
        );
        assert!(web.printed.contains(reason), "{reason}: {}", web.printed);
        let token = web.session();
        let report = web.cards(&token).1;
        assert_eq!(report["cards"][0]["id"], card.item);
        assert_eq!(report["cards"][0]["ticket"], Value::Null);
        let says = report["answers"].as_str().unwrap();
        assert!(says.contains("only shows the cards"), "{says}");
        assert_eq!(web.click(&token, &json!("t"), 1).0, "403");
    }
    assert_eq!(only_card(&sandbox.project), card);
    assert!(inbox(&hub, HUB_PROJECT_NAME).is_empty());

    // The same pane, with a Herdr that lists no agent in it, is a person's.
    let web = Web::start_as(&sandbox, &[own_pane], project);
    assert!(web.printed.contains("It takes answers"), "{}", web.printed);
    let report = web.cards(&web.session()).1;
    assert!(report["cards"][0]["ticket"].is_string(), "{report}");
}

#[test]
fn a_long_card_is_shortened_and_says_so() {
    let sandbox = Sandbox::new();
    let options: Vec<String> = (0..21).map(|n| format!("{n}{}", "o".repeat(500))).collect();
    let (question, why) = ("q".repeat(501), "w".repeat(4001));
    backlog::ask(
        &sandbox.project,
        &question,
        &options,
        21,
        true,
        "sandbox",
        &why,
        None,
        None,
        "P2",
        Some(EARLY),
    )
    .unwrap();
    let web = Web::start(&sandbox, &sandbox.root.join("calls.jsonl"));
    let report = web.cards(&web.session()).1;
    let card = &report["cards"][0];
    assert_eq!(card["shortened"], true);
    assert_eq!(card["ticket"], Value::Null);
    assert!(card["refused"].as_str().unwrap().contains("hub pane"));
    assert_eq!(card["question"], format!("{}…", "q".repeat(499)));
    assert_eq!(card["why"], format!("{}…", "w".repeat(3999)));
    let options = card["options"].as_array().unwrap();
    assert_eq!(options.len(), 20);
    for option in options {
        assert_eq!(option.as_str().unwrap().chars().count(), 500);
    }
}

#[test]
fn the_opener_gets_a_private_file_that_is_gone_after_use_and_after_ctrl_c() {
    for use_code in [true, false] {
        let sandbox = Sandbox::new();
        let (web, file) = Web::start_with_opener(&sandbox);
        let directory = file.parent().unwrap().to_owned();
        assert_eq!(directory.parent(), Some(&*sandbox.root.join("tmp")));
        #[cfg(unix)]
        for (path, mode) in [(&file, 0o600), (&directory, 0o700)] {
            let found = fs::symlink_metadata(path).unwrap().permissions().mode();
            assert_eq!(found & 0o7777, mode, "{}", path.display());
        }
        for path in [&file, &directory] {
            assert!(
                mv_core::test_support::is_private(path),
                "{}",
                path.display()
            );
        }
        if use_code {
            web.session();
            wait_until("the file was removed", || !directory.exists());
        }
        let web_code = web.code.clone();
        let (exit, printed) = web.interrupt();
        assert_eq!(exit, Some(0), "{printed}");
        assert!(printed.contains("stopped."), "{printed}");
        assert!(!printed.contains("No browser opened."), "{printed}");
        assert!(!printed.contains(&web_code), "{printed}");
        assert!(!directory.exists());
    }
}

#[test]
fn an_unreadable_project_is_named_without_its_path() {
    let sandbox = Sandbox::new();
    let card = file_card(&sandbox.recipient, "recipient", "First?", "", EARLY);
    fs::create_dir_all(mv_core::path::join(
        &sandbox.project,
        ".multiverse/routing.log",
    ))
    .unwrap();
    let web = Web::start(&sandbox, &sandbox.root.join("calls.jsonl"));
    let (body, report) = web.cards(&web.session());
    assert_eq!(report["unreadable"], json!(["sandbox"]));
    assert_eq!(report["cards"][0]["id"], card.item);
    assert_eq!(
        report["hub"],
        "No hub is set up, so nothing passes answers on."
    );
    assert!(!body.contains(sandbox.root.to_str().unwrap()), "{body}");
    assert_no_project_paths(&report, &sandbox);
}

#[test]
fn without_a_config_no_page_is_started() {
    let sandbox = Sandbox::new();
    let missing = sandbox.root.join("missing.toml");
    let output = Web::by_a_person(&sandbox)
        .args(["web", "--no-open", "--config", missing.to_str().unwrap()])
        .output()
        .unwrap();
    assert_code(&output, 3);
    assert!(output.stdout.is_empty());
}

#[test]
fn a_second_page_starts_while_the_first_runs_and_stops_alone() {
    let sandbox = Sandbox::new();
    file_card(&sandbox.project, "sandbox", "Which fix?", "", EARLY);
    let first = Web::start(&sandbox, &sandbox.root.join("first-calls.jsonl"));
    let second = Web::start(&sandbox, &sandbox.root.join("second-calls.jsonl"));
    assert_ne!(first.port, second.port);
    assert_ne!(first.code, second.code);
    let first_session = first.session();
    let second_session = second.session();
    assert_eq!(
        first.cards(&first_session).1["cards"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (exit, printed) = first.interrupt();
    assert_eq!(exit, Some(0), "{printed}");
    assert!(printed.contains("stopped."), "{printed}");
    assert_eq!(
        second.cards(&second_session).1["cards"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (exit, printed) = second.interrupt();
    assert_eq!(exit, Some(0), "{printed}");
    assert!(printed.contains("stopped."), "{printed}");
}

#[test]
fn the_private_file_path_reaches_the_opener_with_spaces_and_shell_metacharacters() {
    let sandbox = Sandbox::new();
    let place = sandbox.root.join("file & percent% caret^ space");
    mv_core::private::create_dir(&place).unwrap();
    let (web, file) = Web::start_with_opener_in(&sandbox, &place);
    assert_eq!(file.parent().unwrap().parent(), Some(place.as_path()));
    assert!(mv_core::test_support::is_private(&file));
    web.session();
    wait_until("the private file was removed", || !file.exists());
    let (exit, printed) = web.interrupt();
    assert_eq!(exit, Some(0), "{printed}");
    assert!(printed.contains("stopped."), "{printed}");
}
