//! End-to-end `accounts usage` + `dispatch --dry-run` quota pacing tests for
//! provider schema v1 `seat-usage/claude.json` (card `20261204-b-6550ff`).
//! Driven against the real built `multiverse` binary and `fake-herdr` in an
//! isolated `support::Sandbox` — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test dispatch_quota_v1 --locked`.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};

use support::{assert_code, stdout, Sandbox};

fn configure_claude_chain(sandbox: &Sandbox) {
    let claude_home = sandbox.root.join("claude-home");
    fs::create_dir_all(&claude_home).unwrap();
    let config = format!(
        r#"[accounts.claude-seat]
kind = "claude"
short = "cl"
command = "claude-wrap"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{claude_home}'
pool = "claude:main"
vendor = "claude"
usage_file = '{usage_file}'

[accounts.backup-seat]
kind = "codex"
short = "bk"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:backup"
vendor = "codex"

[projects.sandbox]
path = '{project}'

[projects.sandbox.chains]
scout = ["claude-seat", "backup-seat"]

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "queue"
skills = []

[roles.scout.models]
claude = "claude-test"
codex = "gpt-test"
"#,
        usage_file = claude_usage_file(sandbox).display(),
        claude_home = claude_home.display(),
        codex_home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
    );
    fs::write(sandbox.root.join("config/config.toml"), config).unwrap();
    mv_config::load::load_config(&sandbox.root.join("config/config.toml"))
        .expect("integration fixture must be valid under the real config schema");
}

fn claude_usage_file(sandbox: &Sandbox) -> PathBuf {
    sandbox
        .root
        .join("runtime/home/.multiverse/seat-usage/claude.json")
}

fn write_claude_usage(sandbox: &Sandbox, payload: &str) {
    let path = claude_usage_file(sandbox);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, payload).unwrap();
}

fn dry_run(sandbox: &Sandbox) -> String {
    let out = sandbox.dispatch("Inspect schema pacing", &["--dry-run"]);
    assert_code(&out, 0);
    stdout(&out)
}

fn write_fake_herdr_with_open_agent(dir: &Path, agent_name: &str) -> PathBuf {
    let script = dir.join("fake-herdr-busy.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             case \" $* \" in\n\
               *\" agent list \"*)\n\
                 printf '%s\\n' '{{\"id\":\"cli:agent:list\",\"result\":{{\"type\":\"agent_list\",\"agents\":[{{\"name\":\"{agent_name}\",\"pane_id\":\"w1:p1\",\"agent_status\":\"working\"}}]}}}}'\n\
                 exit 0\n\
                 ;;\n\
             esac\n\
             exit 1\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

#[test]
fn dispatch_dry_run_logs_v1_projection_slowdown_rate_limit_skip_and_reverts_cleanly() {
    let sandbox = Sandbox::new();
    configure_claude_chain(&sandbox);

    let now = mv_core::time::now_utc();
    let obs1 = mv_core::time::format_seconds_utc(now - time::Duration::minutes(5));
    let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(48));
    let projected = mv_core::time::format_seconds_utc(now + time::Duration::hours(10));
    let secret_source = "https://provider.example.invalid/private-feed";

    // 1. Projection before reset slows claude-seat to at_ceiling_limit=1 and logs reason.
    write_claude_usage(
        &sandbox,
        &format!(
            r#"{{
                "version": 1,
                "seat": "claude",
                "source": "{secret_source}",
                "state": "available",
                "accounts": 1,
                "with_room": 1,
                "observed_at": "{obs1}",
                "headroom": {{"weekly": 0.27, "five_hour": 0.70}},
                "rate_per_hour": 0.05,
                "projected_threshold_at": "{projected}",
                "warnings": ["weekly projected to hit threshold before reset"],
                "rate_limited_until": null,
                "in_flight": 0,
                "per_account": [
                    {{
                        "account": "account 1",
                        "five_hour_used": 0.30,
                        "weekly_used": 0.33,
                        "threshold": 0.6,
                        "weekly_resets": "{reset}"
                    }}
                ]
            }}"#
        ),
    );
    let usage_out = sandbox.cli(&["accounts", "usage"]);
    assert_code(&usage_out, 0);
    let usage_text = stdout(&usage_out);
    assert!(!usage_text.contains("provider.example.invalid"));

    let proj_report = dry_run(&sandbox);
    assert!(
        proj_report.contains("  selected    claude-seat\n"),
        "0 open lanes should still allow the first lane:\n{proj_report}"
    );
    assert!(
        proj_report.contains(&format!(
            "projected threshold {projected} before reset: at most 1 concurrent lanes"
        )),
        "dry-run reason must log projection slowdown:\n{proj_report}"
    );
    assert!(
        !proj_report.contains("provider.example.invalid"),
        "source must never appear in dry-run output:\n{proj_report}"
    );

    // With 1 open worker on claude-seat (recorded in routing.log + live in Herdr),
    // the projection cap refuses a 2nd concurrent lane under queue policy.
    let routing_log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(routing_log.parent().unwrap()).unwrap();
    fs::write(
        &routing_log,
        format!(
            "{obs1}\tevent=dispatch\ttask=20261205-builder-111111\tproject=sandbox\t\
             role=builder\taccount=claude-seat\tpool=claude:main\toutcome=chain-primary\t\
             reason=r\tagent=sandbox-builder-1-cl\n\
             {obs1}\tevent=started\ttask=20261205-builder-111111\tpane=w1:p1\n"
        ),
    )
    .unwrap();
    let busy_herdr = write_fake_herdr_with_open_agent(&sandbox.root, "sandbox-builder-1-cl");
    let busy_out = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &busy_herdr)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect busy projection cap",
            "--role",
            "scout",
            "--dry-run",
        ])
        .output()
        .unwrap();
    // on_exhausted = "queue" stops on AtCapacity with exit 3 naming at cap: 1/1 open agents.
    assert_code(&busy_out, 3);
    let busy_err = String::from_utf8_lossy(&busy_out.stderr);
    assert!(
        busy_err.contains("at cap: 1/1 open agents"),
        "1 open lane should hit projection soft-ceiling cap:\n{busy_err}"
    );
    fs::remove_file(&routing_log).unwrap();

    // 2. Future rate_limited_until skips claude-seat like the hard ceiling (even under queue).
    let obs2 = mv_core::time::format_seconds_utc(now - time::Duration::minutes(3));
    let rate_limited_until = mv_core::time::format_seconds_utc(now + time::Duration::minutes(30));
    write_claude_usage(
        &sandbox,
        &format!(
            r#"{{
                "version": 1,
                "seat": "claude",
                "source": "{secret_source}",
                "state": "available",
                "accounts": 1,
                "with_room": 1,
                "observed_at": "{obs2}",
                "projected_threshold_at": null,
                "rate_limited_until": "{rate_limited_until}",
                "per_account": [
                    {{
                        "account": "account 1",
                        "weekly_used": 0.33,
                        "threshold": 0.6,
                        "weekly_resets": "{reset}"
                    }}
                ]
            }}"#
        ),
    );
    assert_code(&sandbox.cli(&["accounts", "usage"]), 0);

    let rl_report = dry_run(&sandbox);
    assert!(
        rl_report.contains("  selected    backup-seat\n"),
        "rate_limited_until must skip claude-seat even under queue policy:\n{rl_report}"
    );
    assert!(
        rl_report.contains(&format!(
            "  skipped     claude-seat: rate limited until {rate_limited_until}: skipped"
        )),
        "dry-run must log rate-limited skip reason:\n{rl_report}"
    );
    assert!(
        rl_report.contains("WOULD LOG")
            && rl_report.contains(&format!("rate limited until {rate_limited_until}: skipped")),
        "WOULD LOG must carry the rate-limited skip reason:\n{rl_report}"
    );
    assert!(!rl_report.contains("provider.example.invalid"));

    // 3. Revert check: clearing projection and rate limit restores normal primary selection.
    let obs3 = mv_core::time::format_seconds_utc(now - time::Duration::minutes(1));
    write_claude_usage(
        &sandbox,
        &format!(
            r#"{{
                "version": 1,
                "seat": "claude",
                "state": "available",
                "accounts": 1,
                "with_room": 1,
                "observed_at": "{obs3}",
                "projected_threshold_at": null,
                "rate_limited_until": null,
                "per_account": [
                    {{
                        "account": "account 1",
                        "weekly_used": 0.33,
                        "threshold": 0.6,
                        "weekly_resets": "{reset}"
                    }}
                ]
            }}"#
        ),
    );
    assert_code(&sandbox.cli(&["accounts", "usage"]), 0);

    let reverted = dry_run(&sandbox);
    assert!(
        reverted.contains("  selected    claude-seat\n"),
        "clearing v1 signals must restore primary selection:\n{reverted}"
    );
    assert!(
        !reverted.contains("rate limited until") && !reverted.contains("projected threshold"),
        "cleared reading must not log stale projection or rate-limit reasons:\n{reverted}"
    );
}

#[test]
fn claude_pool_opt_in_keeps_an_independent_sidecar_and_dispatch_uses_pool_capacity() {
    let sandbox = Sandbox::new();
    configure_claude_chain(&sandbox);
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        r#"
[accounts.independent-seat]
kind = "claude"
vendor = "claude"
short = "in"
command = "claude-wrap"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{independent_home}'
pool = "claude:independent"
"#,
        independent_home = sandbox.root.join("independent-home").display(),
    ));
    fs::write(config_path, config).unwrap();
    let now = mv_core::time::now_utc();
    let observed = now - time::Duration::minutes(2);
    let reset = now + time::Duration::hours(48);
    let reading = mv_engine::usage::parse_claude_statusline(
        &format!(
            r#"{{"rate_limits":{{"seven_day":{{"used_percentage":42,"resets_at":{}}}}}}}"#,
            reset.unix_timestamp(),
        ),
        "claude:independent",
        observed,
    )
    .unwrap();
    let state_dir = sandbox.root.join("runtime");
    mv_engine::usage::write_claude_usage_sidecar(&state_dir, &reading).unwrap();
    mv_state::gauge::with_locked(&state_dir, |gauges| {
        gauges.insert(
            "claude:independent".into(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("claude".into()),
                percent_left: Some(5.0),
                label: Some("3/5 with room · 57%/60% weekly".into()),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(reset)),
                window_minutes: Some(10080),
                ..Default::default()
            },
        );
    })
    .unwrap();
    write_claude_usage(
        &sandbox,
        &format!(
            r#"{{"version":1,"seat":"claude","source":"private-source-sentinel","state":"available","accounts":5,"with_room":3,"observed_at":"{}","per_account":[{{"weekly_used":0.57,"threshold":0.6,"weekly_resets":"{}"}}]}}"#,
            mv_core::time::format_seconds_utc(now - time::Duration::minutes(1)),
            mv_core::time::format_seconds_utc(reset),
        ),
    );
    let before_gauges = fs::read(mv_state::gauge::store_path(&state_dir)).unwrap();
    let usage = sandbox.cli(&["accounts", "usage"]);
    assert_code(&usage, 0);
    let text = stdout(&usage);
    let independent = text
        .lines()
        .find(|line| line.starts_with("independent-seat"))
        .unwrap();
    assert!(independent.contains("42% used"), "{text}");
    assert!(!independent.contains("with room"), "{text}");
    let pool = text
        .lines()
        .find(|line| line.starts_with("claude-seat"))
        .unwrap();
    assert!(
        pool.contains("pacing: 3/5 seats with room before reset"),
        "{text}"
    );
    assert!(pool.contains("~43% weekly left"), "{text}");
    assert!(pool.contains("worst 95% used"), "{text}");
    assert!(
        !pool.contains("0% left") && !pool.contains("pool 60% left"),
        "{text}"
    );
    assert!(!text.contains("private-source-sentinel"));

    let json = sandbox.cli(&["accounts", "usage", "--json"]);
    assert_code(&json, 0);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    let row = |name: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["account"] == name)
            .unwrap()
    };
    assert_eq!(row("claude-seat")["gauge"]["percent_left"], 60);
    assert_eq!(row("independent-seat")["gauge"]["percent_left"], 58);
    assert_eq!(
        fs::read(mv_state::gauge::store_path(&state_dir)).unwrap(),
        before_gauges,
        "accounts usage must never modify gauge-state.json"
    );
    let report = dry_run(&sandbox);
    assert!(report.contains("  selected    claude-seat\n"), "{report}");
    assert!(!report.contains("quota hard ceiling"), "{report}");
    assert!(!report.contains("private-source-sentinel"), "{report}");
}
