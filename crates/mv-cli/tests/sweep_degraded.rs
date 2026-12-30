//! Card `20261218-b-79595e`: sweep, board and status report degraded state
//! instead of an incomplete healthy view — an unavailable Herdr listing, a
//! routing-log append that failed (with its durable retry marker), and
//! damaged routing lines readers skip. Driven against the real built
//! `multiverse` binary and the repository's `fake-herdr`, in isolated
//! config/state/HOME (`support::Sandbox`) — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test sweep_degraded --locked`.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

#[allow(dead_code)]
#[path = "../../../tests/support/process_inspection.rs"]
mod process_inspection;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{assert_code, stdout, Sandbox};

const TASK: &str = "20250101-scout-dddddd";

/// A settled (`done`, with a result) but unrecorded task in `sandbox`.
fn seed_settled_unrecorded(sandbox: &Sandbox) {
    let directory = sandbox.project.join(".multiverse/tasks").join(TASK);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("brief.md"), "# Scout task\n").unwrap();
    fs::write(directory.join("status"), "done\n").unwrap();
    fs::write(directory.join("result.md"), "# Result\n\nDone.\n").unwrap();
    fs::write(
        routing_log(sandbox),
        format!(
            "2025-01-01T00:00:00+00:00\tevent=dispatch\ttask={TASK}\tproject=sandbox\trole=scout\taccount=test-seat\tpool=codex:integration\toutcome=chain-primary\tbranch=main\n\
             2025-01-01T00:01:00+00:00\tevent=started\ttask={TASK}\tpane=w52:p100\n"
        ),
    )
    .unwrap();
}

/// A valid frozen ticket that can start as soon as sweep drains.
fn seed_queued_scout(sandbox: &Sandbox) -> String {
    let task = "20261221-scout-eeeeee".to_string();
    let ticket = mv_state::queue_store::Ticket {
        schema_version: mv_state::queue_store::SCHEMA_VERSION,
        task_id: task.clone(),
        project: "sandbox".into(),
        card: String::new(),
        role: "scout".into(),
        priority: 0,
        enqueued_at: "2026-12-21T00:00:00Z".into(),
        seat_chain: vec!["test-seat".into()],
        prefer: Vec::new(),
        pin: "unpinned".into(),
        pool: "fleet".into(),
        reviewing: Vec::new(),
        into: None,
        exclude_vendor: Vec::new(),
        commits: Vec::new(),
        scope: Vec::new(),
        input: Vec::new(),
        title: None,
        column: None,
        full: false,
        from_revise: None,
    };
    let frozen = mv_engine::queue::FrozenRequest {
        schema_version: mv_engine::queue::REQUEST_SCHEMA_VERSION,
        project_path: sandbox.project.display().to_string(),
        config_path: sandbox
            .root
            .join("config/config.toml")
            .display()
            .to_string(),
        task: "Inspect the sandbox project".into(),
        role: "scout".into(),
        into: None,
        from_revise: None,
        inputs: Vec::new(),
        scope: Vec::new(),
        exclude_vendor: Vec::new(),
        prefer: Vec::new(),
        reviewing: Vec::new(),
        commits: Vec::new(),
        full: false,
        column: None,
        timeout_seconds: 5.0,
        force: false,
        title: None,
        wait: false,
        no_reconcile: true,
        covers_card: false,
        allow_production_host: Vec::new(),
    };
    mv_engine::queue::enqueue(
        &mv_state::queue_store::QueueStore::new(&sandbox.root.join("runtime")),
        &ticket,
        "# Inspect the sandbox project\n",
        &frozen,
    )
    .unwrap();
    task
}

fn routing_log(sandbox: &Sandbox) -> PathBuf {
    sandbox.project.join(".multiverse/routing.log")
}

fn retry_marker(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("runtime/routing-retry/sandbox.json")
}

fn summary_line(output: &str, project: &str) -> String {
    let prefix = format!("{project}: in progress ");
    let line = output
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no {project} summary line in:\n{output}"));
    // A sandbox without ps adds this independent warning. Keep checking
    // every routing-history fragment even when process inspection is denied.
    if !process_inspection::available() {
        line.strip_suffix("; warning: process-cwd probe unknown")
            .unwrap_or(line)
            .to_string()
    } else {
        line.to_string()
    }
}

fn status_json(sandbox: &Sandbox) -> Value {
    let output = sandbox.cli(&["status", "--json"]);
    assert_code(&output, 0);
    serde_json::from_str(&stdout(&output)).expect("status --json is one JSON document")
}

fn project_json<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["name"] == name)
        .unwrap_or_else(|| panic!("no project {name} in {doc}"))
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A versioned `update` line, and the same line with its body altered so
/// its checksum no longer matches — damaged, skipped by every reader.
fn good_and_damaged_line() -> (String, String) {
    let good = mv_state::log::encode_versioned(
        "2025-01-01T00:02:00+00:00",
        1,
        "update",
        &[("project", "sandbox")],
    )
    .unwrap();
    let damaged = good.replace("project=sandbox", "project=sandboz");
    (good, damaged)
}

#[test]
fn herdr_unavailable_is_named_by_sweep_status_and_board() {
    let sandbox = Sandbox::new();
    seed_settled_unrecorded(&sandbox);
    // fake-herdr fails closed on a corrupt state file: `agent list` errors.
    fs::write(sandbox.root.join("fake-herdr.json"), "broken").unwrap();

    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(
        summary_line(&text, "sandbox"),
        "sandbox: in progress 1 -> 1, recorded 0, reclaimed 0; \
         degraded: herdr listing unavailable; reconcile skipped"
    );
    assert!(
        !retry_marker(&sandbox).exists(),
        "no append was attempted, so nothing is owed a retry"
    );

    let doc = status_json(&sandbox);
    assert_eq!(doc["producer"]["herdr_ok"], Value::Bool(false), "{doc}");

    let output = sandbox.cli(&["board", "--no-reconcile"]);
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("herdr unavailable"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_failed_append_leaves_a_retry_marker_the_next_clean_sweep_clears() {
    let sandbox = Sandbox::new();
    seed_settled_unrecorded(&sandbox);
    let log = routing_log(&sandbox);
    set_mode(&log, 0o444);
    if fs::OpenOptions::new().append(true).open(&log).is_ok() {
        // Privileges that ignore file modes cannot make the append fail.
        set_mode(&log, 0o644);
        return;
    }

    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(
        summary_line(&text, "sandbox"),
        format!(
            "sandbox: in progress 1 -> 1, recorded 0, reclaimed 0; \
             degraded: routing append failed; 1 outcome not recorded ({TASK}); retry pending"
        )
    );
    let marker: Value =
        serde_json::from_slice(&fs::read(retry_marker(&sandbox)).expect("retry marker written"))
            .unwrap();
    assert_eq!(marker["project"], "sandbox");
    assert_eq!(marker["tasks"], serde_json::json!([TASK]));
    let since = marker["since"].as_str().unwrap().to_string();

    let doc = status_json(&sandbox);
    let degraded = &project_json(&doc, "sandbox")["degraded"];
    assert_eq!(degraded["unrecorded_outcomes"], 1, "{doc}");
    assert_eq!(degraded["damaged_routing_lines"], 0, "{doc}");
    assert!(degraded["retry_since"].is_string(), "{doc}");
    assert!(project_json(&doc, "recipient").get("degraded").is_none());

    // A wide COLUMNS so the assertion checks the banner's content, not the
    // 80-column off-tty fallback that clips it (card 20261221-b-26235b).
    let banner = format!("sandbox: routing retry pending since {since} (1 outcome not recorded)");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("COLUMNS", "200")
        .args(["board", "--no-reconcile"])
        .output()
        .expect("run built multiverse binary");
    assert_code(&output, 0);
    let board = stdout(&output);
    assert!(board.lines().any(|line| line == banner), "{board}");

    // The trade-off: at the fallback width the same banner is clipped to
    // exactly 80 display columns.
    let output = sandbox.cli(&["board", "--no-reconcile"]);
    assert_code(&output, 0);
    let board = stdout(&output);
    let clipped = mv_board::layout::truncate(&banner, 80);
    assert!(banner.len() > 80 && clipped != banner, "{banner}");
    assert_eq!(mv_board::layout::cell_width(&clipped), 80);
    assert!(board.lines().any(|line| line == clipped), "{board}");

    // A dry run names the pending retry and leaves the marker alone.
    let output = sandbox.cli(&["sweep", "--dry-run"]);
    assert_code(&output, 0);
    assert!(
        summary_line(&stdout(&output), "sandbox").ends_with(&format!(
            "; routing retry pending since {since} (1 outcome not recorded)"
        )),
        "{}",
        stdout(&output)
    );
    assert!(retry_marker(&sandbox).exists());

    set_mode(&log, 0o644);
    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    assert_eq!(
        summary_line(&stdout(&output), "sandbox"),
        "sandbox: in progress 1 -> 0, recorded 1, reclaimed 0; \
         routing append recovered; retry marker cleared"
    );
    assert!(!retry_marker(&sandbox).exists(), "cleared after the append");
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        log_text.contains(&format!(
            "event=result\ttask={TASK}\tstatus=done\tstate=reconciled"
        )),
        "the retry recorded the outcome the failed pass owed:\n{log_text}"
    );
    assert!(project_json(&status_json(&sandbox), "sandbox")
        .get("degraded")
        .is_none());

    let output = sandbox.cli(&["sweep"]);
    assert_eq!(
        summary_line(&stdout(&output), "sandbox"),
        "sandbox: in progress 0 -> 0, recorded 0, reclaimed 0",
        "the recovery note prints once"
    );
}

#[test]
fn failed_supersede_and_expiry_appends_are_degraded_and_retried() {
    let task = "20000101-builder-aaaaaa";
    let newer = "20000101-builder-bbbbbb";
    for leg in ["blocked-supersede", "awaiting-supersede", "expiry"] {
        let sandbox = Sandbox::new();
        let mut history = format!(
            "2000-01-01T00:00:00Z\tevent=dispatch\ttask={task}\tproject=sandbox\trole=builder\tbranch=multiverse/{task}\n"
        );
        if leg == "blocked-supersede" {
            history.push_str(&format!(
                "2000-01-01T00:01:00Z\tevent=result\ttask={task}\tstatus=blocked\tstate=needs-human\trevisions=0\n"
            ));
        }
        if leg != "expiry" {
            history.push_str(&format!(
                "2000-01-01T00:02:00Z\tevent=dispatch\ttask={newer}\tproject=sandbox\trole=builder\tbranch=multiverse/{task}\n\
                 2000-01-01T00:03:00Z\tevent=result\ttask={newer}\tstatus=done\tstate=finished\n"
            ));
        }
        let log = routing_log(&sandbox);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, &history).unwrap();
        set_mode(&log, 0o444);
        if fs::OpenOptions::new().append(true).open(&log).is_ok() {
            // The state unit test covers the injected failure even when
            // the test user can bypass file permissions.
            set_mode(&log, 0o644);
            continue;
        }

        let output = sandbox.cli(&["sweep"]);
        assert_code(&output, 0);
        let text = stdout(&output);
        let summary = summary_line(&text, "sandbox");
        assert!(
            summary.contains(&format!(
                "degraded: routing append failed; 1 outcome not recorded ({task}); retry pending"
            )),
            "{leg}: {text}"
        );
        let kind = if leg == "expiry" {
            "expired"
        } else {
            "superseded"
        };
        assert!(
            summary.contains(&format!("not recorded: {kind} {task}")),
            "{leg}: {text}"
        );
        assert!(!summary.contains(&format!("; {kind}:")), "{leg}: {text}");
        assert_eq!(fs::read_to_string(&log).unwrap(), history, "{leg}");
        let marker: Value =
            serde_json::from_slice(&fs::read(retry_marker(&sandbox)).unwrap()).unwrap();
        assert_eq!(marker["tasks"], serde_json::json!([task]), "{leg}");
        assert!(marker["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()));

        let output = sandbox.cli(&["sweep", "--dry-run"]);
        assert_code(&output, 0);
        assert!(
            stdout(&output).contains("routing retry pending since"),
            "{leg}"
        );
        assert!(retry_marker(&sandbox).exists(), "{leg}");
        set_mode(&log, 0o644);
        let output = sandbox.cli(&["sweep"]);
        assert_code(&output, 0);
        let text = stdout(&output);
        let summary = summary_line(&text, "sandbox");
        assert!(
            summary.contains("routing append recovered; retry marker cleared"),
            "{leg}: {text}"
        );
        assert!(
            summary.contains(&format!("; {kind}: {task} (")),
            "{leg}: {text}"
        );
        assert!(!summary.contains("not recorded:"), "{leg}: {text}");
        assert!(!retry_marker(&sandbox).exists(), "{leg}");
        let history_after = fs::read_to_string(&log).unwrap();
        assert_eq!(
            history_after.lines().count(),
            history.lines().count() + 1,
            "{leg}"
        );
        let last = history_after.lines().last().unwrap();
        let event = if leg == "blocked-supersede" {
            "supersede"
        } else {
            "result"
        };
        assert!(
            last.contains(&format!("event={event}\ttask={task}")),
            "{leg}: {last}"
        );
        let status = if leg == "expiry" { "failed" } else { "done" };
        assert!(last.contains(&format!("status={status}")), "{leg}: {last}");

        let output = sandbox.cli(&["sweep"]);
        assert_code(&output, 0);
        assert!(
            !stdout(&output).contains("routing append recovered"),
            "{leg}"
        );
        assert_eq!(fs::read_to_string(&log).unwrap(), history_after, "{leg}");
    }
}

#[test]
fn damaged_routing_lines_are_counted_by_board_and_status() {
    let sandbox = Sandbox::new();
    sandbox.seed_task();
    let (good, damaged) = good_and_damaged_line();
    let mut log = fs::read_to_string(routing_log(&sandbox)).unwrap();
    log.push_str(&format!("{good}\n{damaged}\n{damaged}\n"));
    fs::write(routing_log(&sandbox), log).unwrap();

    let output = sandbox.cli(&["board", "--no-reconcile"]);
    assert_code(&output, 0);
    let board = stdout(&output);
    assert!(
        board
            .lines()
            .any(|line| line == "sandbox: 2 damaged routing lines skipped"),
        "{board}"
    );

    let doc = status_json(&sandbox);
    let degraded = &project_json(&doc, "sandbox")["degraded"];
    assert_eq!(degraded["damaged_routing_lines"], 2, "{doc}");
    assert_eq!(degraded["unrecorded_outcomes"], 0, "{doc}");
    assert!(degraded["retry_since"].is_null(), "{doc}");

    let output = sandbox.cli(&["status"]);
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("    degraded: 2 damaged routing lines skipped\n"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_healthy_fleet_prints_no_degraded_output() {
    let sandbox = Sandbox::new();
    sandbox.seed_task();

    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    for project in ["sandbox", "recipient"] {
        assert_eq!(
            summary_line(&text, project),
            format!("{project}: in progress 0 -> 0, recorded 0, reclaimed 0")
        );
    }
    assert!(!sandbox.root.join("runtime/routing-retry").exists());

    let output = sandbox.cli(&["board", "--no-reconcile"]);
    assert_code(&output, 0);
    let board = stdout(&output);
    for word in ["degraded", "damaged", "retry", "herdr unavailable"] {
        assert!(!board.contains(word), "{word}: {board}");
    }

    let output = sandbox.cli(&["status", "--json"]);
    assert_code(&output, 0);
    assert!(!stdout(&output).contains("degraded"), "{}", stdout(&output));
    let output = sandbox.cli(&["status"]);
    assert_code(&output, 0);
    assert!(!stdout(&output).contains("degraded"), "{}", stdout(&output));
}

/// Card `20261221-b-1996b4`: one project's `routing.log` exists but cannot
/// be read. Sweep names it in place of that project's summary line, skips
/// its reconcile, and still reconciles the healthy project (exit 0);
/// `status --json` nulls the unreadable project's history fields beside an
/// `error` naming the file, never `0` or `[]`; plain `status` prints it.
/// Revert check: drop the `probe_history_for_root` skip in sweep's project
/// loop and `recipient` prints an ordinary `in progress 0 -> 0` line.
#[test]
fn unreadable_history_skips_that_project_and_sweeps_the_rest() {
    let sandbox = Sandbox::new();
    seed_settled_unrecorded(&sandbox);
    let broken = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(&broken).unwrap();

    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.lines().any(|line| line
            == format!(
                "recipient: degraded: routing history unreadable: {}: is a directory; \
                 inspect {}; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history); reconcile skipped",
                broken.display(), broken.display()
            )),
        "{text}"
    );
    assert!(
        !text.contains("recipient: in progress"),
        "no summary from an unread fold: {text}"
    );
    assert_eq!(
        summary_line(&text, "sandbox"),
        "sandbox: in progress 1 -> 0, recorded 1, reclaimed 0",
        "the healthy project is still swept"
    );
    assert!(broken.is_dir(), "the unreadable log is left as it was");

    let doc = status_json(&sandbox);
    let recipient = project_json(&doc, "recipient");
    assert_eq!(
        recipient["error"], "routing history unreadable: .multiverse/routing.log: is a directory",
        "{doc}"
    );
    for field in [
        "owed_replies",
        "unread_mail",
        "p1_open",
        "seat_lanes",
        "borrowed_critics",
    ] {
        assert!(recipient[field].is_null(), "{field}: {doc}");
    }
    assert!(recipient["degraded"].is_object(), "{doc}");
    assert!(
        recipient["degraded"]["damaged_routing_lines"].is_null(),
        "{doc}"
    );
    let sandbox_json = project_json(&doc, "sandbox");
    assert!(sandbox_json.get("error").is_none(), "{doc}");
    assert_eq!(sandbox_json["borrowed_critics"], serde_json::json!([]));
    assert_eq!(sandbox_json["p1_open"], 0, "{doc}");

    let output = sandbox.cli(&["status"]);
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains(
            "    degraded: routing history unreadable: .multiverse/routing.log: is a directory\n"
        ),
        "{}",
        stdout(&output)
    );
}

/// Card `20261221-b-136511`: an `agent list` reply that exits 0 but is
/// malformed (here a record with no string `pane_id`) is a failed listing,
/// not an empty roster: sweep reconciles nothing, says so on the summary
/// line, and names the reason on stderr. Revert check: put back the
/// `filter_map` + `unwrap_or_default` reader in `HerdrAgents::list_checked`
/// and the settled task is recorded against a roster Herdr never gave.
#[test]
fn a_malformed_agent_listing_skips_reconcile_instead_of_reading_empty() {
    let sandbox = Sandbox::new();
    seed_settled_unrecorded(&sandbox);
    let queued = seed_queued_scout(&sandbox);
    let agents_before: Value =
        serde_json::from_slice(&sandbox.herdr(&["agent", "list"]).stdout).unwrap();
    let fake = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("the sandbox names its fake Herdr");
    let wrapper = sandbox.root.join("malformed-herdr.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n  \
             printf '%s\\n' '{{\"result\":{{\"agents\":[{{\"name\":\"ghost\"}}]}}}}'\n  exit 0\nfi\n\
             exec \"{}\" \"$@\"\n",
            fake.display()
        ),
    )
    .unwrap();
    set_mode(&wrapper, 0o700);
    let before = fs::read_to_string(routing_log(&sandbox)).unwrap();

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &wrapper)
        .args(["sweep"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(
        summary_line(&text, "sandbox"),
        "sandbox: in progress 1 -> 1, recorded 0, reclaimed 0; \
         degraded: herdr listing unavailable; reconcile skipped"
    );
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        errors.contains(
            "warning: herdr listing unavailable: herdr agent list's agents[0] has no string \"pane_id\""
        ),
        "{errors}"
    );
    assert_eq!(
        fs::read_to_string(routing_log(&sandbox)).unwrap(),
        before,
        "nothing recorded from a malformed listing"
    );

    let queued_dir = sandbox.project.join(".multiverse/tasks").join(&queued);
    assert!(!queued_dir.exists(), "no task directory before drain");
    let store = mv_state::queue_store::QueueStore::new(&sandbox.root.join("runtime"));
    assert_eq!(
        store
            .snapshot()
            .unwrap()
            .waiting
            .iter()
            .map(|t| &t.ticket.task_id)
            .collect::<Vec<_>>(),
        [&queued]
    );
    assert!(!before.contains(&queued));
    let fake_state: Value =
        serde_json::from_slice(&sandbox.herdr(&["agent", "list"]).stdout).unwrap();
    assert_eq!(
        fake_state["result"]["agents"], agents_before["result"]["agents"],
        "no Herdr start: {fake_state}"
    );

    // The next tick with a well-formed listing retries and records it.
    let output = sandbox.cli(&["sweep"]);
    assert_code(&output, 0);
    assert_eq!(
        summary_line(&stdout(&output), "sandbox"),
        "sandbox: in progress 1 -> 0, recorded 1, reclaimed 0"
    );
    assert!(
        store.snapshot().unwrap().waiting.is_empty(),
        "the same ticket starts with a good listing"
    );
    assert!(queued_dir.join("brief.md").is_file());
    assert!(fs::read_to_string(routing_log(&sandbox))
        .unwrap()
        .contains(&format!("event=dispatch\ttask={queued}")));
}

#[test]
fn dispatch_refuses_unreadable_review_history_with_exit_one_and_the_path() {
    let sandbox = Sandbox::new();
    let log = routing_log(&sandbox);
    fs::create_dir_all(&log).unwrap();
    let output = sandbox.cli(&[
        "dispatch",
        sandbox.project.to_str().unwrap(),
        "Review the task",
        "--role",
        "builder",
        "--reviewing",
        "20261221-builder-aaaaaa",
        "--no-reconcile",
        "--yes",
    ]);
    assert_code(&output, 1);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("routing history unreadable"), "{error}");
    assert!(error.contains(&log.display().to_string()), "{error}");
}
