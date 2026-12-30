//! Card `20261116-b-34a189`: proof that `tasks --reclaimable` trusts a
//! live pane as its own recorded task's occupant when that pane's label
//! still names the task (`mv_state::tasks::reclaimable_panes`'s
//! `label_names_task` gate, fed by `AgentPanes::pane_label` -> `pane get`).
//! The sibling fixture in `legacy_name_guard.rs`
//! (`seed_reclaimable_legacy_fixer_task`) dispatches with no `agent=` at
//! all, which short-circuits that gate entirely (`task.agent.is_none()` ->
//! `(true, true)`); this file is the one integration test that actually
//! drives the label-matching path end to end, against the real built
//! `fake-herdr` binary.
//!
//! Run with `cargo test -p mv-cli --test reclaim_pane_label --locked`.

// `support`'s other helpers (`cli_without_curl`, `dispatch`,
// `dispatch_background_with_slow_pane_layout`, `snapshot`, `task_dirs`,
// `seed_task`) exist for other integration binaries' own coverage; each
// integration test compiles `mod support` fresh, so unused ones would
// otherwise warn here, as `prompt_commands.rs`/`legacy_name_guard.rs`
// already document next to their own identical `#[allow(dead_code)]`.
#[allow(dead_code)]
mod support;

use std::fs;

use serde_json::Value;
use support::{assert_code, stdout, Sandbox};

/// A single recorded, done `builder` task whose pane is still live and
/// whose label (set the same way `mv_engine::runner::pane_rename` labels a
/// real dispatch, via `runner::pane_label`'s own
/// `"{agent} · {program} · {model} · {seat} · {role} {task_id}"` shape)
/// still names this exact task. No `branch=` and no
/// `.multiverse/worktrees/<task>` lane, so `reclaim_lane_is_safe` finds
/// nothing to check and falls straight to the occupancy witness this test
/// exists to exercise.
fn seed_live_labelled_builder_task(sandbox: &Sandbox) -> String {
    let workspace = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        "reclaim-label",
        "--cwd",
        sandbox.project.to_str().unwrap(),
    ]);
    let workspace: Value = serde_json::from_slice(&workspace.stdout).expect("JSON reply");
    let pane_id = workspace["result"]["root_pane"]["pane_id"]
        .as_str()
        .expect("workspace create returns a root pane id")
        .to_string();

    let task_id = "20250101-builder-aaaaaa".to_string();
    let agent_name = "x-build-cl";
    sandbox.herdr(&[
        "agent", "start", agent_name, "--pane", &pane_id, "--kind", "codex",
    ]);
    let label =
        format!("{agent_name} · claude-interactive · test-model · test-seat · builder {task_id}");
    sandbox.herdr(&["pane", "rename", &pane_id, &label]);

    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "2025-01-01T00:00:00+00:00\tevent=dispatch\ttask={task_id}\tproject=sandbox\trole=builder\taccount=test-seat\tpool=codex:integration\toutcome=chain-primary\tagent={agent_name}\n\
             2025-01-01T00:01:00+00:00\tevent=started\ttask={task_id}\tpane={pane_id}\n\
             2025-01-01T00:02:00+00:00\tevent=result\ttask={task_id}\tstatus=done\tstate=done\trevisions=0\n"
        ),
    )
    .unwrap();
    task_id
}

#[test]
fn reclaimable_prints_would_close_for_a_live_pane_whose_label_still_names_its_task() {
    let sandbox = Sandbox::new();
    let task_id = seed_live_labelled_builder_task(&sandbox);

    let output = sandbox.cli(&["tasks", "sandbox", "--no-reconcile", "--reclaimable"]);
    assert_code(&output, 0);
    let text = stdout(&output);

    assert!(
        text.contains(&format!("would close {task_id} ")),
        "a live pane whose label still names its own dispatching task must be \
         listed as a reclaim candidate (\"would close\"), not stale bookkeeping: {text}"
    );
    assert!(
        !text.contains("stale bookkeeping"),
        "a confirmed occupant (matching name and pane label) must never fall \
         through to the stale-bookkeeping list: {text}"
    );
}

/// [`seed_live_labelled_builder_task`], recorded failed-to-start instead, with
/// `screen` on its pane and no agent Herdr detected in it.
#[cfg(unix)]
fn seed_agentless_failed_start(sandbox: &Sandbox, screen: &str) -> String {
    let task_id = seed_live_labelled_builder_task(sandbox);
    let log_path = sandbox.project.join(".multiverse/routing.log");
    let log = fs::read_to_string(&log_path).unwrap();
    let log: String = log
        .lines()
        .filter(|line| !line.contains("event=started"))
        .map(|line| {
            let line = line.replace(
                "status=done\tstate=done\trevisions=0",
                "status=failed\tstate=failed-to-start\trevisions=0\tpane=PANE",
            );
            format!("{line}\n")
        })
        .collect();
    let state_path = sandbox.root.join("fake-herdr.json");
    let mut fake: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let agents = fake["agents"].as_array_mut().unwrap();
    let index = agents
        .iter()
        .position(|agent| agent["name"] == "x-build-cl")
        .unwrap();
    let pane = agents.remove(index)["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    fake["text"][&pane] = screen.into();
    fs::write(&state_path, serde_json::to_vec(&fake).unwrap()).unwrap();
    fs::write(&log_path, log.replace("PANE", &pane)).unwrap();
    task_id
}

/// Task `20261225-builder-f9a816`: a pane on a usage-limit dialog is waiting
/// for a human, so it is listed with the dialog's name and `--yes` keeps it.
/// The dialog is read from the pane, since Herdr lists no agent in it.
// Unix only: closes a pane, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn reclaimable_keeps_a_failed_start_pane_on_a_usage_limit_dialog() {
    let sandbox = Sandbox::new();
    let dialog = include_str!("../../../tests/fixtures/rate-limit/codex-out-of-credits.txt");
    let task_id = seed_agentless_failed_start(&sandbox, dialog);
    for apply in [false, true] {
        let mut args = vec!["tasks", "sandbox", "--no-reconcile", "--reclaimable"];
        if apply {
            args.push("--yes");
        }
        let output = sandbox.cli(&args);
        assert_code(&output, 0);
        let text = stdout(&output);
        assert!(
            text.lines()
                .any(|line| line.contains(&format!("kept {task_id} "))
                    && line.ends_with("needs a human: usage-limit prompt")),
            "{text}"
        );
        assert!(stdout(&sandbox.herdr(&["pane", "list"])).contains(&task_id));
    }
}

/// A lane whose pane is still on a trust dialog was never recorded failed,
/// and is listed all the same.
// Unix only: closes a pane, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn reclaimable_lists_an_unrecorded_lane_parked_on_a_trust_dialog() {
    let sandbox = Sandbox::new();
    let dialog =
        include_str!("../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt");
    let task_id = seed_agentless_failed_start(&sandbox, dialog);
    let state = sandbox.project.join(".multiverse");
    let log_path = state.join("routing.log");
    let log = fs::read_to_string(&log_path).unwrap();
    let log: String = log
        .lines()
        .map(|line| {
            let line = line
                .replace("event=result", "event=pane")
                .replace("\tstatus=failed\tstate=failed-to-start\trevisions=0", "");
            format!("{line}\n")
        })
        .collect();
    fs::write(&log_path, log).unwrap();
    fs::create_dir_all(state.join("evidence")).unwrap();
    fs::write(
        state.join(format!("evidence/{task_id}-failed-to-start.txt")),
        "reason: needs-attention:trust-dialog\n",
    )
    .unwrap();

    let output = sandbox.cli(&[
        "tasks",
        "sandbox",
        "--no-reconcile",
        "--reclaimable",
        "--yes",
    ]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.lines()
            .any(|line| line.contains(&format!("kept {task_id} "))
                && line.ends_with("needs a human: trust dialog")),
        "{text}"
    );
    assert!(stdout(&sandbox.herdr(&["pane", "list"])).contains(&task_id));
}

/// Task `20261225-builder-d41830`: a lane recorded failed-to-start whose
/// pane is still open, with no agent in it, is listed by `--reclaimable` and
/// closed by `--yes`, through the real `pane list` and `pane close`.
// Unix only: closes a pane, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn reclaimable_lists_and_closes_an_agentless_failed_start_pane() {
    let sandbox = Sandbox::new();
    let task_id =
        seed_agentless_failed_start(&sandbox, "host % codex --sandbox 'workspace-wri\nquote> ");

    let reclaim = ["tasks", "sandbox", "--no-reconcile", "--reclaimable"];
    let preview = sandbox.cli(&reclaim);
    assert_code(&preview, 0);
    let text = stdout(&preview);
    assert!(text.contains("failed to start, pane still open:"), "{text}");
    assert!(text.contains(&format!("would close {task_id} ")), "{text}");
    assert!(!text.contains("stale bookkeeping"), "{text}");
    assert!(stdout(&sandbox.herdr(&["pane", "list"])).contains(&task_id));

    let mut apply = reclaim.to_vec();
    apply.push("--yes");
    let closed = sandbox.cli(&apply);
    assert_code(&closed, 0);
    let text = stdout(&closed);
    assert!(text.contains(&format!("closed {task_id} ")), "{text}");
    assert!(text.contains(", confirmed gone"), "{text}");
    assert!(!stdout(&sandbox.herdr(&["pane", "list"])).contains(&task_id));
}

/// Card 20261204-b-c175d7: a recorded outcome is not permission to close
/// a pane still running its own background work, even when Herdr says done.
// Unix only: closes a pane, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn background_work_guards_reclaim_and_workers_under_fake_herdr() {
    let agy_running =
        include_str!("../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
    let agy_idle = include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");
    let claude_running =
        include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
    let claude_idle = claude_running.replace(" · 1 shell", "");
    for (kind, text, busy, expected_status) in [
        ("antigravity", agy_running, true, "working"),
        ("antigravity", agy_idle, false, "done"),
        ("claude", claude_running, true, "waiting-on-shell"),
        ("claude", claude_idle.as_str(), false, "done"),
    ] {
        for state in ["idle", "done"] {
            let sandbox = Sandbox::new();
            let config_path = sandbox.root.join("config/config.toml");
            let config = fs::read_to_string(&config_path).unwrap().replace(
                "kind = \"codex\"",
                &format!("kind = {kind:?}\nshort = \"bg\""),
            );
            let config = config.replace(
                "codex = \"gpt-test\"",
                &format!("codex = \"gpt-test\"\n{kind} = \"test-model\""),
            );
            let config = if kind == "claude" {
                config.replace(
                    "config_dir_var = \"CODEX_HOME\"",
                    "config_dir_var = \"CLAUDE_CONFIG_DIR\"",
                )
            } else {
                config
            };
            fs::write(&config_path, config).unwrap();
            let task = seed_live_labelled_builder_task(&sandbox);
            let state_path = sandbox.root.join("fake-herdr.json");
            let mut fake: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
            let agent = fake["agents"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|agent| agent["name"] == "x-build-cl")
                .unwrap();
            agent["name"] = "sandbox-buil-bg".into();
            agent["agent_status"] = state.into();
            let pane = agent["pane_id"].as_str().unwrap().to_string();
            fake["text"][&pane] = text.into();
            fs::write(&state_path, serde_json::to_vec(&fake).unwrap()).unwrap();
            let log_path = sandbox.project.join(".multiverse/routing.log");
            let log = fs::read_to_string(&log_path)
                .unwrap()
                .replace("x-build-cl", "sandbox-buil-bg");
            fs::write(log_path, log).unwrap();

            let output = sandbox.cli(&["workers", "--read-only", "--json"]);
            assert_code(&output, 0);
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            let row = report["workers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["task"] == task)
                .unwrap();
            assert_eq!(
                row["status"],
                if busy { expected_status } else { state },
                "{kind}: {}",
                stdout(&output)
            );

            let calls_path = sandbox.root.join("calls.jsonl");
            for apply in [false, true] {
                let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
                command
                    .env_remove("MULTIVERSE_STATE_DIR")
                    .env_remove("MULTIVERSE_CONFIG")
                    .env("MV_FAKE_HERDR_CALLS", &calls_path)
                    .args([
                        "tasks",
                        "sandbox",
                        "--no-reconcile",
                        "--reclaimable",
                        "--config",
                        config_path.to_str().unwrap(),
                    ]);
                if apply {
                    command.arg("--yes");
                }
                let output = command.output().unwrap();
                assert_code(&output, 0);
                let output = stdout(&output);
                assert!(
                    output.contains(&format!(
                        "{} {task} ",
                        if busy {
                            "kept"
                        } else if apply {
                            "closed"
                        } else {
                            "would close"
                        }
                    )),
                    "{kind}: {output}"
                );
                let calls: Vec<Vec<String>> = fs::read_to_string(&calls_path)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let closes: Vec<_> = calls
                    .iter()
                    .filter(|args| args.starts_with(&["pane".into(), "close".into()]))
                    .collect();
                assert_eq!(
                    closes.len(),
                    usize::from(apply && !busy),
                    "{kind}/{state}: {calls:?}"
                );
                if let Some(close) = closes.first() {
                    assert_eq!(close[2], pane);
                }
            }
        }
    }
}
