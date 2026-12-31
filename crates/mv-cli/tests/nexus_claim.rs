#[allow(dead_code)]
mod support;

use std::fs;
use support::{assert_code, stderr, Sandbox};

fn write_claim(sandbox: &Sandbox, token: &str) {
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/nexus.claim"),
        serde_json::to_vec(&serde_json::json!({
            // As the program writes it: with `\\?\` in front on Windows.
            "project_root": fs::canonicalize(&sandbox.project).unwrap(),
            "workspace_id": "w52",
            "pane_id": "w52:p1",
            "agent_name": "sandbox-nexus",
            "token": token,
            "started_at": "2026-12-01T00:00:00Z"
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn old_token_dispatch_refuses_before_any_write() {
    let sandbox = Sandbox::new();
    write_claim(&sandbox, "current-token");
    let before = sandbox.snapshot();
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MULTIVERSE_NEXUS_TOKEN", "old-token")
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "retired session",
            "--role",
            "scout",
            "--yes",
            "--timeout",
            "5",
        ])
        .output()
        .unwrap();
    assert_code(&output, 2);
    assert!(stderr(&output).contains("this session is no longer the Nexus for sandbox"));
    assert_eq!(before, sandbox.snapshot());
}

fn token_cli(sandbox: &Sandbox, token: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    if let Some(token) = token {
        command.env("MULTIVERSE_NEXUS_TOKEN", token);
    }
    command.args(args).output().unwrap()
}

fn interactive(sandbox: &Sandbox) {
    let path = sandbox.root.join("config/config.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("kind = \"codex\"", "kind = \"codex\"\ninteractive = true");
    fs::write(path, format!("lend_interactive_to_workers = true\n{text}")).unwrap();
}

/// An open Nexus with its claim, both left behind by `start`.
#[cfg(unix)]
fn open_nexus(sandbox: &Sandbox) {
    interactive(sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
}

/// The same on Windows, which refuses `start` but closes a Nexus.
#[cfg(windows)]
fn open_nexus(sandbox: &Sandbox) {
    const AGENT: &str = "sandbox-nexu-te";
    interactive(sandbox);
    let reply = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        "sandbox",
        "--cwd",
        sandbox.project.to_str().unwrap(),
    ]);
    let reply: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
    let pane = &reply["result"]["root_pane"];
    let (workspace, pane) = (
        pane["workspace_id"].as_str().unwrap(),
        pane["pane_id"].as_str().unwrap(),
    );
    sandbox.herdr(&["agent", "start", AGENT, "--pane", pane, "--kind", "codex"]);
    mv_state::nexus_claim::Claim::fresh(&sandbox.project, workspace, pane, AGENT)
        .unwrap()
        .write()
        .unwrap();
    fs::write(sandbox.project.join(".multiverse").join("start.lock"), "").unwrap();
}

fn claim(sandbox: &Sandbox) -> mv_state::nexus_claim::Claim {
    mv_state::nexus_claim::read(&sandbox.project)
        .unwrap()
        .unwrap()
}

#[test]
fn guarded_writes_refuse_without_changes_and_readers_remain_available() {
    let sandbox = Sandbox::new();
    write_claim(&sandbox, "current-token");
    for args in [
        vec!["backlog", "add", "retired write", "--why", "test"],
        vec!["tasks", "sandbox", "--reconcile"],
        vec!["activity", "send", "recipient", "retired mail"],
        vec![
            "activity",
            "update",
            "20000101-builder-000001",
            "--phase",
            "working",
        ],
        vec!["start", "sandbox"],
        vec!["stop", "sandbox"],
        vec!["halt", "off"],
    ] {
        let before = sandbox.snapshot();
        let output = token_cli(&sandbox, Some("old-token"), &args);
        assert_code(&output, 2);
        assert!(
            stderr(&output).contains("2026-12-01T00:00:00Z"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(before, sandbox.snapshot(), "{args:?}");
    }
    for token in [Some("current-token"), None, Some("")] {
        assert_code(
            &token_cli(
                &sandbox,
                token,
                &["backlog", "add", "accepted", "--why", "test"],
            ),
            0,
        );
        assert_code(
            &token_cli(&sandbox, token, &["tasks", "sandbox", "--reconcile"]),
            0,
        );
    }
    for args in [
        vec!["backlog", "list"],
        vec!["tasks", "sandbox", "--read-only"],
        vec!["activity", "inbox", "--peek"],
        vec!["halt", "status"],
        vec!["tasks", "sandbox", "--close-stranded"],
    ] {
        assert_code(&token_cli(&sandbox, Some("old-token"), &args), 0);
    }
    let read_only = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MULTIVERSE_NEXUS_TOKEN", "old-token")
        .env("MULTIVERSE_READ_ONLY", "1")
        .args(["tasks", "sandbox", "--reconcile"])
        .output()
        .unwrap();
    assert_code(&read_only, 0);
    fs::write(sandbox.project.join(".multiverse/nexus.claim"), "broken").unwrap();
    let before = sandbox.snapshot();
    let output = token_cli(
        &sandbox,
        Some("current-token"),
        &["backlog", "add", "bad", "--why", "test"],
    );
    assert_code(&output, 2);
    assert!(stderr(&output).contains(
        &mv_state::nexus_claim::path(&sandbox.project)
            .display()
            .to_string()
    ));
    assert_eq!(before, sandbox.snapshot());
    fs::remove_file(sandbox.project.join(".multiverse/nexus.claim")).unwrap();
    fs::create_dir(sandbox.project.join(".multiverse/nexus.claim")).unwrap();
    let output = token_cli(
        &sandbox,
        Some("current-token"),
        &["backlog", "add", "unreadable", "--why", "test"],
    );
    assert_code(&output, 2);
    assert!(stderr(&output).contains("nexus.claim"));
}

/// The vendor auth dispatch clears for a seat with no `command`.
#[cfg(unix)]
const INHERITED_AUTH: [&str; 3] = [
    "CLAUDE_CODE_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];

/// Runs the one line a dispatch typed into its pane, in a real shell that
/// holds a Nexus token and inherited vendor auth, with a fake `codex` that
/// records its environment. Returns the variable names that agent received.
/// Fails if the line never starts the agent.
#[cfg(unix)]
fn launched_agent_variables(sandbox: &Sandbox, typed: &str) -> Vec<String> {
    let bin = sandbox.root.join("vendor-bin");
    fs::create_dir(&bin).unwrap();
    // A child writes the script, so no fork of this test process can hold it
    // open for writing when it is executed (Linux ETXTBSY).
    let written = sandbox
        .command("/bin/sh")
        .args([
            "-c",
            "printf '%s\\n' '#!/bin/sh' 'env > \"$AGENT_ENV_RECORD\"' > \"$1\" && chmod 700 \"$1\"",
            "sh",
        ])
        .arg(bin.join("codex"))
        .output()
        .unwrap();
    assert_code(&written, 0);
    let record = sandbox.root.join("agent.env");
    let launched = std::process::Command::new("/bin/sh")
        .args(["-c", typed])
        .env_clear()
        .env("HOME", sandbox.root.join("home"))
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("AGENT_ENV_RECORD", &record)
        .env("MULTIVERSE_NEXUS_TOKEN", "current-token")
        .envs(INHERITED_AUTH.map(|name| (name, "inherited")))
        .output()
        .unwrap();
    assert_code(&launched, 0);
    fs::read_to_string(&record)
        .unwrap_or_else(|error| panic!("no agent started by {typed:?}: {error}"))
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// The guarantee is about the agent's environment, not the typed text: the
/// typed line only sources the task's `launch.sh`, which clears the token.
/// Revert: drop `MULTIVERSE_NEXUS_TOKEN` from `start_agent_in_pane`'s `vars`
/// (seat with no `command`) or from `command_launch_line_with_cd` (seat with
/// one), and that seat's agent records the token.
// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn current_and_tokenless_dispatch_work_and_lanes_clear_the_token() {
    for seat_command in [false, true] {
        for token in [Some("current-token"), None] {
            let sandbox = Sandbox::new();
            write_claim(&sandbox, "current-token");
            if seat_command {
                let path = sandbox.root.join("config/config.toml");
                let config = fs::read_to_string(&path).unwrap().replace(
                    "pool = \"codex:integration\"",
                    "pool = \"codex:integration\"\ncommand = \"codex\"",
                );
                fs::write(path, config).unwrap();
            }
            let calls = sandbox.root.join("calls.jsonl");
            let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
            if let Some(token) = token {
                command.env("MULTIVERSE_NEXUS_TOKEN", token);
            }
            let output = command
                .env("MV_FAKE_HERDR_CALLS", &calls)
                .args([
                    "dispatch",
                    sandbox.project.to_str().unwrap(),
                    "accepted",
                    "--role",
                    "scout",
                    "--yes",
                    "--timeout",
                    "5",
                ])
                .output()
                .unwrap();
            assert_code(&output, 0);
            let calls: Vec<Vec<String>> = fs::read_to_string(calls)
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            assert!(!calls
                .iter()
                .flatten()
                .any(|s| s.starts_with("MULTIVERSE_NEXUS_TOKEN=")));
            let typed: Vec<_> = calls
                .iter()
                .filter(|args| args.starts_with(&["pane".into(), "run".into()]))
                .collect();
            assert_eq!(typed.len(), 1, "{typed:?}");
            let received = launched_agent_variables(&sandbox, typed[0].last().unwrap());
            let has = |name: &str| received.iter().any(|variable| variable == name);
            // The agent does inherit the pane shell's other variables.
            assert!(has("AGENT_ENV_RECORD"), "{received:?}");
            assert!(
                !has("MULTIVERSE_NEXUS_TOKEN"),
                "command seat {seat_command}: {received:?}"
            );
            if !seat_command {
                for name in INHERITED_AUTH {
                    assert!(!has(name), "{name}: {received:?}");
                }
            }
        }
    }
}

#[test]
fn messages_verify_only_the_current_sender_and_never_a_relay() {
    let sandbox = Sandbox::new();
    write_claim(&sandbox, "current-token");
    assert_code(
        &token_cli(
            &sandbox,
            Some("current-token"),
            &[
                "activity",
                "send",
                "recipient",
                "current sender",
                "--id",
                "verified",
                "--ask",
            ],
        ),
        0,
    );
    assert_code(
        &token_cli(
            &sandbox,
            None,
            &[
                "activity",
                "send",
                "recipient",
                "worker sender",
                "--id",
                "unverified",
                "--not-a-reply",
            ],
        ),
        0,
    );
    let log = mv_state::activity::ProjectLog::open("recipient", &sandbox.recipient);
    let messages = log.inbox_messages().unwrap();
    assert!(messages[0].nexus_verified);
    assert!(!messages[1].nexus_verified);
    let seq = messages[0].seq.to_string();
    assert_code(
        &token_cli(
            &sandbox,
            Some("current-token"),
            &[
                "activity",
                "reply",
                &format!("recipient#{seq}"),
                "relayed answer",
                "--id",
                "relay",
            ],
        ),
        0,
    );
    let replies = mv_state::activity::ProjectLog::open("sandbox", &sandbox.project)
        .inbox_messages()
        .unwrap();
    assert!(!replies[0].nexus_verified);
    assert_eq!(replies[0].relayed_by.as_deref(), Some("sandbox"));
    for args in [
        vec!["activity", "inbox", "--peek"],
        vec!["activity", "inbox", "--replay-last", "10"],
        vec!["activity", "show", &seq],
    ] {
        let output = sandbox.cli_in(&sandbox.recipient, &args);
        assert_code(&output, 0);
        assert!(support::stdout(&output).contains("verified"));
    }
    let json = sandbox.cli_in(
        &sandbox.recipient,
        &["activity", "inbox", "--peek", "--json"],
    );
    assert_code(&json, 0);
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json[0]["nexus_verified"], true);
    assert_eq!(json[1]["nexus_verified"], false);
    let json = sandbox.cli_in(&sandbox.recipient, &["activity", "show", &seq, "--json"]);
    assert_code(&json, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json.stdout).unwrap()["nexus_verified"],
        true
    );
    fs::remove_file(mv_state::nexus_claim::path(&sandbox.project)).unwrap();
    assert_code(
        &token_cli(
            &sandbox,
            Some("legacy-without-claim"),
            &[
                "activity",
                "send",
                "recipient",
                "legacy session",
                "--id",
                "legacy",
                "--not-a-reply",
            ],
        ),
        0,
    );
    assert!(!log.inbox_messages().unwrap().last().unwrap().nexus_verified);
}

// Unix only: starts a Nexus, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn nexus_launch_passes_token_in_creation_environment_never_in_typed_text() {
    let sandbox = Sandbox::new();
    interactive(&sandbox);
    let calls = sandbox.root.join("calls.jsonl");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", &calls)
        .args(["start", "sandbox"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let first = claim(&sandbox);
    let calls: Vec<Vec<String>> = fs::read_to_string(calls)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(calls.iter().any(
        |args| args.starts_with(&["workspace".into(), "create".into()])
            && args
                .windows(2)
                .any(|pair| pair == ["--env", &format!("MULTIVERSE_NEXUS_TOKEN={}", first.token)])
    ));
    let typed: Vec<_> = calls
        .iter()
        .filter(|args| args.starts_with(&["pane".into(), "run".into()]))
        .collect();
    assert!(!typed.is_empty(), "Nexus launch must include pane run");
    assert!(typed.iter().all(|args| args
        .iter()
        .all(|arg| !arg.contains(&first.token) && !arg.contains("MULTIVERSE_NEXUS_TOKEN"))));
}

#[test]
fn down_without_a_claim_does_not_create_a_start_lock() {
    let sandbox = Sandbox::new();
    open_nexus(&sandbox);
    fs::remove_file(mv_state::nexus_claim::path(&sandbox.project)).unwrap();
    let lock = sandbox.project.join(".multiverse/start.lock");
    fs::remove_file(&lock).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/PASSDOWN.md"),
        "## STATE\nNothing to restart.\n",
    )
    .unwrap();
    fs::write(
        sandbox.project.join(".multiverse/passdown.state"),
        "wrapped",
    )
    .unwrap();
    assert_code(&sandbox.cli(&["down", "sandbox", "--timeout", "2"]), 0);
    assert!(!lock.exists());
    assert!(mv_state::nexus_claim::read(&sandbox.project)
        .unwrap()
        .is_none());
}

// Unix only: starts a Nexus, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn start_claim_is_private_preserved_on_reseed_and_rotated_after_pane_loss() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    interactive(&sandbox);
    let calls = sandbox.root.join("calls.jsonl");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", &calls)
        .args(["start", "sandbox"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let first = claim(&sandbox);
    assert_eq!(
        fs::metadata(mv_state::nexus_claim::path(&sandbox.project))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let calls = fs::read_to_string(calls).unwrap();
    assert!(calls.contains(&format!("MULTIVERSE_NEXUS_TOKEN={}", first.token)));
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_eq!(first, claim(&sandbox));
    assert_code(&sandbox.cli(&["start", "sandbox", "--reseed"]), 0);
    assert_eq!(first, claim(&sandbox));
    // An unreachable Herdr cannot replace a claim.
    let failed = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", "/usr/bin/false")
        .args(["start", "sandbox"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(first, claim(&sandbox));
    sandbox.herdr(&[
        "pane",
        "split",
        "--pane",
        &first.pane_id,
        "--cwd",
        sandbox.project.to_str().unwrap(),
        "--direction",
        "right",
        "--no-focus",
    ]);
    sandbox.herdr(&["pane", "close", &first.pane_id]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_ne!(first.token, claim(&sandbox).token);
    assert_eq!(first.workspace_id, claim(&sandbox).workspace_id);
    assert_code(
        &token_cli(
            &sandbox,
            Some(&first.token),
            &["backlog", "add", "retired", "--why", "test"],
        ),
        2,
    );
}

// Unix only: starts and stops a Nexus, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn stop_removes_only_the_claim_of_the_closed_session() {
    let sandbox = Sandbox::new();
    interactive(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_code(&sandbox.cli(&["stop", "sandbox"]), 0);
    assert!(mv_state::nexus_claim::read(&sandbox.project)
        .unwrap()
        .is_none());
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let mut different = claim(&sandbox);
    different.pane_id = "w999:p9".into();
    different.write().unwrap();
    assert_code(&sandbox.cli(&["stop", "sandbox"]), 0);
    assert_eq!(different, claim(&sandbox));
}

#[test]
fn down_removes_the_captured_claim_after_wrapped_close() {
    let sandbox = Sandbox::new();
    open_nexus(&sandbox);
    let before = claim(&sandbox);
    fs::write(
        sandbox.project.join(".multiverse/PASSDOWN.md"),
        "## STATE\nNothing to restart.\n",
    )
    .unwrap();
    fs::write(
        sandbox.project.join(".multiverse/passdown.state"),
        "wrapped",
    )
    .unwrap();
    assert_code(&sandbox.cli(&["down", "sandbox", "--timeout", "2"]), 0);
    assert!(mv_state::nexus_claim::read(&sandbox.project)
        .unwrap()
        .is_none());
    assert!(!before.token.is_empty());
}

// Unix only: starts and stops a Nexus, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn failed_close_preserves_the_claim_and_a_replacement_during_close_survives() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    interactive(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let before = claim(&sandbox);
    let state_path = sandbox.root.join("fake-herdr.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let agent_idx = state["agents"]
        .as_array()
        .unwrap()
        .iter()
        .position(|a| a["name"] == before.agent_name)
        .unwrap();
    state["agents"][agent_idx]["agent_status"] = "working".into();
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    assert_code(&sandbox.cli(&["stop", "sandbox"]), 1);
    assert_eq!(before, claim(&sandbox));
    state["agents"][agent_idx]["agent_status"] = "idle".into();
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    let real_fake = command
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .unwrap()
        .1
        .unwrap()
        .to_owned();
    let wrapper = sandbox.root.join("close-herdr.py");
    fs::write(
        &wrapper,
        r#"#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:3] == ['workspace', 'close']:
    if os.environ['CLAIM_CLOSE_MODE'] == 'fail':
        sys.exit(1)
    with open(os.environ['CLAIM_TEST_PATH']) as stream:
        claim = json.load(stream)
    claim['token'] = 'replacement-during-close'
    with open(os.environ['CLAIM_TEST_PATH'], 'w') as stream:
        json.dump(claim, stream)
os.execv(os.environ['CLAIM_REAL_FAKE'], [os.environ['CLAIM_REAL_FAKE'], *sys.argv[1:]])
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    for (mode, expected) in [("fail", 1), ("replace", 0)] {
        let output = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("HERDR_BIN_PATH", &wrapper)
            .env("CLAIM_REAL_FAKE", &real_fake)
            .env(
                "CLAIM_TEST_PATH",
                mv_state::nexus_claim::path(&sandbox.project),
            )
            .env("CLAIM_CLOSE_MODE", mode)
            .args(["stop", "sandbox"])
            .output()
            .unwrap();
        assert_code(&output, expected);
        if mode == "fail" {
            assert_eq!(before, claim(&sandbox));
        } else {
            assert_eq!(claim(&sandbox).token, "replacement-during-close");
        }
    }
}

#[test]
fn a_retired_hub_token_cannot_act_on_a_different_project() {
    let sandbox = Sandbox::new();
    let hub = mv_core::path::join(&sandbox.root, "runtime/home");
    fs::create_dir_all(&hub).unwrap();
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[projects.multiverse]\npath = '{}'\n",
        hub.display()
    ));
    fs::write(config_path, config).unwrap();
    let hub_claim =
        mv_state::nexus_claim::Claim::fresh(&hub, "w50", "w50:p1", "hub-nexus").unwrap();
    hub_claim.write().unwrap();
    write_claim(&sandbox, "leaf-token");
    let before = sandbox.snapshot();
    let args = [
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "hub task",
        "--role",
        "scout",
        "--yes",
        "--timeout",
        "5",
    ];
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .current_dir(&hub)
        .env("MULTIVERSE_NEXUS_TOKEN", "retired-hub")
        .args(args)
        .output()
        .unwrap();
    assert_code(&output, 2);
    assert!(stderr(&output).contains("no longer the Nexus for multiverse"));
    assert_eq!(before, sandbox.snapshot());
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .current_dir(&hub)
        .env("MULTIVERSE_NEXUS_TOKEN", &hub_claim.token)
        .args(args)
        .output()
        .unwrap();
    // The guard lets the current hub act. Windows then refuses the start.
    if cfg!(windows) {
        assert_code(&output, 1);
        assert!(
            stderr(&output).contains("dispatch: starting an agent is not supported on Windows yet")
        );
        return;
    }
    assert_code(&output, 0);
}
