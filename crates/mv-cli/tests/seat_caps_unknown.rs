//! Unreadable per-seat counts must not block dispatch or imply a full seat.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use support::{assert_code, stderr, stdout, Sandbox};

fn failing_agent_list(sandbox: &Sandbox) -> PathBuf {
    let script = sandbox.root.join("unreachable-herdr.sh");
    fs::write(
        &script,
        "#!/bin/sh\nif [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n  if [ -n \"${MV_TEST_AGENT_REPLY:-}\" ]; then\n    printf '%s\\n' \"$MV_TEST_AGENT_REPLY\"\n    exit 0\n  fi\n  echo 'herdr: socket unavailable' >&2\n  exit 1\nfi\nexit 1\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn command(sandbox: &Sandbox) -> Command {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    command
        .env("HERDR_BIN_PATH", failing_agent_list(sandbox))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH");
    command
}

#[test]
fn accounts_reports_unknown_instead_of_at_cap_when_agent_list_fails() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let output = command(&sandbox).args(["accounts"]).output().unwrap();
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("open: unknown"), "{text}");
    assert!(text.contains("Herdr unreachable: non-zero exit"), "{text}");
    assert!(!text.contains("at cap"), "{text}");
}

#[test]
fn dispatch_selects_a_capped_seat_with_a_warning_when_agent_list_fails() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let output = command(&sandbox)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect unknown capacity",
            "--role",
            "scout",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(stdout(&output).contains("selected    test-seat"));
    assert!(stderr(&output)
        .contains("warning: open-agent count unreadable (Herdr unreachable: non-zero exit)"));
    assert!(stderr(&output).contains("max_concurrent"));
}

#[test]
fn a_malformed_agent_listing_warns_instead_of_becoming_a_zero_count() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let output = command(&sandbox)
        .env("MV_TEST_AGENT_REPLY", r#"{"result":{}}"#)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect malformed capacity",
            "--role",
            "scout",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(stdout(&output).contains("selected    test-seat"));
    assert!(stderr(&output).contains(
        "warning: open-agent count unreadable (Herdr unreachable: missing agents array)"
    ));
}

#[test]
fn unknown_seat_count_does_not_bypass_a_full_fleet() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("max_concurrent = 1\n{config}")).unwrap();
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        "2026-12-05T00:00:00Z\tevent=dispatch\ttask=20261205-scout-aaaaaa\trole=scout\taccount=test-seat\tagent=sandbox-scout-1-test-seat\n\
         2026-12-05T00:00:01Z\tevent=started\ttask=20261205-scout-aaaaaa\tpane=w52:p2\n",
    )
    .unwrap();
    let output = command(&sandbox)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect full fleet",
            "--role",
            "scout",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(diagnostic.contains("max_concurrent is 1"), "{diagnostic}");
    assert!(!diagnostic.contains("at cap:"), "{diagnostic}");
}
