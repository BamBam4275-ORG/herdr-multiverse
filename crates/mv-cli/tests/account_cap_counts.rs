//! Account cap displays and dispatch admission use one routed-worker count.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use support::{assert_code, stderr, stdout, Sandbox};

fn configure(sandbox: &Sandbox) -> mv_config::load::Config {
    let path = sandbox.root.join("config/config.toml");
    fs::write(
        &path,
        format!(
            r#"
max_concurrent = 20
[accounts.seat]
kind = "codex"
short = "se"
config_dir_var = "CODEX_HOME"
config_dir = '{}'
pool = "codex:test"
[accounts.spare]
kind = "codex"
short = "sp"
config_dir_var = "CODEX_HOME"
config_dir = '{0}'
pool = "vendor-b:test"
[accounts.third]
kind = "codex"
short = "th"
config_dir_var = "CODEX_HOME"
config_dir = '{0}'
pool = "vendor-c:test"
[projects.sandbox]
path = '{}'
[projects.sandbox.chains]
scout = ["seat"]
council = ["seat", "spare", "third"]
[roles.scout]
write_scope = "none"
on_exhausted = "degrade"
[roles.scout.models]
codex = "gpt-test"
[roles.council]
write_scope = "none"
[roles.council.models]
codex = "gpt-test"
"#,
            sandbox.root.join("codex-home").display(),
            sandbox.project.display(),
        ),
    )
    .unwrap();
    mv_config::load::load_config(&path).unwrap()
}

fn record(task: &str, role: &str, account: &str, name: Option<&str>, recent: bool) -> String {
    let when = if recent {
        mv_core::time::now_stamp()
    } else {
        "2020-01-01T00:00:00+00:00".into()
    };
    let agent = name
        .map(|name| format!("\tagent={name}"))
        .unwrap_or_default();
    format!("{when}\tevent=dispatch\ttask={task}\tproject=sandbox\trole={role}\taccount={account}\tpool=codex:test{agent}\tbranch=\n{when}\tevent=started\ttask={task}\tpane=w52:p10\n")
}

fn listing(sandbox: &Sandbox, agents: serde_json::Value) -> serde_json::Value {
    let payload = serde_json::json!({"result": {"agents": agents}});
    let path = sandbox.root.join("agents.json");
    fs::write(&path, payload.to_string()).unwrap();
    let script = sandbox.root.join("cap-herdr.sh");
    fs::write(&script, format!("#!/bin/sh\nif [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n  cat '{}'\nelse\n  exit 1\nfi\n", path.display())).unwrap();
    fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
    payload
}

fn run(sandbox: &Sandbox, args: &[&str]) -> std::process::Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", sandbox.root.join("cap-herdr.sh"))
        .env("MULTIVERSE_READ_ONLY", "1")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn routed_worker_cap_matrix_agrees_with_accounts_and_dispatch() {
    for (case, status, role, routed, named, recent, account, expected) in [
        (
            "working", "working", "builder", true, true, false, "seat", 1,
        ),
        (
            "blocked", "blocked", "builder", true, true, false, "seat", 1,
        ),
        ("idle", "idle", "builder", true, true, false, "seat", 0),
        ("done", "done", "builder", true, true, false, "seat", 0),
        (
            "unknown", "unknown", "builder", true, true, false, "seat", 0,
        ),
        ("nexus", "working", "nexus", true, true, false, "seat", 0),
        (
            "pane-only-nexus",
            "working",
            "nexus",
            true,
            false,
            false,
            "seat",
            0,
        ),
        (
            "pane-only-worker",
            "working",
            "builder",
            true,
            false,
            false,
            "seat",
            1,
        ),
        (
            "hand-started",
            "working",
            "builder",
            false,
            true,
            false,
            "seat",
            0,
        ),
        (
            "unrouted-nexus",
            "working",
            "nexus",
            false,
            true,
            false,
            "seat",
            0,
        ),
        (
            "startup-absent",
            "absent",
            "builder",
            true,
            true,
            true,
            "seat",
            1,
        ),
        (
            "startup-idle",
            "idle",
            "builder",
            true,
            true,
            true,
            "seat",
            1,
        ),
        (
            "startup-done",
            "done",
            "builder",
            true,
            true,
            true,
            "seat",
            1,
        ),
        (
            "startup-nexus",
            "idle",
            "nexus",
            true,
            false,
            true,
            "seat",
            0,
        ),
        (
            "renamed-suffixed",
            "working",
            "builder",
            true,
            true,
            false,
            "old-seat",
            1,
        ),
    ] {
        let sandbox = Sandbox::new();
        let config = configure(&sandbox);
        let name = if role == "nexus" {
            "demo-nexus-se-2"
        } else {
            "demo-builder-se-2"
        };
        let history = if routed {
            record(
                "20261218-builder-aaaaaa",
                role,
                account,
                named.then_some(name),
                recent,
            )
        } else {
            String::new()
        };
        fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
        fs::write(sandbox.project.join(".multiverse/routing.log"), history).unwrap();
        let payload = listing(
            &sandbox,
            if status == "absent" {
                serde_json::json!([])
            } else {
                serde_json::json!([{"name": name, "pane_id": "w52:p10", "agent_status": status}])
            },
        );
        let counts = mv_engine::seatstate::cap_counts_from_payload(
            &config,
            &payload,
            mv_core::time::now_utc(),
        )
        .unwrap();
        assert_eq!(counts.get("se").copied().unwrap_or(0), expected, "{case}");
        mv_engine::seatstate::set_cap(&sandbox.root.join("runtime"), "seat", Some(1)).unwrap();
        let accounts = run(&sandbox, &["accounts"]);
        assert_code(&accounts, 0);
        assert!(
            stdout(&accounts).contains(&format!("⛁ open: {expected}/1")),
            "{case}: {}",
            stdout(&accounts)
        );
        let dispatch = run(
            &sandbox,
            &[
                "dispatch",
                sandbox.project.to_str().unwrap(),
                "test cap",
                "--role",
                "scout",
                "--dry-run",
            ],
        );
        let text = format!("{}{}", stdout(&dispatch), stderr(&dispatch));
        let council = run(
            &sandbox,
            &[
                "council",
                sandbox.project.to_str().unwrap(),
                "test cap",
                "--dry-run",
            ],
        );
        assert_code(&council, 0);
        let check = run(&sandbox, &["check"]);
        let scout_unresolved = stdout(&check).lines().any(|line| {
            line.contains("sandbox/Scout:") && line.contains("UNRESOLVED: ChainExhaustedError")
        });
        assert_eq!(
            scout_unresolved,
            expected == 1,
            "{case}: {}",
            stdout(&check)
        );
        let councillors = if expected == 1 { 2 } else { 3 };
        assert!(
            stdout(&council).contains(&format!("Would ask {councillors} councillors")),
            "{case}: {}",
            stdout(&council)
        );
        if expected == 1 {
            assert!(!dispatch.status.success(), "{case}: {text}");
            assert!(text.contains("at cap: 1/1 open agents"), "{case}: {text}");
        } else {
            assert_code(&dispatch, 0);
        }
    }
}

#[test]
fn lowered_cap_reports_known_overage_and_refuses_new_dispatch() {
    let sandbox = Sandbox::new();
    let config = configure(&sandbox);
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "{}{}",
            record(
                "20261218-builder-aaaaaa",
                "builder",
                "seat",
                Some("demo-builder-se"),
                false
            ),
            record(
                "20261218-builder-bbbbbb",
                "builder",
                "seat",
                Some("demo-builder-se-2"),
                false
            ),
        ),
    )
    .unwrap();
    let payload = listing(
        &sandbox,
        serde_json::json!([
            {"name":"demo-builder-se", "pane_id":"w52:p10", "agent_status":"working"},
            {"name":"demo-builder-se-2", "pane_id":"w52:p11", "agent_status":"blocked"},
        ]),
    );
    assert_eq!(
        mv_engine::seatstate::cap_counts_from_payload(&config, &payload, mv_core::time::now_utc())
            .unwrap()["se"],
        2
    );
    let state = sandbox.root.join("runtime");
    mv_engine::seatstate::set_cap(&state, "seat", Some(3)).unwrap();
    assert_code(
        &run(
            &sandbox,
            &[
                "dispatch",
                sandbox.project.to_str().unwrap(),
                "test cap",
                "--role",
                "scout",
                "--dry-run",
            ],
        ),
        0,
    );
    mv_engine::seatstate::set_cap(&state, "seat", Some(1)).unwrap();
    let explanation = "2 counted, cap 1 (cap is below current count; new dispatch refused)";
    let accounts = run(&sandbox, &["accounts"]);
    assert_code(&accounts, 0);
    assert!(
        stdout(&accounts).contains(explanation),
        "{}",
        stdout(&accounts)
    );
    let dispatch = run(
        &sandbox,
        &[
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "test cap",
            "--role",
            "scout",
            "--dry-run",
        ],
    );
    assert!(!dispatch.status.success());
    assert!(format!("{}{}", stdout(&dispatch), stderr(&dispatch)).contains(explanation));
}
