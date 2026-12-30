//! Card `20261208-b-b9ced6` slice 4: `multiverse queue`, `queue list`,
//! `queue cancel <task>`, and `--json`. Every run uses the repository's
//! fake Herdr (`HERDR_BIN_PATH`) and the isolated sandbox: temporary HOME,
//! config, state, and project checkouts. Never the real fleet.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use support::{assert_code, stderr, stdout, Sandbox};

use mv_state::queue_store::{
    telemetry_path, tickets_dir, QueueStore, TelemetryEvent, TelemetryKind, Ticket, SCHEMA_VERSION,
};

/// Unique marker planted in a frozen brief so `--json` can prove it never
/// emits brief text.
const BRIEF_MARKER: &str = "UNIQUE-BRIEF-MARKER-ca13a1-DO-NOT-EMIT";

const TASK_A: &str = "20261209-builder-aaaaaa";
const TASK_B: &str = "20261209-scout-bbbbbb";

fn store(sandbox: &Sandbox) -> QueueStore {
    QueueStore::new(&sandbox.root.join("runtime"))
}

fn ticket(task_id: &str, project: &str, role: &str, pool: &str) -> Ticket {
    Ticket {
        schema_version: SCHEMA_VERSION,
        task_id: task_id.to_string(),
        project: project.to_string(),
        card: String::new(),
        role: role.to_string(),
        priority: 0,
        enqueued_at: "2026-12-09T00:00:00+00:00".to_string(),
        seat_chain: vec!["test-seat".to_string()],
        prefer: Vec::new(),
        pin: "unpinned".to_string(),
        pool: pool.to_string(),
        reviewing: Vec::new(),
        into: None,
        exclude_vendor: Vec::new(),
        commits: Vec::new(),
        scope: Vec::new(),
        input: Vec::new(),
        title: Some("Queued work".to_string()),
        column: None,
        full: false,
        from_revise: None,
    }
}

fn enqueue(sandbox: &Sandbox, task_id: &str, project: &str, role: &str, pool: &str) {
    store(sandbox)
        .enqueue(
            &ticket(task_id, project, role, pool),
            &format!("# Task {task_id}\n{BRIEF_MARKER}\n"),
            &serde_json::json!({ "task": task_id }),
        )
        .unwrap();
}

fn append_start(sandbox: &Sandbox, project: &str, wait_seconds: u64) {
    store(sandbox)
        .append_telemetry(&TelemetryEvent {
            at: "2026-12-09T01:00:00+00:00".into(),
            task_id: "20261209-builder-zzzzzz".into(),
            project: project.into(),
            event: TelemetryKind::Start,
            wait_seconds,
            reason: None,
        })
        .unwrap();
}

fn tree(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

fn cli(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox.cli(args)
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_str(stdout(output).trim()).unwrap_or_else(|error| {
        panic!("stdout is not JSON ({error}): {}", stdout(output));
    })
}

/// Revert: create the queue directory (or lock, or telemetry) on an empty
/// list and the runtime tree grows.
#[test]
fn empty_list_exits_0_and_creates_no_files() {
    let sandbox = Sandbox::new();
    let before = tree(&sandbox.root.join("runtime"));
    let output = cli(&sandbox, &["queue"]);
    assert_code(&output, 0);
    assert_eq!(stdout(&output), "queue empty\n");
    assert_eq!(stderr(&output), "");
    assert_eq!(tree(&sandbox.root.join("runtime")), before);

    let listed = cli(&sandbox, &["queue", "list"]);
    assert_code(&listed, 0);
    assert_eq!(stdout(&listed), "queue empty\n");
    assert_eq!(tree(&sandbox.root.join("runtime")), before);

    let json = cli(&sandbox, &["queue", "--json"]);
    assert_code(&json, 0);
    let value = parse_json(&json);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["waiting"], serde_json::json!([]));
    assert_eq!(value["wait_seconds_by_project"], serde_json::json!({}));
    assert_eq!(tree(&sandbox.root.join("runtime")), before);
}

/// Revert: sort by task id or reverse enqueue order and the first row is
/// not TASK_A / sandbox / builder.
#[test]
fn two_queued_tickets_list_in_fifo_order_with_role_and_project() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    enqueue(&sandbox, TASK_B, "recipient", "scout", "own:recipient");
    let output = cli(&sandbox, &["queue"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].contains("POSITION"), "{text}");
    assert!(lines[1].contains(TASK_A), "{text}");
    assert!(lines[1].contains("sandbox"), "{text}");
    assert!(lines[1].contains("builder"), "{text}");
    assert!(lines[2].contains(TASK_B), "{text}");
    assert!(lines[2].contains("recipient"), "{text}");
    assert!(lines[2].contains("scout"), "{text}");
    let pos_a = text.find(TASK_A).unwrap();
    let pos_b = text.find(TASK_B).unwrap();
    assert!(pos_a < pos_b, "{text}");
}

/// Card `20261219-b-d761e7`. Revert the header to `SKIP` and the table
/// presents a skip recorded by an earlier drain round (never re-probed by
/// `queue list`) as the ticket's current blocker.
#[test]
fn skip_column_is_labelled_as_the_last_observation() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    store(&sandbox)
        .append_telemetry(&TelemetryEvent {
            at: "2026-12-09T01:00:00+00:00".into(),
            task_id: TASK_A.into(),
            project: "sandbox".into(),
            event: TelemetryKind::Skip,
            wait_seconds: 30,
            reason: Some("workers full".into()),
        })
        .unwrap();
    let output = cli(&sandbox, &["queue"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].ends_with(" ETA LAST SKIP"), "{text}");
    assert!(lines[1].ends_with("workers full"), "{text}");
    assert_eq!(
        lines[0].find("LAST SKIP"),
        lines[1].find("workers full"),
        "the last column must stay aligned under its header: {text}"
    );
}

/// Revert: include the frozen brief in the JSON object, drop
/// `schema_version`, or omit `waiting`.
#[test]
fn json_shape_omits_brief_text() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    enqueue(&sandbox, TASK_B, "recipient", "scout", "own:recipient");
    store(&sandbox)
        .append_telemetry(&TelemetryEvent {
            at: "2026-12-09T01:00:00+00:00".into(),
            task_id: TASK_A.into(),
            project: "sandbox".into(),
            event: TelemetryKind::Skip,
            wait_seconds: 30,
            reason: Some("fairness".into()),
        })
        .unwrap();

    let output = cli(&sandbox, &["queue", "list", "--json"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(!text.contains(BRIEF_MARKER), "{text}");
    assert!(!text.contains("# Task"), "{text}");
    let value = parse_json(&output);
    assert_eq!(value["schema_version"], 1);
    let waiting = value["waiting"].as_array().expect("waiting array");
    assert_eq!(waiting.len(), 2);
    assert_eq!(waiting[0]["position"], 1);
    assert_eq!(waiting[0]["task_id"], TASK_A);
    assert_eq!(waiting[0]["project"], "sandbox");
    assert_eq!(waiting[0]["role"], "builder");
    assert_eq!(waiting[0]["enqueued_at"], "2026-12-09T00:00:00+00:00");
    assert!(waiting[0]["wait_seconds"].as_u64().is_some());
    assert!(waiting[0]["eta_seconds"].is_null());
    assert_eq!(waiting[0]["skip_reason"], "fairness");
    assert!(waiting[0]["own_queue"].is_null());
    assert_eq!(waiting[1]["task_id"], TASK_B);
    assert_eq!(waiting[1]["own_queue"], "recipient");
    assert!(waiting[1]["skip_reason"].is_null());
    assert!(value["wait_seconds_by_project"]["sandbox"]["count"]
        .as_u64()
        .is_some());
}

/// Revert: print a number before three start events, or keep "?" after
/// three starts with a reachable Herdr.
#[test]
fn eta_is_question_with_fewer_than_three_starts_and_a_number_with_three() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let few = cli(&sandbox, &["queue", "--json"]);
    assert_code(&few, 0);
    let few_json = parse_json(&few);
    assert!(few_json["waiting"][0]["eta_seconds"].is_null());
    assert!(stdout(&cli(&sandbox, &["queue"])).contains('?'));

    append_start(&sandbox, "sandbox", 60);
    append_start(&sandbox, "sandbox", 120);
    append_start(&sandbox, "sandbox", 180);
    let enough = cli(&sandbox, &["queue", "--json"]);
    assert_code(&enough, 0);
    let value = parse_json(&enough);
    assert_eq!(value["waiting"][0]["eta_seconds"], 120);
    let text = stdout(&cli(&sandbox, &["queue"]));
    assert!(text.contains("2 min"), "{text}");
    assert!(!text.contains(BRIEF_MARKER), "{text}");
}

/// Revert: leave the ticket on disk, or skip the cancel telemetry line.
#[test]
fn cancel_ok_removes_the_ticket_and_logs_telemetry() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let output = cli(&sandbox, &["queue", "cancel", TASK_A]);
    assert_code(&output, 0);
    assert_eq!(stdout(&output), format!("cancelled {TASK_A}\n"));
    assert!(store(&sandbox).snapshot().unwrap().waiting.is_empty());
    assert!(!tickets_dir(&sandbox.root.join("runtime"))
        .join(format!("000000000001-{TASK_A}.json"))
        .exists());
    let telemetry = fs::read_to_string(telemetry_path(&sandbox.root.join("runtime"))).unwrap();
    assert!(telemetry.contains("\"event\":\"cancel\""), "{telemetry}");
    assert!(telemetry.contains(TASK_A), "{telemetry}");
    assert!(!telemetry.contains(BRIEF_MARKER), "{telemetry}");
}

/// Revert: treat an unknown id as success, or map it to exit 1.
#[test]
fn cancel_unknown_exits_3() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let output = cli(&sandbox, &["queue", "cancel", "20261209-builder-ffffff"]);
    assert_code(&output, 3);
    assert!(
        stderr(&output).contains("unknown task id"),
        "{}",
        stderr(&output)
    );
    assert_eq!(store(&sandbox).snapshot().unwrap().waiting.len(), 1);
}

/// Revert: unlink a ticket whose routing log already names it, or exit 3.
#[test]
fn cancel_already_started_exits_1() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        format!(
            "2026-12-09T00:00:00Z\tevent=dispatch\ttask={TASK_A}\tproject=sandbox\trole=builder\n"
        ),
    )
    .unwrap();
    let output = cli(&sandbox, &["queue", "cancel", TASK_A]);
    assert_code(&output, 1);
    assert!(
        stderr(&output).contains("already started"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        store(&sandbox).snapshot().unwrap().waiting[0]
            .ticket
            .task_id,
        TASK_A
    );
}

/// Revert: cancel under `MULTIVERSE_READ_ONLY=1` and the ticket disappears.
#[test]
fn cancel_under_read_only_exits_1_and_writes_nothing() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let before = tree(&sandbox.root.join("runtime"));
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .args(["queue", "cancel", TASK_A])
        .env("MULTIVERSE_READ_ONLY", "1")
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(
        stderr(&output).contains("MULTIVERSE_READ_ONLY"),
        "{}",
        stderr(&output)
    );
    assert_eq!(tree(&sandbox.root.join("runtime")), before);
    assert_eq!(
        store(&sandbox).snapshot().unwrap().waiting[0]
            .ticket
            .task_id,
        TASK_A
    );
}

/// Revert: accept a prefix of a queued id as that ticket.
#[test]
fn cancel_prefix_of_a_real_id_exits_3() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let output = cli(&sandbox, &["queue", "cancel", "20261209-builder-aaaa"]);
    assert_code(&output, 3);
    assert!(
        stderr(&output).contains("unknown task id"),
        "{}",
        stderr(&output)
    );
    assert_eq!(store(&sandbox).snapshot().unwrap().waiting.len(), 1);
}

/// Revert: accept a missing task id (or map clap's usage to 1/3).
#[test]
fn cancel_missing_task_id_exits_2() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["queue", "cancel"]);
    assert_code(&output, 2);
}

/// Revert: `queue cancel` still snapshots before `store.cancel`, so a
/// truncated `{` body blocks removal and the file stays.
#[test]
fn cancel_removes_a_corrupt_ticket_named_with_a_valid_id() {
    let sandbox = Sandbox::new();
    let task = "20261209-builder-aaaaaa";
    let tickets = tickets_dir(&sandbox.root.join("runtime"));
    fs::create_dir_all(&tickets).unwrap();
    let path = tickets.join(format!("000000000003-{task}.json"));
    fs::write(&path, "{").unwrap();
    let output = cli(&sandbox, &["queue", "cancel", task]);
    assert_code(&output, 0);
    assert_eq!(stdout(&output), format!("cancelled {task}\n"));
    assert!(
        stderr(&output).contains("no ticket details for telemetry"),
        "{}",
        stderr(&output)
    );
    assert!(!path.exists(), "corrupt ticket file must be gone");
}

/// Revert: one corrupt sibling makes every cancel fail, including a
/// healthy ticket whose file name still matches.
#[test]
fn cancel_of_a_healthy_ticket_succeeds_while_a_corrupt_sibling_exists() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let tickets = tickets_dir(&sandbox.root.join("runtime"));
    let corrupt = tickets.join("000000000003-20261209-builder-ffffff.json");
    fs::write(&corrupt, "{").unwrap();
    let output = cli(&sandbox, &["queue", "cancel", TASK_A]);
    assert_code(&output, 0);
    assert_eq!(stdout(&output), format!("cancelled {TASK_A}\n"));
    assert!(
        stderr(&output).contains("no ticket details for telemetry"),
        "{}",
        stderr(&output)
    );
    assert!(!tickets.join(format!("000000000001-{TASK_A}.json")).exists());
    assert!(
        corrupt.exists(),
        "the corrupt sibling stays until cancelled"
    );
    let second = cli(&sandbox, &["queue", "cancel", "20261209-builder-ffffff"]);
    assert_code(&second, 0);
    assert!(!corrupt.exists());
}

/// Card `20261221-b-52f062` policy: a damaged ticket fails `queue` closed
/// (exit 1, naming the file, never dropping the ticket), while `status`
/// renders the same queue as unreadable and still exits 0. Revert: skip a
/// bad ticket, follow a symlinked one, or let `status` fail on it.
// Unix only: one damaged ticket is a symlink to a file.
#[cfg(unix)]
#[test]
fn a_damaged_ticket_fails_queue_closed_while_status_degrades() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    let tickets = tickets_dir(&sandbox.root.join("runtime"));
    let name = "000000000002-20261209-builder-ffffff.json";
    let damaged = tickets.join(name);
    let good = fs::read(tickets.join(format!("000000000001-{TASK_A}.json"))).unwrap();
    let elsewhere = sandbox.root.join("elsewhere.json");
    fs::write(&elsewhere, &good).unwrap();

    for case in ["corrupt", "symlink", "directory"] {
        match case {
            "corrupt" => fs::write(&damaged, "{").unwrap(),
            "symlink" => std::os::unix::fs::symlink(&elsewhere, &damaged).unwrap(),
            _ => fs::create_dir(&damaged).unwrap(),
        }
        for args in [&["queue"][..], &["queue", "--json"][..]] {
            let output = cli(&sandbox, args);
            assert_code(&output, 1);
            assert!(
                stderr(&output).contains(name),
                "{case}: {}",
                stderr(&output)
            );
            assert_eq!(stdout(&output), "", "{case}: no partial listing");
        }
        let status = cli(&sandbox, &["status", "--json"]);
        assert_code(&status, 0);
        assert_eq!(parse_json(&status)["fleet"]["dispatch_queue"], Value::Null);
        assert!(damaged.symlink_metadata().is_ok(), "{case}: left in place");
        if case == "directory" {
            fs::remove_dir(&damaged).unwrap();
        } else {
            fs::remove_file(&damaged).unwrap();
        }
    }
}

/// Card `20261221-b-52f062` policy: telemetry is display-only, so a damaged
/// line or an unreadable file prints one warning naming the file, the
/// listing still prints, the exit stays 0, and the file is left as found.
#[test]
fn damaged_telemetry_warns_once_and_keeps_queue_exit_0() {
    let sandbox = Sandbox::new();
    enqueue(&sandbox, TASK_A, "sandbox", "builder", "fleet");
    append_start(&sandbox, "sandbox", 5);
    let path = telemetry_path(&sandbox.root.join("runtime"));
    let bytes = fs::read(&path).unwrap();
    let mut damaged = bytes.clone();
    damaged.extend_from_slice(b"{not json}\n");
    fs::write(&path, &damaged).unwrap();
    let line = bytes.iter().filter(|byte| **byte == b'\n').count() + 1;

    let output = cli(&sandbox, &["queue"]);
    assert_code(&output, 0);
    assert!(stdout(&output).contains(TASK_A), "{}", stdout(&output));
    let warning = stderr(&output);
    assert_eq!(warning.lines().count(), 1, "{warning}");
    assert!(warning.contains("telemetry.jsonl"), "{warning}");
    assert!(warning.contains(&format!("line {line}")), "{warning}");
    assert_eq!(fs::read(&path).unwrap(), damaged);

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let output = cli(&sandbox, &["queue", "--json"]);
    assert_code(&output, 0);
    assert_eq!(parse_json(&output)["waiting"][0]["task_id"], TASK_A);
    let warning = stderr(&output);
    assert_eq!(warning.lines().count(), 1, "{warning}");
    assert!(warning.contains("telemetry.jsonl"), "{warning}");
    assert!(path.is_dir());
}
