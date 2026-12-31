//! Breaker recovery through the real CLI with the repository fake Herdr.
//! `support::Sandbox` isolates HOME, config, runtime state and project history,
//! and sets HERDR_BIN_PATH explicitly. Never contacts the live fleet.
//!
//! Run: cargo test -p mv-cli --test breaker_auto_close --locked

#[allow(dead_code)]
mod support;

use std::fs;

use mv_core::time::format_seconds_utc;
use mv_state::breaker_store::{self, BreakerEntry, BreakerMap};
use mv_state::gauge::{self, GaugeEntry, GaugeMap};
use support::{assert_code, stderr, stdout, Sandbox};
use time::{Duration, OffsetDateTime};

const POOL: &str = "codex:integration";

fn seed(sandbox: &Sandbox, manual: bool, expired: bool) {
    let now = OffsetDateTime::now_utc();
    let entry = BreakerEntry {
        open: Some(true),
        manual: manual.then_some(true),
        tripped_at: Some(format_seconds_utc(now - Duration::hours(2))),
        reset_at: Some(format_seconds_utc(
            now + if expired {
                -Duration::minutes(1)
            } else {
                Duration::hours(3)
            },
        )),
        vendor: Some("codex".to_string()),
        rule: Some("codex_usage_limit_reached".to_string()),
        kind: Some("rolling".to_string()),
        caller: Some("runner".to_string()),
        ..Default::default()
    };
    breaker_store::save(
        &sandbox.root.join("runtime"),
        &BreakerMap::from([(POOL.to_string(), entry)]),
    )
    .unwrap();
    save_gauge(sandbox, 80.0, Duration::minutes(5), Duration::hours(3));
}

fn save_gauge(sandbox: &Sandbox, percent: f64, age: Duration, reset_after: Duration) {
    let now = OffsetDateTime::now_utc();
    gauge::save(
        &sandbox.root.join("runtime"),
        &GaugeMap::from([(
            POOL.to_string(),
            GaugeEntry {
                vendor: Some("codex".to_string()),
                percent_left: Some(percent),
                observed_at: Some(format_seconds_utc(now - age)),
                resets_at: Some(format_seconds_utc(now + reset_after)),
                ..Default::default()
            },
        )]),
    )
    .unwrap();
}

// An unused seat still owns a configured pool that maintenance must visit.
fn add_unused_pool(sandbox: &Sandbox) {
    let home = sandbox.root.join("unused-home");
    fs::create_dir(&home).unwrap();
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[accounts.unused-seat]\nkind = \"codex\"\nshort = \"u2\"\n\
         config_dir_var = \"CODEX_HOME\"\nconfig_dir = '{}'\npool = \"codex:unused\"\n",
        home.display(),
    ));
    fs::write(&config_path, config).unwrap();
    #[cfg(unix)]
    mv_config::load::load_config(&config_path).expect("unused seat fixture must load");
    #[cfg(windows)]
    assert_code(&sandbox.cli(&["projects"]), 0);
    let state_dir = sandbox.root.join("runtime");
    let mut entries = breaker_store::load(&state_dir).unwrap();
    entries.insert("codex:unused".to_string(), entries[POOL].clone());
    breaker_store::save(&state_dir, &entries).unwrap();
    let mut gauges = gauge::load(&state_dir);
    gauges.insert("codex:unused".to_string(), gauges[POOL].clone());
    gauge::save(&state_dir, &gauges).unwrap();
}

fn bytes(sandbox: &Sandbox) -> Vec<u8> {
    fs::read(breaker_store::store_path(&sandbox.root.join("runtime"))).unwrap()
}

fn assert_closed(sandbox: &Sandbox) {
    let map = breaker_store::load(&sandbox.root.join("runtime")).unwrap();
    let entry = &map[POOL];
    assert_eq!(entry.open, Some(false), "{entry:?}");
    assert!(entry.closed_at.is_some());
    assert_eq!(entry.rule.as_deref(), Some("codex_usage_limit_reached"));
    assert_eq!(entry.caller.as_deref(), Some("runner"));
    assert_eq!(entry.vendor.as_deref(), Some("codex"));
}

// Revert: remove sweep's pool_status_persisting pass (or gate it on tick or
// !halted) and at least one recovered automatic entry remains stored open.
#[test]
fn sweep_closes_recovered_automatic_fences_on_bare_tick_and_halted_passes() {
    for tick in [false, true] {
        for halted in [false, true] {
            let sandbox = Sandbox::new();
            seed(&sandbox, false, false);
            add_unused_pool(&sandbox);
            if halted {
                assert_code(&sandbox.cli(&["halt", "on", "--reason", "maintenance"]), 0);
            }
            let args: &[&str] = if tick {
                &["sweep", "--tick"]
            } else {
                &["sweep"]
            };
            let output = sandbox.cli(args);
            assert_code(&output, 0);
            assert_closed(&sandbox);
            let entries = breaker_store::load(&sandbox.root.join("runtime")).unwrap();
            assert_eq!(entries["codex:unused"].open, Some(false));
        }
    }
}

// Revert: replace resolve_with's persisting adapter with real_breaker alone.
// The invalid title stops dispatch after selection, before admission can hide
// the missing selection write by persisting the same close itself.
// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn dispatch_selects_the_recovered_seat_and_persists_the_close() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, false);
    let refused = sandbox.dispatch(
        "Inspect breaker recovery",
        &["--yes", "--title", "invalid\ttitle"],
    );
    assert_code(&refused, 1);
    assert!(stderr(&refused).contains("--title must not contain a tab or newline"));
    assert_closed(&sandbox);
    assert!(!sandbox.project.join(".multiverse/routing.log").exists());
    let output = sandbox.dispatch("Inspect breaker recovery", &["--yes"]);
    assert_code(&output, 0);
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains("event=dispatch") && line.contains("account=test-seat")),
        "{log}"
    );
    assert_eq!(sandbox.task_dirs().len(), 1);
}

// Revert: remove the admission recheck's .persisting(). The fake restores
// the recoverable trip only once dispatch holds its fleet lock, after both
// selection passes, so only admission can persist this second close.
// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn admission_recheck_persists_a_close_after_selection() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    seed(&sandbox, false, false);
    fs::write(sandbox.root.join("original-breaker.json"), bytes(&sandbox)).unwrap();
    let wrapper = sandbox.root.join("admission-herdr.py");
    fs::write(
        &wrapper,
        r#"#!/usr/bin/env python3
import fcntl
import json
import os
from pathlib import Path
import sys

root = Path(os.environ["MV_TEST_SANDBOX"])
lock_path = root / "runtime/dispatch.lock"
marker = root / "admission-restored"
if sys.argv[1:3] == ["agent", "list"] and lock_path.exists() and not marker.exists():
    with lock_path.open("rb") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            store = root / "runtime/breaker-state.json"
            assert json.loads(store.read_text())["codex:integration"]["open"] is False
            replacement = root / "runtime/restored-breaker.json"
            replacement.write_bytes((root / "original-breaker.json").read_bytes())
            replacement.replace(store)
            marker.touch()
os.execv(os.environ["MV_TEST_REAL_HERDR"], [os.environ["MV_TEST_REAL_HERDR"], *sys.argv[1:]])
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    let fake = command
        .get_envs()
        .find_map(|(key, value)| (key == "HERDR_BIN_PATH").then(|| value.unwrap().to_owned()))
        .expect("sandbox always supplies the repository fake");
    let output = command
        .env("MV_TEST_REAL_HERDR", fake)
        .env("MV_TEST_SANDBOX", &sandbox.root)
        .env("HERDR_BIN_PATH", &wrapper)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect admission recovery",
            "--role",
            "scout",
            "--yes",
            "--no-reconcile",
            "--timeout",
            "5",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(sandbox.root.join("admission-restored").exists());
    assert_closed(&sandbox);
    assert_eq!(sandbox.task_dirs().len(), 1);
}

// Revert: bypass the stale filter in gauge_reading_from_entry_at. A stale
// positive reading reaches pool_status_persisting's recovery branch directly
// and closes this still-current fence, with no second fresh_gauge check.
#[test]
fn sweep_does_not_close_from_a_positive_reading_older_than_its_short_window() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, false);
    save_gauge(&sandbox, 80.0, Duration::minutes(45), Duration::hours(2));
    let state_dir = sandbox.root.join("runtime");
    let mut gauges = gauge::load(&state_dir);
    gauges.get_mut(POOL).unwrap().window_minutes = Some(30);
    gauge::save(&state_dir, &gauges).unwrap();
    let before = bytes(&sandbox);
    assert_code(&sandbox.cli(&["sweep"]), 0);
    assert_eq!(bytes(&sandbox), before);
}

// Revert: remove past-reset rejection from both gauge_reading_from_entry_at
// and fresh_gauge. Either gate alone still protects this expired fence.
#[test]
fn sweep_does_not_retrip_from_a_zero_reading_after_its_window_reset() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, true);
    save_gauge(&sandbox, 0.0, Duration::minutes(5), -Duration::minutes(1));
    for _ in 0..2 {
        assert_code(&sandbox.cli(&["sweep", "--tick"]), 0);
        assert_closed(&sandbox);
    }
}

// Revert: remove the six-hour bound from the shared gauge_is_stale helper.
// Bypassing only the parser is masked by fresh_gauge's second check.
#[test]
fn sweep_ignores_an_old_zero_reading_with_a_future_reset() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, true);
    save_gauge(&sandbox, 0.0, Duration::hours(7), Duration::hours(2));
    // Keep the observation newer than the trip so freshness alone prevents
    // the retrip, rather than last_change_at independently masking it.
    let state_dir = sandbox.root.join("runtime");
    let mut entries = breaker_store::load(&state_dir).unwrap();
    entries.get_mut(POOL).unwrap().tripped_at = Some(format_seconds_utc(
        OffsetDateTime::now_utc() - Duration::hours(8),
    ));
    breaker_store::save(&state_dir, &entries).unwrap();
    assert_code(&sandbox.cli(&["sweep", "--tick"]), 0);
    assert_closed(&sandbox);
}

// Revert: permit automatic recovery to overwrite a manual fence and sweep or
// dispatch changes its bytes; dispatch would also select a human-fenced seat.
#[test]
fn a_fresh_eighty_percent_gauge_leaves_a_manual_fence_open() {
    let sandbox = Sandbox::new();
    seed(&sandbox, true, false);
    let before = bytes(&sandbox);
    assert_code(&sandbox.cli(&["sweep", "--tick"]), 0);
    assert_eq!(bytes(&sandbox), before);
    // Windows refuses every start before it looks at a seat; a preview makes
    // the same choice of a seat there.
    let mode = if cfg!(windows) { "--dry-run" } else { "--yes" };
    let refused = sandbox.dispatch("Inspect manual fence", &[mode]);
    assert_code(&refused, 3);
    assert!(
        stderr(&refused).contains("every account in the Scout chain for 'sandbox' is unavailable"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(bytes(&sandbox), before);
    let entry = &breaker_store::load(&sandbox.root.join("runtime")).unwrap()[POOL];
    assert_eq!(entry.open, Some(true));
    assert_eq!(entry.manual, Some(true));
}

// Revert: persist breaker recovery while assembling a status/board snapshot
// and the stored open entry's bytes change on one of these read-only paths.
#[test]
fn status_json_and_read_only_board_leave_recoverable_breaker_bytes_unchanged() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, false);
    let before = bytes(&sandbox);
    let status = sandbox.cli(&["status", "--json"]);
    assert_code(&status, 0);
    serde_json::from_str::<serde_json::Value>(&stdout(&status)).unwrap();
    assert_eq!(bytes(&sandbox), before);
    assert_code(&sandbox.cli(&["board", "--read-only"]), 0);
    assert_eq!(bytes(&sandbox), before);
    // Check also uses StoreBreakerQuery, and must retain its pure default.
    assert_code(&sandbox.cli(&["check", "--dispatch-only"]), 0);
    assert_eq!(bytes(&sandbox), before);
}

// These commands jointly honor MULTIVERSE_READ_ONLY. Sweep has gates in
// both the command and pool_status_persisting; dispatch's --dry-run also
// disables writes independently. This does not isolate any one of those
// gates; the engine unit test covers the adapter with persist=true.
#[test]
fn read_only_environment_leaves_recoverable_breaker_bytes_unchanged() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, false);
    let before = bytes(&sandbox);
    for args in [
        vec!["sweep", "--tick"],
        vec!["accounts"],
        vec!["board"],
        vec![
            "dispatch",
            ".",
            "Inspect read-only recovery",
            "--role",
            "scout",
            "--dry-run",
        ],
    ] {
        let output = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("MULTIVERSE_READ_ONLY", "1")
            .args(&args)
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert_eq!(bytes(&sandbox), before, "{args:?}");
    }
}

// Revert: enable persistence for dispatch previews or sweep dry-runs and
// the recovered entry is written closed before any real maintenance run.
#[test]
fn previews_leave_recoverable_breaker_bytes_unchanged() {
    let sandbox = Sandbox::new();
    seed(&sandbox, false, false);
    let before = bytes(&sandbox);
    assert_code(
        &sandbox.dispatch("Inspect recovery preview", &["--dry-run"]),
        0,
    );
    assert_eq!(bytes(&sandbox), before);
    assert_code(&sandbox.cli(&["sweep", "--tick", "--dry-run"]), 0);
    assert_eq!(bytes(&sandbox), before);
}
