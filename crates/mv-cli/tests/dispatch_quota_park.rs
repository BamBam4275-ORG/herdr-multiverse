//! Dispatch refusal of a quota-parked project (card `20261130-b-f39dae`,
//! slice 6). Driven against the real built `multiverse` binary and the
//! repository's `fake-herdr`, in isolated config/state/HOME
//! (`support::Sandbox`) — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test dispatch_quota_park --locked`.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;

use support::{assert_code, stderr, stdout, Sandbox};

fn sidecar(project: &Path) -> std::path::PathBuf {
    project.join(".multiverse/passdown.state")
}

fn park_record(project: &Path) -> std::path::PathBuf {
    project.join(".multiverse/quota-park.state")
}

fn passdown(project: &Path) -> std::path::PathBuf {
    project.join(".multiverse/PASSDOWN.md")
}

fn write_sidecar(project: &Path, value: &str) {
    fs::create_dir_all(project.join(".multiverse")).unwrap();
    fs::write(sidecar(project), value).unwrap();
}

fn write_park_clock(project: &Path, resets_at: &str) {
    fs::create_dir_all(project.join(".multiverse")).unwrap();
    fs::write(
        park_record(project),
        format!("pool=codex:integration\nseat=test-seat\nresets_at={resets_at}\nparked_at=2026-12-01T00:00:00Z\n"),
    )
    .unwrap();
}

fn write_passdown_clock(project: &Path, resets_at: &str) {
    fs::create_dir_all(project.join(".multiverse")).unwrap();
    fs::write(
        passdown(project),
        format!("## STATE\n\nWeekly quota park.\n\nresets_at: {resets_at}\n"),
    )
    .unwrap();
}

fn refused_reason(sandbox: &Sandbox, extra: &[&str]) -> String {
    let before = sandbox.snapshot();
    let output = sandbox.dispatch("Map the repository", extra);
    assert_code(&output, 1);
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert_eq!(sandbox.snapshot(), before);
    stderr(&output)
}

#[test]
fn dispatch_refuses_a_quota_wrapped_project() {
    let sandbox = Sandbox::new();
    write_sidecar(&sandbox.project, "quota-wrapped");
    write_park_clock(&sandbox.project, "2026-12-08T00:00:00Z");
    let diagnostic = refused_reason(&sandbox, &["--yes"]);
    assert!(
        diagnostic.contains("quota-parked (quota-wrapped)"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("weekly quota resets at 2026-12-08T00:00:00Z"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("quota_backup_accounts"), "{diagnostic}");
    assert!(diagnostic.contains("sweep --tick"), "{diagnostic}");
    assert!(diagnostic.contains("--force"), "{diagnostic}");
}

#[test]
fn dispatch_refuses_a_quota_pending_project() {
    let sandbox = Sandbox::new();
    write_sidecar(&sandbox.project, "quota-pending");
    write_passdown_clock(&sandbox.project, "2026-12-09T12:00:00Z");
    let diagnostic = refused_reason(&sandbox, &["--yes"]);
    assert!(
        diagnostic.contains("quota-parked (quota-pending)"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("weekly quota resets at 2026-12-09T12:00:00Z"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("quota_backup_accounts"), "{diagnostic}");
}

#[test]
fn dispatch_dry_run_reports_the_quota_park_refusal() {
    let sandbox = Sandbox::new();
    write_sidecar(&sandbox.project, "quota-wrapped");
    let diagnostic = refused_reason(&sandbox, &["--dry-run"]);
    assert!(
        diagnostic.contains("quota-parked (quota-wrapped)"),
        "{diagnostic}"
    );
}

#[test]
fn dispatch_does_not_refuse_a_fleet_wrapped_sidecar() {
    let sandbox = Sandbox::new();
    write_sidecar(&sandbox.project, "wrapped");
    write_passdown_clock(&sandbox.project, "must-not-appear");
    let output = sandbox.dispatch("Map the repository", &["--yes", "--wait"]);
    assert_code(&output, 0);
    let diagnostic = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        !diagnostic.contains("quota-parked"),
        "fleet wrapped must not refuse: {diagnostic}"
    );
}

#[test]
fn dispatch_force_overrides_a_quota_park_and_prints_the_reason() {
    let sandbox = Sandbox::new();
    write_sidecar(&sandbox.project, "quota-wrapped");
    write_park_clock(&sandbox.project, "2026-12-08T00:00:00Z");
    let output = sandbox.dispatch("Map the repository", &["--yes", "--force", "--wait"]);
    assert_code(&output, 0);
    let diagnostic = stderr(&output);
    assert!(diagnostic.contains("dispatch override:"), "{diagnostic}");
    assert!(
        diagnostic.contains("quota-parked (quota-wrapped)"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("weekly quota resets at 2026-12-08T00:00:00Z"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("Dispatching anyway because --force was given"),
        "{diagnostic}"
    );
    assert_eq!(sandbox.task_dirs().len(), 1);
}
