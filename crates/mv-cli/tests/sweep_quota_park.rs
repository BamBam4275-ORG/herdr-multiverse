//! `sweep --tick`'s Nexus quota park (card `20261130-b-f39dae`, slice 3,
//! backlog `20261203-b-c2d760`; the statusLine fold is card
//! `20261203-b-dca169`), and `down` reporting a closed quota-parked project
//! as parked. Driven against the real built `multiverse` binary and the
//! repository's `fake-herdr`, in isolated config/state/HOME
//! (`support::Sandbox`) — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test sweep_quota_park --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use mv_engine::usage::{write_claude_usage_sidecar, ClaudeRateWindow, ClaudeStatusLineUsage};
use serde_json::Value;
use support::{assert_code, stdout, Sandbox};
use time::{Duration, OffsetDateTime};

const POOL: &str = "claude:nexus";

/// A claude interactive seat on `POOL` (every Nexus runs there) plus the
/// hub project, so the park covers Home too. `recipient` stays configured
/// but is never started: it has no live Nexus to park.
fn enable_claude_nexus_and_hub(sandbox: &Sandbox) -> PathBuf {
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    let claude_home = sandbox.root.join("claude-home");
    let hub_home = sandbox.root.join("hub-home");
    fs::create_dir_all(&claude_home).unwrap();
    fs::create_dir_all(&hub_home).unwrap();
    config.push_str(&format!(
        "\n[accounts.nexus-seat]\nkind = \"claude\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
         config_dir = '{claude_home}'\npool = \"{POOL}\"\ncommand = \"claude-nexus\"\n\
         interactive = true\n\n\
         [projects.multiverse]\nshort = \"mv\"\npath = '{hub_home}'\n",
        claude_home = claude_home.display(),
        hub_home = hub_home.display(),
    ));
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    hub_home
}

/// `enable_claude_nexus_and_hub` plus both Nexus panes started.
#[cfg(unix)]
fn started_fleet(sandbox: &Sandbox) -> PathBuf {
    let hub_home = enable_claude_nexus_and_hub(sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_code(&sandbox.cli(&["start", "multiverse"]), 0);
    hub_home
}

fn calls_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("fake-herdr-calls.jsonl")
}

/// `sandbox.cli`, with every fake-herdr argv logged to [`calls_path`] so a
/// test can count the prompts this one invocation sent.
fn cli_logged(sandbox: &Sandbox, args: &[&str]) -> Output {
    let _ = fs::remove_file(calls_path(sandbox));
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", calls_path(sandbox))
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

/// The text of every `agent prompt` the last [`cli_logged`] call sent.
#[cfg(unix)]
fn prompts(sandbox: &Sandbox) -> Vec<String> {
    let Ok(log) = fs::read_to_string(calls_path(sandbox)) else {
        return Vec::new();
    };
    log.lines()
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .filter(|argv| argv.first().map(String::as_str) == Some("agent"))
        .filter(|argv| argv.get(1).map(String::as_str) == Some("prompt"))
        .filter_map(|argv| {
            argv.into_iter()
                .skip(2)
                .filter(|arg| !arg.starts_with("--"))
                .nth(1)
        })
        .collect()
}

fn sidecar(project: &Path) -> PathBuf {
    project.join(".multiverse/passdown.state")
}

fn sidecar_value(project: &Path) -> Option<String> {
    fs::read_to_string(sidecar(project))
        .ok()
        .map(|text| text.trim().to_string())
}

fn passdown(project: &Path) -> PathBuf {
    project.join(".multiverse/PASSDOWN.md")
}

fn outbox(sandbox: &Sandbox) -> Vec<Value> {
    fs::read_to_string(sandbox.root.join("runtime/notify-outbox.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[cfg(unix)]
fn gauge_store(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("runtime/gauge-state.json")
}

/// The reset clock as the gauge store and the prompt spell it.
fn clock(instant: OffsetDateTime) -> String {
    mv_core::time::format_seconds_utc(instant)
}

/// Write `POOL`'s statusLine sidecar, observed `age` ago.
fn write_usage(
    sandbox: &Sandbox,
    age: Duration,
    weekly: Option<(f64, OffsetDateTime)>,
    session: Option<(f64, OffsetDateTime)>,
) {
    let window = |(used, reset): (f64, OffsetDateTime)| ClaudeRateWindow {
        used_percentage: used,
        resets_at: Some(reset.unix_timestamp()),
    };
    write_claude_usage_sidecar(
        &sandbox.root.join("runtime"),
        &ClaudeStatusLineUsage {
            pool: POOL.to_string(),
            observed_at: clock(OffsetDateTime::now_utc() - age),
            seven_day: weekly.map(window),
            five_hour: session.map(window),
        },
    )
    .unwrap();
}

fn weekly_reset() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    now.replace_nanosecond(0).unwrap() + Duration::days(3)
}

fn workspace_open(sandbox: &Sandbox, label: &str) -> bool {
    // No state file yet: nothing was ever started, so nothing is open.
    let Ok(bytes) = fs::read(sandbox.root.join("fake-herdr.json")) else {
        return false;
    };
    let state: Value = serde_json::from_slice(&bytes).unwrap();
    state["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|workspace| workspace["label"].as_str() == Some(label))
}

/// Backdate `path`'s mtime by `age` (the pending clock is the sidecar's own
/// mtime).
#[cfg(unix)]
fn backdate(path: &Path, age: std::time::Duration) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

// ---------------------------------------------------------------------
// A 91% weekly sidecar parks every project with a live Nexus on the pool —
// Home included — with exactly one wrap prompt each that names the reset
// clock, one urgent notify for the pool, and the sidecar folded into the
// gauge store.
// ---------------------------------------------------------------------

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_91_percent_weekly_sidecar_parks_every_project_on_the_pool() {
    let sandbox = Sandbox::new();
    let hub_home = started_fleet(&sandbox);
    let reset = weekly_reset();
    write_usage(&sandbox, Duration::minutes(5), Some((91.0, reset)), None);

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);

    for project in [&sandbox.project, &hub_home] {
        assert_eq!(
            sidecar_value(project).as_deref(),
            Some("quota-pending"),
            "{}: {text}",
            project.display()
        );
    }
    assert_eq!(
        sidecar_value(&sandbox.recipient),
        None,
        "a project with no live Nexus is never parked: {text}"
    );

    let sent = prompts(&sandbox);
    let quota: Vec<&String> = sent.iter().filter(|p| p.contains("quota park")).collect();
    assert_eq!(
        quota.len(),
        2,
        "one wrap prompt per parked project: {sent:?}"
    );
    for prompt in &quota {
        assert!(
            prompt.contains(&format!("The quota resets at `{}`", clock(reset))),
            "the prompt must render the reset clock: {prompt}"
        );
    }
    assert!(
        !sent.iter().any(|p| p.starts_with("Hub cycle tick")),
        "a parked project never also gets the heartbeat: {sent:?}"
    );
    assert!(text.contains("sandbox: quota park requested"), "{text}");
    assert!(text.contains("multiverse: quota park requested"), "{text}");

    let notes = outbox(&sandbox);
    assert_eq!(notes.len(), 1, "one notify per pool: {notes:?}");
    assert_eq!(notes[0]["dedup_key"], format!("quota-wrap:{POOL}"));
    assert_eq!(notes[0]["priority"], "urgent");
    let body = notes[0]["message"].as_str().unwrap();
    for needle in ["91% used", &clock(reset), "sandbox", "multiverse"] {
        assert!(body.contains(needle), "{needle} missing from {body}");
    }

    let gauges: Value = serde_json::from_slice(&fs::read(gauge_store(&sandbox)).unwrap()).unwrap();
    assert_eq!(gauges[POOL]["percent_left"], 9, "{gauges}");
    assert_eq!(gauges[POOL]["label"], "weekly limit");

    // A second tick is idempotent: still pending, no second notify, and
    // no fresh park line.
    let again = cli_logged(&sandbox, &["sweep", "--tick"]);
    assert_code(&again, 0);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-pending")
    );
    assert!(
        !stdout(&again).contains("quota: parked"),
        "{}",
        stdout(&again)
    );
    assert_eq!(outbox(&sandbox).len(), 1);

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_50_percent_weekly_sidecar_parks_nothing() {
    let sandbox = Sandbox::new();
    let hub_home = started_fleet(&sandbox);
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((50.0, weekly_reset())),
        None,
    );

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(sidecar_value(&sandbox.project), None, "{text}");
    assert_eq!(sidecar_value(&hub_home), None, "{text}");
    assert!(!text.contains("quota"), "{text}");
    assert!(!prompts(&sandbox).iter().any(|p| p.contains("quota park")));
    assert!(outbox(&sandbox).is_empty());

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_stale_weekly_gauge_parks_nothing() {
    let sandbox = Sandbox::new();
    let hub_home = started_fleet(&sandbox);
    // Seven hours old: past the six-hour freshness window.
    write_usage(
        &sandbox,
        Duration::hours(7),
        Some((95.0, weekly_reset())),
        None,
    );

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(sidecar_value(&sandbox.project), None, "{text}");
    assert_eq!(sidecar_value(&hub_home), None, "{text}");
    assert!(!prompts(&sandbox).iter().any(|p| p.contains("quota park")));
    assert!(outbox(&sandbox).is_empty());

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_session_only_95_percent_notifies_but_parks_nothing() {
    let sandbox = Sandbox::new();
    let hub_home = started_fleet(&sandbox);
    let reset = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() + Duration::hours(2);
    write_usage(&sandbox, Duration::minutes(5), None, Some((95.0, reset)));

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(sidecar_value(&sandbox.project), None, "{text}");
    assert_eq!(sidecar_value(&hub_home), None, "{text}");
    assert!(!prompts(&sandbox).iter().any(|p| p.contains("quota park")));
    assert!(text.contains("notify only"), "{text}");

    let notes = outbox(&sandbox);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["dedup_key"], format!("quota-session:{POOL}"));
    assert_ne!(notes[0]["priority"], "urgent");

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn dry_run_prints_the_park_plan_and_writes_nothing() {
    let sandbox = Sandbox::new();
    let hub_home = started_fleet(&sandbox);
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((91.0, weekly_reset())),
        None,
    );

    let output = cli_logged(&sandbox, &["sweep", "--tick", "--dry-run"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("sandbox: would quota park"), "{text}");
    assert!(text.contains("multiverse: would quota park"), "{text}");
    assert!(text.contains("quota: would park"), "{text}");
    assert_eq!(sidecar_value(&sandbox.project), None, "{text}");
    assert_eq!(sidecar_value(&hub_home), None, "{text}");
    assert!(prompts(&sandbox).is_empty(), "{:?}", prompts(&sandbox));
    assert!(outbox(&sandbox).is_empty());
    assert!(
        !gauge_store(&sandbox).exists(),
        "a dry run must not fold the sidecar into the store"
    );

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_quota_wrapped_project_with_idle_agents_closes_on_the_next_tick() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    fs::write(
        passdown(&sandbox.project),
        "## STATE\n\nWeekly quota park.\n",
    )
    .unwrap();
    fs::write(sidecar(&sandbox.project), "quota-wrapped").unwrap();
    assert!(workspace_open(&sandbox, "sandbox"));

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("sandbox: quota parked: closed"), "{text}");
    assert!(!workspace_open(&sandbox, "sandbox"), "{text}");
    assert!(prompts(&sandbox).is_empty(), "{:?}", prompts(&sandbox));
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-wrapped"),
        "the sidecar stays quota-wrapped for the resume slice"
    );
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_project_pending_past_the_timeout_gets_a_stub_passdown_and_quota_wrapped() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let reset = weekly_reset();
    write_usage(&sandbox, Duration::minutes(5), Some((92.0, reset)), None);
    fs::write(sidecar(&sandbox.project), "quota-pending").unwrap();
    backdate(
        &sidecar(&sandbox.project),
        std::time::Duration::from_secs(31 * 60),
    );
    assert!(!passdown(&sandbox.project).exists());

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-wrapped"),
        "{text}"
    );
    let stub = fs::read_to_string(passdown(&sandbox.project)).unwrap();
    for section in [
        "## STATE",
        "## IN FLIGHT",
        "## DECISIONS",
        "## NEXT UP",
        "## BRING-UP",
        "## GOTCHAS",
    ] {
        assert!(stub.contains(section), "{section} missing: {stub}");
    }
    assert!(stub.contains("unconfirmed"), "{stub}");
    assert!(
        stub.contains(&format!("resets_at: {}", clock(reset))),
        "{stub}"
    );
    assert!(stub.contains("nothing to restart"), "{stub}");
    assert!(text.contains("stub PASSDOWN.md written"), "{text}");
    // The idle Nexus lets the same tick close the workspace.
    assert!(!workspace_open(&sandbox, "sandbox"), "{text}");
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_pending_project_inside_the_timeout_is_left_pending_without_a_stub() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((92.0, weekly_reset())),
        None,
    );
    fs::write(sidecar(&sandbox.project), "quota-pending").unwrap();

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-pending"),
        "{text}"
    );
    assert!(!passdown(&sandbox.project).exists(), "{text}");
    assert!(workspace_open(&sandbox, "sandbox"), "{text}");
    // The idle Nexus is re-asked, never given the heartbeat.
    let sent = prompts(&sandbox);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("quota park"), "{sent:?}");

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_halted_fleet_parks_nothing() {
    let sandbox = Sandbox::new();
    let hub_home = started_fleet(&sandbox);
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((91.0, weekly_reset())),
        None,
    );
    assert_code(&sandbox.cli(&["halt", "on", "--reason", "maintenance"]), 0);

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("sandbox: skipped (fleet halted)"), "{text}");
    assert_eq!(sidecar_value(&sandbox.project), None, "{text}");
    assert_eq!(sidecar_value(&hub_home), None, "{text}");
    assert!(prompts(&sandbox).is_empty(), "{:?}", prompts(&sandbox));
    assert!(outbox(&sandbox).is_empty());

    sandbox.cli(&["halt", "off"]);
    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn read_only_parks_nothing() {
    let sandbox = Sandbox::new();
    started_fleet(&sandbox);
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((91.0, weekly_reset())),
        None,
    );

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MULTIVERSE_READ_ONLY", "1")
        .args(["sweep", "--tick", "--dry-run"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(!stdout(&output).contains("quota"), "{}", stdout(&output));
    assert_eq!(sidecar_value(&sandbox.project), None);

    sandbox.cli(&["stop", "--all"]);
}

// ---------------------------------------------------------------------
// `down` reports a closed quota-parked project as already parked, not as
// a skipped problem with a non-zero exit.
// ---------------------------------------------------------------------

#[test]
fn down_reports_a_closed_quota_parked_project_as_parked() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        passdown(&sandbox.project),
        "## STATE\n\nWeekly quota park.\n",
    )
    .unwrap();
    fs::write(sidecar(&sandbox.project), "quota-wrapped").unwrap();

    let output = sandbox.cli(&["down", "sandbox"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("already parked"), "{text}");
    assert!(!text.contains("SKIPPED"), "{text}");
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-wrapped"),
        "down must not rewrite a closed park's sidecar"
    );
    sandbox.cli(&["halt", "off"]);
}

// ---------------------------------------------------------------------
// Slice 4 (backlog `20261203-b-8b2c9c`): resume a `quota-wrapped` project
// whose workspace is closed — on a healthy backup seat immediately, else
// on its own seat once the park's reset clock has passed — and do not
// park it again on a reading taken before that reset.
// ---------------------------------------------------------------------

const BACKUP_POOL: &str = "claude:backup";

/// Append a `kind = "claude"` backup seat (`backup-seat`, pool
/// [`BACKUP_POOL`], one Nexus slot) and return its config dir.
fn add_backup_seat(sandbox: &Sandbox) -> PathBuf {
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    let backup_home = sandbox.root.join("backup-home");
    fs::create_dir_all(&backup_home).unwrap();
    config.push_str(&format!(
        "\n[accounts.backup-seat]\nkind = \"claude\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
         config_dir = '{backup_home}'\npool = \"{BACKUP_POOL}\"\ncommand = \"claude-backup\"\n\
         short = \"bk\"\nnexus_slots = 1\n",
        backup_home = backup_home.display(),
    ));
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    backup_home
}

/// `pool`'s statusLine sidecar with a weekly window only.
fn write_pool_usage(
    sandbox: &Sandbox,
    pool: &str,
    age: Duration,
    used: f64,
    reset: OffsetDateTime,
) {
    write_claude_usage_sidecar(
        &sandbox.root.join("runtime"),
        &ClaudeStatusLineUsage {
            pool: pool.to_string(),
            observed_at: clock(OffsetDateTime::now_utc() - age),
            seven_day: Some(ClaudeRateWindow {
                used_percentage: used,
                resets_at: Some(reset.unix_timestamp()),
            }),
            five_hour: None,
        },
    )
    .unwrap();
}

fn park_record(project: &Path) -> PathBuf {
    project.join(".multiverse/quota-park.state")
}

fn park_field(project: &Path, key: &str) -> Option<String> {
    fs::read_to_string(park_record(project))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}=")).map(str::to_string))
}

/// A closed, `quota-wrapped` project on `POOL` with a PASSDOWN and a park
/// record (`resets_at` as given, parked an hour before now).
fn closed_park(project: &Path, resets_at: Option<OffsetDateTime>) {
    fs::create_dir_all(project.join(".multiverse")).unwrap();
    fs::write(passdown(project), "## STATE\n\nWeekly quota park.\n").unwrap();
    fs::write(sidecar(project), "quota-wrapped").unwrap();
    let mut record = format!("pool={POOL}\nseat=nexus-seat\n");
    if let Some(reset) = resets_at {
        record.push_str(&format!("resets_at={}\n", clock(reset)));
    }
    record.push_str(&format!(
        "parked_at={}\n",
        clock(OffsetDateTime::now_utc() - Duration::hours(1))
    ));
    fs::write(park_record(project), record).unwrap();
}

/// Every `pane run` script the last [`cli_logged`] call sent.
fn launch_scripts(sandbox: &Sandbox) -> Vec<String> {
    let Ok(log) = fs::read_to_string(calls_path(sandbox)) else {
        return Vec::new();
    };
    log.lines()
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .filter(|argv| argv.first().map(String::as_str) == Some("pane"))
        .filter(|argv| argv.get(1).map(String::as_str) == Some("run"))
        .filter_map(|argv| argv.last().cloned())
        .collect()
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_healthy_backup_seat_resumes_the_park_immediately_and_is_judged_by_its_own_pool() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    let backup_home = add_backup_seat(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let reset = weekly_reset();
    write_usage(&sandbox, Duration::minutes(5), Some((91.0, reset)), None);

    // Tick 1 parks on the interactive pool and records it.
    assert_code(&cli_logged(&sandbox, &["sweep", "--tick"]), 0);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-pending")
    );
    assert_eq!(park_field(&sandbox.project, "pool").as_deref(), Some(POOL));
    assert_eq!(
        park_field(&sandbox.project, "resets_at"),
        Some(clock(reset))
    );

    // The Nexus wraps; tick 2 closes the workspace and, the reset being
    // three days out, resumes on the backup seat in the same tick.
    fs::write(
        passdown(&sandbox.project),
        "## STATE\n\nWeekly quota park.\n",
    )
    .unwrap();
    fs::write(sidecar(&sandbox.project), "quota-wrapped").unwrap();
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("sandbox: quota parked: closed; quota resumed on backup-seat (backup seat)"),
        "{text}"
    );
    assert!(workspace_open(&sandbox, "sandbox"), "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-backup"), "{scripts:?}");
    assert!(
        scripts[0].contains(&backup_home.display().to_string()),
        "the launch names the backup's config dir: {scripts:?}"
    );
    assert!(!scripts[0].contains("claude-nexus"), "{scripts:?}");
    assert_eq!(
        park_field(&sandbox.project, "resumed_on").as_deref(),
        Some("backup-seat")
    );
    let seed = fs::read_to_string(mv_engine::nexus_seed::seed_path(&sandbox.project)).unwrap();
    assert!(
        seed.contains("PASSDOWN.md"),
        "the seed resume hook ran: {seed}"
    );
    let notes = outbox(&sandbox);
    let resumed: Vec<&Value> = notes
        .iter()
        .filter(|note| note["dedup_key"] == format!("quota-resume:{POOL}"))
        .collect();
    assert_eq!(resumed.len(), 1, "{notes:?}");
    assert_ne!(resumed[0]["priority"], "urgent");
    assert!(
        resumed[0]["message"]
            .as_str()
            .unwrap()
            .contains("sandbox on backup-seat"),
        "{notes:?}"
    );

    // Tick 3: still `quota-wrapped` — wait for `up`, never close or relaunch.
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert!(
        text.contains("sandbox: quota resumed on backup-seat: waiting for passdown.state `up`"),
        "{text}"
    );
    assert!(workspace_open(&sandbox, "sandbox"), "{text}");
    assert!(launch_scripts(&sandbox).is_empty());

    // The Nexus brings up. The interactive pool is still 91% used, but this
    // project now runs on the backup pool, which has no gauge: no re-park.
    fs::write(sidecar(&sandbox.project), "up").unwrap();
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("up"),
        "{text}"
    );
    assert!(
        !prompts(&sandbox).iter().any(|p| p.contains("quota park")),
        "{text}"
    );
    assert!(
        text.contains("sandbox: ticked"),
        "the backup Nexus gets its heartbeat: {text}"
    );

    sandbox.cli(&["stop", "--all"]);
}

#[test]
fn a_backup_at_the_threshold_with_a_future_reset_waits_and_notifies_once() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    add_backup_seat(&sandbox);
    let reset = weekly_reset();
    write_usage(&sandbox, Duration::minutes(5), Some((92.0, reset)), None);
    write_pool_usage(&sandbox, BACKUP_POOL, Duration::minutes(5), 95.0, reset);
    closed_park(&sandbox.project, Some(reset));

    for _ in 0..2 {
        let output = cli_logged(&sandbox, &["sweep", "--tick"]);
        let text = stdout(&output);
        assert_code(&output, 0);
        assert!(
            text.contains(&format!(
                "sandbox: quota parked: waiting for the reset ({})",
                clock(reset)
            )),
            "{text}"
        );
        assert!(text.contains("backup-seat \u{2014} 95% used"), "{text}");
        assert!(!workspace_open(&sandbox, "sandbox"), "{text}");
        assert!(launch_scripts(&sandbox).is_empty());
        assert_eq!(
            sidecar_value(&sandbox.project).as_deref(),
            Some("quota-wrapped")
        );
    }
    let notes = outbox(&sandbox);
    assert_eq!(
        notes.len(),
        1,
        "one fallback-low notify across ticks: {notes:?}"
    );
    assert_eq!(notes[0]["dedup_key"], format!("quota-fallback-low:{POOL}"));
    assert_eq!(
        park_field(&sandbox.project, "fallback_low_notified").as_deref(),
        Some("1")
    );
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_passed_reset_with_no_backup_resumes_on_the_same_seat() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    closed_park(
        &sandbox.project,
        Some(OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() - Duration::minutes(10)),
    );

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("sandbox: quota resumed on nexus-seat (reset "),
        "{text}"
    );
    assert!(workspace_open(&sandbox, "sandbox"), "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-nexus"), "{scripts:?}");
    assert_eq!(
        park_field(&sandbox.project, "resumed_on").as_deref(),
        Some("nexus-seat")
    );
    let notes = outbox(&sandbox);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["dedup_key"], format!("quota-resume:{POOL}"));
    assert!(notes[0]["message"].as_str().unwrap().contains("nexus-seat"));

    sandbox.cli(&["stop", "--all"]);
}

/// A project resumed on its own seat whose Nexus wrote `up`, with the park
/// record's `resets_at`/`resumed_at` as given.
#[cfg(unix)]
fn resumed_on_own_seat(
    sandbox: &Sandbox,
    resets_at: Option<OffsetDateTime>,
    resumed_ago: Duration,
) {
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let mut record = format!("pool={POOL}\nseat=nexus-seat\n");
    if let Some(reset) = resets_at {
        record.push_str(&format!("resets_at={}\n", clock(reset)));
    }
    record.push_str(&format!(
        "parked_at={}\nresumed_on=nexus-seat\nresumed_at={}\n",
        clock(now - Duration::days(2)),
        clock(now - resumed_ago)
    ));
    fs::write(park_record(&sandbox.project), record).unwrap();
    fs::write(sidecar(&sandbox.project), "up").unwrap();
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_resumed_project_with_a_still_high_pre_reset_reading_is_not_parked_again() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    // The park's reset was an hour ago; the reading is two hours old (taken
    // before that reset) but still inside the freshness window.
    resumed_on_own_seat(
        &sandbox,
        Some(now - Duration::hours(1)),
        Duration::minutes(50),
    );
    write_usage(
        &sandbox,
        Duration::hours(2),
        Some((95.0, weekly_reset())),
        None,
    );

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("up"),
        "{text}"
    );
    assert!(text.contains("quota: re-park held for sandbox"), "{text}");
    assert!(
        !prompts(&sandbox).iter().any(|p| p.contains("quota park")),
        "{text}"
    );
    assert!(text.contains("sandbox: ticked"), "{text}");

    // A reading taken after the park's reset that is over the threshold
    // parks it again.
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((95.0, weekly_reset())),
        None,
    );
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-pending"),
        "{text}"
    );

    sandbox.cli(&["stop", "--all"]);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn a_resume_with_no_reset_clock_holds_off_a_re_park_for_sixty_minutes() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    write_usage(
        &sandbox,
        Duration::minutes(5),
        Some((95.0, weekly_reset())),
        None,
    );

    resumed_on_own_seat(&sandbox, None, Duration::minutes(20));
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("up"),
        "{text}"
    );
    assert!(text.contains("within 60 minutes of a resume"), "{text}");

    resumed_on_own_seat(&sandbox, None, Duration::minutes(61));
    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    let text = stdout(&output);
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-pending"),
        "{text}"
    );

    sandbox.cli(&["stop", "--all"]);
}

#[test]
fn dry_run_prints_the_resume_plan_and_writes_nothing() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    add_backup_seat(&sandbox);
    closed_park(&sandbox.project, Some(weekly_reset()));
    let record_before = fs::read(park_record(&sandbox.project)).unwrap();
    let herdr_before = fs::read(sandbox.root.join("fake-herdr.json")).ok();

    let output = cli_logged(&sandbox, &["sweep", "--tick", "--dry-run"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("sandbox: quota parked: would resume on backup-seat (backup seat)"),
        "{text}"
    );
    assert!(
        text.contains("quota: would resume sandbox on backup-seat"),
        "{text}"
    );
    assert!(launch_scripts(&sandbox).is_empty());
    assert!(!workspace_open(&sandbox, "sandbox"), "{text}");
    assert_eq!(
        fs::read(sandbox.root.join("fake-herdr.json")).ok(),
        herdr_before
    );
    assert_eq!(
        fs::read(park_record(&sandbox.project)).unwrap(),
        record_before
    );
    assert_eq!(
        sidecar_value(&sandbox.project).as_deref(),
        Some("quota-wrapped")
    );
    assert!(outbox(&sandbox).is_empty());
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn plain_start_still_launches_on_the_interactive_seat_with_a_backup_configured() {
    let sandbox = Sandbox::new();
    enable_claude_nexus_and_hub(&sandbox);
    add_backup_seat(&sandbox);

    let output = cli_logged(&sandbox, &["start", "sandbox"]);
    assert_code(&output, 0);
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-nexus"), "{scripts:?}");
    assert!(!scripts[0].contains("claude-backup"), "{scripts:?}");

    sandbox.cli(&["stop", "--all"]);
}
