//! Foreign councillors and borrowed Critics are fleet resources: they are
//! admitted only with fleet room and other projects' floors preserved,
//! and retain borrowed fleet slots once running. All CLI calls use the
//! existing isolated sandbox and repository fake Herdr.

// Unix only: its fake programs are scripts that run by their first line.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::Value;
use support::{assert_code, stderr, stdout, Sandbox};

fn configure(sandbox: &Sandbox, pinned: bool, max_lanes: u32) {
    let pin = if pinned {
        "seat = \"seat-a\"\nborrow_critic = true"
    } else {
        ""
    };
    let config = format!(
        r#"max_concurrent = 1
[accounts.seat-a]
kind = "codex"
short = "sa"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "vendor-a:1"

[accounts.seat-b]
kind = "codex"
short = "sb"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "vendor-b:1"

[projects.local]
path = '{project}'
queue = "own"
max_lanes = {max_lanes}
{pin}

[projects.local.chains]
scout = ["seat-a"]
council = ["seat-a", "seat-b"]
critic = ["seat-b", "seat-a"]

[projects.shared]
path = '{recipient}'

[projects.shared.chains]
scout = ["seat-a"]

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
codex = "gpt-test"

[roles.critic]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.critic.models]
codex = "gpt-test"

[roles.council]
write_scope = "none"

[roles.council.models]
codex = "gpt-test"
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    );
    let path = sandbox.root.join("config/config.toml");
    fs::write(&path, config).unwrap();
    mv_config::load::load_config(&path).expect("valid own-queue council fixture");
}

fn start_pane(sandbox: &Sandbox, name: &str) {
    let workspace = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        name,
        "--cwd",
        sandbox.project.to_str().unwrap(),
    ]);
    let workspace: Value = serde_json::from_slice(&workspace.stdout).unwrap();
    let pane = workspace["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap();
    sandbox.herdr(&["agent", "start", name, "--pane", pane, "--kind", "codex"]);
}

/// Keep fake councillors working rather than using fake-herdr's automatic
/// brief/result completion. Every Herdr operation still runs the repository fake.
fn active_council_herdr(sandbox: &Sandbox) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins fake-herdr");
    let script = sandbox.root.join("active-council-herdr.py");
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
# No brief path means the fake cannot write a completed status/result pair.
args[-1] = "Remain active without writing a result."
reply = subprocess.run([real, *args], capture_output=True)
sys.stderr.buffer.write(reply.stderr)
if reply.returncode:
    sys.stdout.buffer.write(reply.stdout)
    sys.exit(reply.returncode)
payload = json.loads(reply.stdout)
agent = payload["result"]["agent"]
path = Path(os.environ["MV_FAKE_HERDR_STATE"])
state = json.loads(path.read_text())
for row in state["agents"]:
    if row["name"] == agent["name"]:
        row["agent_status"] = "working"
        agent["agent_status"] = "working"
for pane in state["panes"]:
    if pane["pane_id"] == agent["pane_id"]:
        pane["agent_status"] = "working"
path.write_text(json.dumps(state))
print(json.dumps(payload))
"#,
            real = real.to_str().unwrap(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn set_pane_status(sandbox: &Sandbox, name: &str, status: &str) {
    let path = sandbox.root.join("fake-herdr.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let agent = state["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|agent| agent["name"] == name)
        .expect("created fake agent");
    agent["agent_status"] = status.into();
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
}

fn seed_task(sandbox: &Sandbox, suffix: &str, name: &str, seat: Option<&str>) {
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut text = fs::read_to_string(&log).unwrap_or_default();
    let account = seat.map_or(String::new(), |seat| format!("\taccount={seat}"));
    text.push_str(&format!(
        "{}\tevent=dispatch\ttask=20261208-council-{suffix}\tproject=local\trole=council\tagent={name}{account}\n",
        mv_core::time::now_stamp()
    ));
    fs::write(log, text).unwrap();
}

/// One working on-pin Scout holds an own-queue lane without using the fleet.
fn seed_on_pin_scout(sandbox: &Sandbox) {
    let name = "local-scou-sa";
    start_pane(sandbox, name);
    set_pane_status(sandbox, name, "working");
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        format!(
            "{}\tevent=dispatch\ttask=20261208-scout-aaaaaa\tproject=local\trole=scout\t\
             account=seat-a\tpool=vendor-a:1\tagent={name}\n",
            mv_core::time::now_stamp()
        ),
    )
    .unwrap();
}

fn shared_dispatch(sandbox: &Sandbox, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "dispatch",
        sandbox.recipient.to_str().unwrap(),
        "Inspect the shared project",
        "--role",
        "scout",
    ];
    args.extend_from_slice(extra);
    sandbox.cli(&args)
}

fn status(sandbox: &Sandbox) -> Value {
    let output = sandbox.cli(&["status", "--json"]);
    assert_code(&output, 0);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_counts(sandbox: &Sandbox, held: u32, working: u32) {
    let snapshot = status(sandbox);
    assert_eq!(snapshot["fleet"]["workers"], held);
    assert_eq!(snapshot["fleet"]["working"], working);
    let board = sandbox.cli(&["board", "--all", "--no-color"]);
    assert_code(&board, 0);
    let board = stdout(&board);
    assert!(board.contains(&format!("{working} working")), "{board}");
    assert!(board.contains(&format!("{held} held / 1 cap")), "{board}");
    let workers = sandbox.cli(&["workers", "--read-only", "--json"]);
    assert_code(&workers, 0);
    let workers: Value = serde_json::from_slice(&workers.stdout).unwrap();
    assert_eq!(workers["worker_count"], held);
}

/// Revert: clone the project's open count into the off-pin gate and the
/// on-pin Scout prevents council admission. Restore the per-root counts
/// flag and the later fleet dispatch is admitted.
#[test]
fn a_convened_foreign_councillor_keeps_the_last_fleet_slot() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    seed_on_pin_scout(&sandbox);
    assert_eq!(status(&sandbox)["fleet"]["workers"], 0);
    let council = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", active_council_herdr(&sandbox))
        .args([
            "council",
            sandbox.project.to_str().unwrap(),
            "Which design should we keep?",
            "--yes",
            "--timeout",
            "0.01",
        ])
        .output()
        .unwrap();
    // The fake starts both councillors but writes no answers. Timeout leaves
    // their panes open, exactly the state whose capacity must remain held.
    assert_code(&council, 1);
    let tasks = mv_state::tasks::sweep_tasks(&sandbox.project);
    assert_eq!(tasks.len(), 3, "{}", stdout(&council));
    let councillors: Vec<_> = tasks.iter().filter(|task| task.role == "council").collect();
    assert_eq!(councillors.len(), 2, "{tasks:?}");
    for task in councillors {
        assert!(task.started_at.is_some(), "{task:?}\n{}", stdout(&council));
        assert!(!task.recorded && task.file_status.is_none(), "{task:?}");
    }
    assert_eq!(
        tasks
            .iter()
            .filter(|task| task.account.as_deref() == Some("seat-b"))
            .count(),
        1
    );
    assert_eq!(status(&sandbox)["fleet"]["workers"], 1);
    let dispatch = shared_dispatch(&sandbox, &["--yes", "--no-queue"]);
    assert_code(&dispatch, 3);
    assert!(
        stderr(&dispatch).contains("workers 1/1:"),
        "{}",
        stderr(&dispatch)
    );
    assert!(!sandbox.recipient.join(".multiverse/routing.log").exists());
}

/// Revert: count every own-queue task in the fleet and this dispatch is refused.
#[test]
fn an_on_pin_lane_leaves_the_fleet_slot_free() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    // A contradictory pane suffix must not override durable account=seat-a.
    start_pane(&sandbox, "local-coun-sb");
    seed_task(&sandbox, "aaaaaa", "local-coun-sb", Some("seat-a"));
    assert_eq!(status(&sandbox)["fleet"]["workers"], 0);
    let dispatch = shared_dispatch(&sandbox, &["--yes"]);
    assert_code(&dispatch, 0);
    assert!(
        stdout(&dispatch).contains("Dispatched"),
        "{}",
        stdout(&dispatch)
    );
}

/// Revert: exclude own roots in either fleet counter and the expected one is zero.
#[test]
fn tracked_foreign_workers_agree_with_the_board_and_workers_summary() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    start_pane(&sandbox, "local-coun-sa");
    start_pane(&sandbox, "local-coun-sb");
    // Routing-log accounts win over both contradictory pane suffixes.
    seed_task(&sandbox, "aaaaaa", "local-coun-sa", Some("seat-b"));
    seed_task(&sandbox, "bbbbbb", "local-coun-sb", Some("seat-a"));
    set_pane_status(&sandbox, "local-coun-sa", "working");
    set_pane_status(&sandbox, "local-coun-sb", "working");
    assert_counts(&sandbox, 1, 1);
    set_pane_status(&sandbox, "local-coun-sa", "idle");
    assert_counts(&sandbox, 1, 0);
}

/// Revert: skip all own-queue live panes and an untracked foreign seat counts zero.
#[test]
fn live_panes_and_old_records_without_accounts_use_the_same_pin_rule() {
    for tracked in [false, true] {
        let sandbox = Sandbox::new();
        configure(&sandbox, true, 3);
        for (suffix, name) in [("aaaaaa", "local-coun-sa"), ("bbbbbb", "local-coun-sb")] {
            start_pane(&sandbox, name);
            set_pane_status(&sandbox, name, "working");
            if tracked {
                seed_task(&sandbox, suffix, name, None);
            }
        }
        assert_counts(&sandbox, 1, 1);
        let dispatch = shared_dispatch(&sandbox, &["--yes", "--no-queue"]);
        // Tracked tasks refuse at plan time; untracked panes at final admission.
        assert_code(&dispatch, if tracked { 3 } else { 1 });
        assert!(
            stderr(&dispatch).contains("workers 1/1:"),
            "{}",
            stderr(&dispatch)
        );
    }
}

/// Revert: treat an absent pin as foreign and an unpinned own queue fills the fleet.
#[test]
fn an_unpinned_own_queue_keeps_all_councillors_outside_the_fleet() {
    let sandbox = Sandbox::new();
    configure(&sandbox, false, 3);
    for (suffix, name, seat) in [
        ("aaaaaa", "local-coun-sa", "seat-a"),
        ("bbbbbb", "local-coun-sb", "seat-b"),
    ] {
        start_pane(&sandbox, name);
        set_pane_status(&sandbox, name, "working");
        seed_task(&sandbox, suffix, name, Some(seat));
    }
    assert_counts(&sandbox, 0, 0);
}

/// Revert: exclude foreign councillors from own max_lanes and the local plan passes.
#[test]
fn foreign_councillors_still_use_the_projects_total_lane_ceiling() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 1);
    seed_task(&sandbox, "aaaaaa", "local-coun-sb", Some("seat-b"));
    let dispatch = sandbox.dispatch("Inspect the local project", &["--dry-run"]);
    assert_code(&dispatch, 3);
    assert!(
        stderr(&dispatch).contains("own queue local 1/1:"),
        "{}",
        stderr(&dispatch)
    );
}

/// A Critic borrowed off `seat-a` onto `seat-b`: the pinned seat's vendor
/// is excluded, so every seat it can take is off the project's pin.
fn borrowed_critic(sandbox: &Sandbox, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "Review the local work",
        "--role",
        "critic",
        "--exclude-vendor",
        "seat-a",
    ];
    args.extend_from_slice(extra);
    sandbox.cli(&args)
}

/// One unrecorded fleet-queue lane dispatched now: it holds the only fleet
/// slot through its startup grace whether or not Herdr lists it.
fn seed_fleet_lane(sandbox: &Sandbox) {
    let log = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        format!(
            "{}\tevent=dispatch\ttask=20261208-scout-ffffff\tproject=shared\trole=scout\t\
             account=seat-a\tpool=vendor-a:1\tagent=shared-scou-ffffff\n",
            mv_core::time::now_stamp()
        ),
    )
    .unwrap();
}

/// Revert: drop the plan-time off-pin gate and the borrowed Critic's dry
/// run accepts the full fleet instead of refusing with exit code 3.
#[test]
fn a_borrowed_critic_is_refused_when_the_fleet_is_full() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    seed_on_pin_scout(&sandbox);
    seed_fleet_lane(&sandbox);
    assert_eq!(status(&sandbox)["fleet"]["workers"], 1);
    for extra in [&["--dry-run"][..], &["--yes", "--no-queue"][..]] {
        let dispatch = borrowed_critic(&sandbox, extra);
        assert_code(&dispatch, 3);
        assert!(
            stderr(&dispatch).contains("workers 1/1:"),
            "{}",
            stderr(&dispatch)
        );
    }
    let tasks = mv_state::tasks::sweep_tasks(&sandbox.project);
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].role, "scout");
}

/// Revert: discard other projects' floor gaps in the off-pin gate and the
/// borrowed Critic takes the fleet slot reserved for the shared project.
#[test]
fn a_borrowed_critic_preserves_another_projects_unmet_floor() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        config.replace("[projects.shared]", "[projects.shared]\nmin_slots = 1"),
    )
    .unwrap();
    mv_config::load::load_config(&path).expect("valid fleet floor fixture");
    seed_on_pin_scout(&sandbox);
    assert_eq!(status(&sandbox)["fleet"]["workers"], 0);
    for extra in [&["--dry-run"][..], &["--yes", "--no-queue"][..]] {
        let dispatch = borrowed_critic(&sandbox, extra);
        assert_code(&dispatch, 3);
        let error = stderr(&dispatch);
        assert!(
            error.contains("other projects still need 1 slot(s)"),
            "{error}"
        );
        assert!(error.contains("shared"), "{error}");
    }
    let tasks = mv_state::tasks::sweep_tasks(&sandbox.project);
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].role, "scout");
}

/// Revert: drop the final-admission off-pin gate and the live fleet worker
/// the plan-time count cannot see no longer refuses the borrowed Critic.
#[test]
fn a_borrowed_critic_is_refused_at_admission_by_a_live_fleet_worker() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    // An untracked foreign councillor pane: only the live listing sees it.
    start_pane(&sandbox, "local-coun-sb");
    set_pane_status(&sandbox, "local-coun-sb", "working");
    let dispatch = borrowed_critic(&sandbox, &["--yes", "--no-queue"]);
    assert_code(&dispatch, 1);
    assert!(
        stderr(&dispatch).contains("workers 1/1:"),
        "{}",
        stderr(&dispatch)
    );
    assert!(mv_state::tasks::sweep_tasks(&sandbox.project).is_empty());
}

/// Revert: clone the project's open count into the off-pin gate and the
/// on-pin Scout prevents Critic admission. Tag the Critic as on-pin (or never
/// count own-queue tasks) and the later fleet dispatch is admitted.
#[test]
fn an_admitted_borrowed_critic_counts_once_in_the_fleet() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    seed_on_pin_scout(&sandbox);
    assert_eq!(status(&sandbox)["fleet"]["workers"], 0);
    let dispatch = borrowed_critic(&sandbox, &["--yes"]);
    assert_code(&dispatch, 0);
    assert!(
        stdout(&dispatch).contains("on seat-b"),
        "{}",
        stdout(&dispatch)
    );
    let tasks = mv_state::tasks::sweep_tasks(&sandbox.project);
    assert_eq!(tasks.len(), 2, "{tasks:?}");
    let critic = tasks.iter().find(|task| task.role == "critic").unwrap();
    assert_eq!(critic.account.as_deref(), Some("seat-b"));
    // The fake completes a prompted brief at once; keep the Critic running.
    // A read-only role's brief lives under the project's own task dir.
    let dir = sandbox
        .project
        .join(".multiverse/tasks")
        .join(&critic.task_id);
    for name in ["status", "result.md"] {
        let _ = fs::remove_file(dir.join(name));
    }
    set_pane_status(&sandbox, critic.agent.as_deref().unwrap(), "working");
    assert_counts(&sandbox, 1, 1);
    let shared = shared_dispatch(&sandbox, &["--yes", "--no-queue"]);
    assert_code(&shared, 3);
    assert!(
        stderr(&shared).contains("workers 1/1:"),
        "{}",
        stderr(&shared)
    );
}

/// Revert: gate every own-queue dispatch on the fleet and this on-pin
/// dispatch is refused by the fleet lane.
#[test]
fn an_on_pin_dispatch_is_admitted_while_the_fleet_is_full() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    seed_fleet_lane(&sandbox);
    assert_eq!(status(&sandbox)["fleet"]["workers"], 1);
    let dispatch = sandbox.cli(&[
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "Inspect the local project",
        "--role",
        "scout",
        "--yes",
    ]);
    assert_code(&dispatch, 0);
    assert!(
        stdout(&dispatch).contains("on seat-a"),
        "{}",
        stdout(&dispatch)
    );
}

/// Revert: restore `is_some_and` in the per-task seat refinement and the
/// pinned project's unknown-seat task frees its fleet slot.
#[test]
fn an_unknown_seat_counts_only_in_a_pinned_own_queue() {
    for pinned in [true, false] {
        let sandbox = Sandbox::new();
        configure(&sandbox, pinned, 3);
        // No account and a pane name no project's naming recognizes.
        start_pane(&sandbox, "mystery-pane");
        set_pane_status(&sandbox, "mystery-pane", "working");
        seed_task(&sandbox, "cccccc", "mystery-pane", None);
        let held = u32::from(pinned);
        assert_eq!(status(&sandbox)["fleet"]["workers"], held);
        let dispatch = shared_dispatch(&sandbox, &["--yes", "--no-queue"]);
        if pinned {
            assert_code(&dispatch, 3);
            assert!(
                stderr(&dispatch).contains("workers 1/1:"),
                "{}",
                stderr(&dispatch)
            );
        } else {
            assert_code(&dispatch, 0);
        }
    }
}

/// Revert: drop `mv_config`'s same-path check and two own-queue pins share
/// one checkout, leaving its tasks' pin to iteration order.
#[test]
fn two_own_queue_entries_cannot_share_one_checkout() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true, 3);
    let path = sandbox.root.join("config/config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str(&format!(
        "\n[projects.twin]\npath = '{}'\nqueue = \"own\"\nmax_lanes = 3\nseat = \"seat-b\"\n\n\
         [projects.twin.chains]\nscout = [\"seat-b\"]\n",
        sandbox.project.display()
    ));
    fs::write(&path, text).unwrap();
    let err = mv_config::load::load_config(&path).unwrap_err();
    assert!(err.message().contains("same path"), "{}", err.message());
}
