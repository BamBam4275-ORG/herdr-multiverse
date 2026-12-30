//! Card `20261208-b-b9ced6` slice 2: with `[queue] enabled = true`, a real
//! `dispatch --yes` at fleet, project, or own-queue cap parks a frozen
//! ticket in `<state>/dispatch-queue/` and exits 0 with one
//! `queued <task> position <N>` line instead of refusing. It writes no
//! `event=dispatch` line, task directory, or pane.
//!
//! Every run uses the repository's fake Herdr (`HERDR_BIN_PATH`) and the
//! isolated sandbox: temporary HOME, config, state, and project checkouts.
//! Never the real fleet.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::{json, Value};
use support::{assert_code, stderr, stdout, Sandbox};

const ENABLED: &str = "[queue]\nenabled = true";
const DISABLED: &str = "[queue]\nenabled = false";

/// A settled Builder lane in the sandbox project, authored on `seat-a`.
const LANE: &str = "20250101-builder-abcdef";

/// `max_concurrent = 1`, so one fleet lane fills the fleet. `local` is
/// the sandbox project with `placement` in its table; `shared` is an
/// ordinary fleet project in the recipient checkout. `seat-a` and `seat-b`
/// are on different vendors (each pool's prefix).
fn config_text(sandbox: &Sandbox, queue: &str, placement: &str) -> String {
    format!(
        r#"max_concurrent = 1
{queue}

[accounts.seat-a]
kind = "codex"
short = "sa"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "vendor-a:1"

[accounts.seat-b]
kind = "codex"
short = "sb"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "vendor-b:1"

[projects.local]
path = '{project}'
{placement}

[projects.local.chains]
scout = ["seat-a"]
builder = ["seat-a"]
critic = ["seat-b", "seat-a"]
council = ["seat-a", "seat-b"]

[projects.shared]
path = '{recipient}'

[projects.shared.chains]
scout = ["seat-a"]

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
codex = "gpt-test"

[roles.builder]
write_scope = "declared"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.builder.models]
codex = "gpt-test"

[roles.critic]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.critic.models]
codex = "gpt-test"

[roles.council]
write_scope = "none"

[roles.council.models]
codex = "gpt-test"
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    )
}

fn configure(sandbox: &Sandbox, queue: &str, placement: &str) {
    let path = sandbox.root.join("config/config.toml");
    fs::write(&path, config_text(sandbox, queue, placement)).unwrap();
    mv_config::load::load_config(&path).expect("valid dispatch-queue fixture");
}

/// One fleet lane dispatched now in `shared`: it holds the only fleet slot
/// through its startup grace whether or not Herdr lists it.
fn fill_fleet(sandbox: &Sandbox) {
    let log = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        format!(
            "{}\tevent=dispatch\ttask=20261208-scout-ffffff\tproject=shared\trole=scout\t\
             account=seat-a\tpool=vendor-a:1\tagent=shared-scou-ffffff\n",
            mv_core::time::now_stamp()
        ),
    )
    .unwrap();
}

/// One on-pin Scout lane dispatched now in `local`.
fn fill_own_queue(sandbox: &Sandbox) {
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        format!(
            "{}\tevent=dispatch\ttask=20261208-scout-aaaaaa\tproject=local\trole=scout\t\
             account=seat-a\tpool=vendor-a:1\tagent=local-scou-sa\n",
            mv_core::time::now_stamp()
        ),
    )
    .unwrap();
}

fn git(sandbox: &Sandbox, cwd: &Path, args: &[&str]) {
    let output = sandbox
        .command("git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=Integration Test",
            "-c",
            "user.email=integration@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert_code(&output, 0);
}

/// [`LANE`]: a worktree with one commit, recorded as a finished Builder
/// task on `seat-a`. Returns the lane's path.
fn settled_lane(sandbox: &Sandbox) -> PathBuf {
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    git(sandbox, &sandbox.project, &["add", ".gitignore"]);
    git(
        sandbox,
        &sandbox.project,
        &["commit", "-qm", "ignore task state"],
    );
    let path = mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .create(LANE, "HEAD")
        .unwrap()
        .path;
    fs::write(path.join("lane.txt"), "lane work\n").unwrap();
    git(sandbox, &path, &["add", "lane.txt"]);
    git(sandbox, &path, &["commit", "-qm", "lane work"]);
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        format!(
            "2025-01-01T00:00:00Z\tevent=dispatch\ttask={LANE}\tproject=local\trole=builder\t\
             account=seat-a\tpool=vendor-a:1\tagent=local-buil-sa\tbranch=multiverse/{LANE}\n\
             2025-01-01T00:01:00Z\tevent=started\ttask={LANE}\tpane=w9:p9\n\
             2025-01-01T00:02:00Z\tevent=result\ttask={LANE}\tstatus=done\tstate=idle\trevisions=0\n"
        ),
    )
    .unwrap();
    path
}

fn dispatch(sandbox: &Sandbox, args: &[&str]) -> Output {
    let mut argv = vec!["dispatch", sandbox.project.to_str().unwrap()];
    argv.extend_from_slice(args);
    sandbox.cli(&argv)
}

fn scout(sandbox: &Sandbox, extra: &[&str]) -> Output {
    let mut args = vec!["Inspect the local project", "--role", "scout"];
    args.extend_from_slice(extra);
    dispatch(sandbox, &args)
}

fn queue_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("runtime/dispatch-queue")
}

/// The task id on the one stdout line, which must say `position`. A
/// successful enqueue says nothing on stderr.
fn queued_task(output: &Output, position: usize) -> String {
    assert_eq!(stderr(output), "", "stdout:\n{}", stdout(output));
    let text = stdout(output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "stdout:\n{text}\nstderr:\n{}",
        stderr(output)
    );
    let (task, at) = lines[0]
        .strip_prefix("queued ")
        .and_then(|rest| rest.split_once(" position "))
        .unwrap_or_else(|| panic!("not a queued line: {text}"));
    assert_eq!(at, position.to_string(), "{text}");
    task.to_string()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .unwrap()
}

/// The only ticket on disk, after checking its brief and request exist.
fn only_ticket(sandbox: &Sandbox, task: &str) -> (Value, String, Value) {
    let tickets: Vec<PathBuf> = fs::read_dir(queue_dir(sandbox).join("tickets"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(tickets.len(), 1, "{tickets:?}");
    assert!(
        tickets[0].ends_with(format!("000000000001-{task}.json")),
        "{tickets:?}"
    );
    let ticket = read_json(&tickets[0]);
    assert_eq!(ticket["task_id"], task);
    let brief =
        fs::read_to_string(queue_dir(sandbox).join("briefs").join(format!("{task}.md"))).unwrap();
    let request = read_json(
        &queue_dir(sandbox)
            .join("requests")
            .join(format!("{task}.json")),
    );
    (ticket, brief, request)
}

fn assert_not_queued(sandbox: &Sandbox, output: &Output) {
    assert!(
        !queue_dir(sandbox).exists(),
        "{:?}",
        fs::read_dir(queue_dir(sandbox)).map(|d| d.count())
    );
    assert!(!stdout(output).contains("queued "), "{}", stdout(output));
}

/// The fake Herdr's pane counter and agent names: unchanged means no pane
/// was split and no agent started.
fn herdr_footprint(sandbox: &Sandbox) -> (Value, Vec<Value>) {
    match fs::read(sandbox.root.join("fake-herdr.json")) {
        Err(_) => (Value::Null, Vec::new()),
        Ok(bytes) => {
            let state: Value = serde_json::from_slice(&bytes).unwrap();
            let names = state["agents"]
                .as_array()
                .map(|agents| agents.iter().map(|a| a["name"].clone()).collect())
                .unwrap_or_default();
            (state["next_pane"].clone(), names)
        }
    }
}

fn routing_log(root: &Path) -> String {
    fs::read_to_string(root.join(".multiverse/routing.log")).unwrap_or_default()
}

/// Revert: return the cap refusal from `enqueue_or_refuse` (or drop the
/// `AtCapacity` wrap in `capacity_engine_error`) and this dispatch exits 3
/// with `workers 1/1:` and no ticket.
#[test]
fn a_full_fleet_parks_a_frozen_ticket_instead_of_refusing() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    fill_fleet(&sandbox);
    // Materialize the fake's state so a read-only call cannot change it.
    sandbox.herdr(&["agent", "list"]);
    let herdr_before = herdr_footprint(&sandbox);
    let log_before = routing_log(&sandbox.project);

    let output = scout(&sandbox, &["--yes"]);
    assert_code(&output, 0);
    let task = queued_task(&output, 1);
    assert_eq!(stderr(&output), "", "no refusal, no warning");

    let (ticket, brief, request) = only_ticket(&sandbox, &task);
    assert_eq!(ticket["project"], "local");
    assert_eq!(ticket["role"], "scout");
    assert_eq!(ticket["pool"], "fleet");
    assert_eq!(ticket["pin"], "unpinned");
    assert_eq!(ticket["seat_chain"], json!(["seat-a"]));
    assert!(brief.contains(&task), "{brief}");
    assert!(brief.contains("Inspect the local project"), "{brief}");
    assert!(brief.contains("seat-a"), "{brief}");
    assert_eq!(request["task"], "Inspect the local project");
    assert_eq!(request["role"], "scout");
    assert_eq!(
        request["project_path"],
        sandbox.project.display().to_string()
    );

    // Nothing started: no pane, no dispatch record, no task directory.
    assert_eq!(herdr_footprint(&sandbox), herdr_before);
    assert_eq!(routing_log(&sandbox.project), log_before);
    assert!(!routing_log(&sandbox.project).contains("event=dispatch"));
    assert!(!sandbox
        .project
        .join(".multiverse/tasks")
        .join(&task)
        .exists());

    // A second identical dispatch the same day queues behind it under a
    // fresh id rather than colliding with the queued one.
    let again = scout(&sandbox, &["--yes"]);
    assert_code(&again, 0);
    assert_eq!(queued_task(&again, 2), format!("{task}-2"));
}

/// Revert: drop the queue check from `task_id_taken` and the live dispatch
/// takes the queued ticket's own id instead of rebinding to `-2`.
#[test]
fn a_live_dispatch_never_takes_a_queued_tickets_id() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    fill_fleet(&sandbox);
    let queued = scout(&sandbox, &["--yes"]);
    assert_code(&queued, 0);
    let task = queued_task(&queued, 1);

    // Free the fleet slot: the queued ticket left no task directory,
    // branch, evidence, or routing line for the live rebind to find.
    fs::remove_file(sandbox.recipient.join(".multiverse/routing.log")).unwrap();
    let live = scout(&sandbox, &["--yes", "--no-queue"]);
    assert_code(&live, 0);

    let rebound = format!("{task}-2");
    let log = routing_log(&sandbox.project);
    assert!(
        log.contains(&format!("event=dispatch\ttask={rebound}\t")),
        "{log}"
    );
    assert!(
        !log.contains(&format!("event=dispatch\ttask={task}\t")),
        "{log}"
    );
    let tasks = sandbox.project.join(".multiverse/tasks");
    assert!(tasks.join(&rebound).is_dir());
    assert!(!tasks.join(&task).exists());

    // The ticket still holds its own id, with its frozen inputs.
    let (ticket, brief, request) = only_ticket(&sandbox, &task);
    assert_eq!(ticket["task_id"], task);
    assert!(brief.contains(&task), "{brief}");
    assert_eq!(request["task"], "Inspect the local project");
}

/// Revert: make a failed telemetry append fail the enqueue (or print it on
/// stdout) and this dispatch exits non-zero or its stdout gains a line.
#[test]
fn a_failed_telemetry_append_still_queues_with_one_warning() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    fill_fleet(&sandbox);
    // A directory where `telemetry.jsonl` belongs: the append cannot open
    // it, but the ticket, brief, and request still land.
    fs::create_dir_all(queue_dir(&sandbox).join("telemetry.jsonl")).unwrap();

    let output = scout(&sandbox, &["--yes"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    let task = text
        .strip_prefix("queued ")
        .and_then(|rest| rest.strip_suffix(" position 1\n"))
        .unwrap_or_else(|| panic!("stdout is not exactly one queued line: {text:?}"));
    assert!(mv_state::paths::is_valid_task_id(task), "{text:?}");
    let error = stderr(&output);
    let lines: Vec<&str> = error.lines().collect();
    assert_eq!(lines.len(), 1, "{error}");
    assert!(
        lines[0].starts_with("warning: dispatch queue telemetry: "),
        "{error}"
    );
    only_ticket(&sandbox, task);
}

/// Revert: ignore `[queue] enabled = false` and this dispatch is parked
/// instead of refused.
#[test]
fn an_explicitly_disabled_queue_keeps_todays_refusal() {
    let sandbox = Sandbox::new();
    configure(&sandbox, DISABLED, "");
    fill_fleet(&sandbox);
    let output = scout(&sandbox, &["--yes"]);
    assert_code(&output, 3);
    let error = stderr(&output);
    assert!(error.contains("workers 1/1:"), "{error}");
    assert!(error.contains("nothing was started"), "{error}");
    assert_not_queued(&sandbox, &output);
}

/// Revert: ignore `no_queue` in `EnqueueGate` and this dispatch is parked.
#[test]
fn no_queue_restores_todays_refusal_byte_for_byte() {
    let sandbox = Sandbox::new();
    configure(&sandbox, DISABLED, "");
    fill_fleet(&sandbox);
    let today = scout(&sandbox, &["--yes"]);
    assert_code(&today, 3);

    configure(&sandbox, ENABLED, "");
    let refused = scout(&sandbox, &["--yes", "--no-queue"]);
    assert_eq!(refused.status.code(), today.status.code());
    assert_eq!(stdout(&refused), stdout(&today));
    assert_eq!(stderr(&refused), stderr(&today));
    assert_not_queued(&sandbox, &refused);
}

/// Revert: let `--wait-for-seat-seconds` through `EnqueueGate` and the
/// timed-out wait is parked instead of refused.
#[test]
fn wait_for_seat_still_times_out_and_queues_nothing() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    fill_fleet(&sandbox);
    let output = scout(&sandbox, &["--yes", "--wait-for-seat-seconds", "0.1"]);
    assert_code(&output, 3);
    let error = stderr(&output);
    assert!(error.contains("workers 1/1:"), "{error}");
    assert!(error.contains("with --wait-for-seat"), "{error}");
    assert_not_queued(&sandbox, &output);
}

/// Revert: let `dry_run` through `EnqueueGate` and the preview is parked.
#[test]
fn a_dry_run_at_cap_queues_nothing() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    fill_fleet(&sandbox);
    let output = scout(&sandbox, &["--dry-run"]);
    assert_code(&output, 3);
    assert!(
        stderr(&output).contains("workers 1/1:"),
        "{}",
        stderr(&output)
    );
    assert_not_queued(&sandbox, &output);
}

/// Revert: drop `OwnQueueFull` from `is_capacity_refusal` and the dispatch
/// refuses `own queue local 1/1`; report every ticket as `fleet` and the
/// pool assertion fails.
#[test]
fn an_own_queue_on_pin_at_max_lanes_queues_in_its_own_pool() {
    let sandbox = Sandbox::new();
    configure(
        &sandbox,
        ENABLED,
        "queue = \"own\"\nmax_lanes = 1\nseat = \"seat-a\"",
    );
    fill_own_queue(&sandbox);
    let output = scout(&sandbox, &["--yes"]);
    assert_code(&output, 0);
    let task = queued_task(&output, 1);
    let (ticket, _, _) = only_ticket(&sandbox, &task);
    assert_eq!(ticket["pool"], "own:local");
    assert_eq!(ticket["pin"], "pinned:seat-a");
    assert_eq!(ticket["seat_chain"], json!(["seat-a"]));
}

/// Revert: compute the pool from `is_own_queue` alone (ignoring the off-pin
/// seat) and this borrowed Critic is filed under `own:local`.
#[test]
fn a_borrowed_critic_at_a_full_fleet_queues_in_the_fleet_with_its_pin() {
    let sandbox = Sandbox::new();
    configure(
        &sandbox,
        ENABLED,
        "queue = \"own\"\nmax_lanes = 3\nseat = \"seat-a\"\nborrow_critic = true",
    );
    fill_fleet(&sandbox);
    let output = dispatch(
        &sandbox,
        &[
            "Review the local work",
            "--role",
            "critic",
            "--exclude-vendor",
            "seat-a",
            "--yes",
        ],
    );
    assert_code(&output, 0);
    let task = queued_task(&output, 1);
    let (ticket, brief, _) = only_ticket(&sandbox, &task);
    assert_eq!(ticket["role"], "critic");
    assert_eq!(ticket["pool"], "fleet");
    assert_eq!(ticket["pin"], "borrowed_critic:seat-a");
    assert_eq!(ticket["exclude_vendor"], json!(["seat-a"]));
    assert!(brief.contains("seat-b"), "{brief}");
}

/// Revert: render the queued brief without `review_scope` (or freeze
/// `request.into` instead of the store's lane) and the lane is missing.
#[test]
fn a_critic_reviewing_and_a_builder_into_freeze_briefs_naming_the_lane() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    let lane = settled_lane(&sandbox);
    fill_fleet(&sandbox);

    let critic = dispatch(
        &sandbox,
        &[
            "Review the lane",
            "--role",
            "critic",
            "--reviewing",
            LANE,
            "--yes",
        ],
    );
    assert_code(&critic, 0);
    let critic_task = queued_task(&critic, 1);
    let (ticket, brief, request) = only_ticket(&sandbox, &critic_task);
    assert_eq!(ticket["reviewing"], json!([LANE]));
    assert_eq!(request["reviewing"], json!([LANE]));
    assert!(brief.contains("## What to review"), "{brief}");
    assert!(brief.contains(&format!("### Lane {LANE}")), "{brief}");
    assert!(brief.contains("lane.txt"), "{brief}");

    let builder = dispatch(
        &sandbox,
        &[
            "Continue the lane work",
            "--role",
            "builder",
            "--into",
            LANE,
            "--yes",
        ],
    );
    assert_code(&builder, 0);
    let builder_task = queued_task(&builder, 2);
    let ticket = read_json(
        &queue_dir(&sandbox)
            .join("tickets")
            .join(format!("000000000002-{builder_task}.json")),
    );
    assert_eq!(ticket["into"], LANE);
    let brief = fs::read_to_string(
        queue_dir(&sandbox)
            .join("briefs")
            .join(format!("{builder_task}.md")),
    )
    .unwrap();
    assert!(brief.contains(&lane.display().to_string()), "{brief}");
    // The adopted lane is untouched until the ticket starts.
    assert!(!lane.join(".multiverse/tasks").join(&builder_task).exists());
}

/// Revert: route `council` through the dispatch queue and the convene at
/// cap is parked instead of refused.
#[test]
fn a_council_at_cap_still_refuses_and_queues_nothing() {
    let sandbox = Sandbox::new();
    configure(&sandbox, ENABLED, "");
    fill_fleet(&sandbox);
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .args([
            "council",
            sandbox.project.to_str().unwrap(),
            "Which design should we keep?",
            "--timeout",
            "5",
            "--yes",
        ])
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(
        stderr(&output).contains("workers 1/1:"),
        "{}",
        stderr(&output)
    );
    assert_not_queued(&sandbox, &output);
}

/// Revert: accept any `tie_order` in `mv_config::load::parse_queue` and
/// this dispatch plans normally (exit 0).
#[test]
fn an_unknown_tie_order_is_a_config_error() {
    let sandbox = Sandbox::new();
    fs::write(
        sandbox.root.join("config/config.toml"),
        config_text(
            &sandbox,
            "[queue]\nenabled = true\ntie_order = \"priority\"",
            "",
        ),
    )
    .unwrap();
    let output = scout(&sandbox, &["--dry-run"]);
    assert_code(&output, 3);
    assert!(stderr(&output).contains("tie_order"), "{}", stderr(&output));
    assert_not_queued(&sandbox, &output);
}
