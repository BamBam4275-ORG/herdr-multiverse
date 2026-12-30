//! A pinned project's Nexus runs on its `seat` (card `20261207-b-be6aa4`):
//! `start` opens it there and an unpinned project's on the interactive
//! seat, and a quota-parked pinned project never resumes on a backup seat.
//!
//! Driven against the real built `multiverse` binary and the repository's
//! `fake-herdr`, in isolated config/state/HOME (`support::Sandbox`) with no
//! pane or socket variables — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test pinned_nexus --locked`.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use mv_engine::usage::{write_claude_usage_sidecar, ClaudeRateWindow, ClaudeStatusLineUsage};
use support::{assert_code, stdout, Sandbox};
use time::{Duration, OffsetDateTime};

const PIN_POOL: &str = "claude:a";

/// `seat-i` (interactive, `claude-nexus`), `seat-a` (not interactive,
/// `claude-seat-a`, pool [`PIN_POOL`]) and `seat-b` (a healthy backup
/// with a free Nexus slot). `project-a` (the sandbox project) is pinned to
/// `seat-a`; `project-b` (the recipient checkout) is not pinned.
fn write_config(sandbox: &Sandbox) {
    let home = |name: &str| {
        let dir = sandbox.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        dir.display().to_string()
    };
    let config = format!(
        r#"quota_backup_accounts = ["seat-b"]

[accounts.seat-i]
kind = "claude"
short = "si"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{seat_i}'
pool = "claude:i"
command = "claude-nexus"
interactive = true

[accounts.seat-a]
kind = "claude"
short = "sa"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{seat_a}'
pool = "{PIN_POOL}"
command = "claude-seat-a"

[accounts.seat-b]
kind = "claude"
short = "sb"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{seat_b}'
pool = "claude:b"
command = "claude-seat-b"
nexus_slots = 1

[projects.project-a]
path = '{project}'
seat = "seat-a"

[projects.project-b]
path = '{recipient}'
"#,
        seat_i = home("seat-i-home"),
        seat_a = home("seat-a-home"),
        seat_b = home("seat-b-home"),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    );
    let path = sandbox.root.join("config/config.toml");
    fs::write(&path, config).unwrap();
    fs::copy(
        &path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
}

fn calls_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("fake-herdr-calls.jsonl")
}

/// The built binary with every fake-herdr argv logged to [`calls_path`].
fn cli_logged(sandbox: &Sandbox, args: &[&str]) -> Output {
    let _ = fs::remove_file(calls_path(sandbox));
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .env("MV_FAKE_HERDR_CALLS", calls_path(sandbox))
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

fn calls(sandbox: &Sandbox) -> Vec<Vec<String>> {
    fs::read_to_string(calls_path(sandbox))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Every `pane run` script the last [`cli_logged`] call sent.
fn launch_scripts(sandbox: &Sandbox) -> Vec<String> {
    calls(sandbox)
        .into_iter()
        .filter(|argv| argv.len() > 2 && argv[0] == "pane" && argv[1] == "run")
        .filter_map(|argv| argv.last().cloned())
        .collect()
}

/// Every name the last [`cli_logged`] call gave an agent.
fn renamed_agents(sandbox: &Sandbox) -> Vec<String> {
    calls(sandbox)
        .into_iter()
        .filter(|argv| argv.len() == 4 && argv[0] == "agent" && argv[1] == "rename")
        .map(|argv| argv[3].clone())
        .collect()
}

#[test]
fn start_opens_a_pinned_nexus_on_its_seat_and_an_unpinned_one_on_the_interactive_seat() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);

    let output = cli_logged(&sandbox, &["start", "project-a"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("project-a-nexu-sa"), "{text}");
    assert_eq!(renamed_agents(&sandbox), ["project-a-nexu-sa"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-seat-a"), "{scripts:?}");
    assert!(!scripts[0].contains("claude-nexus"), "{scripts:?}");

    let output = cli_logged(&sandbox, &["start", "project-b"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(renamed_agents(&sandbox), ["project-b-nexu-si"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-nexus"), "{scripts:?}");

    // Started again, the pinned project's live Nexus is found on its own
    // seat: nothing is relaunched.
    let output = cli_logged(&sandbox, &["start", "project-a"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(launch_scripts(&sandbox).is_empty(), "{text}");
    assert!(renamed_agents(&sandbox).is_empty(), "{text}");
}

fn clock(instant: OffsetDateTime) -> String {
    mv_core::time::format_seconds_utc(instant)
}

/// A closed, `quota-wrapped` `project` parked on [`PIN_POOL`] with a
/// PASSDOWN and a park record whose reset is `resets_at`.
fn closed_park(project: &Path, resets_at: OffsetDateTime) {
    let dir = project.join(".multiverse");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("PASSDOWN.md"), "## STATE\n\nWeekly quota park.\n").unwrap();
    fs::write(dir.join("passdown.state"), "quota-wrapped").unwrap();
    fs::write(
        dir.join("quota-park.state"),
        format!(
            "pool={PIN_POOL}\nseat=seat-a\nresets_at={}\nparked_at={}\n",
            clock(resets_at),
            clock(OffsetDateTime::now_utc() - Duration::hours(1))
        ),
    )
    .unwrap();
}

#[test]
fn a_quota_parked_pinned_project_waits_for_its_own_seat_never_a_backup() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    closed_park(&sandbox.project, now + Duration::days(3));
    // The pin's own pool is still over the line until its reset.
    write_claude_usage_sidecar(
        &sandbox.root.join("runtime"),
        &ClaudeStatusLineUsage {
            pool: PIN_POOL.to_string(),
            observed_at: clock(now - Duration::minutes(5)),
            seven_day: Some(ClaudeRateWindow {
                used_percentage: 99.0,
                resets_at: Some((now + Duration::days(3)).unix_timestamp()),
            }),
            five_hour: None,
        },
    )
    .unwrap();

    // `seat-b` is a healthy backup with a free slot, but the pin wins.
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("project-a: quota parked: waiting for the reset"),
        "{text}"
    );
    assert!(!text.contains("seat-b"), "{text}");
    assert!(launch_scripts(&sandbox).is_empty(), "{text}");

    // Past its reset it resumes on its own seat, which needs no
    // `nexus_slots` to host its own Nexus.
    closed_park(&sandbox.project, now - Duration::minutes(1));
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("project-a: quota resumed on seat-a"),
        "{text}"
    );
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-seat-a"), "{scripts:?}");
    assert_eq!(renamed_agents(&sandbox), ["project-a-nexu-sa"], "{text}");
}
