//! `dispatch --into` reclaims only the lane's own settled, idle pane.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use serde_json::Value;
use support::{assert_code, stderr, stdout, Sandbox};

const TASK: &str = "20250101-builder-abcdef";
const AGENT: &str = "sandbox-buil-test";

struct Fixture {
    sandbox: Sandbox,
    lane: PathBuf,
    pane: String,
    calls: PathBuf,
}

impl Fixture {
    fn new(status: Option<&str>, state: &str, recorded: bool) -> Self {
        let sandbox = Sandbox::new();
        fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
        assert_code(
            &sandbox
                .command("git")
                .args(["add", ".gitignore"])
                .output()
                .unwrap(),
            0,
        );
        assert_code(
            &sandbox
                .command("git")
                .args([
                    "-c",
                    "user.name=Integration Test",
                    "-c",
                    "user.email=integration@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "ignore task state",
                ])
                .output()
                .unwrap(),
            0,
        );
        let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
            .unwrap()
            .create(TASK, "HEAD")
            .unwrap()
            .path;
        let workspace = sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            "old-lane",
            "--cwd",
            lane.to_str().unwrap(),
        ]);
        let workspace: Value = serde_json::from_slice(&workspace.stdout).unwrap();
        let pane = workspace["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        sandbox.herdr(&["agent", "start", AGENT, "--pane", &pane, "--kind", "codex"]);
        sandbox.herdr(&["pane", "rename", &pane, &format!("builder {TASK}")]);
        let task_dir = lane.join(".multiverse/tasks").join(TASK);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("brief.md"), "# Previous task\n").unwrap();
        fs::write(
            task_dir.join("result.md"),
            "# Previous result\n\nCompleted.\n",
        )
        .unwrap();
        if let Some(status) = status {
            fs::write(task_dir.join("status"), status).unwrap();
            // Worktrees::adopt also accepts the lane-local status file.
        }
        let mut log = format!(
            "2025-01-01T00:00:00Z\tevent=dispatch\ttask={TASK}\trole=builder\taccount=test-seat\tagent={AGENT}\tbranch=multiverse/{TASK}\n\
             2025-01-01T00:01:00Z\tevent=started\ttask={TASK}\tpane={pane}\n"
        );
        if recorded {
            log.push_str(&format!("2025-01-01T00:02:00Z\tevent=result\ttask={TASK}\tstatus=done\tstate=done\trevisions=0\n"));
        }
        fs::write(sandbox.project.join(".multiverse/routing.log"), log).unwrap();
        let calls = sandbox.root.join("calls.jsonl");
        let fixture = Self {
            sandbox,
            lane,
            pane,
            calls,
        };
        fixture.change_agent("agent_status", state);
        fixture
    }

    fn change_agent(&self, field: &str, value: &str) {
        let path = self.sandbox.root.join("fake-herdr.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let agent = state["agents"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|agent| agent["pane_id"] == self.pane)
            .unwrap();
        agent[field] = value.into();
        fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    fn dispatch(&self, extra: &[&str]) -> std::process::Output {
        self.sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("MV_FAKE_HERDR_CALLS", &self.calls)
            .args([
                "dispatch",
                self.sandbox.project.to_str().unwrap(),
                "Continue the previous work",
                "--role",
                "builder",
                "--into",
                TASK,
                "--no-reconcile",
                "--timeout",
                "5",
            ])
            .args(extra)
            .output()
            .unwrap()
    }

    fn closes(&self) -> Vec<String> {
        fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
            .filter(|args| args.starts_with(&["pane".into(), "close".into()]))
            .map(|args| args[2].clone())
            .collect()
    }

    fn seed_unrelated_reclaimable_pane(&self) -> String {
        let task = "20250101-scout-fedcba";
        let workspace = self.sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            "unrelated",
            "--cwd",
            self.sandbox.project.to_str().unwrap(),
        ]);
        let workspace: Value = serde_json::from_slice(&workspace.stdout).unwrap();
        let pane = workspace["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.sandbox.herdr(&[
            "agent",
            "start",
            "unrelated",
            "--pane",
            &pane,
            "--kind",
            "codex",
        ]);
        self.sandbox
            .herdr(&["pane", "rename", &pane, &format!("scout {task}")]);
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(self.sandbox.project.join(".multiverse/routing.log"))
            .unwrap();
        writeln!(log, "2025-01-01T00:00:00Z\tevent=dispatch\ttask={task}\trole=scout\taccount=test-seat\tagent=unrelated\n\
            2025-01-01T00:01:00Z\tevent=started\ttask={task}\tpane={pane}\n\
            2025-01-01T00:02:00Z\tevent=result\ttask={task}\tstatus=done\tstate=done\trevisions=0").unwrap();
        pane
    }
}

#[test]
fn into_reclaims_terminal_idle_or_done_pane_and_dispatches_without_force() {
    for (status, state, recorded) in [
        ("done", "done", true),
        ("blocked", "idle", true),
        ("failed", "done", false),
        ("done", "idle", false),
    ] {
        let fixture = Fixture::new(Some(status), state, recorded);
        let unrelated = fixture.seed_unrelated_reclaimable_pane();
        let output = fixture.dispatch(&["--yes"]);
        assert_code(&output, 0);
        assert!(
            stdout(&output).contains(fixture.lane.to_str().unwrap()),
            "{}",
            stdout(&output)
        );
        assert_eq!(fixture.closes(), vec![fixture.pane.clone()]);
        assert_code(&fixture.sandbox.herdr(&["pane", "get", &unrelated]), 0);
        let tasks = mv_state::tasks::sweep_tasks(&fixture.sandbox.project);
        assert!(tasks
            .iter()
            .any(|task| task.task_id != TASK && task.branch == format!("multiverse/{TASK}")));
    }
}

#[test]
fn into_never_closes_a_working_pane_even_with_force() {
    for extra in [vec!["--yes"], vec!["--yes", "--force"]] {
        let fixture = Fixture::new(Some("done"), "working", true);
        let output = fixture.dispatch(&extra);
        assert_code(&output, 1);
        assert!(stderr(&output).contains("working"), "{}", stderr(&output));
        assert!(
            !stderr(&output).contains("rerun with --force"),
            "{}",
            stderr(&output)
        );
        assert!(fixture.closes().is_empty());
    }
}

#[test]
fn into_keeps_blocked_unknown_or_unreadable_agent_states() {
    for state in ["blocked", "unknown", "busy"] {
        let fixture = Fixture::new(Some("done"), state, true);
        assert_code(&fixture.dispatch(&["--yes", "--force"]), 1);
        assert!(fixture.closes().is_empty());
    }
}

#[test]
fn into_keeps_a_dirty_lane_pane() {
    let fixture = Fixture::new(Some("done"), "done", true);
    fs::write(fixture.lane.join("unfinished.txt"), "unfinished work\n").unwrap();
    assert_code(&fixture.dispatch(&["--yes", "--force"]), 1);
    assert!(fixture.closes().is_empty());
}

#[test]
fn into_never_closes_a_pane_without_terminal_status() {
    for status in [None, Some("running"), Some("donedone")] {
        let fixture = Fixture::new(status, "done", true);
        let output = fixture.dispatch(&["--yes", "--force"]);
        assert_code(&output, 1);
        assert!(
            stderr(&output).contains("terminal status"),
            "{}",
            stderr(&output)
        );
        assert!(fixture.closes().is_empty());
    }
}

#[test]
fn into_never_closes_a_reused_pane_or_mismatched_label() {
    for wrong_name in [true, false] {
        let fixture = Fixture::new(Some("done"), "done", true);
        if wrong_name {
            fixture.change_agent("name", "unrelated-agent");
        } else {
            fixture
                .sandbox
                .herdr(&["pane", "rename", &fixture.pane, "builder another-task"]);
        }
        let output = fixture.dispatch(&["--yes", "--force"]);
        assert_code(&output, 1);
        assert!(fixture.closes().is_empty());
    }
}

#[test]
fn into_dry_run_leaves_terminal_pane_open() {
    let fixture = Fixture::new(Some("done"), "done", true);
    assert_code(&fixture.dispatch(&["--dry-run"]), 0);
    assert!(fixture.closes().is_empty());
}

/// Drop the final input-line guard and --into discards the draft. Keep a
/// cached verdict and the second dispatch never reclaims the cleared pane.
#[test]
fn into_keeps_a_finished_draft_then_reclaims_it_once_cleared() {
    for text in ["half a follow-up", "", "\u{1b}[2mTry another task\u{1b}[0m"] {
        let fixture = Fixture::new(Some("done"), "done", true);
        let state_path = fixture.sandbox.root.join("fake-herdr.json");
        let set_screen = |text: &str| {
            let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
            let screen =
                format!("Completed.\n\n› {text}\n\n  \u{1b}[2msample-model · 90% left\u{1b}[0m\n");
            state["text"][&fixture.pane] = screen.into();
            fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        };
        set_screen(text);
        let output = fixture.dispatch(&["--yes"]);
        if text == "half a follow-up" {
            assert!(
                !output.status.success(),
                "the same lane cannot be reused while its draft remains"
            );
            assert!(fixture.closes().is_empty(), "a draft must keep its pane");
            let state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
            assert!(
                state["text"][&fixture.pane]
                    .as_str()
                    .unwrap()
                    .contains(text),
                "draft must survive"
            );
            set_screen("");
            assert_code(&fixture.dispatch(&["--yes"]), 0);
        } else {
            assert_code(&output, 0);
        }
        assert_eq!(
            fixture.closes(),
            [fixture.pane.as_str()],
            "cleared and vendor-only boxes must release the lane"
        );
    }
}
