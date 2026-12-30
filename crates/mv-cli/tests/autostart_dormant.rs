//! `[projects.<name>].autostart = false` dormant/manual-start behavior
//! (card `20261207-b-85af59`):
//! - bare `up --dry-run` omits dormant projects from `would start:` and the
//!   pending-PASSDOWN wait while printing `  <name> skipped — autostart = false`;
//!   explicit `up --dry-run <name>` still lists it;
//! - bare `up` makes no Herdr start call for dormant projects (and skips
//!   PASSDOWN wait for them);
//! - `sweep --tick` never launches, restarts, reseeds, or quota-resumes
//!   (onto any seat, including `quota_backup_accounts`) a dormant project
//!   with no live Nexus, while an `autostart = true` sibling still resumes
//!   and an explicitly started live Nexus of a dormant project keeps normal
//!   tick handling;
//! - `board`, `workers`, and `check` show an `autostart = false` project
//!   with no live Nexus as `dormant (manual start)` and remain byte-identical
//!   for an all-`autostart = true` fleet.
//!
//! Driven against the real built `multiverse` binary and the repository's
//! `fake-herdr`, in isolated config/state/HOME (`support::Sandbox`) — never
//! the live fleet.
//!
//! Run with `cargo test -p mv-cli --test autostart_dormant --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

#[cfg(unix)]
use serde_json::Value;
use support::{assert_code, stdout, Sandbox};
#[cfg(unix)]
use time::{Duration, OffsetDateTime};

const NEXUS_POOL: &str = "claude:nexus";
#[cfg(unix)]
const BACKUP_POOL: &str = "claude:backup";

fn config_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("config/config.toml")
}

fn sync_config(sandbox: &Sandbox, content: &str) {
    let path = config_path(sandbox);
    fs::write(&path, content).unwrap();
    mv_config::load::load_config(&path)
        .expect("autostart fixture must be valid under the real config schema");
    fs::copy(
        &path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
}

fn set_autostart_for(sandbox: &Sandbox, project: &str, value: bool) {
    let config = fs::read_to_string(config_path(sandbox)).unwrap();
    let header = format!("[projects.{project}]\n");
    assert!(config.contains(&header), "{config}");
    let updated = config.replacen(&header, &format!("{header}autostart = {value}\n"), 1);
    sync_config(sandbox, &updated);
}

fn add_interactive_claude_nexus(sandbox: &Sandbox) {
    let mut config = fs::read_to_string(config_path(sandbox)).unwrap();
    let nexus_home = sandbox.root.join("claude-nexus-home");
    fs::create_dir_all(&nexus_home).unwrap();
    config.push_str(&format!(
        "\n[accounts.nexus-seat]\nkind = \"claude\"\nshort = \"ne\"\n\
         config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = '{nexus_home}'\n\
         pool = \"{NEXUS_POOL}\"\ncommand = \"claude-nexus\"\ninteractive = true\n",
        nexus_home = nexus_home.display(),
    ));
    sync_config(sandbox, &config);
}

fn write_pending_passdown(project: &Path) {
    fs::create_dir_all(project.join(".multiverse")).unwrap();
    fs::write(
        project.join(".multiverse/PASSDOWN.md"),
        "## STATE\n\nWrapped.\n",
    )
    .unwrap();
    fs::write(project.join(".multiverse/passdown.state"), "wrapped\n").unwrap();
}

#[cfg(unix)]
fn clock(instant: OffsetDateTime) -> String {
    mv_core::time::format_seconds_utc(instant)
}

#[cfg(unix)]
fn write_closed_quota_park(project: &Path, resets_at: OffsetDateTime) {
    fs::create_dir_all(project.join(".multiverse")).unwrap();
    fs::write(
        project.join(".multiverse/PASSDOWN.md"),
        "## STATE\n\nWeekly quota park.\n",
    )
    .unwrap();
    fs::write(project.join(".multiverse/passdown.state"), "quota-wrapped").unwrap();
    let record = format!(
        "pool={NEXUS_POOL}\nseat=nexus-seat\nresets_at={}\nparked_at={}\n",
        clock(resets_at),
        clock(OffsetDateTime::now_utc() - Duration::hours(1)),
    );
    fs::write(project.join(".multiverse/quota-park.state"), record).unwrap();
}

#[cfg(unix)]
fn calls_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("fake-herdr-calls.jsonl")
}

#[cfg(unix)]
fn cli_logged(sandbox: &Sandbox, args: &[&str]) -> Output {
    let _ = fs::remove_file(calls_path(sandbox));
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", calls_path(sandbox))
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

fn cli_wide(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("NO_COLOR")
        .env("TERM", "xterm-256color")
        .env("COLUMNS", "400")
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

#[cfg(unix)]
fn logged_calls(sandbox: &Sandbox) -> Vec<Vec<String>> {
    let Ok(log) = fs::read_to_string(calls_path(sandbox)) else {
        return Vec::new();
    };
    log.lines()
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .collect()
}

#[cfg(unix)]
fn launch_scripts(sandbox: &Sandbox) -> Vec<String> {
    logged_calls(sandbox)
        .into_iter()
        .filter(|argv| argv.len() > 2 && argv[0] == "pane" && argv[1] == "run")
        .filter_map(|argv| argv.last().cloned())
        .collect()
}

#[cfg(unix)]
fn workspace_open(sandbox: &Sandbox, label: &str) -> bool {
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

#[cfg(unix)]
fn init_git_project(sandbox: &Sandbox, name: &str) -> PathBuf {
    let dir = sandbox.root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let mut git = sandbox.command("git");
    git.current_dir(&dir).args(["init", "-q", "-b", "main"]);
    assert_code(&git.output().unwrap(), 0);
    fs::write(dir.join("README.md"), "Autostart dormant fixture\n").unwrap();
    let mut git = sandbox.command("git");
    git.current_dir(&dir).args(["add", "README.md"]);
    assert_code(&git.output().unwrap(), 0);
    let mut git = sandbox.command("git");
    git.current_dir(&dir).args([
        "-c",
        "user.name=Integration Test",
        "-c",
        "user.email=integration@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
        "commit",
        "-qm",
        "fixture",
    ]);
    assert_code(&git.output().unwrap(), 0);
    dir
}

// ---------------------------------------------------------------------
// (1a) Bare `up --dry-run` omits an `autostart = false` project from the
// start set, `would start:`, and PASSDOWN wait, printing
// `  <name> skipped — autostart = false`; `up --dry-run <name>` lists it.
// ---------------------------------------------------------------------

#[test]
fn bare_up_dry_run_skips_dormant_project_and_explicit_up_dry_run_includes_it() {
    let sandbox = Sandbox::new();
    set_autostart_for(&sandbox, "recipient", false);
    write_pending_passdown(&sandbox.project);
    write_pending_passdown(&sandbox.recipient);

    let bare = sandbox.cli(&["up", "--dry-run"]);
    assert_code(&bare, 0);
    let bare_text = stdout(&bare);
    assert!(
        bare_text
            .lines()
            .any(|line| line == "  recipient skipped \u{2014} autostart = false"),
        "bare up --dry-run must report recipient skipped:\n{bare_text}"
    );
    assert!(
        bare_text.lines().any(|line| line == "would start: sandbox"),
        "bare up --dry-run must list only autostart=true projects:\n{bare_text}"
    );
    assert!(
        bare_text
            .lines()
            .any(|line| line.contains("sandbox")
                && line.contains("would wait on its pending PASSDOWN")),
        "bare up --dry-run must keep pending PASSDOWN wait for sandbox:\n{bare_text}"
    );
    assert!(
        !bare_text
            .lines()
            .any(|line| line.contains("recipient") && line.contains("PASSDOWN")),
        "bare up --dry-run must exclude dormant project from PASSDOWN wait:\n{bare_text}"
    );

    let explicit = sandbox.cli(&["up", "--dry-run", "recipient"]);
    assert_code(&explicit, 0);
    let explicit_text = stdout(&explicit);
    assert!(
        explicit_text
            .lines()
            .any(|line| line == "would start: recipient"),
        "explicit up --dry-run recipient must list recipient:\n{explicit_text}"
    );
    assert!(
        explicit_text
            .lines()
            .any(|line| line.contains("recipient") && line.contains("would wait on its pending PASSDOWN")),
        "explicit up --dry-run recipient must keep recipient's pending PASSDOWN wait:\n{explicit_text}"
    );
    assert!(
        !explicit_text.contains("skipped \u{2014} autostart = false"),
        "explicit up --dry-run recipient must not skip recipient:\n{explicit_text}"
    );
}

// ---------------------------------------------------------------------
// (1b) Bare `up` real run makes no Herdr start call for an
// `autostart = false` project and does not wait on its pending PASSDOWN.
// ---------------------------------------------------------------------

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn bare_up_real_run_makes_no_herdr_start_call_for_dormant_project() {
    let sandbox = Sandbox::new();
    add_interactive_claude_nexus(&sandbox);
    set_autostart_for(&sandbox, "recipient", false);
    // Give recipient a pending PASSDOWN that will never confirm: if bare `up`
    // failed to exclude dormant projects, it would time out (exit 1) here.
    write_pending_passdown(&sandbox.recipient);

    let output = cli_logged(&sandbox, &["up", "--timeout", "1"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("recipient") && line.contains("autostart = false"))
            .count(),
        1,
        "bare up must report recipient skipped exactly once:\n{text}"
    );
    assert!(
        text.lines()
            .any(|line| line == "  recipient skipped \u{2014} autostart = false"),
        "bare up skip line must match dry-run:\n{text}"
    );
    assert!(
        !text
            .lines()
            .any(|line| line.contains("recipient") && line.contains("PASSDOWN")),
        "bare up must not wait on or report PASSDOWN for dormant recipient:\n{text}"
    );
    assert!(workspace_open(&sandbox, "sandbox"), "{text}");
    assert!(!workspace_open(&sandbox, "recipient"), "{text}");

    let recipient_str = sandbox.recipient.to_string_lossy().into_owned();
    let calls = logged_calls(&sandbox);
    assert!(
        !calls.iter().any(|argv| {
            argv.first().map(String::as_str) == Some("workspace")
                && argv.get(1).map(String::as_str) == Some("create")
                && argv
                    .iter()
                    .any(|arg| arg == "recipient" || arg.contains(&recipient_str))
        }),
        "bare up must make no Herdr workspace create call for dormant recipient: {calls:?}"
    );
    assert!(
        !launch_scripts(&sandbox)
            .iter()
            .any(|script| script.contains(&recipient_str)),
        "bare up must make no pane run launch for dormant recipient"
    );

    // When every project is dormant, bare `up` makes zero Herdr launch calls.
    let all_dormant = Sandbox::new();
    add_interactive_claude_nexus(&all_dormant);
    set_autostart_for(&all_dormant, "sandbox", false);
    set_autostart_for(&all_dormant, "recipient", false);
    let all_out = cli_logged(&all_dormant, &["up", "--timeout", "1"]);
    assert_code(&all_out, 0);
    assert!(
        logged_calls(&all_dormant).is_empty(),
        "all-dormant bare up must make zero Herdr calls: {:?}",
        logged_calls(&all_dormant)
    );
}

// ---------------------------------------------------------------------
// (2) `sweep --tick` never starts, restarts, reseeds, or quota-resumes
// (onto any seat, including `quota_backup_accounts`) a dormant project
// with no live Nexus, while an `autostart = true` sibling still resumes
// and a live explicitly started dormant Nexus keeps normal handling.
// ---------------------------------------------------------------------

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn sweep_tick_never_launches_or_quota_resumes_dormant_projects_while_autostart_sibling_resumes() {
    let sandbox = Sandbox::new();
    let dormant_dead = init_git_project(&sandbox, "dormant-dead");
    let nexus_home = sandbox.root.join("claude-nexus-home");
    let backup_home = sandbox.root.join("claude-backup-home");
    fs::create_dir_all(&nexus_home).unwrap();
    fs::create_dir_all(&backup_home).unwrap();

    let config = format!(
        r#"quota_backup_accounts = ["backup-seat"]

[accounts.nexus-seat]
kind = "claude"
short = "ne"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{nexus_home}'
pool = "{NEXUS_POOL}"
command = "claude-nexus"
interactive = true

[accounts.backup-seat]
kind = "claude"
short = "bk"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{backup_home}'
pool = "{BACKUP_POOL}"
command = "claude-backup"
nexus_slots = 2

[projects.sandbox]
path = '{sandbox_path}'

[projects.recipient]
path = '{recipient_path}'
autostart = false

[projects.dormant-dead]
path = '{dormant_dead_path}'
autostart = false
"#,
        nexus_home = nexus_home.display(),
        backup_home = backup_home.display(),
        sandbox_path = sandbox.project.display(),
        recipient_path = sandbox.recipient.display(),
        dormant_dead_path = dormant_dead.display(),
    );
    sync_config(&sandbox, &config);

    // Both `sandbox` (autostart = true) and `recipient` (autostart = false)
    // are closed and `quota-wrapped` with a future reset and a healthy backup
    // seat with two free Nexus slots. `dormant-dead` has no live Nexus and no
    // quota park.
    let reset = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() + Duration::days(3);
    write_closed_quota_park(&sandbox.project, reset);
    write_closed_quota_park(&sandbox.recipient, reset);

    let output = cli_logged(&sandbox, &["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);

    assert!(
        text.contains("sandbox: quota resumed on backup-seat (backup seat)"),
        "autostart=true sibling must still resume onto healthy backup:\n{text}"
    );
    assert!(workspace_open(&sandbox, "sandbox"), "{text}");
    assert!(
        !workspace_open(&sandbox, "recipient"),
        "quota-parked dormant project must never resume:\n{text}"
    );
    assert!(
        !workspace_open(&sandbox, "dormant-dead"),
        "dormant project with dead Nexus must never start:\n{text}"
    );
    assert!(
        text.contains("recipient: quota parked (skipped \u{2014} autostart = false)"),
        "dormant quota-parked line should explain the skip:\n{text}"
    );
    assert!(text.contains("dormant-dead: skipped (no Nexus)"), "{text}");

    let scripts = launch_scripts(&sandbox);
    assert_eq!(
        scripts.len(),
        1,
        "only the autostart=true sibling may launch on sweep --tick: {scripts:?}"
    );
    assert!(
        scripts[0].contains(&backup_home.display().to_string()),
        "only backup-seat launch for sandbox expected: {scripts:?}"
    );
    let recipient_str = sandbox.recipient.to_string_lossy().into_owned();
    let dead_str = dormant_dead.to_string_lossy().into_owned();
    let calls = logged_calls(&sandbox);
    assert!(
        !calls.iter().any(|argv| {
            argv.first().map(String::as_str) == Some("workspace")
                && argv.get(1).map(String::as_str) == Some("create")
                && argv.iter().any(|arg| {
                    arg == "recipient"
                        || arg == "dormant-dead"
                        || arg.contains(&recipient_str)
                        || arg.contains(&dead_str)
                })
        }),
        "sweep --tick must not open any workspace for dormant projects: {calls:?}"
    );

    // Explicitly starting a dormant project restores normal live-Nexus tick
    // handling for it.
    assert_code(&sandbox.cli(&["start", "dormant-dead"]), 0);
    assert!(workspace_open(&sandbox, "dormant-dead"));
    let live_tick = cli_logged(&sandbox, &["sweep", "--tick"]);
    assert_code(&live_tick, 0);
    let live_text = stdout(&live_tick);
    assert!(
        live_text.contains("dormant-dead: ticked"),
        "live, explicitly started Nexus of an autostart=false project must keep normal tick handling:\n{live_text}"
    );
}

// ---------------------------------------------------------------------
// (3) `board`, `workers`, and `check` show `dormant (manual start)` for
// an `autostart = false` project with no live Nexus, stay byte-identical
// for an all-`autostart = true` fleet, and drop the dormant label once
// the project is explicitly started.
// ---------------------------------------------------------------------

#[test]
fn board_workers_check_show_dormant_manual_start_and_stay_byte_identical_for_autostart_fleet() {
    let sandbox = Sandbox::new();
    add_interactive_claude_nexus(&sandbox);

    // Baseline: all projects default to autostart = true (omitted).
    let board_default = cli_wide(
        &sandbox,
        &[
            "board",
            "--all",
            "--read-only",
            "--no-reconcile",
            "--no-color",
        ],
    );
    let workers_default = cli_wide(&sandbox, &["workers", "--read-only"]);
    let check_default = cli_wide(&sandbox, &["check"]);
    assert_code(&board_default, 0);
    assert_code(&workers_default, 0);
    assert_code(&check_default, 0);
    let board_default_text = stdout(&board_default);
    let workers_default_text = stdout(&workers_default);
    let check_default_text = stdout(&check_default);
    assert!(
        !board_default_text.contains("dormant (manual start)"),
        "{board_default_text}"
    );
    assert!(
        !workers_default_text.contains("dormant (manual start)"),
        "{workers_default_text}"
    );
    assert!(
        !check_default_text.contains("dormant (manual start)"),
        "{check_default_text}"
    );

    // Explicit `autostart = true` on every project is byte-identical.
    set_autostart_for(&sandbox, "sandbox", true);
    set_autostart_for(&sandbox, "recipient", true);
    let board_explicit_true = cli_wide(
        &sandbox,
        &[
            "board",
            "--all",
            "--read-only",
            "--no-reconcile",
            "--no-color",
        ],
    );
    let workers_explicit_true = cli_wide(&sandbox, &["workers", "--read-only"]);
    let check_explicit_true = cli_wide(&sandbox, &["check"]);
    assert_code(&board_explicit_true, 0);
    assert_code(&workers_explicit_true, 0);
    assert_code(&check_explicit_true, 0);
    assert_eq!(stdout(&board_explicit_true), board_default_text);
    assert_eq!(stdout(&workers_explicit_true), workers_default_text);
    assert_eq!(stdout(&check_explicit_true), check_default_text);

    // Flip `recipient` to `autostart = false` (no live Nexus).
    let raw = fs::read_to_string(config_path(&sandbox)).unwrap();
    let updated = raw.replacen(
        "[projects.recipient]\nautostart = true\n",
        "[projects.recipient]\nautostart = false\n",
        1,
    );
    sync_config(&sandbox, &updated);

    let board_dormant = cli_wide(
        &sandbox,
        &[
            "board",
            "--all",
            "--read-only",
            "--no-reconcile",
            "--no-color",
        ],
    );
    assert_code(&board_dormant, 0);
    let board_text = stdout(&board_dormant);
    // `--no-color` also forces the ASCII board, which prints U+00B7 as `.`.
    assert!(
        board_text.contains("recipient  0 . dormant (manual start)"),
        "board MAIL card must show dormant (manual start) for recipient:\n{board_text}"
    );
    assert!(
        board_text.contains("recipient  dormant (manual start)"),
        "board NEXUS LAST PASS card must show dormant (manual start) for recipient:\n{board_text}"
    );
    assert!(
        board_text.contains("sandbox  0 . offline (no live Nexus)"),
        "autostart=true sandbox must keep offline label on board:\n{board_text}"
    );

    let workers_dormant = cli_wide(&sandbox, &["workers", "--read-only"]);
    assert_code(&workers_dormant, 0);
    let workers_text = stdout(&workers_dormant);
    assert!(
        workers_text.lines().any(|line| {
            line == "projects: recipient 0 open, ceiling 3, dormant (manual start); sandbox 0 open, ceiling 3"
        }),
        "workers projects line must show dormant (manual start) only for recipient:\n{workers_text}"
    );

    let check_dormant = cli_wide(&sandbox, &["check"]);
    assert_code(&check_dormant, 0);
    let check_text = stdout(&check_dormant);
    assert!(
        check_text
            .lines()
            .any(|line| line.starts_with("  recipient:") && line.contains("dormant (manual start)")),
        "check project line must show dormant (manual start) for recipient:\n{check_text}"
    );
    assert!(
        check_text
            .lines()
            .any(|line| line.starts_with("  sandbox:") && !line.contains("dormant (manual start)")),
        "check project line must not change for autostart=true sandbox:\n{check_text}"
    );

    // Once `recipient` is explicitly started, its live Nexus clears the
    // dormant label on all three surfaces.
    assert_code(&sandbox.cli(&["start", "recipient"]), 0);
    let board_live = cli_wide(
        &sandbox,
        &[
            "board",
            "--all",
            "--read-only",
            "--no-reconcile",
            "--no-color",
        ],
    );
    let workers_live = cli_wide(&sandbox, &["workers", "--read-only"]);
    let check_live = cli_wide(&sandbox, &["check"]);
    assert_code(&board_live, 0);
    assert_code(&workers_live, 0);
    assert_code(&check_live, 0);
    assert!(
        !stdout(&board_live).contains("dormant (manual start)"),
        "live recipient must not show dormant on board:\n{}",
        stdout(&board_live)
    );
    assert!(
        !stdout(&workers_live).contains("dormant (manual start)"),
        "live recipient must not show dormant on workers:\n{}",
        stdout(&workers_live)
    );
    assert!(
        !stdout(&check_live).contains("dormant (manual start)"),
        "live recipient must not show dormant on check:\n{}",
        stdout(&check_live)
    );
}
