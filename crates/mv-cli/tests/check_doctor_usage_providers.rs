//! End-to-end tests for backlog `20261206-b-b8f7f3`:
//! - `multiverse check` converges onto `accounts::read_seat_gauge` (read-only,
//!   never spawns providers or writes `gauge-state.json`) and agrees with
//!   `multiverse accounts` on a configured provider seat.
//! - `multiverse check` and `multiverse doctor` report provider diagnostics
//!   (`kind`, `curl` on `PATH`, `auth_env` / `auth_file` owner-only perms,
//!   `argv[0]` resolvable, `path` readable, stored `last_error` kind) without
//!   ever printing token values or file contents.

#[allow(dead_code)]
mod support;

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use time::{Duration, OffsetDateTime};

use support::{assert_code, stand_in, stderr, stdout, Sandbox};

fn stamp(t: OffsetDateTime) -> String {
    mv_core::time::format_seconds_utc(t)
}

fn call_count(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

/// A program that must never be called: it notes each call in `calls_file`.
fn sentinel(folder: &Path, name: &str, calls_file: &Path) -> PathBuf {
    let answer = serde_json::json!([{
        "append": {"path": calls_file, "text": "called\n"},
        "stdout": "{\"left\":99}\n",
    }]);
    stand_in(folder, name, answer)
}

/// Lets others than the owner read `path`, a file that only its owner could.
fn let_others_read(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
    }
    #[cfg(windows)]
    {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .args(["/grant", "*S-1-1-0:R"])
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls failed: {output:?}");
    }
}

fn prepend_path(dir: &Path) -> OsString {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).unwrap()
}

fn path_without_curl(base_dir: &Path) -> OsString {
    // A folder with a `git` for `doctor`'s own checks and no `curl`. The real
    // `git` cannot be named here: on Windows its folder can hold a `curl` too.
    let bin_dir = base_dir.join("no-curl-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let answers = serde_json::json!([
        {"args": ["-C", "*", "rev-parse", "--is-inside-work-tree"], "stdout": "true\n"},
        {"args": ["config", "--get", "*"], "stdout": "test\n"},
        {"code": 1},
    ]);
    stand_in(&bin_dir, "git", answers);
    bin_dir.into_os_string()
}

/// `multiverse check` and `multiverse accounts` must agree on an `antigravity`
/// seat with a configured `[accounts.<name>.usage]` provider — even when
/// `antigravity.json` is absent or disagrees with `gauge-state.json` — and
/// `check`/`doctor` must never spawn the provider or write `gauge-state.json`.
#[test]
fn check_and_accounts_agree_on_provider_seat_and_spawn_no_provider() {
    let sandbox = Sandbox::new();
    let state_dir = sandbox.root.join("runtime");
    let sentinel_calls = sandbox.root.join("provider.calls");
    let sentinel_script = sentinel(&sandbox.root, "sentinel-provider", &sentinel_calls);

    let ag_home = sandbox.root.join("ag-home");
    fs::create_dir_all(&ag_home).unwrap();

    let config = format!(
        "dispatch_min_quota_percent = 20\n\n\
         [accounts.ag]\n\
         kind = \"antigravity\"\n\
         short = \"ag\"\n\
         config_dir_var = \"ANTIGRAVITY_HOME\"\n\
         config_dir = {:?}\n\
         pool = \"antigravity:main\"\n\n\
         [accounts.ag.usage]\n\
         kind = \"command\"\n\
         argv = [{:?}]\n\
         min_interval_s = 0\n\n\
         [accounts.ag.usage.map]\n\
         pct_left = \"/left\"\n\
         scale = \"percent\"\n\n\
         [projects.sandbox]\n\
         path = {:?}\n\n\
         [projects.sandbox.chains]\n\
         scout = [\"ag\"]\n",
        ag_home.to_str().unwrap(),
        sentinel_script.to_str().unwrap(),
        sandbox.project.to_str().unwrap(),
    );
    fs::write(sandbox.root.join("config/config.toml"), &config).unwrap();

    let run = |argv: &[&str]| {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove(mv_engine::usage::ANTIGRAVITY_USAGE_PATH_ENV)
            .args(argv)
            .output()
            .unwrap()
    };

    let gauge_path = mv_state::gauge::store_path(&state_dir);
    let gauge_lock = gauge_path.with_extension("lock");

    // 0. With no gauge-state.json at all, `check` must neither create it nor
    //    spawn the configured command provider.
    let empty_check = run(&["check"]);
    assert_code(&empty_check, 0);
    assert_eq!(call_count(&sentinel_calls), 0, "check spawned provider");
    assert!(!gauge_path.exists(), "check created gauge-state.json");
    assert!(!gauge_lock.exists(), "check created gauge-state.lock");

    // 1. Store a fresh 5% gauge in gauge-state.json (below the 20% floor) with
    //    NO builtin antigravity.json present. Both `accounts` and `check` must
    //    report DRAINING (the old check code removed the pool entry when
    //    antigravity.json was missing).
    let now = OffsetDateTime::now_utc();
    let reset = stamp(now + Duration::hours(2));
    mv_state::gauge::with_locked(&state_dir, |map| {
        map.insert(
            "antigravity:main".into(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("antigravity".into()),
                percent_left: Some(5.0),
                observed_at: Some(stamp(now)),
                resets_at: Some(reset.clone()),
                window_minutes: Some(300),
                ..Default::default()
            },
        );
    })
    .unwrap();
    let before_bytes = fs::read(&gauge_path).unwrap();

    let accounts_low = run(&["accounts"]);
    assert_code(&accounts_low, 0);
    let accounts_low_out = stdout(&accounts_low);
    assert!(
        accounts_low_out.contains("DRAINING"),
        "accounts should report DRAINING:\n{accounts_low_out}"
    );

    let check_low = run(&["check"]);
    assert_code(&check_low, 3);
    let check_low_out = stdout(&check_low);
    assert!(
        check_low_out.contains("ag: DRAINING"),
        "check must agree with accounts and report ag: DRAINING:\n{check_low_out}"
    );
    assert!(
        check_low_out.contains("UNRESOLVED: ChainExhaustedError"),
        "check chain must be unresolved when sole seat is draining:\n{check_low_out}"
    );
    assert_eq!(
        fs::read(&gauge_path).unwrap(),
        before_bytes,
        "check modified gauge-state.json"
    );
    assert_eq!(call_count(&sentinel_calls), 0, "check spawned provider");

    // 2. Write a conflicting builtin antigravity.json claiming 90% left while
    //    gauge-state.json still holds 5% left. Both `accounts` and `check` must
    //    still report DRAINING from the configured provider's stored gauge.
    let ag_file = state_dir.join(mv_engine::usage::ANTIGRAVITY_USAGE_RELATIVE);
    fs::create_dir_all(ag_file.parent().unwrap()).unwrap();
    fs::write(
        &ag_file,
        format!(r#"{{"models":[{{"left_pct":90,"reset_utc":"{reset}"}}]}}"#),
    )
    .unwrap();

    let accounts_conflict = run(&["accounts"]);
    assert_code(&accounts_conflict, 0);
    assert!(
        stdout(&accounts_conflict).contains("DRAINING"),
        "{}",
        stdout(&accounts_conflict)
    );

    let check_conflict = run(&["check"]);
    assert_code(&check_conflict, 3);
    assert!(
        stdout(&check_conflict).contains("ag: DRAINING"),
        "check must ignore builtin antigravity.json for a provider seat:\n{}",
        stdout(&check_conflict)
    );
    assert_eq!(call_count(&sentinel_calls), 0, "check spawned provider");

    // 3. Invert: builtin antigravity.json claims 5% left while gauge-state.json
    //    holds 85% left. Neither `accounts` nor `check` may report DRAINING.
    fs::write(
        &ag_file,
        format!(r#"{{"models":[{{"left_pct":5,"reset_utc":"{reset}"}}]}}"#),
    )
    .unwrap();
    mv_state::gauge::with_locked(&state_dir, |map| {
        map.get_mut("antigravity:main").unwrap().percent_left = Some(85.0);
    })
    .unwrap();

    let accounts_high = run(&["accounts"]);
    assert_code(&accounts_high, 0);
    assert!(
        !stdout(&accounts_high).contains("DRAINING"),
        "{}",
        stdout(&accounts_high)
    );

    let check_high = run(&["check"]);
    assert_code(&check_high, 0);
    assert!(
        !stdout(&check_high).contains("DRAINING"),
        "check must agree with accounts (not DRAINING):\n{}",
        stdout(&check_high)
    );
    assert_eq!(call_count(&sentinel_calls), 0, "check spawned provider");
}

/// `check` and `doctor` report diagnostics for every configured usage provider
/// (`http-json`, `command`, `file`), flag missing `auth_env`, missing `curl`,
/// group-readable `auth_file`, and stored `last_error`, never spawn any
/// provider or `curl`, and never print token values or file contents.
#[test]
fn check_and_doctor_provider_diagnostics_flag_issues_without_printing_secrets() {
    let sandbox = Sandbox::new();
    let state_dir = sandbox.root.join("runtime");

    let env_secret = "CANARY_ENV_SECRET_552198";
    let auth_file_secret = "CANARY_AUTH_FILE_SECRET_847231";
    let file_payload_secret = "CANARY_FILE_PAYLOAD_SECRET_918342";
    let poison_error_secret = "CANARY_POISON_LAST_ERROR_736109";

    let bin_dir = sandbox.root.join("fake-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let curl_calls = sandbox.root.join("curl.calls");
    sentinel(&bin_dir, "curl", &curl_calls);

    let cmd_calls = sandbox.root.join("cmd.calls");
    let cmd_script = sentinel(&sandbox.root, "provider-cmd", &cmd_calls);

    let token_file = sandbox.root.join("auth-token");
    writeln!(
        mv_core::private::open_file(&token_file, false).unwrap(),
        "{auth_file_secret}"
    )
    .unwrap();

    let usage_file = sandbox.root.join("usage.json");
    fs::write(
        &usage_file,
        format!(r#"{{"left":50,"secret":"{file_payload_secret}"}}"#),
    )
    .unwrap();

    let seat_dir = sandbox.root.join("tmp");
    let config = format!(
        "[accounts.http_env]\n\
         kind = \"local\"\n\
         short = \"he\"\n\
         config_dir_var = \"LOCAL_HOME\"\n\
         config_dir = {seat_dir:?}\n\
         pool = \"http:env\"\n\
         [accounts.http_env.usage]\n\
         kind = \"http-json\"\n\
         url = \"https://example.invalid/capacity\"\n\
         auth_env = \"TEST_MV_DIAG_TOKEN\"\n\
         [accounts.http_env.usage.map]\n\
         pct_left = \"/left\"\n\
         scale = \"percent\"\n\n\
         [accounts.http_file]\n\
         kind = \"local\"\n\
         short = \"hf\"\n\
         config_dir_var = \"LOCAL_HOME\"\n\
         config_dir = {seat_dir:?}\n\
         pool = \"http:file\"\n\
         [accounts.http_file.usage]\n\
         kind = \"http-json\"\n\
         url = \"https://example.invalid/capacity\"\n\
         auth_file = {:?}\n\
         [accounts.http_file.usage.map]\n\
         pct_left = \"/left\"\n\
         scale = \"percent\"\n\n\
         [accounts.cmd_seat]\n\
         kind = \"local\"\n\
         short = \"cm\"\n\
         config_dir_var = \"LOCAL_HOME\"\n\
         config_dir = {seat_dir:?}\n\
         pool = \"cmd:seat\"\n\
         [accounts.cmd_seat.usage]\n\
         kind = \"command\"\n\
         argv = [{:?}]\n\
         [accounts.cmd_seat.usage.map]\n\
         pct_left = \"/left\"\n\
         scale = \"percent\"\n\n\
         [accounts.file_seat]\n\
         kind = \"local\"\n\
         short = \"fl\"\n\
         config_dir_var = \"LOCAL_HOME\"\n\
         config_dir = {seat_dir:?}\n\
         pool = \"file:seat\"\n\
         [accounts.file_seat.usage]\n\
         kind = \"file\"\n\
         path = {:?}\n\
         [accounts.file_seat.usage.map]\n\
         pct_left = \"/left\"\n\
         scale = \"percent\"\n\n\
         [projects.sandbox]\n\
         path = {:?}\n",
        token_file.to_str().unwrap(),
        cmd_script.to_str().unwrap(),
        usage_file.to_str().unwrap(),
        sandbox.project.to_str().unwrap(),
    );
    fs::write(sandbox.root.join("config/config.toml"), &config).unwrap();

    mv_state::gauge::with_locked(&state_dir, |map| {
        let mut cmd_entry = mv_state::gauge::GaugeEntry::default();
        cmd_entry
            .extra
            .insert("last_error".into(), serde_json::Value::from("timeout"));
        map.insert("cmd:seat".into(), cmd_entry);

        let mut file_entry = mv_state::gauge::GaugeEntry::default();
        file_entry.extra.insert(
            "last_error".into(),
            serde_json::Value::from(format!("bearer {poison_error_secret}")),
        );
        map.insert("file:seat".into(), file_entry);
    })
    .unwrap();

    let assert_no_secrets = |out: &std::process::Output| {
        let combined = format!("{}\n{}", stdout(out), stderr(out));
        for secret in [
            env_secret,
            auth_file_secret,
            file_payload_secret,
            poison_error_secret,
        ] {
            assert!(
                !combined.contains(secret),
                "diagnostic output leaked secret {secret:?}:\n{combined}"
            );
        }
    };

    let with_curl_path = prepend_path(&bin_dir);
    let no_curl_path = path_without_curl(&sandbox.root);

    // Subcase A: missing `auth_env`, owner-only `auth_file`, `curl` on PATH,
    // stored `last_error = "timeout"` on `cmd_seat`, poisoned `last_error`
    // ignored on `file_seat`. Config itself loads cleanly (no config error).
    for (argv, expected_code) in [(&["check"][..], 0), (&["doctor"][..], 1)] {
        let out = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("PATH", &with_curl_path)
            .env_remove("TEST_MV_DIAG_TOKEN")
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH")
            .args(argv)
            .output()
            .unwrap();
        assert_code(&out, expected_code);
        assert_no_secrets(&out);
        let text = stdout(&out);
        assert!(
            !text.contains("config error:") && !text.contains("config parses:"),
            "Subcase A must exercise the loaded-config path:\n{text}"
        );
        assert!(
            text.contains("http_env (http-json)")
                && text.contains("curl on PATH")
                && text.contains("auth_env TEST_MV_DIAG_TOKEN unset"),
            "{argv:?}:\n{text}"
        );
        assert!(
            text.contains("http_file (http-json)")
                && text.contains("auth_file exists (owner-only)"),
            "{argv:?}:\n{text}"
        );
        assert!(
            text.contains("cmd_seat (command)")
                && text.contains("resolvable")
                && text.contains("last_error=timeout"),
            "{argv:?}:\n{text}"
        );
        assert!(
            text.contains("file_seat (file)")
                && text.contains("path readable")
                && text.contains("last_error=none"),
            "{argv:?}:\n{text}"
        );
    }

    // Subcase B: `auth_env` set to canary secret AND `curl` absent from PATH.
    for (argv, expected_code) in [(&["check"][..], 0), (&["doctor"][..], 1)] {
        let out = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("PATH", &no_curl_path)
            .env("TEST_MV_DIAG_TOKEN", env_secret)
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH")
            .args(argv)
            .output()
            .unwrap();
        assert_code(&out, expected_code);
        assert_no_secrets(&out);
        let text = stdout(&out);
        assert!(
            !text.contains("config error:") && !text.contains("config parses:"),
            "Subcase B must exercise the loaded-config path:\n{text}"
        );
        assert!(
            text.contains("curl missing from PATH")
                && text.contains("auth_env TEST_MV_DIAG_TOKEN set"),
            "{argv:?}:\n{text}"
        );
    }

    // Subcase C: `auth_file` readable by others (`0o640`). Both `check` and
    // `doctor` must flag the permissions without leaking `auth_file` contents.
    let_others_read(&token_file);
    let refusal = if cfg!(windows) {
        "auth_file refused: "
    } else {
        "auth_file not owner-only (mode 0640)"
    };
    for (argv, expected_code) in [(&["check"][..], 3), (&["doctor"][..], 1)] {
        let out = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("PATH", &with_curl_path)
            .env("TEST_MV_DIAG_TOKEN", env_secret)
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH")
            .args(argv)
            .output()
            .unwrap();
        assert_code(&out, expected_code);
        assert_no_secrets(&out);
        let text = stdout(&out);
        assert!(
            text.contains("http_file (http-json)") && text.contains(refusal),
            "{argv:?}:\n{text}"
        );
    }

    // Neither `check` nor `doctor` ever spawned the command provider or `curl`.
    assert_eq!(
        call_count(&cmd_calls),
        0,
        "diagnostics spawned command provider"
    );
    assert_eq!(call_count(&curl_calls), 0, "diagnostics spawned curl");
}

/// Backlog `20261206-b-485d35` (Critic `20261206-critic-f36f6f` F1):
/// two accounts sharing one pool (one with a configured command provider and a
/// stored fresh 5% gauge, one builtin reading 90% from `antigravity.json`) must
/// keep independent per-seat views regardless of account name order: `check`
/// and `accounts` agree, only the provider seat is draining, `check` exits 3
/// when a chain depends on the provider seat (and 0 when only the builtin seat
/// is in chains), the provider sentinel is never created, and
/// `gauge-state.json` stays byte-identical.
#[test]
fn shared_pool_provider_and_builtin_seats_agree_across_check_and_accounts_in_both_orders() {
    let now = OffsetDateTime::now_utc();
    let reset = stamp(now + Duration::hours(2));
    let observed = stamp(now);

    for (provider_name, builtin_name) in [("ag_a", "ag_z"), ("ag_z", "ag_a")] {
        let sandbox = Sandbox::new();
        let state_dir = sandbox.root.join("runtime");
        let sentinel_calls = sandbox.root.join("provider.calls");
        let sentinel_script = sentinel(&sandbox.root, "sentinel-provider", &sentinel_calls);

        let ag_home = sandbox.root.join("ag-home");
        fs::create_dir_all(&ag_home).unwrap();

        let make_config = |chains: &str| {
            format!(
                "dispatch_min_quota_percent = 20\n\n\
                 [accounts.{provider_name}]\n\
                 kind = \"antigravity\"\n\
                 short = \"ap\"\n\
                 config_dir_var = \"ANTIGRAVITY_HOME\"\n\
                 config_dir = {:?}\n\
                 pool = \"antigravity:main\"\n\n\
                 [accounts.{provider_name}.usage]\n\
                 kind = \"command\"\n\
                 argv = [{:?}]\n\
                 min_interval_s = 0\n\n\
                 [accounts.{provider_name}.usage.map]\n\
                 pct_left = \"/left\"\n\
                 scale = \"percent\"\n\n\
                 [accounts.{builtin_name}]\n\
                 kind = \"antigravity\"\n\
                 short = \"ab\"\n\
                 config_dir_var = \"ANTIGRAVITY_HOME\"\n\
                 config_dir = {:?}\n\
                 pool = \"antigravity:main\"\n\n\
                 [projects.sandbox]\n\
                 path = {:?}\n\n\
                 [projects.sandbox.chains]\n\
                 {chains}\n",
                ag_home.to_str().unwrap(),
                sentinel_script.to_str().unwrap(),
                ag_home.to_str().unwrap(),
                sandbox.project.to_str().unwrap(),
            )
        };

        let both_chains = format!("scout = [{provider_name:?}]\nbuilder = [{builtin_name:?}]");
        fs::write(
            sandbox.root.join("config/config.toml"),
            make_config(&both_chains),
        )
        .unwrap();

        mv_state::gauge::with_locked(&state_dir, |map| {
            map.insert(
                "antigravity:main".into(),
                mv_state::gauge::GaugeEntry {
                    vendor: Some("antigravity".into()),
                    percent_left: Some(5.0),
                    observed_at: Some(observed.clone()),
                    resets_at: Some(reset.clone()),
                    window_minutes: Some(300),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        let ag_file = state_dir.join(mv_engine::usage::ANTIGRAVITY_USAGE_RELATIVE);
        fs::create_dir_all(ag_file.parent().unwrap()).unwrap();
        fs::write(
            &ag_file,
            format!(r#"{{"models":[{{"left_pct":90,"reset_utc":"{reset}"}}]}}"#),
        )
        .unwrap();

        let gauge_path = mv_state::gauge::store_path(&state_dir);
        let before_bytes = fs::read(&gauge_path).unwrap();

        let run = |argv: &[&str]| {
            sandbox
                .command(env!("CARGO_BIN_EXE_multiverse"))
                .env_remove("HERDR_PANE_ID")
                .env_remove("HERDR_SOCKET_PATH")
                .env_remove(mv_engine::usage::ANTIGRAVITY_USAGE_PATH_ENV)
                .args(argv)
                .output()
                .unwrap()
        };

        let accounts_out = run(&["accounts"]);
        assert_code(&accounts_out, 0);
        let accounts_text = stdout(&accounts_out);
        let provider_row = accounts_text
            .lines()
            .find(|line| line.split_whitespace().next() == Some(provider_name))
            .unwrap_or_else(|| {
                panic!("missing {provider_name} row in accounts output:\n{accounts_text}")
            });
        let builtin_row = accounts_text
            .lines()
            .find(|line| line.split_whitespace().next() == Some(builtin_name))
            .unwrap_or_else(|| {
                panic!("missing {builtin_name} row in accounts output:\n{accounts_text}")
            });
        assert!(
            provider_row.contains("DRAINING"),
            "accounts must mark provider seat {provider_name} DRAINING (builtin={builtin_name}):\n{accounts_text}"
        );
        assert!(
            !builtin_row.contains("DRAINING") && builtin_row.contains("available"),
            "accounts must keep builtin seat {builtin_name} available (provider={provider_name}):\n{accounts_text}"
        );
        assert!(
            !sentinel_calls.exists(),
            "accounts must never spawn provider sentinel ({provider_name}/{builtin_name})"
        );
        assert_eq!(
            fs::read(&gauge_path).unwrap(),
            before_bytes,
            "accounts modified gauge-state.json ({provider_name}/{builtin_name})"
        );

        let check_out = run(&["check"]);
        assert_code(&check_out, 3);
        let check_text = stdout(&check_out);
        assert!(
            check_text.contains(&format!("{provider_name}: DRAINING")),
            "check must report {provider_name}: DRAINING (builtin={builtin_name}):\n{check_text}"
        );
        assert!(
            !check_text.contains(&format!("{builtin_name}: DRAINING")),
            "check must not report {builtin_name}: DRAINING (provider={provider_name}):\n{check_text}"
        );
        assert!(
            check_text.contains("sandbox/Scout:")
                && check_text.contains("UNRESOLVED: ChainExhaustedError"),
            "check must mark provider-only scout chain unresolved ({provider_name}/{builtin_name}):\n{check_text}"
        );
        assert!(
            !check_text.contains("sandbox/Builder:"),
            "check must keep builtin-only builder chain resolved ({provider_name}/{builtin_name}):\n{check_text}"
        );
        assert!(
            !sentinel_calls.exists(),
            "check must never spawn provider sentinel ({provider_name}/{builtin_name})"
        );
        assert_eq!(
            fs::read(&gauge_path).unwrap(),
            before_bytes,
            "check modified gauge-state.json ({provider_name}/{builtin_name})"
        );

        // When chains depend only on the healthy builtin seat, `check` exits 0
        // in both name orders while still reporting only the provider seat as
        // draining.
        let builtin_only_chain = format!("builder = [{builtin_name:?}]");
        fs::write(
            sandbox.root.join("config/config.toml"),
            make_config(&builtin_only_chain),
        )
        .unwrap();
        let check_healthy = run(&["check"]);
        assert_code(&check_healthy, 0);
        let check_healthy_text = stdout(&check_healthy);
        assert!(
            check_healthy_text.contains(&format!("{provider_name}: DRAINING")),
            "check (builtin-only chain) must still report {provider_name}: DRAINING:\n{check_healthy_text}"
        );
        assert!(
            !check_healthy_text.contains(&format!("{builtin_name}: DRAINING")),
            "check (builtin-only chain) must not report {builtin_name}: DRAINING:\n{check_healthy_text}"
        );
        assert!(
            !sentinel_calls.exists(),
            "check (builtin-only chain) spawned provider sentinel ({provider_name}/{builtin_name})"
        );
        assert_eq!(
            fs::read(&gauge_path).unwrap(),
            before_bytes,
            "check (builtin-only chain) modified gauge-state.json ({provider_name}/{builtin_name})"
        );
    }
}

/// Finding A18: a usage provider that would send its token over plain http to
/// another host is a config error (exit 3) naming the key and the fix. The
/// same provider pointed at this machine loads.
#[test]
fn provider_auth_over_plain_http_exits_3_unless_the_host_is_loopback() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("config/config.toml");
    let base = fs::read_to_string(&path).unwrap();
    let seat_dir = sandbox.root.join("tmp");
    for (url, code) in [
        ("http://example.invalid/capacity", 3),
        ("http://127.0.0.1:1/capacity", 0),
    ] {
        fs::write(
            &path,
            format!(
                "{base}\n\
                 [accounts.http_env]\n\
                 kind = \"local\"\n\
                 short = \"he\"\n\
                 config_dir_var = \"LOCAL_HOME\"\n\
                 config_dir = {seat_dir:?}\n\
                 pool = \"http:env\"\n\
                 [accounts.http_env.usage]\n\
                 kind = \"http-json\"\n\
                 url = \"{url}\"\n\
                 auth_env = \"TEST_MV_DIAG_TOKEN\"\n\
                 [accounts.http_env.usage.map]\n\
                 pct_left = \"/left\"\n\
                 scale = \"percent\"\n"
            ),
        )
        .unwrap();
        let output = sandbox.cli(&["accounts"]);
        assert_code(&output, code);
        if code == 3 {
            let error = stderr(&output);
            assert!(
                error.contains("accounts.http_env.usage: \"auth_env\"")
                    && error.contains("use https://"),
                "{error}"
            );
        }
    }
}
