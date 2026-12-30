//! Settled foreign lanes must cost the same capacity before and after
//! `workers` records their outcomes. Every CLI uses the isolated fake
//! Herdr, config, state, HOME and projects from the existing sandbox.

#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
#[cfg(unix)]
use support::stderr;
use support::{assert_code, stdout, Sandbox};

fn snapshot_excluding_pane_watch(sandbox: &Sandbox) -> BTreeMap<PathBuf, Vec<u8>> {
    // `multiverse workers` writes stalled-pane hashes to
    // `runtime/pane-watch.json` and its lock by design (main commit 4e8d178).
    let mut files = sandbox.snapshot();
    files.remove(Path::new("runtime/pane-watch.json"));
    files.remove(Path::new("runtime/pane-watch.json.lock"));
    files
}

fn seed_foreign_lanes(sandbox: &Sandbox, cap: u32) -> String {
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("kind = \"codex\"", "kind = \"codex\"\nshort = \"ts\"");
    fs::write(
        &config_path,
        format!(
            "max_concurrent = {cap}\n{config}\n[projects.recipient.chains]\nbuilder = [\"test-seat\"]\n"
        ),
    )
    .unwrap();

    let mut log = String::new();
    let mut panes = Vec::new();
    for index in 1..=3 {
        let task = format!("20250101-builder-a0000{index}");
        let name = format!("recipient-buil-ts-{index}");
        let workspace = sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            &format!("lane-{index}"),
            "--cwd",
            sandbox.recipient.to_str().unwrap(),
        ]);
        let workspace: Value = serde_json::from_slice(&workspace.stdout).unwrap();
        let pane = workspace["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        sandbox.herdr(&["agent", "start", &name, "--pane", &pane, "--kind", "codex"]);
        log.push_str(&format!(
            "2025-01-01T00:00:00Z\tevent=dispatch\ttask={task}\tproject=recipient\trole=builder\taccount=test-seat\tagent={name}\n\
             2025-01-01T00:01:00Z\tevent=started\ttask={task}\tpane={pane}\n"
        ));
        let task_dir = sandbox.recipient.join(".multiverse/tasks").join(&task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "# Result\nCompleted.\n").unwrap();
        panes.push(pane);
    }
    // Two terminal lanes have stopped; the third has a status file but
    // is still working and must continue holding the one occupied slot.
    let state_path = sandbox.root.join("fake-herdr.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    for agent in state["agents"].as_array_mut().unwrap() {
        if let Some(index) = panes.iter().position(|pane| agent["pane_id"] == *pane) {
            agent["agent_status"] = ["done", "idle", "working"][index].into();
        }
    }
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    fs::write(sandbox.recipient.join(".multiverse/routing.log"), &log).unwrap();
    log
}

fn status_count(sandbox: &Sandbox) -> u64 {
    let output = sandbox.cli(&["status", "--json"]);
    assert_code(&output, 0);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    status["fleet"]["workers"].as_u64().unwrap()
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn workers_status_and_dispatch_agree_on_foreign_done_unrecorded_lanes() {
    for cap in [1, 2] {
        let sandbox = Sandbox::new();
        let log = seed_foreign_lanes(&sandbox, cap);
        let log_path = sandbox.recipient.join(".multiverse/routing.log");
        let before = snapshot_excluding_pane_watch(&sandbox);
        assert_eq!(status_count(&sandbox), 1);
        let workers = sandbox.cli(&["workers", "--read-only"]);
        assert_code(&workers, 0);
        assert!(stdout(&workers).contains(&format!("workers 1/{cap}")));
        let workers = sandbox.cli(&["workers", "--read-only", "--json"]);
        assert_code(&workers, 0);
        let workers: Value = serde_json::from_slice(&workers.stdout).unwrap();
        assert_eq!(workers["worker_count"], 1);
        assert_eq!(workers["workers"].as_array().unwrap().len(), 3);
        assert_eq!(
            snapshot_excluding_pane_watch(&sandbox),
            before,
            "readers must not write"
        );

        let workers = sandbox.cli(&["workers"]);
        assert_code(&workers, 0);
        assert!(stdout(&workers).contains(&format!("workers 1/{cap}")));
        let recorded = fs::read_to_string(&log_path).unwrap();
        assert_eq!(recorded.matches("event=result").count(), 2);
        assert_eq!(status_count(&sandbox), 1);

        // Restore the unrecorded history so dispatch must independently
        // establish room, rather than benefit from workers' write above.
        fs::write(&log_path, &log).unwrap();
        // `--no-queue`: the queue is on by default (card
        // `20261208-b-b9ced6`); this test pins today's refusal at cap.
        let output = sandbox.dispatch("Inspect the project", &["--yes", "--no-queue"]);
        if cap == 1 {
            // Plan-time `DispatchError::FleetCapExceeded` maps through
            // `to_engine_error` -> `EngineError::NeedsConfig` -> exit 3.
            assert_code(&output, 3);
            assert!(
                stderr(&output).contains("workers 1/1: 1 agent(s) already running"),
                "{}",
                stderr(&output)
            );
        } else {
            assert_code(&output, 0);
            assert!(
                stdout(&output).contains("Dispatched"),
                "{}",
                stdout(&output)
            );
            assert!(
                fs::read_to_string(sandbox.project.join(".multiverse/routing.log"))
                    .unwrap()
                    .contains("event=started")
            );
        }
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            log,
            "dispatch must never record another project's outcomes"
        );
    }
}

#[test]
fn a_dirty_done_lane_keeps_capacity_without_readers_refreshing_its_index() {
    let sandbox = Sandbox::new();
    seed_foreign_lanes(&sandbox, 3);
    let task = "20250101-builder-a00001";
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.recipient).unwrap();
    let lane = worktrees.create(task, "HEAD").unwrap().path;
    // Keep task audit files out of the dirty-work observation, as in an
    // ordinary lane. The only pending change is the unfinished file.
    fs::write(
        sandbox.recipient.join(".git/info/exclude"),
        ".multiverse/\n",
    )
    .unwrap();
    let task_dir = lane.join(".multiverse/tasks").join(task);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("status"), "done\n").unwrap();
    fs::write(task_dir.join("result.md"), "# Result\nCompleted.\n").unwrap();
    fs::write(lane.join("unfinished.txt"), "pending work\n").unwrap();
    // A tracked file's stale stat makes a normal `git status` refresh
    // the index even though its contents are unchanged. Readers must
    // leave those bytes alone as well as preserve the unfinished work.
    fs::File::open(lane.join("README.md"))
        .unwrap()
        .set_times(
            fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
            ),
        )
        .unwrap();

    let before = snapshot_excluding_pane_watch(&sandbox);
    assert_eq!(status_count(&sandbox), 2);
    let workers = sandbox.cli(&["workers", "--read-only"]);
    assert_code(&workers, 0);
    assert!(
        stdout(&workers).contains("workers 2/3"),
        "{}",
        stdout(&workers)
    );
    assert_eq!(
        snapshot_excluding_pane_watch(&sandbox),
        before,
        "Git index and history must stay unchanged"
    );

    fs::remove_file(lane.join("unfinished.txt")).unwrap();
    assert_eq!(status_count(&sandbox), 1, "the clean lane is now settled");
}
