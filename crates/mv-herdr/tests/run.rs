//! Subprocess contracts against the compiled fake on Unix and Windows.
use mv_herdr::argv::*;
use mv_herdr::envelope::EXIT_OK;
use mv_herdr::error::HerdrError;
use mv_herdr::run::*;
use mv_herdr::{argv, envelope};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(windows)]
use std::thread;
use std::time::{Duration, Instant};

use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Holds the shared lock and restores `HERDR_BIN_PATH` to whatever
/// it was before this guard was created, for as long as the guard
/// is alive.
pub struct HerdrBinPathGuard {
    _lock: MutexGuard<'static, ()>,
    previous: Option<String>,
}

impl HerdrBinPathGuard {
    /// Hold the lock with `HERDR_BIN_PATH` unset, regardless of
    /// whatever the ambient shell (possibly a real Herdr pane) had
    /// set it to.
    pub fn unset() -> Self {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var("HERDR_BIN_PATH").ok();
        std::env::remove_var("HERDR_BIN_PATH");
        Self {
            _lock: lock,
            previous,
        }
    }

    /// Hold the lock with `HERDR_BIN_PATH` set to `value`.
    pub fn set(value: &str) -> Self {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var("HERDR_BIN_PATH").ok();
        std::env::set_var("HERDR_BIN_PATH", value);
        Self {
            _lock: lock,
            previous,
        }
    }
}

impl Drop for HerdrBinPathGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("HERDR_BIN_PATH", value),
            None => std::env::remove_var("HERDR_BIN_PATH"),
        }
    }
}
struct EnvVarGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvVarGuard {
    fn set(entries: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(entries.len());
        for &(key, value) in entries {
            saved.push((key, std::env::var(key).ok()));
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.iter().rev() {
            match previous {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn run_executes_and_parses_json() {
    let command = echo(r#"{"result": {"type": "ok"}}"#);
    let result = run(&command, None).unwrap();
    assert!(result.ok());
    assert_eq!(
        result.payload,
        Some(serde_json::json!({"result": {"type": "ok"}}))
    );
}

#[test]
fn run_reports_a_nonzero_exit_without_raising() {
    let script = fake_response(json!({"code":1}));
    let command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);
    let result = run(&command, None).unwrap();
    assert!(!result.ok());
    assert_eq!(result.message(), "exit 1");
}

#[test]
fn non_json_output_leaves_payload_empty() {
    let result = run(&echo("not json"), None).unwrap();
    assert!(result.ok());
    assert_eq!(result.payload, None);
}

#[test]
fn truncated_json_is_a_protocol_failure_for_run_and_listing() {
    let script = fake_response(json!({"stdout": r#"{"result":{"agents":["#}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = run(&agent_list(), None).unwrap();
    assert!(!result.ok());
    assert_eq!(result.stdout, r#"{"result":{"agents":["#);
    assert!(result.payload.is_none());
    assert!(result.protocol_error.is_some());
    assert_eq!(
        list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap_err(),
        AgentListError::Protocol
    );
    std::fs::remove_file(&script).unwrap();
}

#[test]
fn harmless_stderr_noise_does_not_fail_a_valid_listing() {
    let script = fake_response(
        json!({"stdout":r#"{"result":{"agents":[]}}"#, "stderr":"warning: optional feature unavailable\n"}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap();
    assert!(result.ok());
    assert_eq!(result.returncode, EXIT_OK);
    assert_eq!(result.stderr, "warning: optional feature unavailable\n");
    assert_eq!(
        result.payload.unwrap()["result"]["agents"],
        serde_json::json!([])
    );
    std::fs::remove_file(&script).unwrap();
}

#[test]
fn nonzero_exit_preserves_plain_socket_stderr_and_status() {
    let script = fake_response(json!({"stderr":"  herdr: socket unavailable  \n", "code":2}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = run(&agent_list(), None).unwrap();
    assert!(!result.ok());
    assert_eq!(result.returncode, 2);
    assert_eq!(result.stderr, "  herdr: socket unavailable  \n");
    assert_eq!(result.message(), "herdr: socket unavailable");
    assert!(result.protocol_error.is_none());
    std::fs::remove_file(&script).unwrap();
}

#[test]
fn detailed_listing_keeps_the_last_socket_diagnostic() {
    let dir = fake_herdr_dir().join(format!("diagnostic-{}", unique_suffix()));
    std::fs::create_dir(&dir).unwrap();
    let script = fake_herdr_counting(
        &dir,
        json!({"stderr":"first failure\n", "code":1}),
        json!({"stderr":"herdr: socket unavailable\n", "code":2}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let failure = list_agents_detailed().unwrap_err();
    assert_eq!(failure.kind, AgentListError::NonZeroExit);
    assert_eq!(failure.detail.as_deref(), Some("herdr: socket unavailable"));
    assert_eq!(
        failure.to_string(),
        "non-zero exit: herdr: socket unavailable"
    );
    assert_eq!(counted_calls(&dir), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn listing_output_cap_is_a_protocol_error() {
    let (script, data) = fake_herdr_printing(&"x".repeat(MAX_OUTPUT_BYTES + 1));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    assert_eq!(
        list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap_err(),
        AgentListError::Protocol
    );
    std::fs::remove_file(&script).unwrap();
    std::fs::remove_file(data).unwrap();
}

#[test]
fn pane_reads_keep_only_the_newest_bounded_buffer() {
    let text = "old\n".repeat(100) + "newest\n" + &"x".repeat(MAX_PANE_READ_BYTES + 100);
    let (script, data) = fake_herdr_printing(&text);
    let command = HerdrCommand::new(vec![
        script.to_string_lossy().into_owned(),
        "agent".to_string(),
        "read".to_string(),
        "agent".to_string(),
    ]);

    let result = run(&command, None).unwrap();
    std::fs::remove_file(&script).ok();
    std::fs::remove_file(&data).ok();

    assert!(result.stdout.len() <= MAX_PANE_READ_BYTES);
    assert!(result.stdout.ends_with(&"x".repeat(100)));
}

/// Card `20261103-b-57c876`: unlike a pane/agent read, a JSON
/// listing's stdout must not be silently tailed — a huge or hostile
/// reply is refused outright rather than parsed from a truncated,
/// invalid JSON tail.
#[test]
fn a_huge_json_listing_is_refused_rather_than_silently_truncated() {
    let huge = "x".repeat(MAX_OUTPUT_BYTES + 100);
    let (script, data) = fake_herdr_printing(&huge);
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let error = run(&agent_list(), None).unwrap_err();
    std::fs::remove_file(&script).ok();
    std::fs::remove_file(&data).ok();

    match error {
        HerdrError::OutputTooLarge { limit_bytes, .. } => {
            assert_eq!(limit_bytes, MAX_OUTPUT_BYTES);
        }
        other => panic!("expected OutputTooLarge, got {other:?}"),
    }
}

/// Same cap, applied to stderr regardless of what command ran.
#[test]
fn huge_stderr_is_refused_rather_than_silently_truncated() {
    let huge = "x".repeat(MAX_OUTPUT_BYTES + 100);
    let (script, data) = fake_herdr_printing(&huge);
    script.configure(json!({"stderr": std::fs::read_to_string(&data).unwrap(), "code":0}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let error = run(&agent_list(), None).unwrap_err();
    std::fs::remove_file(&script).ok();
    std::fs::remove_file(&data).ok();

    match error {
        HerdrError::OutputTooLarge { limit_bytes, .. } => {
            assert_eq!(limit_bytes, MAX_OUTPUT_BYTES);
        }
        other => panic!("expected OutputTooLarge, got {other:?}"),
    }
}

#[test]
fn herdr_exit_zero_without_result_is_an_error() {
    let script = fake_response(json!({"stdout":"{}"}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = run(&agent_list(), None).unwrap();
    std::fs::remove_file(&script).ok();

    assert!(!result.ok());
    assert!(result.message().contains("without a 'result' field"));
}

#[test]
fn creation_commands_reject_malformed_envelopes() {
    for reply in ["not json", "{}", r#"{"result": null}"#, r#"{"result": []}"#] {
        let (script, data) = fake_herdr_printing(reply);
        let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

        let result = run(&agent_list(), None).unwrap();
        std::fs::remove_file(&script).ok();
        std::fs::remove_file(&data).ok();

        assert!(!result.ok(), "reply {reply:?} should not be ok");
        assert!(result.protocol_error.is_some());
    }
}

#[test]
fn pane_layout_and_pane_resize_reject_malformed_envelopes() {
    for reply in ["not json", "{}", r#"{"result": null}"#, r#"{"result": []}"#] {
        let (script, data) = fake_herdr_printing(reply);
        let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

        let layout = run(&pane_layout("w1:p1"), None).unwrap();
        let resize = run(&pane_resize("w1:p1", "down", 0.1), None).unwrap();
        std::fs::remove_file(&script).ok();
        std::fs::remove_file(&data).ok();

        assert!(!layout.ok(), "pane_layout reply {reply:?} should not be ok");
        assert!(layout.protocol_error.is_some());
        assert!(!resize.ok(), "pane_resize reply {reply:?} should not be ok");
        assert!(resize.protocol_error.is_some());
    }
}

// Synthetic reply fixture matching the nested-rect envelope `mv-engine`
// parses — not a captured live Herdr transcript.
#[test]
fn pane_layout_synthetic_envelope_parses_the_nested_rect() {
    let script = fake_response(
        json!({"stdout": r#"{"result":{"layout":{"panes":[{"pane_id":"w1:p1","rect":{"x":0.0,"y":0.0,"width":160.0,"height":48.0}}]}}}"#}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let result = run(&pane_layout("w1:p1"), None).unwrap();
    std::fs::remove_file(&script).ok();
    assert!(result.ok());
    assert!(result.protocol_error.is_none());
    assert_eq!(
        result.payload.as_ref().unwrap()["result"]["layout"]["panes"][0]["rect"]["height"],
        48.0
    );
}

// Synthetic reply fixture matching the resize envelope `mv-engine`
// parses — not a captured live Herdr transcript.
#[test]
fn pane_resize_synthetic_envelope_parses_changed_and_layout() {
    let script = fake_response(
        json!({"stdout": r#"{"result":{"resize":{"changed":true,"layout":{"panes":[{"pane_id":"w1:p1","rect":{"x":0.0,"y":0.0,"width":160.0,"height":24.0}}]}}}}"#}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let result = run(&pane_resize("w1:p1", "down", -0.1), None).unwrap();
    std::fs::remove_file(&script).ok();
    assert!(result.ok());
    assert_eq!(
        result.payload.as_ref().unwrap()["result"]["resize"]["changed"],
        true
    );
}

#[test]
fn every_argv_builder_classifies_a_non_json_zero_exit_by_expects_json() {
    let script = fake_response(json!({"stdout":"not json"}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let builders = [
        pane_split("/repo", &[], None, true, None, false),
        workspace_create("x", "/tmp", &[], false),
        pane_list(None),
        pane_get("w1:p1"),
        pane_rename("w1:p1", "label"),
        pane_layout("w1:p1"),
        pane_resize("w1:p1", "right", 0.1),
        workspace_close("w1"),
        workspace_list(),
        tab_list(None),
        tab_create("w1", "/tmp", "dashboard", &[], false),
        plugin_pane_open("multiverse", "dashboard", Some("w1"), false),
        agent_start("x", "claude", "w1:p2", None, &[]),
        agent_prompt("x", "go", false, None),
        agent_send_keys("x", &["Enter"]),
        agent_rename("t", "n"),
        agent_get("x"),
        agent_list(),
        agent_wait("x", &["idle"], Some(1000)),
        agent_read("x", None, None),
        pane_run("p1", "script"),
        pane_read("p1", None, None),
        pane_close("p1"),
    ];
    assert_eq!(builders.len(), 23);
    for command in builders {
        let result = run(&command, None).unwrap();
        let name = command.argv[1..].join(" ");
        if command.expects_json {
            assert!(
                !result.ok() && result.protocol_error.is_some(),
                "{name} expects JSON so a non-JSON zero-exit must be a protocol error"
            );
        } else {
            assert!(
                result.ok() && result.protocol_error.is_none(),
                "{name} prints text so a non-JSON zero-exit must stay ok"
            );
        }
    }
    std::fs::remove_file(&script).ok();
}

/// `mv-state::worktrees::agent_list_snapshot` builds its command through
/// `argv::agent_list()` (so `is_herdr` is set at construction) and then
/// overrides `argv[0]` to a caller-pinned binary that need not match
/// `HERDR_BIN_PATH` (`HerdrLaneObserver::with_herdr_binary`). Before
/// this fix, `run()` re-derived `is_herdr` by comparing `argv[0]`
/// against the *current* `herdr_binary()`, so that mismatch silently
/// read as `is_herdr == false` — losing both the bounded default
/// timeout and (exercised here, since it needs no real wait) the
/// Herdr-envelope classification below. Reverting to that
/// re-derivation makes this assertion fail deterministically, with no
/// risk of hanging: nothing here blocks on a subprocess timeout.
#[test]
fn run_still_treats_an_overridden_argv0_as_a_herdr_call() {
    let script = fake_response(json!({"stdout":"not json"}));
    let _guard = HerdrBinPathGuard::set("/some/other/herdr-pin-that-does-not-match");
    let mut command = agent_list();
    command.argv[0] = script.to_string_lossy().into_owned();

    let result = run(&command, None).unwrap();
    std::fs::remove_file(&script).ok();

    assert!(!result.ok());
    assert!(result.protocol_error.is_some());
}

#[test]
fn plain_text_herdr_replies_stay_ok_for_commands_that_print_text() {
    let script = fake_response(json!({"stdout":"ok\n"}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    assert!(run(&pane_run("w1:p1", "unset FOO"), None).unwrap().ok());
    assert!(run(&agent_read("mv-fix-cl", None, None), None)
        .unwrap()
        .ok());

    let listing = run(&agent_list(), None).unwrap();
    std::fs::remove_file(&script).ok();
    assert!(!listing.ok());
    assert!(listing.message().contains("non-JSON"));
}

#[test]
fn a_successful_result_has_no_error_code() {
    let result = run(&echo("{}"), None).unwrap();
    assert_eq!(result.error_code(), None);
}

#[test]
fn run_feeds_command_stdin_to_the_real_subprocess() {
    let script = fake_response(json!({"mode":"stdin"}));
    let mut command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);
    command.stdin = Some("hello from stdin\n".to_string());
    let result = run(&command, None).unwrap();
    assert!(result.ok());
    assert_eq!(result.stdout, "hello from stdin\n");
}

#[test]
fn run_with_no_stdin_set_does_not_hang_or_send_anything() {
    let script = fake_response(json!({"mode":"stdin"}));
    let command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);
    let result = run(&command, Some(Duration::from_secs(10))).unwrap();
    assert!(result.ok());
    assert_eq!(result.stdout, "");
}

#[test]
fn run_errors_when_the_binary_is_missing() {
    let command = HerdrCommand::new(vec!["/no/such/binary-xyz".to_string()]);
    let error = run(&command, None).unwrap_err();
    assert!(matches!(error, HerdrError::MissingBinary { .. }));
    assert!(error.to_string().contains("/no/such/binary-xyz"));
}

/// EAGAIN (`WouldBlock`) twice, then a real spawn succeeds: the
/// transient error must retry exactly like the `ExecutableFileBusy`
/// case already did, not fail on the first attempt.
#[test]
fn spawn_with_retry_succeeds_after_transient_eagain_clears() {
    let mut calls = 0u32;
    let mut child = spawn_with_retry(
        || {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            } else {
                Command::new(env!("CARGO_BIN_EXE_fake-herdr"))
                    .args(["--runner-echo", "ok"])
                    .spawn()
            }
        },
        env!("CARGO_BIN_EXE_fake-herdr"),
    )
    .unwrap();
    assert_eq!(calls, 3);
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_slow_binary_times_out_with_a_typed_error() {
    let script = fake_response(json!({"sleep_ms":1000}));
    let command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);

    let error = run(&command, Some(Duration::from_millis(10))).unwrap_err();
    std::fs::remove_file(&script).ok();

    match error {
        HerdrError::Timeout { timeout_secs, .. } => {
            assert!((timeout_secs - 0.01).abs() < 1e-9);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
}

/// Finding A10: `herdr` answers and exits, but something it started
/// still holds its stdout. The answer is returned at the timeout; joining
/// the reader would wait out the leftover's 60 seconds.
#[test]
fn a_leftover_child_holding_the_pipe_cannot_outlast_the_timeout() {
    let script = fake_response(json!({"mode":"leftover"}));
    let command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);
    let started = Instant::now();
    let result = run(&command, Some(Duration::from_secs(5)));
    std::fs::remove_file(&script).ok();
    assert!(started.elapsed() < Duration::from_secs(50));
    let result = result.unwrap();
    assert!(result.ok());
    assert_eq!(result.stdout, "answered\n");
}

#[test]
fn extra_json_fields_on_a_zero_exit_listing_are_not_a_protocol_error() {
    let script = fake_response(
        json!({"stdout": r#"{"id":"cli:agent:list","extra":true,"result":{"type":"agent_list","agents":[]}}"#}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let result = run(&agent_list(), None).unwrap();
    std::fs::remove_file(&script).ok();
    assert!(result.ok());
    assert!(result.protocol_error.is_none());
    assert_eq!(
        result
            .payload
            .as_ref()
            .and_then(|payload| payload.get("extra")),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn a_nonzero_exit_with_json_on_stdout_is_captured_not_raised() {
    let (script, data) =
        fake_herdr_printing(r#"{"error":{"code":"timeout","message":"wait expired"}}"#);
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    // The fixture prints JSON and exits 1.
    script.configure(json!({"stdout": std::fs::read_to_string(&data).unwrap(), "code":1}));

    let result = run(&agent_list(), None).unwrap();
    std::fs::remove_file(&script).ok();
    std::fs::remove_file(&data).ok();

    assert!(!result.ok());
    assert_eq!(result.returncode, 1);
    assert!(result.protocol_error.is_none());
    assert_eq!(result.error_code(), Some(envelope::HerdrErrorCode::Timeout));
}

#[test]
fn missing_pane_error_envelope_is_a_failed_result_not_a_panic() {
    let (script, data) = fake_herdr_printing(
        r#"{"error":{"code":"fake_herdr_error","message":"pane not found: w9:p9"}}"#,
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    script.configure(json!({"stderr": std::fs::read_to_string(&data).unwrap(), "code":1}));

    let command = argv::pane_get("w9:p9");
    let result = run(&command, None).unwrap();
    std::fs::remove_file(&script).ok();
    std::fs::remove_file(&data).ok();

    assert!(!result.ok());
    assert!(result.message().contains("pane not found"));
    assert!(result.error_code().is_none());
}

/// Backlog `20261205-b-ea3454`: Herdr queries run through `run()` must
/// inherit a caller's `HERDR_SOCKET_PATH` while still stripping pane,
/// tab, workspace, and environment identity variables.
#[test]
fn run_passes_herdr_socket_path_while_stripping_identity_vars() {
    let script = fake_response(json!({"mode":"env"}));
    let _bin_guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let custom_socket = "/tmp/mv-test-custom-herdr.sock";
    let _env_guard = EnvVarGuard::set(&[
        ("HERDR_SOCKET_PATH", Some(custom_socket)),
        ("HERDR_PANE_ID", Some("w1:p9")),
        ("HERDR_TAB_ID", Some("t1")),
        ("HERDR_WORKSPACE_ID", Some("w1")),
        ("HERDR_ENV", Some("1")),
    ]);

    let herdr_result = run(&agent_list(), None).unwrap();
    let non_herdr_result = run(
        &HerdrCommand::new(vec![script.to_string_lossy().into_owned()]),
        None,
    )
    .unwrap();

    std::env::remove_var("HERDR_SOCKET_PATH");
    let unset_result = run(&agent_list(), None).unwrap();

    std::fs::remove_file(&script).ok();

    assert!(herdr_result.ok(), "{herdr_result:?}");
    let result_obj = &herdr_result.payload.as_ref().unwrap()["result"];
    assert_eq!(result_obj["socket"], custom_socket);
    assert_eq!(result_obj["pane"], "");
    assert_eq!(result_obj["tab"], "");
    assert_eq!(result_obj["workspace"], "");
    assert_eq!(result_obj["env"], "");
    assert_eq!(result_obj["bin"], "");

    assert!(non_herdr_result.ok(), "{non_herdr_result:?}");
    assert_eq!(
        non_herdr_result.payload.as_ref().unwrap()["result"]["socket"],
        ""
    );

    assert!(unset_result.ok(), "{unset_result:?}");
    assert_eq!(
        unset_result.payload.as_ref().unwrap()["result"]["socket"],
        ""
    );
}

/// Fails if a plugin command's Herdr call loses a variable that names the
/// session or the workspace the user is in.
#[test]
fn a_call_with_the_caller_environment_keeps_every_herdr_variable() {
    let script = fake_response(json!({"mode":"env"}));
    let binary = script.to_string_lossy().into_owned();
    let _bin_guard = HerdrBinPathGuard::set(&binary);
    let _env_guard = EnvVarGuard::set(&[
        ("HERDR_SOCKET_PATH", Some("test-socket")),
        ("HERDR_PANE_ID", Some("w1:p9")),
        ("HERDR_TAB_ID", Some("t1")),
        ("HERDR_WORKSPACE_ID", Some("w1")),
        ("HERDR_ENV", Some("1")),
        ("HERDR_PLUGIN_STATE_DIR", Some("state")),
    ]);
    let result = run_with_caller_environment(&pane_list(None), None).unwrap();
    assert!(result.ok(), "{result:?}");
    assert_eq!(
        result.payload.unwrap()["result"],
        json!({"socket":"test-socket","pane":"w1:p9","tab":"t1","workspace":"w1","env":"1","bin":binary,"plugin":"state"})
    );
}

/// Fails if the call loses the time limit of every other captured call.
#[test]
fn a_call_with_the_caller_environment_still_times_out() {
    let script = fake_response(json!({"sleep_ms":1000}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let error = run_with_caller_environment(&pane_list(None), Some(Duration::from_millis(10)));
    assert!(matches!(error, Err(HerdrError::Timeout { .. })));
}

#[test]
fn hand_over_returns_the_exit_code_of_herdr() {
    for code in [0, 7] {
        let script = fake_response(json!({"code":code}));
        let command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);
        assert_eq!(hand_over(&command).unwrap().code(), Some(code));
    }
    let missing = fake_herdr_dir().join("no-such-herdr");
    let error = hand_over(&HerdrCommand::new(vec![missing
        .to_string_lossy()
        .into_owned()]));
    assert!(matches!(error, Err(HerdrError::MissingBinary { .. })));
}

/// Card `20261209-b-648fa2`: a single transient non-zero exit is retried
/// once; the second attempt's roster is what the caller sees.
#[test]
fn list_agents_retries_once_after_a_nonzero_exit_and_returns_the_roster() {
    let dir = fake_herdr_dir().join(format!(
        "mv-herdr-list-retry-ok-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = fake_herdr_counting(
        &dir,
        json!({"code":1}),
        json!({"stdout": r#"{"result":{"agents":[{"name":"lane-1-se"}]}}"#}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap();
    let calls = counted_calls(&dir);
    std::fs::remove_dir_all(&dir).ok();

    assert!(result.ok());
    assert_eq!(
        result.payload.as_ref().unwrap()["result"]["agents"][0]["name"],
        "lane-1-se"
    );
    assert_eq!(calls, 2);
}

#[test]
fn list_agents_two_nonzero_exits_name_the_last_kind() {
    let dir = fake_herdr_dir().join(format!(
        "mv-herdr-list-retry-fail-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = fake_herdr_counting(&dir, json!({"code":1}), json!({"code":1}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let error = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap_err();
    let calls = counted_calls(&dir);
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(error, AgentListError::NonZeroExit);
    assert_eq!(error.to_string(), "non-zero exit");
    assert_eq!(calls, 2);
}

#[test]
fn list_agents_missing_agents_array_on_both_attempts_is_missing_agents() {
    let dir = fake_herdr_dir().join(format!(
        "mv-herdr-list-missing-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = fake_herdr_counting(
        &dir,
        json!({"stdout": r#"{"result":{}}"#}),
        json!({"stdout": r#"{"result":{}}"#}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let error = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap_err();
    let calls = counted_calls(&dir);
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(error, AgentListError::MissingAgents);
    assert_eq!(error.to_string(), "missing agents array");
    assert_eq!(calls, 2);
}

#[test]
fn list_agents_empty_agents_array_is_a_real_roster_not_a_failure() {
    let script = fake_response(json!({"stdout": r#"{"result":{"agents":[]}}"#}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap();
    std::fs::remove_file(&script).ok();

    assert!(result.ok());
    assert_eq!(
        result.payload.as_ref().unwrap()["result"]["agents"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn list_agents_protocol_error_kind_is_named() {
    let script = fake_response(json!({"stdout":"not json"}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let error = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap_err();
    std::fs::remove_file(&script).ok();

    assert_eq!(error, AgentListError::Protocol);
    assert_eq!(error.to_string(), "protocol error");
}

#[test]
fn list_agents_spawn_error_kind_is_named() {
    let _guard = HerdrBinPathGuard::set("/nonexistent/mv-herdr-list-agents-missing");

    let error = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap_err();
    assert_eq!(error, AgentListError::Spawn);
    assert_eq!(error.to_string(), "spawn error");
}

/// Short timeout override: a hung listing is classified as timeout
/// without waiting out the production 10s bound.
#[test]
fn list_agents_timeout_kind_uses_the_override() {
    let script = fake_response(json!({"sleep_ms":2000}));
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());
    let timeout = Duration::from_millis(50);

    let error = list_agents_with(timeout, list_agents_backoff()).unwrap_err();
    std::fs::remove_file(&script).ok();

    match error {
        AgentListError::Timeout { timeout_secs } => {
            assert!((timeout_secs - timeout.as_secs_f64()).abs() < 1e-9);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
    assert!(error.to_string().starts_with("timeout after "), "{}", error);
    assert!(error.to_string().ends_with('s'), "{}", error);
}

#[test]
fn list_agents_success_on_the_first_attempt_does_not_retry() {
    let dir = fake_herdr_dir().join(format!(
        "mv-herdr-list-once-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = fake_herdr_counting(
        &dir,
        json!({"stdout": r#"{"result":{"agents":[]}}"#}),
        json!({"code":1}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let result = list_agents_with(Duration::from_secs(2), list_agents_backoff()).unwrap();
    let calls = counted_calls(&dir);
    std::fs::remove_dir_all(&dir).ok();

    assert!(result.ok());
    assert_eq!(calls, 1);
}

/// Admission's fresh listing must not retry: a failed first attempt
/// is the answer, even when a second attempt would return a roster.
#[test]
fn list_agents_fresh_does_not_retry_a_nonzero_exit() {
    let dir = fake_herdr_dir().join(format!(
        "mv-herdr-list-fresh-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = fake_herdr_counting(
        &dir,
        json!({"code":1}),
        json!({"stdout": r#"{"result":{"agents":[]}}"#}),
    );
    let _guard = HerdrBinPathGuard::set(&script.to_string_lossy());

    let error = list_agents_fresh().unwrap_err();
    let calls = counted_calls(&dir);
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(error, AgentListError::NonZeroExit);
    assert_eq!(calls, 1);
}

fn unique_suffix() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        << 32)
        | u128::from(NEXT.fetch_add(1, Ordering::Relaxed))
}

fn fake_herdr_dir() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join("target/fake-herdr/mv-herdr");
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Owns only the folder this fixture created. No test needs a shell or a
/// writable executable, and a panic still removes the response data.
struct Fake {
    path: PathBuf,
    folder: PathBuf,
}

impl Fake {
    fn in_folder(folder: PathBuf, response: serde_json::Value) -> Self {
        let path = folder.join(format!("runner{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(env!("CARGO_BIN_EXE_fake-herdr"), &path).unwrap();
        let fake = Self { path, folder };
        fake.configure(response);
        fake
    }

    fn configure(&self, response: serde_json::Value) {
        std::fs::write(
            self.path.with_extension("runner.json"),
            response.to_string(),
        )
        .unwrap();
    }
}

impl std::ops::Deref for Fake {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Fake {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        // This is the exact folder this fixture made, never a caller's root.
        // Windows keeps the file of a killed program for a moment after its end.
        // A child that is still alive keeps it past the limit and fails here.
        let give_up = Instant::now() + Duration::from_secs(10);
        while self.folder.exists() {
            match std::fs::remove_dir_all(&self.folder) {
                Err(error)
                    if cfg!(windows)
                        && error.kind() == std::io::ErrorKind::PermissionDenied
                        && Instant::now() < give_up =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => result.unwrap(),
            }
        }
    }
}

fn fake_response(response: serde_json::Value) -> Fake {
    let folder =
        fake_herdr_dir().join(format!("runner-{}-{}", std::process::id(), unique_suffix()));
    std::fs::create_dir(&folder).unwrap();
    Fake::in_folder(folder, response)
}

fn fake_herdr_printing(content: &str) -> (Fake, PathBuf) {
    let fake = fake_response(json!({"stdout":content}));
    let data = fake.folder.join("stdout.txt");
    std::fs::write(&data, content).unwrap();
    (fake, data)
}

fn echo(text: &str) -> HerdrCommand {
    HerdrCommand::new(vec![
        env!("CARGO_BIN_EXE_fake-herdr").into(),
        "--runner-echo".into(),
        text.into(),
    ])
}

fn list_agents_backoff() -> Duration {
    Duration::from_millis(5)
}

fn fake_herdr_counting(dir: &Path, first: serde_json::Value, later: serde_json::Value) -> Fake {
    Fake::in_folder(
        dir.to_owned(),
        json!({"first":first,"later":later,"count":dir.join("count")}),
    )
}

fn counted_calls(dir: &Path) -> u32 {
    std::fs::read_to_string(dir.join("count"))
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0)
}

/// Fails on any byte/argument change, including shell expansion of % or ^.
#[test]
fn arguments_arrive_unchanged_in_the_child() {
    let fake = fake_response(json!({"mode":"args"}));
    let values = [
        "",
        "two words",
        "say \"hi\"",
        "\\",
        "two words\\",
        "\\\"",
        "%PATH%",
        "a^b",
        "a\nb",
        "café 日本語 🦀",
    ];
    let mut argv = vec![fake.to_string_lossy().into_owned()];
    argv.extend(values.iter().map(|value| (*value).to_owned()));
    let result = run(&HerdrCommand::new(argv), Some(Duration::from_secs(10))).unwrap();
    assert!(result.ok());
    assert_eq!(result.payload.unwrap()["result"]["args"], json!(values));
}

/// Windows socket EOF/reset observes a live grandchild's end without pid reuse
/// or permissions that an administrator runner could accidentally bypass.
#[test]
#[cfg(windows)]
fn a_windows_timeout_ends_a_grandchild_that_provably_ran() {
    use std::io::Read;
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let fake =
        fake_response(json!({"mode":"tree", "address":listener.local_addr().unwrap().to_string()}));
    let command = HerdrCommand::new(vec![fake.to_string_lossy().into_owned()]);
    let running = thread::spawn(move || run(&command, Some(Duration::from_secs(10))));
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut observed = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10))
            }
            other => panic!("grandchild did not connect before timeout: {other:?}"),
        }
    };
    observed
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut ready = [0];
    observed.read_exact(&mut ready).unwrap();
    assert_eq!(
        ready, *b"R",
        "grandchild must have run before its death can be tested"
    );
    assert!(matches!(
        running.join().unwrap(),
        Err(HerdrError::Timeout { .. })
    ));
    match observed.read(&mut ready) {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("timeout left a grandchild holding its socket: {other:?}"),
    }
}

/// Every spelling points at an executable fake that would write a trace.
/// Fails if the guard allows launch; no real Herdr is needed even on failure.
#[test]
fn guarded_herdr_spellings_never_start_the_fake() {
    let _lock = HerdrBinPathGuard::unset();
    let _forbid = EnvVarGuard::set(&[("MV_TEST_FORBID_REAL_HERDR", Some("1"))]);
    #[cfg(unix)]
    let names = ["herdr"];
    #[cfg(windows)]
    let names = ["herdr", "herdr.exe", "Herdr", "HERDR.EXE"];
    for name in names {
        let fake = fake_response(json!({}));
        let path = fake.folder.join(name);
        // Bare Windows names acquire .exe at lookup, even when the caller
        // omits it; path tests include both exact and extension-added forms.
        #[cfg(windows)]
        let image = if path.extension().is_none() {
            path.with_extension("exe")
        } else {
            path.clone()
        };
        #[cfg(unix)]
        let image = path.clone();
        std::fs::copy(env!("CARGO_BIN_EXE_fake-herdr"), &image).unwrap();
        let trace = fake.folder.join("started");
        std::fs::write(
            image.with_extension("runner.json"),
            json!({"trace":trace}).to_string(),
        )
        .unwrap();
        let folder = fake.folder.to_string_lossy().into_owned();
        let _path = EnvVarGuard::set(&[("PATH", Some(&folder))]);
        let spellings = vec![name.to_owned()];
        #[cfg(windows)]
        let spellings = {
            let mut spellings = spellings;
            spellings.extend([
                path.to_string_lossy().into_owned(),
                image.to_string_lossy().replace('\\', "/"),
                format!("{} .", image.display()),
            ]);
            spellings
        };
        for spelling in spellings {
            let command = HerdrCommand::new(vec![spelling.to_owned()]);
            let limit = Some(Duration::from_secs(2));
            for error in [
                run(&command, limit).unwrap_err(),
                run_with_caller_environment(&command, limit).unwrap_err(),
                hand_over(&command).unwrap_err(),
            ] {
                assert!(
                    matches!(error, HerdrError::RealHerdrForbidden { .. }),
                    "{spelling}: {error:?}"
                );
            }
            assert!(!trace.exists(), "guard started {spelling}");
        }
    }
}

/// The contract applies only to screens. Protocol JSON and diagnostic bytes
/// retain their original spelling, and standalone CR stays a cursor control.
#[test]
fn screen_line_endings_are_normalized_at_the_read_boundary_only() {
    let fake = fake_response(json!({"stdout":"one\r\ntwo\rthree\r\n", "stderr":"note\r\n"}));
    let binary = fake.to_string_lossy().into_owned();
    for command in ["pane", "agent"] {
        let result = run(
            &HerdrCommand::new(vec![binary.clone(), command.into(), "read".into()]),
            None,
        )
        .unwrap();
        let expected = if cfg!(windows) {
            "one\ntwo\rthree\n"
        } else {
            "one\r\ntwo\rthree\r\n"
        };
        assert_eq!(result.stdout, expected);
        assert_eq!(result.stderr, "note\r\n");
    }
    fake.configure(json!({"stdout":"{\r\n\"result\":{}\r\n}\r\n", "stderr":"note\r\n"}));
    let result = run(&HerdrCommand::new(vec![binary]), None).unwrap();
    assert_eq!(result.stdout, "{\r\n\"result\":{}\r\n}\r\n");
    assert_eq!(result.payload.unwrap(), json!({"result":{}}));
}

#[cfg(windows)]
mod windows {
    use super::*;

    /// Regressions in quoting expansion, UTF-16 counting or NUL accounting
    /// must refuse without reaching the first instruction of the fake.
    #[test]
    fn oversized_commands_name_the_limit_and_leave_no_trace() {
        let fake = fake_response(json!({}));
        let trace = fake.folder.join("started");
        // Exercise the last legal UTF-16 unit through CreateProcessW too.
        let binary = fake.to_string_lossy().into_owned();
        let last_legal = "a".repeat(32_767 - binary.encode_utf16().count() - 4);
        fake.configure(json!({"mode":"args"}));
        let result = run(
            &HerdrCommand::new(vec![binary, last_legal.to_owned()]),
            Some(Duration::from_secs(10)),
        )
        .unwrap();
        assert!(result.ok());
        assert_eq!(result.payload.unwrap()["result"]["args"][0], last_legal);
        fake.configure(json!({"trace":trace,"mode":"args"}));
        let _guard = HerdrBinPathGuard::set(&fake.to_string_lossy());
        let long = "🦀".repeat(17_000);
        let quotes = "\"".repeat(17_000);
        let script = "echo test\n".repeat(4_000);
        let commands = [
            agent_prompt("test", &long, false, None),
            workspace_create(&long, ".", &[], false),
            workspace_rename("w1", &long),
            pane_rename("p1", &long),
            tab_create("w1", ".", &long, &[], false),
            agent_start(&long, "codex", "p1", None, &[]),
            agent_rename("test", &long),
            pane_run("p1", &script),
            agent_prompt("test", &quotes, false, None),
            agent_start("test", "codex", "p1", None, &[long]),
        ];
        for command in commands {
            let error = run(&command, Some(Duration::from_secs(2))).unwrap_err();
            assert!(error.to_string().contains("32,767"), "{error}");
            assert!(!trace.exists(), "oversized command started a child");
        }
    }

    /// The real child must see a case-insensitive socket exception and no
    /// identity/plugin overrides, whatever spelling Windows stored.
    #[test]
    fn environment_name_case_is_respected_end_to_end() {
        let fake = fake_response(json!({"mode":"env"}));
        let _guard = HerdrBinPathGuard::set(&fake.to_string_lossy());
        let _env = EnvVarGuard::set(&[
            ("herdr_socket_path", Some("test-socket")),
            ("Herdr_Pane_Id", Some("pane")),
            ("herdr_tab_id", Some("tab")),
            ("HERDR_workspace_id", Some("workspace")),
            ("herdr_env", Some("1")),
            ("herdr_plugin_state_dir", Some("state")),
        ]);
        let result = run(&agent_list(), None).unwrap();
        assert_eq!(
            result.payload.unwrap()["result"],
            json!({"socket":"test-socket","pane":"","tab":"","workspace":"","env":"","bin":"","plugin":""})
        );
        let result = run(
            &HerdrCommand::new(vec![fake.to_string_lossy().into_owned()]),
            None,
        )
        .unwrap();
        assert_eq!(result.payload.unwrap()["result"]["socket"], "");
    }

    /// A private probe process isolates cwd/PATH changes from parallel tests.
    /// The .exe on PATH must win over the one in cwd, and missing names must
    /// never run cwd content, even when PATH explicitly includes '.'.
    #[test]
    fn path_lookup_and_batch_refusal_have_distinct_diagnostics() {
        let path_fake = fake_response(json!({"stdout":"from PATH"}));
        let cwd_fake = fake_response(json!({"stdout":"from cwd"}));
        for (fake, stdout) in [(&path_fake, "from PATH"), (&cwd_fake, "from cwd")] {
            let image = fake.folder.join("herdr.exe");
            std::fs::copy(env!("CARGO_BIN_EXE_fake-herdr"), &image).unwrap();
            std::fs::write(
                image.with_extension("runner.json"),
                json!({"stdout":stdout}).to_string(),
            )
            .unwrap();
        }
        let probe = fake_response(json!({"mode":"probe","cwd":cwd_fake.folder,
            "path":path_fake.folder,"argv":["herdr"],"allow_herdr":true}));
        let result = run(
            &HerdrCommand::new(vec![probe.to_string_lossy().into_owned()]),
            None,
        )
        .unwrap();
        assert_eq!(result.payload.unwrap()["result"]["stdout"], "from PATH");
        let unique = format!("mv-herdr-cwd-only-{}", unique_suffix());
        let image = cwd_fake.folder.join(format!("{unique}.exe"));
        let trace = cwd_fake.folder.join("started");
        std::fs::copy(env!("CARGO_BIN_EXE_fake-herdr"), &image).unwrap();
        std::fs::write(
            image.with_extension("runner.json"),
            json!({"trace":trace}).to_string(),
        )
        .unwrap();
        probe.configure(
            json!({"mode":"probe","cwd":cwd_fake.folder,"path":".;relative",
            "argv":[unique]}),
        );
        let result = run(
            &HerdrCommand::new(vec![probe.to_string_lossy().into_owned()]),
            None,
        )
        .unwrap();
        assert_eq!(
            result.payload.as_ref().unwrap()["result"]["kind"],
            "NotFound"
        );
        assert!(result.payload.unwrap()["result"]["error"]
            .as_str()
            .unwrap()
            .contains("not found"));
        assert!(!trace.exists());
        let invalid_image = cwd_fake.folder.join("invalid.exe");
        std::fs::write(&invalid_image, "not a PE image").unwrap();
        let error = run(
            &HerdrCommand::new(vec![invalid_image.to_string_lossy().into_owned()]),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(error, HerdrError::MissingBinary { ref source, .. } if source.kind() != std::io::ErrorKind::NotFound)
        );
        assert!(error.to_string().contains("invalid.exe"));
        for extension in ["cmd", "BAT"] {
            let shim = cwd_fake.folder.join(format!("shim.{extension}"));
            std::fs::write(&shim, format!("@echo started>\"{}\"", trace.display())).unwrap();
            let error = run(
                &HerdrCommand::new(vec![shim.to_string_lossy().into_owned()]),
                None,
            )
            .unwrap_err();
            assert!(
                matches!(error,HerdrError::MissingBinary { ref source,.. } if source.kind()==std::io::ErrorKind::InvalidInput)
            );
            assert!(
                error
                    .to_string()
                    .contains(".bat or .cmd file cannot be started directly"),
                "{error}"
            );
            assert!(!trace.exists(), "batch shim started");
        }
    }
    /// Windows permits unpaired UTF-16 surrogates in an environment block.
    /// A conversion through env::vars() would panic before starting the fake.
    #[test]
    fn a_non_unicode_windows_environment_value_does_not_panic() {
        use std::os::windows::ffi::OsStringExt;
        const KEY: &str = "MV_HERDR_TEST_NON_UNICODE_UTF16";
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var(KEY, value),
                    None => std::env::remove_var(KEY),
                }
            }
        }
        let _lock = HerdrBinPathGuard::unset();
        let _restore = Restore(std::env::var_os(KEY));
        std::env::set_var(KEY, std::ffi::OsString::from_wide(&[0xd800]));
        let result = run(&echo("still runs"), None).unwrap();
        assert_eq!(result.stdout, "still runs\n");
    }
}
