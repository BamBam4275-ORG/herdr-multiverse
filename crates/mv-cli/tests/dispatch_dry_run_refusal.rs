//! CLI-boundary exit-code parity for `dispatch --dry-run` on a command-routed
//! seat (card `20261207-b-942d0e`). Driven against the real built `multiverse`
//! binary and the repository's `fake-herdr` in isolated `support::Sandbox`
//! environments — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test dispatch_dry_run_refusal --locked`.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;

use support::{assert_code, stderr, stdout, Sandbox};

fn set_seat_command(sandbox: &Sandbox, command: &str) {
    let config_path = sandbox.root.join("config/config.toml");
    let before = fs::read_to_string(&config_path).unwrap();
    let needle = "pool = \"codex:integration\"\n";
    let updated = before.replacen(needle, &format!("{needle}command = \"{command}\"\n"), 1);
    assert_ne!(updated, before, "fixture config missing expected pool line");
    fs::write(&config_path, updated).unwrap();
    mv_config::load::load_config(&config_path)
        .expect("fixture config with account command must load");
}

// Revert-mutation: revert dispatch::run's dry_run branch to always return Ok(()) and dry_run exits 0 instead of matching the real dispatch's exit 1 refusal.
#[test]
fn malformed_account_command_dry_run_exits_with_real_dispatch_code_and_message() {
    let dry_sandbox = Sandbox::new();
    set_seat_command(&dry_sandbox, "wrapper 'two words");
    let before = dry_sandbox.snapshot();
    let dry = dry_sandbox.dispatch("Inspect the layout", &["--dry-run"]);

    let real_sandbox = Sandbox::new();
    set_seat_command(&real_sandbox, "wrapper 'two words");
    let real = real_sandbox.dispatch("Inspect the layout", &["--yes"]);

    assert_code(&real, 1);
    assert_eq!(
        dry.status.code(),
        real.status.code(),
        "dry-run stdout:\n{}\ndry-run stderr:\n{}\nreal stdout:\n{}\nreal stderr:\n{}",
        stdout(&dry),
        stderr(&dry),
        stdout(&real),
        stderr(&real),
    );
    assert_eq!(
        dry_sandbox.snapshot(),
        before,
        "dry-run refusal must not write anything"
    );

    let dry_out = stdout(&dry);
    assert!(
        dry_out.contains("\nREFUSED  (the runner would not launch this card)\n"),
        "{dry_out}"
    );
    assert!(
        dry_out.contains("  config error: invalid launch command: unbalanced single quote\n"),
        "{dry_out}"
    );
    assert!(!dry_out.contains("\nREADY\n"), "{dry_out}");

    let dry_err = stderr(&dry);
    let real_err = stderr(&real);
    assert!(
        real_err.contains(
            "dispatch: Scout on test-seat: config error: invalid launch command: unbalanced single quote"
        ),
        "{real_err}"
    );
    assert_eq!(dry_err, real_err);
}

// Revert-mutation: treat a valid READY dry-run preview as a refusal in dispatch::run and this valid command exits non-zero instead of 0.
#[test]
fn valid_account_command_dry_run_exits_zero_and_matches_real_dispatch() {
    let command = "WRAPPER='a b' tool --flag 'x y'";

    let dry_sandbox = Sandbox::new();
    set_seat_command(&dry_sandbox, command);
    let before = dry_sandbox.snapshot();
    let dry = dry_sandbox.dispatch("Inspect the layout", &["--dry-run"]);

    let real_sandbox = Sandbox::new();
    set_seat_command(&real_sandbox, command);
    // The fake cannot detect a vendor behind this arbitrary wrapper name.
    let real = real_sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_COMMAND_KIND", "codex")
        .args([
            "dispatch",
            real_sandbox.project.to_str().unwrap(),
            "Inspect the layout",
            "--role",
            "scout",
            "--timeout",
            "5",
            "--yes",
        ])
        .output()
        .unwrap();

    assert_code(&dry, 0);
    assert_code(&real, 0);
    assert_eq!(
        dry_sandbox.snapshot(),
        before,
        "valid dry-run must not write anything"
    );

    let dry_out = stdout(&dry);
    assert!(dry_out.contains("\nREADY\n"), "{dry_out}");
    assert!(!dry_out.contains("\nREFUSED"), "{dry_out}");
    assert!(
        dry_out.contains(" && WRAPPER='a b' 'tool' '--flag' 'x y' "),
        "{dry_out}"
    );
    assert!(stderr(&dry).is_empty(), "{}", stderr(&dry));

    let tasks = real_sandbox.task_dirs();
    assert_eq!(tasks.len(), 1);
    let script = fs::read_to_string(tasks[0].join("launch.sh")).unwrap();
    assert!(
        script.contains(" && WRAPPER='a b' 'tool' '--flag' 'x y' "),
        "{script}"
    );
}
