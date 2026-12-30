//! Project-scoped lifecycle halt regressions using the isolated fake fleet.
#[allow(dead_code)]
mod support;

use support::{assert_code, stdout, Sandbox};

#[test]
fn subset_down_never_writes_the_fleet_halt() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["down", "sandbox"]);
    assert_code(&output, 1); // No open Nexus still installs the halt.
    assert!(
        !sandbox.root.join("runtime/halt").exists(),
        "subset down wrote the fleet halt: {}",
        stdout(&output)
    );
    assert!(sandbox.root.join("runtime/halt.projects/sandbox").is_file());
    assert!(!sandbox
        .root
        .join("runtime/halt.projects/recipient")
        .exists());
    assert!(stdout(&output).contains("halted project sandbox: fleet down: operator requested"));
}

#[cfg(unix)]
use mv_state::halt::read_project_halt_state;
use mv_state::halt::{write_project_halt_state, HaltState};
use std::fs;
#[cfg(unix)]
use support::stderr;

fn project_marker(sandbox: &Sandbox, name: &str) -> std::path::PathBuf {
    sandbox.root.join("runtime/halt.projects").join(name)
}

fn halt_project(sandbox: &Sandbox, name: &str, reason: &str) {
    write_project_halt_state(
        &sandbox.root.join("runtime"),
        name,
        &HaltState {
            halted: true,
            reason: Some(reason.into()),
            at: Some("2026-12-01T00:00:00Z".into()),
        },
    )
    .unwrap();
}

#[cfg(unix)]
fn configure(sandbox: &Sandbox, interactive: bool) {
    let path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&path).unwrap();
    config.push_str(
        "\n[projects.recipient.chains]\nscout = [\"test-seat\"]\nbuilder = [\"test-seat\"]\n",
    );
    if interactive {
        config.push_str(&format!("\n[accounts.nexus-seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:nexus\"\ninteractive = true\n", sandbox.root.join("codex-home").display()));
    }
    fs::write(path, config).unwrap();
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn halted_dispatch_into_wait_force_and_council_refuse_without_writes() {
    let sandbox = Sandbox::new();
    configure(&sandbox, false);
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    let before = sandbox.snapshot();
    for flags in [
        vec![],
        vec!["--into", "20261201-builder-123abc"],
        vec!["--wait-for-seat"],
        vec!["--force"],
    ] {
        let mut flags = flags;
        flags.push("--yes");
        let output = sandbox.dispatch("Read the fixture", &flags);
        assert_code(&output, 3);
        assert!(stderr(&output).contains("project sandbox is halted (fleet down: maintenance, since 2026-12-01T00:00:00Z); run multiverse up sandbox"), "{}", stderr(&output));
        assert_eq!(
            sandbox.snapshot(),
            before,
            "halt refusal wrote sandbox files"
        );
    }
    let output = sandbox.cli(&[
        "council",
        sandbox.project.to_str().unwrap(),
        "Review the fixture",
        "--yes",
    ]);
    assert_code(&output, 3);
    assert!(
        stderr(&output).contains("project sandbox is halted"),
        "{}",
        stderr(&output)
    );
    assert_eq!(sandbox.snapshot(), before);
    let output = sandbox.cli(&[
        "dispatch",
        sandbox.recipient.to_str().unwrap(),
        "Read the other fixture",
        "--yes",
        "--role",
        "scout",
        "--timeout",
        "5",
    ]);
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("Dispatched"),
        "{}",
        stdout(&output)
    );
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn unreadable_project_record_fails_closed_only_for_that_project() {
    let sandbox = Sandbox::new();
    configure(&sandbox, false);
    fs::create_dir_all(project_marker(&sandbox, "sandbox")).unwrap();
    let before = sandbox.snapshot();
    let output = sandbox.dispatch("Read the fixture", &["--yes"]);
    assert_code(&output, 3);
    assert!(stderr(&output).contains("project sandbox is halted (halt state is unreadable"));
    assert_eq!(sandbox.snapshot(), before);
    assert!(!read_project_halt_state(&sandbox.root.join("runtime"), "recipient").halted);
    let output = sandbox.cli(&[
        "dispatch",
        sandbox.recipient.to_str().unwrap(),
        "Read the other fixture",
        "--yes",
        "--role",
        "scout",
        "--timeout",
        "5",
    ]);
    assert_code(&output, 0);
}

#[test]
fn subset_down_preserves_an_existing_fleet_halt_and_dry_run_writes_nothing() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli(&["halt", "on", "--reason", "operator pause"]),
        0,
    );
    let fleet = fs::read(sandbox.root.join("runtime/halt")).unwrap();
    let before = sandbox.snapshot();
    let output = sandbox.cli(&["down", "sandbox", "--dry-run"]);
    assert_code(&output, 0);
    assert!(stdout(&output).contains("would halt project: sandbox"));
    assert_eq!(sandbox.snapshot(), before);
    assert_code(&sandbox.cli(&["down", "sandbox"]), 1);
    assert_eq!(fs::read(sandbox.root.join("runtime/halt")).unwrap(), fleet);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn named_up_clears_only_its_project_and_bare_up_clears_all_down_halts() {
    let sandbox = Sandbox::new();
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    halt_project(&sandbox, "recipient", "fleet down: maintenance");
    assert_code(
        &sandbox.cli(&["halt", "on", "--reason", "fleet down: maintenance"]),
        0,
    );
    let fleet = fs::read(sandbox.root.join("runtime/halt")).unwrap();
    assert_code(&sandbox.cli(&["up", "sandbox"]), 0);
    assert!(!project_marker(&sandbox, "sandbox").exists());
    assert!(project_marker(&sandbox, "recipient").exists());
    assert_eq!(fs::read(sandbox.root.join("runtime/halt")).unwrap(), fleet);
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    // Also clear down records for a project no longer configured.
    halt_project(&sandbox, "retired", "fleet down: maintenance");
    assert_code(&sandbox.cli(&["up"]), 0);
    assert!(!sandbox.root.join("runtime/halt").exists());
    for name in ["sandbox", "recipient", "retired"] {
        assert!(!project_marker(&sandbox, name).exists());
    }
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn up_preserves_operator_reasons_and_dry_run_preserves_down_records() {
    let sandbox = Sandbox::new();
    halt_project(&sandbox, "sandbox", "operator pause");
    halt_project(&sandbox, "recipient", "fleet down: maintenance");
    assert_code(
        &sandbox.cli(&["halt", "on", "--reason", "operator pause"]),
        0,
    );
    let before = sandbox.snapshot();
    assert_code(&sandbox.cli(&["up", "--dry-run"]), 0);
    assert_eq!(sandbox.snapshot(), before);
    assert_code(&sandbox.cli(&["up", "sandbox"]), 0);
    assert_code(&sandbox.cli(&["up"]), 0);
    assert!(project_marker(&sandbox, "sandbox").exists());
    assert!(sandbox.root.join("runtime/halt").exists());
    assert!(!project_marker(&sandbox, "recipient").exists());
}

#[test]
fn all_projects_named_and_bare_down_keep_the_fleet_output() {
    for named in [false, true] {
        let sandbox = Sandbox::new();
        let args: &[&str] = if named {
            &["down", "sandbox", "recipient"]
        } else {
            &["down"]
        };
        let output = sandbox.cli(args);
        assert_code(&output, 1);
        assert!(stdout(&output).contains("fleet halted since "));
        assert!(!stdout(&output).contains("halted project"));
        assert!(sandbox.root.join("runtime/halt").is_file());
        assert!(!sandbox.root.join("runtime/halt.projects").exists());
    }
}

#[test]
fn status_json_halt_and_board_show_project_halts_without_blocking_reads() {
    let sandbox = Sandbox::new();
    let baseline = sandbox.cli(&["status", "--json"]);
    assert_code(&baseline, 0);
    let value: serde_json::Value = serde_json::from_str(&stdout(&baseline)).unwrap();
    assert!(value["fleet"]["halt"].get("projects").is_none());
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    let before = sandbox.snapshot();
    for args in [
        vec!["halt", "status"],
        vec!["status"],
        vec!["board", "--all", "--read-only"],
    ] {
        let output = sandbox.cli(&args);
        assert_code(&output, 0);
        assert!(
            stdout(&output).contains("halted project sandbox: fleet down: maintenance"),
            "{}",
            stdout(&output)
        );
        assert_eq!(sandbox.snapshot(), before);
    }
    let output = sandbox.cli(&["status", "--json"]);
    assert_code(&output, 0);
    let value: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["fleet"]["halt"]["halted"], false);
    assert_eq!(value["fleet"]["halt"]["projects"][0]["name"], "sandbox");
    assert_eq!(
        value["fleet"]["halt"]["projects"][0]["reason"],
        "fleet down: maintenance"
    );
    assert_eq!(sandbox.snapshot(), before);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn sweep_ticks_only_the_project_without_a_halt() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_code(&sandbox.cli(&["start", "recipient"]), 0);
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    let output = sandbox.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("sandbox: skipped (project sandbox is halted"),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("recipient: ticked"),
        "{}",
        stdout(&output)
    );
    assert!(!sandbox.root.join("runtime/halt").exists());
}

#[test]
fn duplicate_project_names_still_form_a_strict_subset() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["down", "sandbox", "sandbox"]), 1);
    assert!(!sandbox.root.join("runtime/halt").exists());
    assert!(project_marker(&sandbox, "sandbox").is_file());
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn queued_halted_project_yields_a_free_seat_to_the_other_project() {
    let sandbox = Sandbox::new();
    configure(&sandbox, false);
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(&config_path, format!("max_concurrent = 1\n{config}")).unwrap();
    let log_path = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    fs::write(&log_path, format!("{}\tevent=dispatch\ttask=20261201-scout-abcdef\tproject=recipient\trole=scout\taccount=test-seat\tpool=codex:integration\tagent=recipient-scou-abcdef\n", mv_core::time::now_stamp())).unwrap();
    for project in [&sandbox.project, &sandbox.recipient] {
        let output = sandbox.cli(&[
            "dispatch",
            project.to_str().unwrap(),
            "Inspect the fixture",
            "--role",
            "scout",
            "--yes",
        ]);
        assert_code(&output, 0);
        assert!(stdout(&output).contains("queued "), "{}", stdout(&output));
    }
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    fs::remove_file(log_path).unwrap();
    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains("queue: started ") && text.contains(" for recipient"),
        "{text}"
    );
    assert!(text.contains("project sandbox is halted"), "{text}");
    let tickets = fs::read_dir(sandbox.root.join("runtime/dispatch-queue/tickets"))
        .unwrap()
        .map(|entry| {
            serde_json::from_slice::<serde_json::Value>(&fs::read(entry.unwrap().path()).unwrap())
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(tickets.len(), 1);
    assert_eq!(tickets[0]["project"], "sandbox");
    assert!(
        !fs::read_to_string(sandbox.project.join(".multiverse/routing.log"))
            .unwrap_or_default()
            .contains("event=started")
    );
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn sweep_does_not_resume_a_quota_wrapped_halted_project() {
    let sandbox = Sandbox::new();
    configure(&sandbox, true);
    for project in [&sandbox.project, &sandbox.recipient] {
        let dir = project.join(".multiverse");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("passdown.state"), "quota-wrapped").unwrap();
        fs::write(dir.join("PASSDOWN.md"), "## STATE\n\nWrapped.\n").unwrap();
        fs::write(dir.join("quota-park.state"), "pool=codex:nexus\nseat=nexus-seat\nresets_at=2026-01-01T00:00:00Z\nparked_at=2025-12-31T00:00:00Z\n").unwrap();
    }
    halt_project(&sandbox, "sandbox", "fleet down: maintenance");
    let output = sandbox.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    assert_eq!(
        fs::read_to_string(sandbox.project.join(".multiverse/passdown.state")).unwrap(),
        "quota-wrapped"
    );
    assert!(
        stdout(&output).contains("sandbox: skipped (project sandbox is halted"),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("recipient: quota resumed"),
        "{}",
        stdout(&output)
    );
}
