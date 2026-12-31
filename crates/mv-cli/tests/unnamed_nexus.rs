//! Recover a restarted Nexus using only isolated fake-Herdr state.
#[allow(dead_code)]
mod support;

use mv_core::path::join;
use serde_json::{json, Value};
use std::fs;
use support::{assert_code, stdout, Sandbox};

fn fixture() -> (Sandbox, String) {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path)
        .unwrap()
        .replace("sandbox", "demo")
        .replace(
            "kind = \"codex\"",
            "kind = \"codex\"\nshort = \"ns\"\ninteractive = true",
        );
    fs::write(
        path,
        format!("lend_interactive_to_workers = true\n{config}"),
    )
    .unwrap();
    fs::write(
        sandbox.root.join("fake-herdr.json"),
        serde_json::to_vec(&json!({
            "workspaces": [], "panes": [], "agents": [], "tabs": [],
            "next_pane": 100, "next_workspace": 100, "sequence": 5000, "text": {}
        }))
        .unwrap(),
    )
    .unwrap();
    let reply = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        "demo",
        "--cwd",
        sandbox.project.to_str().unwrap(),
    ]);
    let reply: Value = serde_json::from_slice(&reply.stdout).unwrap();
    let pane = reply["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    sandbox.herdr(&[
        "agent",
        "start",
        "demo-nexu-ns",
        "--pane",
        &pane,
        "--kind",
        "codex",
    ]);
    sandbox.herdr(&["pane", "rename", &pane, "demo-nexu-ns · codex"]);
    edit(&sandbox, |state| {
        state["agents"][0].as_object_mut().unwrap().remove("name");
    });
    (sandbox, pane)
}

fn edit(sandbox: &Sandbox, update: impl FnOnce(&mut Value)) {
    let path = sandbox.root.join("fake-herdr.json");
    let mut state = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    update(&mut state);
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
}

fn run(sandbox: &Sandbox, args: &[&str]) -> (String, Vec<Vec<String>>) {
    let log = sandbox.root.join("calls.jsonl");
    let _ = fs::remove_file(&log);
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", &log)
        .env("MULTIVERSE_DF_BIN", "/usr/bin/false")
        .args(args)
        .output()
        .unwrap();
    assert_code(&output, 0);
    let calls = fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (stdout(&output), calls)
}

#[test]
fn sweep_recovers_and_renames_a_labelled_unnamed_nexus() {
    let (sandbox, pane) = fixture();
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert!(text.contains("demo: ticked (renamed)"), "{text}");
    let renames: Vec<_> = calls
        .iter()
        .filter(|args| args.starts_with(&["agent".into(), "rename".into()]))
        .collect();
    assert_eq!(
        renames,
        [&vec![
            "agent".to_string(),
            "rename".into(),
            pane,
            "demo-nexu-ns".into()
        ]]
    );
    assert!(calls
        .iter()
        .any(|args| args.starts_with(&["agent".into(), "prompt".into()])));
}

#[test]
fn claim_recovers_a_pane_without_a_nexus_label() {
    let (sandbox, pane) = fixture();
    edit(&sandbox, |state| {
        state["panes"][0]["label"] = json!("terminal");
    });
    let state: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join("fake-herdr.json")).unwrap()).unwrap();
    mv_state::nexus_claim::Claim::fresh(
        &sandbox.project,
        state["panes"][0]["workspace_id"].as_str().unwrap(),
        &pane,
        "demo-nexu-ns",
    )
    .unwrap()
    .write()
    .unwrap();
    let (text, _) = run(&sandbox, &["sweep", "--tick"]);
    assert!(text.contains("demo: ticked (renamed)"), "{text}");
}

#[test]
fn dry_run_reports_the_rename_without_mutating_the_agent() {
    let (sandbox, _) = fixture();
    let (text, calls) = run(&sandbox, &["sweep", "--tick", "--dry-run"]);
    assert!(text.contains("demo: ticked (would rename)"), "{text}");
    assert!(!calls
        .iter()
        .any(|args| args.starts_with(&["agent".into(), "rename".into()])
            || args.starts_with(&["agent".into(), "prompt".into()])));
}

#[test]
fn named_tick_output_stays_unchanged() {
    let (sandbox, _) = fixture();
    edit(&sandbox, |state| {
        state["agents"][0]["name"] = json!("demo-nexu-ns");
    });
    // Keep this fleet to its named project so no unrelated missing Nexus
    // legitimately needs the recovery fetch.
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap().replace(
        &format!(
            "[projects.recipient]\npath = '{}'\n",
            sandbox.recipient.display()
        ),
        "",
    );
    let config = config.replace(
        "[activity.pairs]\ndemo = [\"recipient\"]\nrecipient = [\"demo\"]\n",
        "",
    );
    fs::write(config_path, config).unwrap();
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert_eq!(
        text.lines().find(|line| line.starts_with("demo: ticked")),
        Some("demo: ticked")
    );
    assert!(!calls
        .iter()
        .any(|args| args.starts_with(&["agent".into(), "rename".into()])));
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.as_slice() == ["workspace", "list"])
            .count(),
        1,
        "only the existing heartbeat fetch: {calls:?}"
    );
    assert_eq!(scoped_pane_lists(&calls), 0);
}

fn scoped_pane_lists(calls: &[Vec<String>]) -> usize {
    calls
        .iter()
        .filter(|args| args.starts_with(&["pane".into(), "list".into(), "--workspace".into()]))
        .count()
}

#[test]
fn sweep_ticks_a_labelled_pane_without_a_roster_agent() {
    let (sandbox, pane) = fixture();
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    // A gauge-capable backup makes the gauge lookup run too, even though
    // the recovered Nexus belongs to the Codex home seat.
    fs::write(config_path, format!(
        "{config}\n[accounts.backup]\nkind = 'claude'\nshort = 'bk'\ncommand = 'fake-claude'\nconfig_dir_var = 'CLAUDE_CONFIG_DIR'\nconfig_dir = '{}'\npool = 'claude:backup'\n",
        sandbox.root.join("home").display()
    )).unwrap();
    edit(&sandbox, |state| state["agents"] = json!([]));
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert!(text.contains("demo: ticked\n"), "{text}");
    assert_eq!(scoped_pane_lists(&calls), 1, "{calls:?}");
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.as_slice() == ["workspace", "list"])
            .count(),
        3,
        "recovery, gauge lookup and heartbeat must share the scoped response: {calls:?}"
    );
    assert_eq!(calls.iter().filter(|args| {
        args.starts_with(&["agent".into(), "prompt".into()])
            && matches!(args.get(2), Some(target) if target == &pane || target == "demo-nexu-ns")
    }).count(), 1, "{calls:?}");
}

#[test]
fn sweep_previews_a_labelled_pane_without_a_roster_agent() {
    let (sandbox, pane) = fixture();
    edit(&sandbox, |state| state["agents"] = json!([]));
    let (text, calls) = run(&sandbox, &["sweep", "--tick", "--dry-run"]);
    // The fake refuses agent reads without a roster entry. Recovery must
    // still reach that existing read gate, addressed by the pane id.
    assert!(text.contains("demo: skipped (unreadable)"), "{text}");
    assert!(
        calls
            .iter()
            .any(|args| args.starts_with(&["agent".into(), "read".into(), pane.clone()])),
        "{calls:?}"
    );
    assert_eq!(scoped_pane_lists(&calls), 1, "{calls:?}");
    assert!(
        !calls.iter().any(|args| {
            args.starts_with(&["agent".into(), "rename".into()])
                || args.starts_with(&["agent".into(), "prompt".into()])
        }),
        "{calls:?}"
    );
}

#[test]
fn sweep_refuses_two_labelled_panes_without_roster_agents() {
    let (sandbox, _) = fixture();
    edit(&sandbox, |state| {
        state["agents"] = json!([]);
        let mut pane = state["panes"][0].clone();
        pane["pane_id"] = json!("duplicate");
        state["panes"].as_array_mut().unwrap().push(pane);
    });
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert!(
        text.contains("demo: skipped (no Nexus: 2 unnamed candidates)"),
        "{text}"
    );
    assert_eq!(scoped_pane_lists(&calls), 1, "{calls:?}");
    assert!(
        !calls.iter().any(|args| {
            args.starts_with(&["agent".into(), "rename".into()])
                || args.starts_with(&["agent".into(), "prompt".into()])
        }),
        "{calls:?}"
    );
}

#[test]
fn sweep_does_not_probe_a_workspace_it_cannot_identify() {
    let (sandbox, _) = fixture();
    edit(&sandbox, |state| {
        state["agents"] = json!([]);
        state["workspaces"] = json!([]);
    });
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert!(text.contains("demo: skipped (no Nexus)"), "{text}");
    assert_eq!(scoped_pane_lists(&calls), 0, "{calls:?}");
    assert!(
        !calls.iter().any(|args| {
            args.starts_with(&["agent".into(), "rename".into()])
                || args.starts_with(&["agent".into(), "prompt".into()])
        }),
        "{calls:?}"
    );
}

#[test]
fn unsafe_cwds_and_foreign_workspaces_are_never_adopted() {
    for case in [
        "worker",
        "cwd",
        "workspace",
        "unlabelled-no-agent",
        "missing-cwd",
    ] {
        let (sandbox, _) = fixture();
        let worker = join(&sandbox.project, ".multiverse/worktrees/lane");
        fs::create_dir_all(&worker).unwrap();
        edit(&sandbox, |state| match case {
            "worker" => {
                state["agents"][0]["cwd"] = json!(worker);
                state["agents"][0]["foreground_cwd"] = json!(worker);
            }
            "cwd" => {
                state["agents"][0]["cwd"] = json!(sandbox.recipient);
                state["agents"][0]["foreground_cwd"] = json!(sandbox.recipient);
            }
            "workspace" => state["workspaces"][0]["label"] = json!("recipient"),
            "unlabelled-no-agent" => {
                state["agents"] = json!([]);
                state["panes"][0]["label"] = json!("terminal");
            }
            "missing-cwd" => {
                state["agents"][0].as_object_mut().unwrap().remove("cwd");
                state["agents"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("foreground_cwd");
            }
            _ => unreachable!(),
        });
        let state: Value =
            serde_json::from_slice(&fs::read(sandbox.root.join("fake-herdr.json")).unwrap())
                .unwrap();
        mv_state::nexus_claim::Claim::fresh(
            &sandbox.project,
            state["panes"][0]["workspace_id"].as_str().unwrap(),
            state["panes"][0]["pane_id"].as_str().unwrap(),
            "demo-nexu-ns",
        )
        .unwrap()
        .write()
        .unwrap();
        let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
        assert!(text.contains("demo: skipped (no Nexus)"), "{case}: {text}");
        assert!(!calls
            .iter()
            .any(|args| args.starts_with(&["agent".into(), "rename".into()])
                || args.starts_with(&["agent".into(), "prompt".into()])));
    }
}

#[test]
fn ambiguous_unnamed_panes_are_skipped() {
    let (sandbox, _) = fixture();
    edit(&sandbox, |state| {
        let mut pane = state["panes"][0].clone();
        pane["pane_id"] = json!("duplicate");
        state["panes"].as_array_mut().unwrap().push(pane);
        let mut agent = state["agents"][0].clone();
        agent["pane_id"] = json!("duplicate");
        state["agents"].as_array_mut().unwrap().push(agent);
    });
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert!(
        text.contains("demo: skipped (no Nexus: 2 unnamed candidates)"),
        "{text}"
    );
    assert!(!calls
        .iter()
        .any(|args| args.starts_with(&["agent".into(), "rename".into()])));
}

#[test]
fn hub_home_recovers_the_same_way() {
    let (sandbox, _) = fixture();
    let hub = join(&sandbox.root, "runtime/home");
    fs::create_dir_all(&hub).unwrap();
    let config = sandbox.root.join("config/config.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("[projects.demo]", "[projects.multiverse]")
        .replace("[projects.demo.chains]", "[projects.multiverse.chains]")
        .replace(
            &format!("path = '{}'", sandbox.project.display()),
            "short = 'mv'",
        );
    fs::write(config, text.replace("demo", "multiverse")).unwrap();
    edit(&sandbox, |state| {
        state["workspaces"][0]["label"] = json!("multiverse");
        state["panes"][0]["cwd"] = json!(hub);
        state["panes"][0]["foreground_cwd"] = json!(hub);
        state["panes"][0]["label"] = json!("mv-nexu-ns · codex");
        state["agents"][0]["cwd"] = json!(hub);
        state["agents"][0]["foreground_cwd"] = json!(hub);
    });
    let (text, _) = run(&sandbox, &["sweep", "--tick"]);
    assert!(text.contains("multiverse: ticked (renamed)"), "{text}");
}

#[test]
fn activity_nudge_and_grant_recover_the_unnamed_nexus() {
    for grant in [false, true] {
        let (sandbox, _) = fixture();
        let hub = join(&sandbox.root, "runtime/home");
        fs::create_dir_all(&hub).unwrap();
        let config = sandbox.root.join("config/config.toml");
        let text = fs::read_to_string(&config).unwrap().replace(
            "[activity.pairs]",
            "[projects.multiverse]\n\n[activity.pairs]\nmultiverse = ['demo']",
        );
        fs::write(config, text).unwrap();
        let args = if grant {
            vec![
                "grant",
                "demo",
                "--lanes",
                "1",
                "--for",
                "1h",
                "--reason",
                "test capacity",
            ]
        } else {
            vec!["activity", "nudge", "demo"]
        };
        let log = sandbox.root.join("calls.jsonl");
        let output = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .current_dir(&hub)
            .env("MV_FAKE_HERDR_CALLS", &log)
            .args(args)
            .output()
            .unwrap();
        assert_code(&output, 0);
        let calls = fs::read_to_string(log).unwrap();
        assert!(
            calls.lines().any(|line| {
                let args: Vec<String> = serde_json::from_str(line).unwrap();
                args.starts_with(&["agent".into(), "rename".into()])
            }),
            "{}",
            stdout(&output)
        );
        assert!(
            calls.lines().any(|line| {
                let args: Vec<String> = serde_json::from_str(line).unwrap();
                args.starts_with(&["agent".into(), "prompt".into()])
            }),
            "{}",
            stdout(&output)
        );
    }
}

#[test]
fn conflicting_claim_and_label_are_ambiguous() {
    let (sandbox, _) = fixture();
    edit(&sandbox, |state| {
        let mut pane = state["panes"][0].clone();
        pane["pane_id"] = json!("claimed");
        pane["label"] = json!("terminal");
        state["panes"].as_array_mut().unwrap().push(pane);
        let mut agent = state["agents"][0].clone();
        agent["pane_id"] = json!("claimed");
        state["agents"].as_array_mut().unwrap().push(agent);
    });
    let state: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join("fake-herdr.json")).unwrap()).unwrap();
    mv_state::nexus_claim::Claim::fresh(
        &sandbox.project,
        state["panes"][0]["workspace_id"].as_str().unwrap(),
        "claimed",
        "demo-nexu-ns",
    )
    .unwrap()
    .write()
    .unwrap();
    let (text, calls) = run(&sandbox, &["sweep", "--tick"]);
    assert!(
        text.contains("demo: skipped (no Nexus: 2 unnamed candidates)"),
        "{text}"
    );
    assert!(!calls
        .iter()
        .any(|args| args.starts_with(&["agent".into(), "rename".into()])));
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn labelled_pane_without_a_roster_agent_is_addressed_by_pane_id() {
    let (sandbox, pane) = fixture();
    edit(&sandbox, |state| {
        state["agents"] = json!([]);
    });
    let log = sandbox.root.join("calls.jsonl");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", &log)
        .args(["start", "demo", "--reseed"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains("reseeded and re-pointed (demo-nexu-ns)"),
        "{text}"
    );
    let calls: Vec<Vec<String>> = fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        calls.iter().any(|args| args
            == &vec![
                "agent".to_string(),
                "rename".into(),
                pane.clone(),
                "demo-nexu-ns".into()
            ]),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|args| {
            args.starts_with(&["agent".into(), "prompt".into()])
                && args.get(2).map(String::as_str) == Some("demo-nexu-ns")
        }),
        "{calls:?}"
    );
}
