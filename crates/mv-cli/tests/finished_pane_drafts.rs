//! Finished panes use the same input-line rule as ordinary failed starts.
#[allow(dead_code)]
mod support;

use std::fs;
use std::process::Output;

use serde_json::{json, Value};
use support::{assert_code, stderr, stdout, Sandbox};

const TASK: &str = "20261220-scout-abcdef";
const AGENT: &str = "sandbox-scou-test";

struct FinishedPane {
    sandbox: Sandbox,
    pane: String,
}

impl FinishedPane {
    fn new(recorded: bool) -> Self {
        Self::with_kind(recorded, "codex")
    }

    fn with_kind(recorded: bool, kind: &str) -> Self {
        let sandbox = Sandbox::new();
        if kind == "claude" {
            let path = sandbox.root.join("config/config.toml");
            let config = fs::read_to_string(&path)
                .unwrap()
                .replace("kind = \"codex\"", "kind = \"claude\"\nshort = \"cl\"")
                .replace(
                    "config_dir_var = \"CODEX_HOME\"",
                    "config_dir_var = \"CLAUDE_CONFIG_DIR\"",
                )
                .replace(
                    "codex = \"gpt-test\"",
                    "codex = \"gpt-test\"\nclaude = \"test-model\"",
                );
            fs::write(path, config).unwrap();
        }
        let reply = sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            "finished",
            "--cwd",
            sandbox.project.to_str().unwrap(),
        ]);
        assert_code(&reply, 0);
        let reply: Value = serde_json::from_slice(&reply.stdout).unwrap();
        let pane = reply["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_code(
            &sandbox.herdr(&["agent", "start", AGENT, "--pane", &pane, "--kind", kind]),
            0,
        );
        assert_code(
            &sandbox.herdr(&["pane", "rename", &pane, &format!("scout {TASK}")]),
            0,
        );
        let task_dir = sandbox.project.join(".multiverse/tasks").join(TASK);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("brief.md"), "# Sample task\n").unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(
            task_dir.join("result.md"),
            "# Result\nCompleted the sample task.\n",
        )
        .unwrap();
        let mut log = format!(
            "2026-12-20T00:00:00Z\tevent=dispatch\ttask={TASK}\trole=scout\taccount=test-seat\tagent={AGENT}\n\
             2026-12-20T00:01:00Z\tevent=started\ttask={TASK}\tpane={pane}\n"
        );
        if recorded {
            log.push_str(&format!("2026-12-20T00:02:00Z\tevent=result\ttask={TASK}\tstatus=done\tstate=done\trevisions=0\tpane={pane}\n"));
        }
        fs::write(sandbox.project.join(".multiverse/routing.log"), log).unwrap();
        Self { sandbox, pane }
    }

    fn screen(&self, text: &str) {
        self.screen_with_status(text, "done");
    }

    fn screen_with_status(&self, text: &str, status: &str) {
        let path = self.sandbox.root.join("fake-herdr.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["text"][&self.pane] = json!(text);
        for agent in state["agents"].as_array_mut().unwrap() {
            if agent["pane_id"] == self.pane {
                agent["agent_status"] = json!(status);
            }
        }
        fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    fn read_screen(&self) -> Option<String> {
        let state: Value =
            serde_json::from_slice(&fs::read(self.sandbox.root.join("fake-herdr.json")).unwrap())
                .unwrap();
        state["text"][&self.pane].as_str().map(str::to_owned)
    }

    fn run(&self, args: &[&str], pass: &str) -> (Output, Vec<Vec<String>>) {
        let calls = self.sandbox.root.join(format!("calls-{pass}.jsonl"));
        let output = self
            .sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .current_dir(&self.sandbox.project)
            .env("MV_FAKE_HERDR_CALLS", &calls)
            .args(args)
            .output()
            .unwrap();
        let calls = fs::read_to_string(calls)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (output, calls)
    }

    fn assert_no_close(&self, calls: &[Vec<String>]) {
        assert!(
            !calls.iter().any(|call| {
                call.first().map(String::as_str) == Some("pane")
                    && call.get(1).map(String::as_str) == Some("close")
            }),
            "a recorded pane must survive a listing: {calls:?}"
        );
    }

    fn assert_last_read(&self, calls: &[Vec<String>], closed: bool) {
        let reads: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, call)| {
                call.first().map(String::as_str) == Some("pane")
                    && call.get(1).map(String::as_str) == Some("read")
                    && call.get(2) == Some(&self.pane)
                    && call.iter().any(|arg| arg == "--ansi")
            })
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            reads.len(),
            1,
            "one input-line read per candidate per pass: {calls:?}"
        );
        let closes: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, call)| {
                call.first().map(String::as_str) == Some("pane")
                    && call.get(1).map(String::as_str) == Some("close")
                    && call.get(2) == Some(&self.pane)
            })
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            closes.len(),
            usize::from(closed),
            "draft protection or clean-close regression: {calls:?}"
        );
        if closed {
            assert_eq!(
                closes[0],
                reads[0] + 1,
                "input line must be the last Herdr read before close"
            );
        }
    }
}

fn codex(text: &str) -> String {
    format!(
        "• Completed the sample task.\n\n› {text}\n\n  \u{1b}[2msample-model · 90% left\u{1b}[0m\n"
    )
}

fn dispatch_args() -> Vec<&'static str> {
    vec![
        "dispatch",
        "sandbox",
        "Inspect the sample",
        "--role",
        "scout",
        "--yes",
        "--wait",
        "--timeout",
        "5",
    ]
}

fn reclaim_args() -> Vec<&'static str> {
    vec![
        "tasks",
        "sandbox",
        "--no-reconcile",
        "--reclaimable",
        "--yes",
    ]
}

/// Dropping a guard closes the first draft. Listings only try newly recorded
/// outcomes; an existing reclaim path must return to a kept pane. An
/// unconditional keep prevents empty and grey suggestion cases from closing.
#[test]
fn finished_drafts_survive_listings_and_close_on_a_later_reclaim() {
    for (args, recorded, cleanup) in [
        (vec!["sweep"], true, vec!["sweep"]),
        (dispatch_args(), true, dispatch_args()),
        (reclaim_args(), true, reclaim_args()),
        (vec!["tasks", "sandbox"], false, vec!["sweep"]),
        (
            vec!["tasks", "sandbox", "--reconcile"],
            false,
            dispatch_args(),
        ),
        (
            vec!["board", "sandbox", "--no-color"],
            false,
            reclaim_args(),
        ),
    ] {
        let fixture = FinishedPane::new(recorded);
        let draft = codex("please check the other case too");
        fixture.screen(&draft);
        let (output, calls) = fixture.run(&args, "draft");
        assert_code(&output, 0);
        assert_eq!(
            fixture.read_screen().as_deref(),
            Some(draft.as_str()),
            "{args:?}: draft must survive byte for byte"
        );
        let report = format!("{}{}", stdout(&output), stderr(&output));
        assert_eq!(
            report.matches("someone is typing in the pane").count(),
            1,
            "one kept-pane explanation per pass: {report}"
        );
        fixture.assert_last_read(&calls, false);

        let cleared = codex("");
        fixture.screen(&cleared);
        if !recorded {
            let (output, calls) = fixture.run(&args, "cleared-listing");
            assert_code(&output, 0);
            assert_eq!(fixture.read_screen().as_deref(), Some(cleared.as_str()));
            fixture.assert_no_close(&calls);
        }
        let (output, calls) = fixture.run(&cleanup, "cleared-reclaim");
        assert_code(&output, 0);
        assert_eq!(
            fixture.read_screen(),
            None,
            "{args:?}: clearing the draft must release the pane"
        );
        fixture.assert_last_read(&calls, true);

        for (case, text) in [
            ("empty", ""),
            ("suggestion", "\u{1b}[2mTry another sample task\u{1b}[0m"),
        ] {
            let fixture = FinishedPane::new(recorded);
            fixture.screen(&codex(text));
            let (output, calls) = fixture.run(&args, case);
            assert_code(&output, 0);
            assert_eq!(
                fixture.read_screen(),
                None,
                "{args:?}, {case}: vendor text must release the worker's place"
            );
            fixture.assert_last_read(&calls, true);
        }
    }
}

/// Restoring reconciliation's recorded-lane revisit closes this empty input
/// line even though the footer still reports the lane's running shell.
#[test]
fn listings_leave_a_recorded_idle_claude_pane_with_a_running_shell_open() {
    let screen =
        include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
    assert!(mv_engine::dispatch::pane_busy_with_background_work(
        "claude", screen
    ));
    assert_eq!(
        mv_engine::input_line::input_line(screen, "claude"),
        mv_engine::input_line::InputLine::Empty
    );
    for args in [
        vec!["tasks", "sandbox"],
        vec!["tasks", "sandbox", "--reconcile"],
        vec!["board", "sandbox", "--no-color"],
    ] {
        let fixture = FinishedPane::with_kind(true, "claude");
        fixture.screen_with_status(screen, "idle");
        let (output, calls) = fixture.run(&args, "running-shell");
        assert_code(&output, 0);
        assert_eq!(fixture.read_screen().as_deref(), Some(screen));
        fixture.assert_no_close(&calls);
    }
}
