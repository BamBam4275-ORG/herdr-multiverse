//! Input pointers/copies and backlog source references, with isolated fake Herdr.

#[allow(dead_code)]
mod support;

#[cfg(unix)]
use std::fs;

use support::{assert_code, stdout, Sandbox};

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn read_only_dispatch_saves_input_pointers_without_copying() {
    let sandbox = Sandbox::new();
    let input = sandbox.root.join("notes with spaces.md");
    fs::write(&input, "external evidence").unwrap();
    let output = sandbox.dispatch(
        "Read the supplied evidence",
        &[
            "--yes",
            "--no-reconcile",
            "--input",
            input.to_str().unwrap(),
        ],
    );
    assert_code(&output, 0);
    let tasks = sandbox.task_dirs();
    assert_eq!(tasks.len(), 1);
    let brief = fs::read_to_string(tasks[0].join("brief.md")).unwrap();
    assert!(brief.contains(&format!("## Read these inputs:\n- {}", input.display())));
    assert!(!brief.contains("external evidence"));
    assert!(!sandbox.project.join(".multiverse/inputs").exists());
    assert!(!sandbox.project.join(".multiverse/worktrees").exists());
    assert_eq!(fs::read_to_string(input).unwrap(), "external evidence");
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn writer_dispatch_keeps_copying_inputs_into_its_lane() {
    let sandbox = Sandbox::new();
    let input = sandbox.root.join("notes with spaces.md");
    fs::write(&input, "external evidence").unwrap();
    let output = sandbox.cli(&[
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "Read the supplied evidence",
        "--role",
        "builder",
        "--yes",
        "--no-reconcile",
        "--input",
        input.to_str().unwrap(),
    ]);
    assert_code(&output, 0);
    let lane = fs::read_dir(sandbox.project.join(".multiverse/worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let task = lane.file_name().unwrap().to_str().unwrap();
    let relative = format!(".multiverse/inputs/{task}/notes with spaces.md");
    assert_eq!(
        fs::read_to_string(lane.join(&relative)).unwrap(),
        "external evidence"
    );
    let brief =
        fs::read_to_string(lane.join(format!(".multiverse/tasks/{task}/brief.md"))).unwrap();
    assert!(brief.contains(&relative));
    assert!(!brief.contains("## Read these inputs:"));
    assert_eq!(fs::read_to_string(input).unwrap(), "external evidence");
}

#[test]
fn backlog_source_reference_survives_cli_write_and_history_projection() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&[
        "backlog",
        "add",
        "Follow the evidence",
        "--source",
        "proj#6000",
    ]);
    assert_code(&output, 0);
    let item = stdout(&output)
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    let output = sandbox.cli(&["backlog", "show", &item]);
    assert_code(&output, 0);
    assert!(stdout(&output).contains("Follow the evidence"));
    let items = mv_state::backlog::read_items(&sandbox.project, false);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].source, "proj#6000");
    assert_eq!(items[0].item, item);
}
