//! Card `20261207-b-1c8443`: a project's `seat` pin governs its Nexus on
//! the two paths `tests/pinned_nexus.rs` does not reach. `new --seat` starts
//! through `start::start_one_by_path` (not `start`'s batch loop), and its
//! Nexus must launch on the pin. In one fleet holding a pinned and an
//! unpinned quota park, `sweep --tick` keeps the pinned project off the
//! healthy backup seat while the unpinned one still resumes there, so the
//! guard is per project, not fleet-wide.
//!
//! Driven against the real built `multiverse` binary and the repository's
//! `fake-herdr`, in isolated config/state/HOME (`support::Sandbox`) with no
//! pane or socket variables — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test nexus_seat_pin --locked`.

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
const INTERACTIVE_POOL: &str = "claude:i";

/// The `seat-<name>-home` config dir a seat's launch exports.
fn seat_home(sandbox: &Sandbox, seat: &str) -> PathBuf {
    sandbox.root.join(format!("{seat}-home"))
}

/// `seat-i` (interactive, `claude-nexus`, pool [`INTERACTIVE_POOL`]),
/// `seat-a` (not interactive, `claude-seat-a`, pool [`PIN_POOL`]) and
/// `seat-b` (a healthy backup with room for two Nexus panes, so a backup
/// slot is never what keeps a project off it). `project-a` (the sandbox
/// project) is pinned to `seat-a`; `project-b` (the recipient checkout) is
/// not pinned. A scout role gives `new` a chain to register.
fn write_config(sandbox: &Sandbox) -> PathBuf {
    let home = |seat: &str| {
        let dir = seat_home(sandbox, seat);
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
pool = "{INTERACTIVE_POOL}"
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
nexus_slots = 2

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "queue"
skills = []

[roles.scout.models]
claude = "claude-test"

[projects.project-a]
path = '{project}'
seat = "seat-a"

[projects.project-b]
path = '{recipient}'
"#,
        seat_i = home("seat-i"),
        seat_a = home("seat-a"),
        seat_b = home("seat-b"),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    );
    let path = sandbox.root.join("config/config.toml");
    fs::write(&path, config).unwrap();
    mv_config::load::load_config(&path)
        .expect("test fixture config must load cleanly under the real schema");
    fs::copy(
        &path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    path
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
        .filter(|line| !line.trim().is_empty())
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

/// Revert check: `start_one_by_path` seeding with the interactive account
/// (`config.accounts.values().find(|a| a.interactive)`) instead of
/// `config.nexus_account(name)` launches `claude-nexus` from `seat-i-home`
/// and names the agent `project-c-nexu-si`.
#[test]
fn new_with_a_seat_pin_starts_its_nexus_on_the_pinned_seat() {
    let sandbox = Sandbox::new();
    let config = write_config(&sandbox);
    let target = sandbox.root.join("project-c");

    let output = cli_logged(
        &sandbox,
        &[
            "--config",
            config.to_str().unwrap(),
            "new",
            "project-c",
            "--path",
            target.to_str().unwrap(),
            "--seat",
            "seat-a",
            "--yes",
        ],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(!text.contains("did not start"), "{text}");
    let loaded = mv_config::load::load_config(&config).unwrap();
    assert_eq!(
        loaded.placement("project-c").seat.as_deref(),
        Some("seat-a"),
        "new registered the pin: {text}"
    );

    assert_eq!(renamed_agents(&sandbox), ["project-c-nexu-sa"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-seat-a"), "{scripts:?}");
    assert!(
        scripts[0].contains(&seat_home(&sandbox, "seat-a").display().to_string()),
        "the launch names the pinned seat's config dir: {scripts:?}"
    );
    assert!(!scripts[0].contains("claude-nexus"), "{scripts:?}");
    assert!(
        !scripts[0].contains(&seat_home(&sandbox, "seat-i").display().to_string()),
        "{scripts:?}"
    );
}

fn clock(instant: OffsetDateTime) -> String {
    mv_core::time::format_seconds_utc(instant)
}

/// A closed, `quota-wrapped` `project` parked on `pool`/`seat` with a
/// PASSDOWN and a park record whose reset is `resets_at`.
fn closed_park(project: &Path, pool: &str, seat: &str, resets_at: OffsetDateTime) {
    let dir = project.join(".multiverse");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("PASSDOWN.md"), "## STATE\n\nWeekly quota park.\n").unwrap();
    fs::write(dir.join("passdown.state"), "quota-wrapped").unwrap();
    fs::write(
        dir.join("quota-park.state"),
        format!(
            "pool={pool}\nseat={seat}\nresets_at={}\nparked_at={}\n",
            clock(resets_at),
            clock(OffsetDateTime::now_utc() - Duration::hours(1))
        ),
    )
    .unwrap();
}

/// Every `<project>: ...` line one tick printed for `project`, joined.
fn project_lines(text: &str, project: &str) -> String {
    let prefix = format!("{project}: ");
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with(&prefix))
        .collect();
    assert!(!lines.is_empty(), "no line for {project}: {text}");
    lines.join("\n")
}

/// Revert checks: dropping the `placement(..).seat.is_none()` guard in
/// `sweep.rs`'s resume candidates resumes `project-a` on `seat-b` too (two
/// launches; `seat-b` has room for both). Widening it to a fleet-wide test
/// (`!config.has_seat_placement()`) leaves `project-b` waiting with no
/// launch at all.
#[test]
fn a_pinned_park_waits_on_its_pin_while_an_unpinned_park_resumes_on_the_backup() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let reset = now + Duration::days(3);
    closed_park(&sandbox.project, PIN_POOL, "seat-a", reset);
    closed_park(&sandbox.recipient, INTERACTIVE_POOL, "seat-i", reset);
    // The pin's own pool is still over the line until its reset.
    write_claude_usage_sidecar(
        &sandbox.root.join("runtime"),
        &ClaudeStatusLineUsage {
            pool: PIN_POOL.to_string(),
            observed_at: clock(now - Duration::minutes(5)),
            seven_day: Some(ClaudeRateWindow {
                used_percentage: 99.0,
                resets_at: Some(reset.unix_timestamp()),
            }),
            five_hour: None,
        },
    )
    .unwrap();

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);

    let pinned = project_lines(&text, "project-a");
    assert!(
        pinned.contains("quota parked: waiting for the reset"),
        "{text}"
    );
    assert!(!pinned.contains("seat-b"), "{text}");

    let unpinned = project_lines(&text, "project-b");
    assert!(
        unpinned.contains("quota resumed on seat-b (backup seat)"),
        "{text}"
    );

    assert_eq!(renamed_agents(&sandbox), ["project-b-nexu-sb"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-seat-b"), "{scripts:?}");
    assert!(
        scripts[0].contains(&seat_home(&sandbox, "seat-b").display().to_string()),
        "{scripts:?}"
    );
    assert!(!scripts[0].contains("claude-seat-a"), "{scripts:?}");
}
