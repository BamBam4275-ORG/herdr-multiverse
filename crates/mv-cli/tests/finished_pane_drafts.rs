//! Finished panes check background work and input text together before closing.

// Unix only: its fake programs are scripts that run by their first line.
#![cfg(unix)]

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
        if kind != "codex" {
            // Only a Claude seat needs a start command.
            let command = if kind == "claude" {
                "\ncommand = \"claude-wrap\""
            } else {
                ""
            };
            let path = sandbox.root.join("config/config.toml");
            let mut config = fs::read_to_string(&path)
                .unwrap()
                .replace(
                    "kind = \"codex\"",
                    &format!("kind = {kind:?}\nshort = \"bg\"{command}"),
                )
                .replace(
                    "config_dir_var = \"CODEX_HOME\"",
                    "config_dir_var = \"CLAUDE_CONFIG_DIR\"",
                )
                .replace(
                    "codex = \"gpt-test\"",
                    &format!("codex = \"gpt-test\"\n{kind} = \"test-model\""),
                );
            if kind == "antigravity" {
                // The fake cannot start an Antigravity turn. The pane that is
                // already there is the subject; a new one may be Codex.
                config = config.replace("scout = [\"test-seat\"]", "scout = [\"new-seat\"]");
                config.push_str(&format!(
                    "\n[accounts.new-seat]\nkind = \"codex\"\nshort = \"cx\"\n\
                     config_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\npool = \"codex:new\"\n",
                    sandbox.root.join("codex-home").to_str().unwrap()
                ));
            }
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
                    && call.get(2) == Some(&self.pane)
            }),
            "a recorded pane must survive a listing: {calls:?}"
        );
    }

    fn assert_last_read(&self, calls: &[Vec<String>], closed: bool) {
        assert_eq!(
            calls
                .iter()
                .filter(|call| {
                    call.first().map(String::as_str) == Some("pane")
                        && call.get(1).map(String::as_str) == Some("read")
                        && call.get(2) == Some(&self.pane)
                })
                .count(),
            1,
            "one read answers both close questions: {calls:?}"
        );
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
        ".",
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

/// Omitting the shared check from any close path closes a running footer;
/// keeping every finished pane fails the later clear-footer reclaim. Counting
/// reads rejects a second background-only probe, including for Codex in the
/// existing draft/empty/suggestion matrix above.
#[test]
fn every_finished_close_path_keeps_background_work_until_a_later_reclaim() {
    let claude =
        include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
    let agy = include_str!("../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
    for (kind, running, cleared, reason) in [
        (
            "claude",
            claude,
            claude.replace(" · 1 shell", ""),
            "waiting-on-shell: a background shell is still running",
        ),
        (
            "antigravity",
            agy,
            include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt")
                .to_owned(),
            "waiting-on-task: a background task is still running",
        ),
    ] {
        for (args, recorded) in [
            (vec!["sweep"], true),
            (dispatch_args(), true),
            (reclaim_args(), true),
            (vec!["tasks", "sandbox"], false),
            (vec!["tasks", "sandbox", "--reconcile"], false),
            (vec!["board", "sandbox", "--no-color"], false),
        ] {
            let fixture = FinishedPane::with_kind(recorded, kind);
            fixture.screen_with_status(running, "idle");
            let (output, calls) = fixture.run(&args, "background");
            assert_code(&output, 0);
            fixture.assert_no_close(&calls);
            fixture.assert_last_read(&calls, false);
            assert_eq!(
                fixture.read_screen().as_deref(),
                Some(running),
                "{kind}: {args:?}"
            );
            let report = format!("{}{}", stdout(&output), stderr(&output));
            assert_eq!(
                report.matches(reason).count(),
                1,
                "{kind}: {args:?}: {report}"
            );
            let history =
                fs::read_to_string(fixture.sandbox.project.join(".multiverse/routing.log"))
                    .unwrap();
            let results: Vec<_> = history
                .lines()
                .filter(|line| {
                    line.contains("event=result") && line.contains(&format!("task={TASK}\t"))
                })
                .collect();
            assert_eq!(
                results.len(),
                1,
                "outcome must remain recorded once: {history}"
            );
            let state = if recorded { "done" } else { "reconciled" };
            assert!(
                results[0].contains(&format!("status=done\tstate={state}\t")),
                "{history}"
            );
            fixture.screen_with_status(&cleared, "idle");
            let (output, calls) = fixture.run(&reclaim_args(), "background-cleared");
            assert_code(&output, 0);
            assert_eq!(
                fixture.read_screen(),
                None,
                "{kind}: {args:?}: a later reclaim must release the pane"
            );
            fixture.assert_last_read(&calls, true);
        }
    }
}

/// Exercise the actual --wait and council callers, not only their shared
/// teardown. Without the background check the new Claude pane is closed;
/// refusing the successful turn changes exit 0; leaking it fails the later
/// reclaim after its footer is cleared.
#[cfg(unix)]
#[test]
fn successful_wait_and_council_turns_keep_background_work_for_a_later_reclaim() {
    use std::os::unix::fs::PermissionsExt;

    for council in [false, true] {
        let mut fixture = FinishedPane::with_kind(true, "claude");
        let config_path = fixture.sandbox.root.join("config/config.toml");
        let mut config = fs::read_to_string(&config_path)
            .unwrap()
            .replace(
                "pool = \"codex:integration\"",
                "pool = \"claude:integration\"",
            )
            .replace(
                "builder = [\"test-seat\"]",
                "builder = [\"test-seat\"]\ncouncil = [\"test-seat\", \"second-seat\"]",
            );
        config.push_str(&format!(
            r#"
[accounts.second-seat]
kind = "codex"
short = "cx"
config_dir_var = "CODEX_HOME"
config_dir = {:?}
pool = "codex:second"

[roles.council]
write_scope = "none"
skills = []

[roles.council.models]
claude = "test-model"
codex = "gpt-test"
"#,
            fixture.sandbox.root.join("codex-home").to_str().unwrap()
        ));
        fs::write(config_path, config).unwrap();
        let real = fixture
            .sandbox
            .command("true")
            .get_envs()
            .find(|(key, _)| *key == "HERDR_BIN_PATH")
            .and_then(|(_, value)| value.map(std::path::PathBuf::from))
            .expect("sandbox pins the repository fake");
        let running =
            include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
        let script = fixture.sandbox.root.join("finished-background-herdr.py");
        fs::write(
            &script,
            format!(
                r#"#!/usr/bin/env python3
import json
import os
from pathlib import Path
import subprocess
import sys

real = {real:?}
args = sys.argv[1:]
if args[:2] != ["agent", "prompt"]:
    os.execv(real, [real, *args])
reply = subprocess.run([real, *args], capture_output=True)
sys.stderr.buffer.write(reply.stderr)
if reply.returncode == 0:
    payload = json.loads(reply.stdout)
    agent = payload["result"]["agent"]
    if agent["agent"] == "claude":
        path = Path(os.environ["MV_FAKE_HERDR_STATE"])
        state = json.loads(path.read_text())
        state["text"][agent["pane_id"]] = {running}
        path.write_text(json.dumps(state))
sys.stdout.buffer.write(reply.stdout)
sys.exit(reply.returncode)
"#,
                real = real.to_str().unwrap(),
                running = serde_json::to_string(running).unwrap()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let calls_path = fixture.sandbox.root.join("turn-calls.jsonl");
        let mut command = fixture.sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
        command
            .current_dir(&fixture.sandbox.project)
            .env("HERDR_BIN_PATH", &script)
            .env("MV_FAKE_HERDR_CALLS", &calls_path);
        if council {
            command.args([
                "council",
                ".",
                "Which case should we check?",
                "--yes",
                "--timeout",
                "5",
            ]);
        } else {
            command.args(dispatch_args());
        }
        let output = command.output().unwrap();
        assert_code(&output, 0);
        let report = format!("{}{}", stdout(&output), stderr(&output));
        assert_eq!(
            report
                .matches("waiting-on-shell: a background shell is still running")
                .count(),
            1,
            "{report}"
        );
        let state: Value = serde_json::from_slice(
            &fs::read(fixture.sandbox.root.join("fake-herdr.json")).unwrap(),
        )
        .unwrap();
        let kept = state["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| {
                // The fake's fleet has Claude agents of other projects.
                agent["agent"] == "claude"
                    && agent["name"] != AGENT
                    && agent["cwd"] == json!(fixture.sandbox.project)
            })
            .expect("successful turn must leave its Claude pane open");
        fixture.pane = kept["pane_id"].as_str().unwrap().to_owned();
        let calls: Vec<Vec<String>> = fs::read_to_string(calls_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        fixture.assert_no_close(&calls);
        assert_eq!(
            fixture.read_screen().as_deref(),
            Some(running),
            "{report}\n{calls:?}"
        );
        if council {
            // Council leaves outcome recording to reconciliation. Recording
            // the successful answer must also preserve the running footer.
            let (output, calls) = fixture.run(&["tasks", "sandbox", "--reconcile"], "turn-record");
            assert_code(&output, 0);
            fixture.assert_no_close(&calls);
            fixture.assert_last_read(&calls, false);
        }
        let tasks = mv_state::tasks::sweep_tasks(&fixture.sandbox.project);
        let task = tasks
            .iter()
            .find(|task| task.pane.as_deref() == Some(fixture.pane.as_str()))
            .unwrap();
        assert!(task.recorded, "successful turn still records its outcome");
        assert_eq!(task.status, Some(mv_state::tasks::TaskStatus::Done));
        fixture.screen_with_status(&running.replace(" · 1 shell", ""), "idle");
        let (output, calls) = fixture.run(&reclaim_args(), "turn-reclaim");
        assert_code(&output, 0);
        assert_eq!(fixture.read_screen(), None);
        fixture.assert_last_read(&calls, true);
    }
}
