//! Dispatch chain provenance and explicit preference boundaries, with fake Herdr.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

const LANE: &str = "20250101-builder-abcdef";
const SOURCE: &str = ".multiverse/roster.toml overrides config.toml";

fn fixture(local: bool, pinned: bool, queue: bool) -> Sandbox {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&path).unwrap();
    config = config.replace(
        "[projects.sandbox]\n",
        &format!(
            "[projects.sandbox]\n{}",
            if pinned { "seat = \"test-seat\"\n" } else { "" }
        ),
    );
    config = config.replace(
        "builder = [\"test-seat\"]",
        "builder = [\"test-seat\", \"seat-b\", \"seat-c\"]",
    );
    config = config.replace("on_exhausted = \"queue\"", "on_exhausted = \"degrade\"");
    for (name, short) in [("seat-b", "sb"), ("seat-c", "sc")] {
        config.push_str(&format!("\n[accounts.{name}]\nkind = \"codex\"\nshort = \"{short}\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:{name}\"\n", sandbox.root.join("codex-home").display()));
    }
    if queue {
        config.push_str("\n[queue]\nenabled = true\n");
    }
    fs::write(path, config).unwrap();
    if local {
        fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
        fs::write(
            sandbox.project.join(".multiverse/roster.toml"),
            "[chains]\nbuilder = [\"test-seat\", \"seat-b\"]\n",
        )
        .unwrap();
    }
    sandbox
}

fn dispatch(sandbox: &Sandbox, extra: &[&str]) -> Output {
    let mut args = vec![
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "Check the layout",
        "--role",
        "builder",
        "--scope",
        "README.md",
        "--timeout",
        "5",
        "--no-reconcile",
    ];
    args.extend_from_slice(extra);
    sandbox.cli(&args)
}

fn no_launch(sandbox: &Sandbox, before: &std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>) {
    assert_eq!(
        &sandbox.snapshot(),
        before,
        "refusal must leave config, state, project and fake Herdr unchanged"
    );
}

#[test]
fn roster_card_and_routing_reason_name_override_only_for_overridden_role() {
    let sandbox = fixture(true, false, false);
    let before = sandbox.snapshot();
    let preview = dispatch(&sandbox, &["--dry-run"]);
    assert_code(&preview, 0);
    no_launch(&sandbox, &before);
    let text = stdout(&preview);
    assert!(
        text.contains(&format!("  chain       test-seat → seat-b ({SOURCE})\n")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("reason=") && line.contains(SOURCE)),
        "{text}"
    );
    let launched = dispatch(&sandbox, &["--yes"]);
    assert_code(&launched, 0);
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        log.lines().any(|line| line.contains("event=dispatch")
            && line
                .split('\t')
                .any(|field| field.starts_with("reason=") && field.contains(SOURCE))),
        "{log}"
    );

    let global = fixture(false, false, false);
    let preview = dispatch(&global, &["--dry-run"]);
    assert_code(&preview, 0);
    assert!(stdout(&preview).contains("  chain       test-seat → seat-b → seat-c\n"));
    assert!(!stdout(&preview).contains("roster.toml"));
    // A roster that overrides Builder must not mark Scout as local.
    let scout = sandbox.dispatch("Inspect the layout", &["--dry-run"]);
    assert_code(&scout, 0);
    assert!(!stdout(&scout).contains("roster.toml"));
}

#[test]
fn off_chain_explicit_preference_refuses_before_any_launch_or_queue_write() {
    for local in [false, true] {
        // For the config-only case, shorten the global chain as well.
        for (prefer, extra) in [
            ("seat-c", vec!["--yes"]),
            ("sc", vec!["--dry-run"]),
            ("sc", vec!["--yes", "--into", LANE]),
            ("seat-c", vec!["--yes", "--prefer", "sb"]),
            ("sb", vec!["--yes", "--prefer", "sc"]),
            ("sc", vec!["--yes", "--fleet-full"]),
        ] {
            let sandbox = fixture(local, false, true);
            if !local {
                let path = sandbox.root.join("config/config.toml");
                let config = fs::read_to_string(&path).unwrap().replace(
                    "builder = [\"test-seat\", \"seat-b\", \"seat-c\"]",
                    "builder = [\"test-seat\", \"seat-b\"]",
                );
                fs::write(path, config).unwrap();
            }
            if extra.contains(&"--fleet-full") {
                let path = sandbox.root.join("config/config.toml");
                let config = fs::read_to_string(&path).unwrap();
                fs::write(path, format!("max_concurrent = 1\n{config}")).unwrap();
                let log = sandbox.recipient.join(".multiverse/routing.log");
                fs::create_dir_all(log.parent().unwrap()).unwrap();
                fs::write(log, format!("{}\tevent=dispatch\ttask=20250101-scout-fedcba\tproject=recipient\trole=scout\taccount=test-seat\tpool=codex:integration\tagent=recipient-scou-test\n", mv_core::time::now_stamp())).unwrap();
            }
            let before = sandbox.snapshot();
            let mut args = vec!["--prefer", prefer];
            args.extend(extra.into_iter().filter(|arg| *arg != "--fleet-full"));
            let output = dispatch(&sandbox, &args);
            assert_code(&output, 2);
            let message = stderr(&output);
            assert!(
                message.contains("seat-c") && message.contains("test-seat → seat-b"),
                "{message}"
            );
            assert!(
                message.contains(if local {
                    ".multiverse/roster.toml (overrides config.toml)"
                } else {
                    "from config.toml"
                }),
                "{message}"
            );
            no_launch(&sandbox, &before);
        }
    }
}

#[test]
fn in_chain_preference_reorders_and_off_chain_fleet_default_is_ignored() {
    let sandbox = fixture(true, false, false);
    mv_engine::selector::save_fleet_prefer(&sandbox.root.join("runtime"), &["seat-c".into()])
        .unwrap();
    let baseline = dispatch(&sandbox, &["--dry-run"]);
    assert_code(&baseline, 0);
    assert!(stdout(&baseline).contains("  selected    test-seat\n"));
    let preferred = dispatch(&sandbox, &["--dry-run", "--prefer", "sb"]);
    assert_code(&preferred, 0);
    assert!(stdout(&preferred).contains("  selected    seat-b\n"));
    let unknown = dispatch(&sandbox, &["--yes", "--prefer", "missing-seat"]);
    assert_code(&unknown, 3);
    assert!(stderr(&unknown).contains("missing-seat"));
}

#[test]
fn pinned_project_ignores_off_chain_preference_and_proceeds() {
    let sandbox = fixture(true, true, false);
    let output = dispatch(&sandbox, &["--yes", "--prefer", "sc"]);
    assert_code(&output, 0);
    assert!(stderr(&output).contains("--prefer ignored"));
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("account=test-seat"), "{log}");
    assert!(!log.contains(SOURCE), "{log}");
}

#[test]
fn exhausted_chain_never_uses_free_off_chain_seat_for_fresh_or_into_dispatch() {
    for into in [false, true] {
        let sandbox = fixture(true, false, true);
        if into {
            let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
                .unwrap()
                .create(LANE, "HEAD")
                .unwrap()
                .path;
            let task = lane.join(".multiverse/tasks").join(LANE);
            fs::create_dir_all(&task).unwrap();
            fs::write(task.join("status"), "done\n").unwrap();
        }
        // Both chain seats have one live worker and a cap of one.
        // The configured seat-c has no worker and remains free.
        let mut log = String::new();
        for (seat, short, task) in [
            ("test-seat", "test", "20250101-builder-111111"),
            ("seat-b", "sb", "20250101-builder-222222"),
        ] {
            assert_code(&sandbox.cli(&["accounts", "limit", seat, "1"]), 0);
            let created = sandbox.herdr(&[
                "workspace",
                "create",
                "--label",
                seat,
                "--cwd",
                sandbox.recipient.to_str().unwrap(),
            ]);
            let created: serde_json::Value = serde_json::from_slice(&created.stdout).unwrap();
            let pane = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
            let agent = format!("recipient-buil-{short}");
            sandbox.herdr(&["agent", "start", &agent, "--pane", pane, "--kind", "codex"]);
            log.push_str(&format!("{}\tevent=dispatch\ttask={task}\tproject=recipient\trole=builder\taccount={seat}\tagent={agent}\n", mv_core::time::now_stamp()));
        }
        let state_path = sandbox.root.join("fake-herdr.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        for agent in state["agents"].as_array_mut().unwrap() {
            agent["agent_status"] = "working".into();
        }
        fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        fs::create_dir_all(sandbox.recipient.join(".multiverse")).unwrap();
        fs::write(sandbox.recipient.join(".multiverse/routing.log"), log).unwrap();
        let before = sandbox.snapshot();
        // The queue is on, and would park this seat-cap refusal.
        let extra = if into {
            vec!["--yes", "--no-queue", "--into", LANE]
        } else {
            vec!["--yes", "--no-queue"]
        };
        let output = dispatch(&sandbox, &extra);
        assert_code(&output, 3);
        let message = stderr(&output);
        assert!(
            message.contains(SOURCE) && message.contains("every account"),
            "{message}"
        );
        assert!(
            message.contains("test-seat") && message.contains("seat-b"),
            "{message}"
        );
        assert!(!message.contains("seat-c:"), "{message}");
        assert_eq!(sandbox.project.join(".multiverse/worktrees").exists(), into);
        assert!(!sandbox.project.join(".multiverse/routing.log").exists());
        assert!(!sandbox.root.join("runtime/dispatch-queue").exists());
        assert_eq!(sandbox.snapshot(), before);
    }
}

#[test]
fn from_revise_checks_preference_before_writing_a_new_task() {
    let sandbox = fixture(true, false, true);
    let directory = sandbox.project.join(".multiverse/tasks").join(LANE);
    fs::create_dir_all(&directory).unwrap();
    let brief = mv_engine::brief::Brief::new(
        LANE,
        "Builder",
        "test-seat",
        &sandbox.project,
        "Check the layout",
    );
    fs::write(directory.join("brief.md"), brief.render()).unwrap();
    fs::write(directory.join("revise"), "README.md: clarify the example\n").unwrap();
    let before = sandbox.snapshot();
    let output = sandbox.cli(&[
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "--from-revise",
        LANE,
        "--prefer",
        "sc",
        "--yes",
        "--no-reconcile",
    ]);
    assert_code(&output, 2);
    let message = stderr(&output);
    assert!(
        message.contains("seat-c")
            && message.contains("test-seat → seat-b")
            && message.contains(".multiverse/roster.toml"),
        "{message}"
    );
    no_launch(&sandbox, &before);
}
