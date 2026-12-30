//! Card `20261212-b-b29dde`: `dispatch` refuses an empty or whitespace-only
//! brief as a usage error (exit 2) before claiming a seat, enqueueing, or
//! creating a worktree, branch, routing-log dispatch, or pane.
//!
//! Every run uses the repository's fake Herdr (`HERDR_BIN_PATH`) and the
//! isolated sandbox: temporary HOME, config, state, and project checkouts.
//! Never the real fleet.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

const EMPTY_BRIEF: &str = "dispatch: the brief is empty; nothing was dispatched";
const INTO_TASK: &str = "20250101-builder-abcdef";

fn enable_queue(sandbox: &Sandbox) {
    let path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&path).unwrap();
    config.push_str("\n[queue]\nenabled = true\n");
    fs::write(&path, config).unwrap();
}

fn dispatch(sandbox: &Sandbox, task: &str, extra: &[&str]) -> Output {
    let mut args = vec![
        "dispatch",
        sandbox.project.to_str().unwrap(),
        task,
        "--role",
        "builder",
        "--yes",
        "--no-reconcile",
        "--timeout",
        "5",
    ];
    args.extend_from_slice(extra);
    sandbox.cli(&args)
}

fn worktree_ids(project: &Path) -> Vec<String> {
    let dir = project.join(".multiverse/worktrees");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    ids.sort();
    ids
}

fn routing_log(project: &Path) -> String {
    fs::read_to_string(project.join(".multiverse/routing.log")).unwrap_or_default()
}

fn dispatch_events(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("event=dispatch"))
        .collect()
}

fn queue_tickets(sandbox: &Sandbox) -> Vec<PathBuf> {
    let dir = mv_state::queue_store::tickets_dir(&sandbox.root.join("runtime"));
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut tickets: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|e| e.path())
        .collect();
    tickets.sort();
    tickets
}

fn assert_refused_without_dispatch(
    sandbox: &Sandbox,
    output: &Output,
    routing_before: &str,
    worktrees_before: &[String],
    tickets_before: &[PathBuf],
) {
    assert_code(output, 2);
    assert!(
        stderr(output).contains(EMPTY_BRIEF),
        "stderr must name the empty brief: {}",
        stderr(output)
    );
    assert!(
        stdout(output).is_empty(),
        "usage refusal must not print to stdout: {}",
        stdout(output)
    );
    assert_eq!(worktree_ids(&sandbox.project), worktrees_before);
    assert_eq!(routing_log(&sandbox.project), routing_before);
    assert_eq!(
        dispatch_events(&routing_log(&sandbox.project)),
        dispatch_events(routing_before)
    );
    assert_eq!(queue_tickets(sandbox), tickets_before);
}

#[test]
fn empty_brief_exits_two_and_creates_no_dispatch_artifacts() {
    let sandbox = Sandbox::new();
    enable_queue(&sandbox);
    let routing_before = routing_log(&sandbox.project);
    let worktrees_before = worktree_ids(&sandbox.project);
    let tickets_before = queue_tickets(&sandbox);

    let output = dispatch(&sandbox, "", &[]);
    assert_refused_without_dispatch(
        &sandbox,
        &output,
        &routing_before,
        &worktrees_before,
        &tickets_before,
    );
}

#[test]
fn whitespace_only_brief_exits_two_and_creates_no_dispatch_artifacts() {
    let sandbox = Sandbox::new();
    enable_queue(&sandbox);
    let routing_before = routing_log(&sandbox.project);
    let worktrees_before = worktree_ids(&sandbox.project);
    let tickets_before = queue_tickets(&sandbox);

    let output = dispatch(&sandbox, "  \n\t", &[]);
    assert_refused_without_dispatch(
        &sandbox,
        &output,
        &routing_before,
        &worktrees_before,
        &tickets_before,
    );
}

#[test]
fn into_with_an_empty_brief_leaves_the_target_lane_untouched() {
    let sandbox = Sandbox::new();
    enable_queue(&sandbox);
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
        .create(INTO_TASK, "HEAD")
        .unwrap()
        .path;
    let task_dir = lane.join(".multiverse/tasks").join(INTO_TASK);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("brief.md"), "# Previous task\nkeep this\n").unwrap();
    fs::write(task_dir.join("marker"), "lane-untouched\n").unwrap();
    let log = format!(
        "2025-01-01T00:00:00Z\tevent=dispatch\ttask={INTO_TASK}\trole=builder\taccount=test-seat\n"
    );
    fs::write(sandbox.project.join(".multiverse/routing.log"), &log).unwrap();

    let routing_before = routing_log(&sandbox.project);
    let worktrees_before = worktree_ids(&sandbox.project);
    let tickets_before = queue_tickets(&sandbox);
    let brief_before = fs::read_to_string(task_dir.join("brief.md")).unwrap();
    let marker_before = fs::read_to_string(task_dir.join("marker")).unwrap();

    let output = dispatch(&sandbox, "", &["--into", INTO_TASK]);
    assert_refused_without_dispatch(
        &sandbox,
        &output,
        &routing_before,
        &worktrees_before,
        &tickets_before,
    );
    assert_eq!(
        fs::read_to_string(task_dir.join("brief.md")).unwrap(),
        brief_before
    );
    assert_eq!(
        fs::read_to_string(task_dir.join("marker")).unwrap(),
        marker_before
    );
    assert!(lane.is_dir(), "the adopted lane directory must still exist");
}

/// Non-empty briefs still dispatch: `a_real_dispatch_prints_the_dispatched_line`
/// in `commands::dispatch` covers the CLI announcement path, and
/// `into_reclaims_terminal_idle_or_done_pane_and_dispatches_without_force`
/// covers a live `--yes --into` dispatch against this same sandbox.
#[test]
fn nonempty_brief_is_not_the_empty_brief_usage_error() {
    let sandbox = Sandbox::new();
    let output = dispatch(&sandbox, "map the repo", &["--dry-run"]);
    assert_ne!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        !stderr(&output).contains(EMPTY_BRIEF),
        "a real brief must not be refused as empty: {}",
        stderr(&output)
    );
}
