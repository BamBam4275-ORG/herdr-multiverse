//! Card `20261208-b-b9ced6` slice 3: `multiverse sweep` (bare and
//! `--tick`) and `multiverse tasks --reconcile` drain the fleet dispatch
//! queue. Each drain starts the oldest eligible ticket into each free slot
//! from its frozen brief and request, records the dispatch the way a live
//! one does, and removes the ticket.
//!
//! Every run uses the repository's fake Herdr (`HERDR_BIN_PATH`) and the
//! isolated sandbox: temporary HOME, config, state, and project checkouts.
//! Never the real fleet.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use support::{assert_code, stderr, stdout, KillOnDrop, Sandbox};

/// A settled Builder lane in the sandbox project, authored on `seat-a`.
const LANE: &str = "20250101-builder-abcdef";

/// `local` is the sandbox project with `placement` in its table; `shared`
/// is an ordinary fleet project in the recipient checkout. `seat-a` and
/// `seat-b` are on different vendors (each pool's prefix). `extra` is
/// top-level tables. The queue is left at its default (enabled).
fn config_text(sandbox: &Sandbox, max_concurrent: u32, extra: &str, placement: &str) -> String {
    format!(
        r#"max_concurrent = {max_concurrent}
{extra}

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
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    )
}

fn configure(sandbox: &Sandbox, max_concurrent: u32, extra: &str, placement: &str) {
    let path = sandbox.root.join("config/config.toml");
    fs::write(
        &path,
        config_text(sandbox, max_concurrent, extra, placement),
    )
    .unwrap();
    let config = mv_config::load::load_config(&path).expect("valid dispatch-queue fixture");
    assert!(config.queue.enabled, "the queue is on by default");
}

/// The start of a fixture lane: a minute ago. A status file dated more than
/// 2 s before its run's start is ignored, so a lane started "now" loses its
/// status when the host clock steps back before the test writes it. A minute
/// is still well inside the 600 s startup grace and every other age limit.
fn lane_stamp() -> String {
    mv_core::time::format_seconds_utc(mv_core::time::now_utc() - time::Duration::seconds(60))
}

/// Write `task`'s result and `done` status under `root`. The status is dated
/// 5 s ago, as after a clock step. Revert: return `now_stamp()` from
/// [`lane_stamp`] and the lane never reads as finished.
fn finish_lane(root: &Path, task: &str) {
    let task_dir = root.join(".multiverse/tasks").join(task);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("result.md"), "# Result\nDone.\n").unwrap();
    let status = task_dir.join("status");
    fs::write(&status, "done\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&status)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(5))
        .unwrap();
}

/// Append a fleet lane dispatched at [`lane_stamp`] to `root`'s routing log:
/// it holds a fleet slot through its startup grace whether or not Herdr
/// lists it.
fn running_lane(root: &Path, project: &str, task: &str, agent: &str) {
    let log = root.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut text = fs::read_to_string(&log).unwrap_or_default();
    text.push_str(&format!(
        "{}\tevent=dispatch\ttask={task}\tproject={project}\trole=scout\t\
         account=seat-a\tpool=vendor-a:1\tagent={agent}\n",
        lane_stamp()
    ));
    fs::write(log, text).unwrap();
}

/// `count` running lanes in `shared`, filling a fleet of that size.
fn fill_fleet(sandbox: &Sandbox, count: u32) {
    for index in 0..count {
        running_lane(
            &sandbox.recipient,
            "shared",
            &format!("20261208-scout-fffff{index}"),
            &format!("shared-scou-fffff{index}"),
        );
    }
}

/// Free every slot [`fill_fleet`] took.
fn free_fleet(sandbox: &Sandbox) {
    fs::remove_file(sandbox.recipient.join(".multiverse/routing.log")).unwrap();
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

/// Keep task state out of the project's Git status, so a Builder's
/// worktree starts from a clean checkout.
fn ignore_task_state(sandbox: &Sandbox) {
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    git(sandbox, &sandbox.project, &["add", ".gitignore"]);
    git(
        sandbox,
        &sandbox.project,
        &["commit", "-qm", "ignore task state"],
    );
}

/// [`LANE`]: a worktree with one commit, recorded as a finished Builder
/// task on `seat-a`. Returns the lane's path.
fn settled_lane(sandbox: &Sandbox) -> PathBuf {
    ignore_task_state(sandbox);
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

fn dispatch_in(sandbox: &Sandbox, project: &Path, args: &[&str]) -> Output {
    let mut argv = vec!["dispatch", project.to_str().unwrap()];
    argv.extend_from_slice(args);
    sandbox.cli(&argv)
}

fn dispatch(sandbox: &Sandbox, args: &[&str]) -> Output {
    dispatch_in(sandbox, &sandbox.project, args)
}

fn scout(sandbox: &Sandbox, task: &str) -> Output {
    dispatch(sandbox, &[task, "--role", "scout", "--yes"])
}

/// The task id on the dispatch's `queued <task> position <N>` line.
fn queued_task(output: &Output) -> String {
    assert_code(output, 0);
    let text = stdout(output);
    text.lines()
        .find_map(|line| line.strip_prefix("queued "))
        .and_then(|rest| rest.split_once(" position "))
        .map(|(task, _)| task.to_string())
        .unwrap_or_else(|| panic!("not queued:\n{text}\nstderr:\n{}", stderr(output)))
}

fn queue_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("runtime/dispatch-queue")
}

/// Task ids still waiting, in seq order.
fn waiting(sandbox: &Sandbox) -> Vec<String> {
    let Ok(entries) = fs::read_dir(queue_dir(sandbox).join("tickets")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter_map(|name| name.strip_suffix(".json").map(str::to_owned))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| name.split_once('-').unwrap().1.to_string())
        .collect()
}

fn telemetry(sandbox: &Sandbox) -> Vec<Value> {
    fs::read_to_string(queue_dir(sandbox).join("telemetry.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn telemetry_for(sandbox: &Sandbox, task: &str, event: &str) -> Vec<Value> {
    telemetry(sandbox)
        .into_iter()
        .filter(|line| line["task_id"] == task && line["event"] == event)
        .collect()
}

fn routing_log(root: &Path) -> String {
    fs::read_to_string(root.join(".multiverse/routing.log")).unwrap_or_default()
}

/// The pane `root`'s routing log says `task` started in, if it started.
fn started_pane(root: &Path, task: &str) -> Option<String> {
    let marker = format!("event=started\ttask={task}\t");
    routing_log(root)
        .lines()
        .find(|line| line.contains(&marker))
        .and_then(|line| {
            line.split('\t')
                .find_map(|field| field.strip_prefix("pane="))
                .map(str::to_owned)
        })
}

fn reconcile(sandbox: &Sandbox) -> Output {
    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    output
}

fn fake_state(sandbox: &Sandbox) -> Value {
    serde_json::from_slice(&fs::read(sandbox.root.join("fake-herdr.json")).unwrap()).unwrap()
}

/// Keep listed agents out of pre-dispatch reconcile by forcing `working`.
fn set_listed_agents_status(sandbox: &Sandbox, status: &str) {
    let mut state = fake_state(sandbox);
    if let Some(agents) = state["agents"].as_array_mut() {
        for agent in agents {
            agent["agent_status"] = status.into();
        }
    }
    fs::write(
        sandbox.root.join("fake-herdr.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
}

/// Revert: start every ready ticket in one round (ignore the re-plan after
/// a start), or skip `store.cancel` on start, and the second ticket starts
/// too or the first one stays queued.
#[test]
fn one_free_slot_starts_only_the_oldest_ticket_and_removes_it() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let first = queued_task(&scout(&sandbox, "Inspect the local project"));
    let second = queued_task(&scout(&sandbox, "Inspect the local project"));
    assert_eq!(waiting(&sandbox), vec![first.clone(), second.clone()]);
    assert_eq!(
        second,
        format!("{first}-2"),
        "the -2 suffix is enqueue-time rebind of the same base id"
    );

    free_fleet(&sandbox);
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {first} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(started_pane(&sandbox.project, &first).is_some(), "{text}");
    assert!(started_pane(&sandbox.project, &second).is_none(), "{text}");
    assert_eq!(waiting(&sandbox), vec![second.clone()]);
    assert!(
        text.contains(&format!("queue: still queued {second} for local")),
        "{text}"
    );
    assert_eq!(telemetry_for(&sandbox, &first, "start").len(), 1);
    // The started task launched the brief frozen at enqueue, under the
    // ticket's own id; the frozen copy is gone with the ticket.
    assert!(sandbox
        .project
        .join(".multiverse/tasks")
        .join(&first)
        .join("brief.md")
        .is_file());
    assert!(!queue_dir(&sandbox)
        .join("briefs")
        .join(format!("{first}.md"))
        .exists());
}

/// Revert: return from the drain on the first skipped ticket (or leave a
/// skipped ticket out of `settled`) and the tail never starts.
#[test]
fn a_head_with_no_seat_is_skipped_and_the_tail_starts() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let head = queued_task(&scout(&sandbox, "Inspect the local project"));
    let tail = queued_task(&dispatch(
        &sandbox,
        &[
            "Review the local project",
            "--role",
            "critic",
            "--exclude-vendor",
            "seat-a",
            "--yes",
        ],
    ));

    // The head's whole chain (`seat-a`) is now unusable; the tail's
    // `seat-b` is not.
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap().replace(
        "short = \"sa\"",
        "short = \"sa\"\navailable = false\nunavailable_reason = \"maintenance\"",
    );
    fs::write(&path, config).unwrap();
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {tail} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(
        text.contains(&format!("queue: still queued {head} for local")),
        "{text}"
    );
    assert_eq!(waiting(&sandbox), vec![head.clone()]);
    assert!(started_pane(&sandbox.project, &head).is_none());
    assert!(!telemetry_for(&sandbox, &head, "skip").is_empty());
}

/// The Critic of the seat-limit tests: `seat-b` is excluded by the flag, so
/// `seat-a` is the only seat it may ever run on.
fn critic_on_seat_a(sandbox: &Sandbox, extra: &[&str]) -> Output {
    let mut args = vec![
        "Review the local project",
        "--role",
        "critic",
        "--exclude-vendor",
        "seat-b",
        "--yes",
    ];
    args.extend_from_slice(extra);
    dispatch(sandbox, &args)
}

/// The reasons `task`'s telemetry records it was skipped for, in order.
fn skip_reasons(sandbox: &Sandbox, task: &str) -> Vec<String> {
    telemetry_for(sandbox, task, "skip")
        .iter()
        .map(|line| line["reason"].as_str().unwrap().to_string())
        .collect()
}

const SEAT_A_FULL: &str = "[seats.seat-a]\nmax_lanes = 1";

/// Leave `seat-a`'s pool with `percent_left` of its five-hour window.
fn set_seat_a_quota(sandbox: &Sandbox, percent_left: f64) {
    let now = mv_core::time::now_utc();
    mv_state::gauge::with_locked(&sandbox.root.join("runtime"), |map| {
        map.insert(
            "vendor-a:1".into(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("vendor-a".into()),
                percent_left: Some(percent_left),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(
                    now + time::Duration::hours(2),
                )),
                window_minutes: Some(300),
                ..Default::default()
            },
        );
    })
    .unwrap();
}

/// The fleet has room, the only seat the dispatch may use does not. Revert:
/// drop the `SeatsFull` wrap in `resolve_planned` and the dispatch exits 3;
/// drop `record_wait` and the ticket has no reason before the first drain;
/// lose `exclude_vendor` on the way and it starts on the free `seat-b`.
#[test]
fn a_dispatch_at_its_seats_cap_queues_with_the_cause_and_starts_when_the_seat_frees() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 10, SEAT_A_FULL, "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&critic_on_seat_a(&sandbox, &[]));
    let cause = "seat-b excluded by --exclude-vendor; seat-a at its cap 1/1";
    assert_eq!(skip_reasons(&sandbox, &task), [cause]);
    let listed = stdout(&sandbox.cli(&["queue"]));
    assert!(listed.contains(cause), "{listed}");
    assert!(started_pane(&sandbox.project, &task).is_none());

    // Still full: the drain gives the same reason and records it once.
    let text = stdout(&reconcile(&sandbox));
    assert!(
        text.contains(&format!("queue: still queued {task} for local ({cause})")),
        "{text}"
    );
    assert_eq!(skip_reasons(&sandbox, &task), [cause]);

    free_fleet(&sandbox);
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {task} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(waiting(&sandbox).is_empty());
    let log = routing_log(&sandbox.project);
    assert!(log.contains("account=seat-a"), "{log}");
    assert!(!log.contains("account=seat-b"), "{log}");
}

/// Revert: drop `Cause::Draining` from `seats_to_wait_for`, or re-plan the
/// ticket with the quota snapshot still in force, and the dispatch exits 3.
#[test]
fn a_dispatch_at_its_seats_quota_ceiling_queues_and_starts_when_quota_returns() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 10, "", "");
    set_seat_a_quota(&sandbox, 2.0);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    assert_eq!(
        skip_reasons(&sandbox, &task),
        ["seat-a at its quota ceiling 93%"]
    );

    set_seat_a_quota(&sandbox, 80.0);
    let output = reconcile(&sandbox);
    assert!(
        stdout(&output).contains(&format!("queue: started {task} for local")),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
}

/// Revert: return `Ok(None)` from `enqueue` when the capacity-blind re-plan
/// finds the seats full and this dispatch refuses at the fleet cap instead.
#[test]
fn a_full_fleet_whose_seat_is_also_full_queues_naming_the_seat() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, SEAT_A_FULL, "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    assert_eq!(skip_reasons(&sandbox, &task), ["seat-a at its cap 1/1"]);
}

/// What still refuses. Revert: ignore `no_queue` in the seat gate, or park
/// every exhausted chain, and one of these leaves a ticket.
#[test]
fn no_queue_and_an_all_excluded_chain_still_refuse_at_the_seats() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 10, SEAT_A_FULL, "");
    fill_fleet(&sandbox, 1);

    let refused = critic_on_seat_a(&sandbox, &["--no-queue"]);
    assert_code(&refused, 3);
    let error = stderr(&refused);
    assert!(
        error.contains(
            "No seat was admitted: seat-b excluded by --exclude-vendor; seat-a at its cap 1/1\n"
        ),
        "{error}"
    );
    // Both configured seats are in the chain, so none outside it had room.
    assert!(!error.contains("route by path"), "{error}");

    let excluded = critic_on_seat_a(&sandbox, &["--exclude-vendor", "seat-a"]);
    assert_code(&excluded, 3);
    assert!(waiting(&sandbox).is_empty());
}

/// Revert: drop the `max_per_project` check from `choose` and the older
/// `local` ticket takes the slot while `local` already holds a worker.
#[test]
fn a_project_at_its_limit_yields_the_slot_to_another_project() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 2, "", "");
    // `local` holds one fleet worker; `shared` holds the other slot.
    running_lane(
        &sandbox.project,
        "local",
        "20261208-scout-eeeee0",
        "local-scou-eeeee0",
    );
    fill_fleet(&sandbox, 1);
    let local = queued_task(&scout(&sandbox, "Inspect the local project"));
    let shared = queued_task(&dispatch_in(
        &sandbox,
        &sandbox.recipient,
        &["Inspect the shared project", "--role", "scout", "--yes"],
    ));
    assert_eq!(waiting(&sandbox), vec![local.clone(), shared.clone()]);

    free_fleet(&sandbox);
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {shared} for shared")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(
        started_pane(&sandbox.recipient, &shared).is_some(),
        "{text}"
    );
    assert!(started_pane(&sandbox.project, &local).is_none(), "{text}");
    assert_eq!(waiting(&sandbox), vec![local.clone()]);
    assert!(telemetry_for(&sandbox, &local, "skip")
        .iter()
        .any(|line| line["reason"] == "fairness"));
}

/// Card 20261225-b-7005f3. Revert: let `RealDrainHost::probe` report a
/// ticket at its own project's `max_slots` as ready and `local`'s last skip
/// reads "fairness" instead of its ceiling.
#[test]
fn a_head_at_its_project_ceiling_leaves_the_slot_to_another_project() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 2, "", "max_slots = 1");
    // `local` is at its ceiling; `shared` holds the other fleet slot.
    running_lane(
        &sandbox.project,
        "local",
        "20261208-scout-eeeee0",
        "local-scou-eeeee0",
    );
    fill_fleet(&sandbox, 1);
    let local = queued_task(&scout(&sandbox, "Inspect the local project"));
    let shared = queued_task(&dispatch_in(
        &sandbox,
        &sandbox.recipient,
        &["Inspect the shared project", "--role", "scout", "--yes"],
    ));

    free_fleet(&sandbox);
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {shared} for shared")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(started_pane(&sandbox.project, &local).is_none(), "{text}");
    let skips = telemetry_for(&sandbox, &local, "skip");
    assert!(!skips.is_empty(), "{text}");
    assert!(
        skips.iter().all(|line| line["reason"] != "fairness"),
        "{skips:?}"
    );
    assert_eq!(waiting(&sandbox), [local]);
}

/// Card 20261225-b-7005f3: `local` runs two lanes at `max_slots = 2`, and
/// one already wrote its status but is still working, so the reconcile
/// ahead of the drain leaves it unrecorded. Fleet slots are free, yet the
/// ticket must wait. Revert: free a project slot on the status file alone
/// in `live_project_open` and the drain starts a third lane.
#[test]
fn a_project_at_its_ceiling_with_a_finishing_lane_starts_nothing_until_it_settles() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 4, "", "max_slots = 2");
    running_lane(
        &sandbox.project,
        "local",
        "20261208-scout-eeeee0",
        "local-scou-eeeee0",
    );
    let finishing = "20261208-scout-eeeee1";
    let agent = "local-scou-eeeee1";
    running_lane(&sandbox.project, "local", finishing, agent);
    let workspace = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        "finishing",
        "--cwd",
        sandbox.root.to_str().unwrap(),
    ]);
    let workspace: Value = serde_json::from_slice(&workspace.stdout).unwrap();
    let pane = workspace["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap();
    sandbox.herdr(&["agent", "start", agent, "--pane", pane, "--kind", "codex"]);
    set_listed_agents_status(&sandbox, "working");
    let mut log = routing_log(&sandbox.project);
    log.push_str(&format!(
        "{}\tevent=started\ttask={finishing}\tpane={pane}\n",
        lane_stamp()
    ));
    fs::write(sandbox.project.join(".multiverse/routing.log"), log).unwrap();
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));

    finish_lane(&sandbox.project, finishing);
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(started_pane(&sandbox.project, &task).is_none(), "{text}");
    assert_eq!(waiting(&sandbox).as_slice(), std::slice::from_ref(&task));
    let skips = telemetry_for(&sandbox, &task, "skip");
    assert!(
        skips.iter().any(|line| line["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("its ceiling is 2"))),
        "{skips:?}"
    );

    // The lane settles, so its slot is free.
    set_listed_agents_status(&sandbox, "done");
    let output = reconcile(&sandbox);
    assert!(
        started_pane(&sandbox.project, &task).is_some(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(waiting(&sandbox).is_empty());
}

/// Card 20261219-b-fffec3: the drain is fleet-wide, so a reconcile run
/// inside `shared` also walks `local`'s ticket, which yields its slot.
/// That skip must not print as `shared`'s own: revert the scope fold and
/// the bare "still queued" line for `local`'s ticket prints here.
#[test]
fn a_reconcile_in_one_project_folds_another_projects_still_queued_ticket() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 2, "", "");
    running_lane(
        &sandbox.project,
        "local",
        "20261208-scout-eeeee0",
        "local-scou-eeeee0",
    );
    fill_fleet(&sandbox, 1);
    let local = queued_task(&scout(&sandbox, "Inspect the local project"));
    let shared = queued_task(&dispatch_in(
        &sandbox,
        &sandbox.recipient,
        &["Inspect the shared project", "--role", "scout", "--yes"],
    ));

    free_fleet(&sandbox);
    let output = sandbox.cli_in(&sandbox.recipient, &["tasks", "--reconcile"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {shared} for shared")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(!text.contains(&local), "{text}");
    assert!(
        text.contains("queue: 1 ticket for another project still queued (see `multiverse queue`)"),
        "{text}"
    );
    assert_eq!(waiting(&sandbox), vec![local.clone()]);
}

/// Revert: count an `own:` ticket against fleet room (or skip the
/// re-plan's own-queue check) and it starts while its own queue is full.
#[test]
fn own_queue_tickets_wait_for_their_own_queue_not_fleet_room() {
    let sandbox = Sandbox::new();
    configure(
        &sandbox,
        2,
        "",
        "queue = \"own\"\nmax_lanes = 1\nseat = \"seat-a\"",
    );
    // One on-pin lane fills `local`'s own queue; the fleet is empty.
    let own_log = sandbox.project.join(".multiverse/routing.log");
    running_lane(
        &sandbox.project,
        "local",
        "20261208-scout-aaaaaa",
        "local-scou-sa",
    );
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    let ticket: Value = serde_json::from_slice(
        &fs::read(
            queue_dir(&sandbox)
                .join("tickets")
                .join(format!("000000000001-{task}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ticket["pool"], "own:local");

    let output = reconcile(&sandbox);
    assert!(
        started_pane(&sandbox.project, &task).is_none(),
        "{}",
        stdout(&output)
    );
    assert_eq!(waiting(&sandbox), vec![task.clone()]);

    // Its own queue frees up: now it starts.
    fs::remove_file(own_log).unwrap();
    let output = reconcile(&sandbox);
    assert!(
        started_pane(&sandbox.project, &task).is_some(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(waiting(&sandbox).is_empty());
}

/// Card 20261225-b-cca716: `local`'s one own-queue lane wrote its status but
/// is still working, so the reconcile ahead of the drain leaves it
/// unrecorded. The ticket must wait, whether `max_lanes` or `seat_caps` is
/// what the lane fills. Revert: count only tasks with no status file in
/// `worker_lanes` and the drain starts a second lane.
#[test]
fn an_own_queue_with_a_finishing_lane_starts_nothing_until_it_settles() {
    for (placement, full) in [
        (
            "queue = \"own\"\nmax_lanes = 1\nseat = \"seat-a\"",
            "own queue local 1/1",
        ),
        (
            "queue = \"own\"\nmax_lanes = 3\nseat = \"seat-a\"\nseat_caps = { seat-a = 1 }",
            "seat-a at its cap 1/1",
        ),
    ] {
        let sandbox = Sandbox::new();
        // Enqueue against a full `max_lanes` in both cases; `placement` is
        // what the drain then plans under.
        configure(
            &sandbox,
            4,
            "",
            "queue = \"own\"\nmax_lanes = 1\nseat = \"seat-a\"",
        );
        let finishing = "20261208-scout-eeeee1";
        let agent = "local-scou-eeeee1";
        running_lane(&sandbox.project, "local", finishing, agent);
        let workspace = sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            "finishing",
            "--cwd",
            sandbox.root.to_str().unwrap(),
        ]);
        let workspace: Value = serde_json::from_slice(&workspace.stdout).unwrap();
        let pane = workspace["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap();
        sandbox.herdr(&["agent", "start", agent, "--pane", pane, "--kind", "codex"]);
        set_listed_agents_status(&sandbox, "working");
        let mut log = routing_log(&sandbox.project);
        log.push_str(&format!(
            "{}\tevent=started\ttask={finishing}\tpane={pane}\n",
            lane_stamp()
        ));
        fs::write(sandbox.project.join(".multiverse/routing.log"), log).unwrap();
        let task = queued_task(&scout(&sandbox, "Inspect the local project"));
        configure(&sandbox, 4, "", placement);

        finish_lane(&sandbox.project, finishing);
        let output = reconcile(&sandbox);
        let text = stdout(&output);
        assert!(started_pane(&sandbox.project, &task).is_none(), "{text}");
        assert_eq!(waiting(&sandbox).as_slice(), std::slice::from_ref(&task));
        let skips = telemetry_for(&sandbox, &task, "skip");
        assert!(
            skips.iter().any(|line| line["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains(full))),
            "{placement}: {skips:?}"
        );

        // The lane settles, so its own-queue lane is free.
        set_listed_agents_status(&sandbox, "done");
        let output = reconcile(&sandbox);
        assert!(
            started_pane(&sandbox.project, &task).is_some(),
            "{}\n{}",
            stdout(&output),
            stderr(&output)
        );
        assert!(waiting(&sandbox).is_empty());
    }
}

/// Revert: skip `queue.lock` around the start (or re-plan from a snapshot
/// read before the lock) and both drains start a ticket into the one slot.
///
/// Two drains both take `queue.lock` (a cross-process flock in
/// `mv-engine/src/queue.rs` around `start_next`), so they serialize even
/// without `dispatch.lock`. A revert that drops the drain's fleet lock
/// still passes here. That revert is named by
/// [`drain_and_live_dispatch_with_one_free_slot_start_exactly_one`].
///
/// The started worker must stay unfinished for the whole test. The fake
/// Herdr completes a prompt naming an existing brief at once: it writes
/// that task's `status` and `result.md`. A drain delivers its prompt after
/// both locks drop, so a drain counting after that point would correctly
/// see a finished worker and a free slot. The wrapper replaces the brief
/// text in every `agent prompt` call, so the started lane stays listed
/// with no status file and holds the one slot however the drains
/// interleave.
#[test]
fn two_concurrent_drains_with_one_free_slot_start_exactly_one() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let first = queued_task(&scout(&sandbox, "Inspect the local project"));
    let second = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);
    let herdr = herdr_wrapper(
        &sandbox,
        "unfinished-prompt-herdr.sh",
        r#"if [ "$1" = agent ] && [ "$2" = prompt ]; then
  for arg do
    shift
    case $arg in
      *brief.md*) set -- "$@" "Begin." ;;
      *) set -- "$@" "$arg" ;;
    esac
  done
fi"#,
    );

    let spawn = || {
        KillOnDrop::new(
            sandbox
                .command(env!("CARGO_BIN_EXE_multiverse"))
                .env("HERDR_BIN_PATH", &herdr)
                .current_dir(&sandbox.project)
                .args(["tasks", "--reconcile"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let (a, b) = (spawn(), spawn());
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert_code(&a, 0);
    assert_code(&b, 0);

    let started = [&first, &second]
        .iter()
        .filter(|task| started_pane(&sandbox.project, task).is_some())
        .count();
    assert_eq!(
        started,
        1,
        "{}\n{}\n{}",
        stdout(&a),
        stdout(&b),
        routing_log(&sandbox.project)
    );
    assert_eq!(
        routing_log(&sandbox.project)
            .matches("\tevent=started\t")
            .count(),
        1
    );
    assert_eq!(waiting(&sandbox).len(), 1);

    // The premise held: the started lane never finished. A change to the
    // fake that completes it anyway would bring back a genuinely free slot.
    let lane = [&first, &second]
        .into_iter()
        .find(|task| started_pane(&sandbox.project, task).is_some())
        .expect("one lane started");
    let task_dir = sandbox.project.join(".multiverse/tasks").join(lane);
    assert!(
        task_dir.join("brief.md").is_file(),
        "{}",
        task_dir.display()
    );
    assert!(!task_dir.join("status").exists(), "{}", task_dir.display());
}

/// Revert: take `queue.lock` without `dispatch.lock` around the drain
/// start and a live `multiverse dispatch` into another project takes the
/// one free slot the drain has already counted, so two lanes start.
///
/// `max_concurrent` is fleet-wide, and `dispatch.lock` is the only lock a
/// drain and a live dispatch for different projects both hold around
/// their count and `record_dispatch`. The drain starts `local`'s ticket;
/// the live dispatch goes to `shared`, so each side has its own routing
/// log and project lock, task directory, checkout, and agent name. A live
/// dispatch takes `queue.lock` only when it is capped and enqueues.
///
/// Ordering, not a race. Under the drain's lock,
/// `runner::reserve_dispatch_at` writes the brief (`prepare`), lists agents
/// for name collisions, then calls `record_dispatch`, which makes the slot
/// visible to anyone else's count. The drain's count (`RealDrainHost::start`, which runs
/// `recheck_admission` itself) comes before that listing. The drain runs
/// alone first; the wrapper recognizes its pre-record listing by the
/// ticket's brief in `local` (`MV_RACE_SIDE=drain`), marks it, and parks
/// it there until the test writes the release file. Only then does the
/// test start the live dispatch, and it releases the drain once the live
/// dispatch exits, or after a third of `LOCK_ACQUIRE_TIMEOUT` (30s), so a
/// live dispatch still waiting on `dispatch.lock` gets it well before its
/// own acquire times out.
///
/// A live dispatch writes its brief before it takes the lock (card
/// `20261225-b-fcf91a`), so its first listing with a brief on disk is its
/// admission count. The wrapper marks one made while the drain is parked.
///
/// The drain must go first. A live dispatch holds `dispatch.lock` from
/// `lock_fleet` through `record_dispatch`, and the drain's
/// `recheck_admission` reads grant state through `grant_store::load`,
/// which takes `dispatch.lock` too. A drain that comes second therefore
/// waits behind the live record and counts a full fleet whether or not
/// its own round holds the fleet lock.
///
/// With the drain's fleet lock, the parked drain holds `dispatch.lock`,
/// so the live dispatch cannot count until the drain records; it is still
/// waiting when the drain is released, then counts `workers 1/1` and
/// queues its request. Without it, the live dispatch counts the free slot
/// while the drain is parked, records, starts in `shared`, and exits; the
/// released drain then records and starts `local`'s ticket too.
///
/// The started worker must stay unfinished for the same reason as
/// [`two_concurrent_drains_with_one_free_slot_start_exactly_one`]: the
/// wrapper rewrites every `agent prompt` brief to "Begin."
#[test]
fn drain_and_live_dispatch_with_one_free_slot_start_exactly_one() {
    use std::time::{Duration, Instant};

    /// Releases the parked drain on every path, a panic included, so its
    /// wrapper never waits out its own bound.
    struct ReleaseOnDrop<'a>(&'a Path);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            let _ = fs::write(self.0, b"");
        }
    }

    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let queued = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);
    let drain_brief = sandbox
        .project
        .join(".multiverse/tasks")
        .join(&queued)
        .join("brief.md");
    let live_tasks = sandbox.recipient.join(".multiverse/tasks");
    let arrived = sandbox.root.join("arrived-before-record");
    let release = sandbox.root.join("release-drain");
    let herdr = herdr_wrapper(
        &sandbox,
        "drain-vs-live-dispatch-herdr.sh",
        &format!(
            r#"if [ "$1" = agent ] && [ "$2" = prompt ]; then
  for arg do
    shift
    case $arg in
      *brief.md*) set -- "$@" "Begin." ;;
      *) set -- "$@" "$arg" ;;
    esac
  done
fi
if [ "$1" = agent ] && [ "$2" = list ] && [ ! -f '{arrived}-'"$MV_RACE_SIDE" ]; then
  case $MV_RACE_SIDE in
    drain)
      if [ -f '{drain_brief}' ]; then
        : > '{arrived}-drain'
        tries=0
        while [ ! -f '{release}' ] && [ "$tries" -lt 1200 ]; do
          [ -d '{root}' ] || exit 1
          sleep 0.05
          tries=$((tries + 1))
        done
      fi ;;
    live)
      for brief in '{live_tasks}'/*/brief.md; do
        if [ -f "$brief" ] && [ ! -f '{release}' ]; then : > '{arrived}-live'; fi
      done ;;
  esac
fi"#,
            arrived = arrived.display(),
            drain_brief = drain_brief.display(),
            live_tasks = live_tasks.display(),
            release = release.display(),
            root = sandbox.root.display(),
        ),
    );
    let marker = |side: &str| PathBuf::from(format!("{}-{side}", arrived.display()));
    let spawn = |side: &str, args: &[&str]| {
        KillOnDrop::new(
            sandbox
                .command(env!("CARGO_BIN_EXE_multiverse"))
                .env("HERDR_BIN_PATH", &herdr)
                .env("MV_RACE_SIDE", side)
                .current_dir(&sandbox.project)
                .args(args)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };

    // The drain alone: it counts the one free slot and parks before its
    // record.
    let mut drain = spawn("drain", &["tasks", "--reconcile"]);
    let _release = ReleaseOnDrop(&release);
    let guard = Instant::now() + support::HANG_GUARD;
    while !marker("drain").exists() {
        if drain.has_exited() {
            let output = drain.wait_with_output().unwrap();
            panic!(
                "the drain exited before its pre-record listing\nstdout:\n{}\nstderr:\n{}",
                stdout(&output),
                stderr(&output)
            );
        }
        assert!(
            Instant::now() < guard,
            "hang guard: the drain neither reached its pre-record listing nor exited \
             within {:?}",
            support::HANG_GUARD
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Then the live dispatch, while the drain is parked. Release the drain
    // when it exits, or before its fleet-lock acquire could time out.
    let recipient = sandbox.recipient.to_str().unwrap();
    let mut live = spawn(
        "live",
        &[
            "dispatch",
            recipient,
            "Inspect the shared project",
            "--role",
            "scout",
            "--timeout",
            "5",
            "--yes",
        ],
    );
    let deadline = Instant::now() + mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 3;
    let mut live_exited_while_parked = false;
    while Instant::now() < deadline {
        if live.has_exited() {
            live_exited_while_parked = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write(&release, b"").unwrap();
    let (drain, live) = (
        drain.wait_with_output().unwrap(),
        live.wait_with_output().unwrap(),
    );
    assert_code(&drain, 0);
    assert_code(&live, 0);

    let started_in = |root: &Path| -> Vec<String> {
        routing_log(root)
            .lines()
            .filter(|line| line.contains("\tevent=started\t"))
            .filter_map(|line| {
                line.split('\t')
                    .find_map(|field| field.strip_prefix("task="))
                    .map(str::to_owned)
            })
            .collect()
    };
    let (in_local, in_shared) = (
        started_in(sandbox.project.as_path()),
        started_in(sandbox.recipient.as_path()),
    );
    let context = format!(
        "queued {queued}; live exited while the drain was parked: \
         {live_exited_while_parked}\ndrain:\n{}{}\nlive:\n{}{}\n{}\n{}",
        stdout(&drain),
        stderr(&drain),
        stdout(&live),
        stderr(&live),
        routing_log(&sandbox.project),
        routing_log(&sandbox.recipient)
    );
    assert_eq!(in_local.len() + in_shared.len(), 1, "{context}");
    assert_eq!(in_local, vec![queued.clone()], "{context}");
    assert!(
        stdout(&drain).contains(&format!("queue: started {queued} for local")),
        "{context}"
    );

    // The premise held: the drain parked between its count and its record,
    // and the live dispatch could not finish, or even count under the lock,
    // until the drain was released.
    assert!(marker("drain").is_file(), "{context}");
    assert!(!live_exited_while_parked, "{context}");
    assert!(!marker("live").exists(), "{context}");

    // The live dispatch was refused by the fleet cap, not by an error: it
    // queued its request.
    assert_eq!(waiting(&sandbox), vec![queued_task(&live)], "{context}");

    let task_dir = sandbox.project.join(".multiverse/tasks").join(&queued);
    assert!(
        task_dir.join("brief.md").is_file(),
        "{}",
        task_dir.display()
    );
    assert!(!task_dir.join("status").exists(), "{}", task_dir.display());
}

/// Revert: drop `drop_reason`'s closed-card check and the ticket for a
/// closed card starts.
#[test]
fn a_ticket_for_a_closed_card_is_dropped_not_started() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    let added = sandbox.cli(&["backlog", "add", "Inspect the queued card"]);
    assert_code(&added, 0);
    let card = stdout(&added)
        .split_whitespace()
        .nth(1)
        .expect("added <id> to local")
        .to_string();
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, &card));
    let ticket: Value = serde_json::from_slice(
        &fs::read(
            queue_dir(&sandbox)
                .join("tickets")
                .join(format!("000000000001-{task}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ticket["card"], card.as_str());
    assert_code(
        &sandbox.cli(&["backlog", "done", &card, "--evidence", "closed elsewhere"]),
        0,
    );

    free_fleet(&sandbox);
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "queue: dropped {task} for local (card {card} is closed)"
        )),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(started_pane(&sandbox.project, &task).is_none());
    assert!(waiting(&sandbox).is_empty());
    assert!(!queue_dir(&sandbox)
        .join("requests")
        .join(format!("{task}.json"))
        .exists());
    assert_eq!(telemetry_for(&sandbox, &task, "drop").len(), 1);
}

/// Revert: drop the halt check from `RealDrainHost::blocked` and the halted
/// fleet starts the ticket.
#[test]
fn a_halted_fleet_starts_nothing_and_keeps_every_ticket() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    assert_code(&sandbox.cli(&["halt", "on", "--reason", "maintenance"]), 0);
    free_fleet(&sandbox);

    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert!(
        started_pane(&sandbox.project, &task).is_none(),
        "{}",
        stdout(&output)
    );
    assert_eq!(waiting(&sandbox), vec![task.clone()]);
    if output.status.success() {
        assert!(
            stdout(&output).contains("queue: nothing started (fleet halted)"),
            "{}",
            stdout(&output)
        );
    }
    assert!(telemetry_for(&sandbox, &task, "start").is_empty());

    let sweep = sandbox.cli(&["sweep"]);
    assert!(
        started_pane(&sandbox.project, &task).is_none(),
        "{}",
        stdout(&sweep)
    );
    assert_eq!(waiting(&sandbox), vec![task]);
}

/// Revert: drain before reconcile in `tasks` (or skip the drain there) and
/// the finished worker's slot is not reused by this run.
#[test]
fn a_finished_worker_reconciled_away_starts_the_next_ticket() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    let live = scout(&sandbox, "Inspect the local project");
    assert_code(&live, 0);
    let worker = routing_log(&sandbox.project)
        .lines()
        .find_map(|line| {
            line.contains("\tevent=dispatch\t")
                .then(|| line.split('\t').find_map(|f| f.strip_prefix("task=")))
                .flatten()
                .map(str::to_owned)
        })
        .expect("the live dispatch is recorded");
    let pane = started_pane(&sandbox.project, &worker).expect("the worker started");
    // Keep the live worker out of the next dispatch's pre-admission
    // reconcile so the fleet is still full when that dispatch runs.
    let task_dir = sandbox.project.join(".multiverse/tasks").join(&worker);
    let _ = fs::remove_file(task_dir.join("result.md"));
    let _ = fs::remove_file(task_dir.join("status"));
    set_listed_agents_status(&sandbox, "working");
    let task = queued_task(&scout(&sandbox, "Inspect the local project again"));

    // The worker finishes: terminal status, result, pane gone, no mail.
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("result.md"), "# Result\nDone.\n").unwrap();
    fs::write(task_dir.join("status"), "done\n").unwrap();
    sandbox.herdr(&["pane", "close", &pane]);

    let output = reconcile(&sandbox);
    assert!(
        started_pane(&sandbox.project, &task).is_some(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(waiting(&sandbox).is_empty());
}

/// Revert: gate the sweep drain on a listed Nexus (or on `HERDR_PANE_ID`)
/// and this tick starts nothing.
#[test]
fn a_sweep_tick_with_no_nexus_pane_starts_a_ticket() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .current_dir(&sandbox.root)
        .env_remove("HERDR_PANE_ID")
        .args(["sweep", "--tick"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("local: skipped (no Nexus)"), "{text}");
    assert!(
        text.contains(&format!("queue: started {task} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(started_pane(&sandbox.project, &task).is_some());
    assert!(waiting(&sandbox).is_empty());
}

/// Revert: return the refusal text instead of `critic-quota-floor` from
/// `drain_skip_reason`, or stop the drain at a skipped Critic, and this
/// assertion (or the Builder's start) fails.
#[test]
fn a_critic_below_the_review_floor_is_skipped_and_a_builder_behind_it_starts() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "[dispatch_quota]\nenabled = false", "");
    ignore_task_state(&sandbox);
    fill_fleet(&sandbox, 1);
    let critic = queued_task(&dispatch(
        &sandbox,
        &[
            "Review the local project",
            "--role",
            "critic",
            "--exclude-vendor",
            "seat-a",
            "--yes",
        ],
    ));
    let builder = queued_task(&dispatch(
        &sandbox,
        &["Build the local feature", "--role", "builder", "--yes"],
    ));

    // `seat-b`, the Critic's only non-author seat, drops below the 20%
    // review floor.
    let now = mv_core::time::now_utc();
    mv_state::gauge::with_locked(&sandbox.root.join("runtime"), |map| {
        map.insert(
            "vendor-b:1".into(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("vendor-b".into()),
                percent_left: Some(15.0),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(
                    now + time::Duration::hours(2),
                )),
                window_minutes: Some(300),
                ..Default::default()
            },
        );
    })
    .unwrap();
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {builder} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(
        text.contains(&format!(
            "queue: still queued {critic} for local (critic-quota-floor)"
        )),
        "{text}"
    );
    assert_eq!(waiting(&sandbox), vec![critic.clone()]);
    assert!(telemetry_for(&sandbox, &critic, "skip")
        .iter()
        .any(|line| line["reason"] == "critic-quota-floor"));
}

/// Revert: launch `build_brief(...).render()` instead of the frozen brief
/// (or rebuild the request without `reviewing`/`into`) and the started
/// task's brief no longer matches the frozen bytes.
#[test]
fn frozen_reviewing_and_into_survive_into_the_started_brief() {
    for (role, flag, task_text) in [
        ("critic", "--reviewing", "Review the lane"),
        ("builder", "--into", "Continue the lane work"),
    ] {
        let sandbox = Sandbox::new();
        configure(&sandbox, 1, "", "");
        let lane = settled_lane(&sandbox);
        fill_fleet(&sandbox, 1);
        let task = queued_task(&dispatch(
            &sandbox,
            &[task_text, "--role", role, flag, LANE, "--yes"],
        ));
        let frozen = fs::read_to_string(
            queue_dir(&sandbox)
                .join("briefs")
                .join(format!("{task}.md")),
        )
        .unwrap();
        free_fleet(&sandbox);

        let output = reconcile(&sandbox);
        assert!(
            started_pane(&sandbox.project, &task).is_some(),
            "{role}: {}\n{}",
            stdout(&output),
            stderr(&output)
        );
        // A Builder `--into` runs in the adopted lane; a reviewing Critic
        // in whichever checkout its launch chose.
        let brief = [lane.clone(), sandbox.project.clone()]
            .iter()
            .map(|root| root.join(".multiverse/tasks").join(&task).join("brief.md"))
            .find(|path| path.is_file())
            .map(|path| fs::read_to_string(path).unwrap())
            .unwrap_or_else(|| panic!("{role}: no started brief for {task}"));
        if role == "builder" {
            assert!(lane
                .join(".multiverse/tasks")
                .join(&task)
                .join("brief.md")
                .is_file());
        }
        assert_eq!(brief, frozen, "{role}");
        if role == "critic" {
            assert!(brief.contains(&format!("### Lane {LANE}")), "{brief}");
        } else {
            assert!(brief.contains(&lane.display().to_string()), "{brief}");
        }
    }
}

/// Revert: drop the Nexus preference from `drain_pane_placement` (or place
/// beside `HERDR_PANE_ID`) and the ticket opens elsewhere.
#[test]
fn a_drained_ticket_opens_beside_its_projects_nexus_pane() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 2, "", "");
    fill_fleet(&sandbox, 2);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    let project = sandbox.project.to_str().unwrap();
    let workspace = |label: &str| -> String {
        let created = sandbox.herdr(&[
            "workspace",
            "create",
            "--label",
            label,
            "--cwd",
            project,
            "--no-focus",
        ]);
        let created: Value = serde_json::from_slice(&created.stdout).unwrap();
        created["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let _plain = workspace("plain");
    let nexus = workspace("nexus");
    sandbox.herdr(&[
        "agent",
        "start",
        "local-nexu-sa",
        "--pane",
        &nexus,
        "--kind",
        "codex",
    ]);
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let pane = started_pane(&sandbox.project, &task)
        .unwrap_or_else(|| panic!("{}\n{}", stdout(&output), stderr(&output)));
    let nexus_workspace = nexus.split(':').next().unwrap();
    assert!(
        pane.starts_with(&format!("{nexus_workspace}:")),
        "{pane} is not beside {nexus}"
    );
    assert_ne!(pane, nexus);
}

/// Revert: fall back to `HERDR_PANE_ID` (or refuse) when no pane is in the
/// project, and the ticket opens beside the caller or never starts.
#[test]
fn a_drained_ticket_with_no_project_pane_opens_a_new_workspace() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let pane = started_pane(&sandbox.project, &task)
        .unwrap_or_else(|| panic!("{}\n{}", stdout(&output), stderr(&output)));
    let state = fake_state(&sandbox);
    let workspace = state["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["label"] == "local")
        .unwrap_or_else(|| panic!("no `local` workspace: {state}"));
    let id = workspace["workspace_id"].as_str().unwrap();
    assert!(pane.starts_with(&format!("{id}:")), "{pane} is not in {id}");
    assert!(!pane.starts_with("w52:"), "{pane} opened beside the caller");
}

/// Card 20261225-b-244a2f: a start that fails closes the workspace it
/// opened, so no other ticket may be placed there while it can still fail.
/// Revert the `round_workspace_panes` check in `RealDrainHost::start` and
/// the second ticket is dispatched into that workspace before the first has
/// started.
#[test]
fn a_second_ticket_waits_for_the_new_workspace_its_project_just_got() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 2, "", "");
    fill_fleet(&sandbox, 2);
    let first = queued_task(&scout(&sandbox, "Inspect the local project"));
    let second = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let log = routing_log(&sandbox.project);
    let context = format!("{}\n{}\n{log}", stdout(&output), stderr(&output));
    let pane = |task: &str| {
        started_pane(&sandbox.project, task).unwrap_or_else(|| panic!("{task}: {context}"))
    };
    let (first_pane, second_pane) = (pane(&first), pane(&second));
    assert_eq!(
        first_pane.split(':').next(),
        second_pane.split(':').next(),
        "one workspace for both: {context}"
    );
    let started = log.find(&format!("event=started\ttask={first}\t"));
    let dispatched = log.find(&format!("event=dispatch\ttask={second}\t"));
    assert!(started.is_some() && started < dispatched, "{context}");
    assert!(
        !telemetry(&sandbox)
            .iter()
            .any(|line| line["event"] == "skip"),
        "waiting for the next round is not a skip: {context}"
    );
}

/// Revert: make `start_dispatch` place an empty pane id the way
/// `NewWorkspace` does and this live dispatch starts without a pane.
#[test]
fn a_live_dispatch_without_herdr_pane_id_is_still_refused() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .current_dir(&sandbox.project)
        .env_remove("HERDR_PANE_ID")
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect the local project",
            "--role",
            "scout",
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("HERDR_PANE_ID"),
        "{}",
        stderr(&output)
    );
    assert!(!routing_log(&sandbox.project).contains("\tevent=started\t"));
}

/// Revert: drop `queue_timer_warning` from `check` (or ignore the
/// installed timer files, or `enabled = false`) and one of these three
/// runs disagrees.
#[test]
fn check_warns_when_the_queue_is_on_and_the_sweep_timer_is_missing() {
    let sandbox = Sandbox::new();
    let combined = |output: &Output| format!("{}{}", stdout(output), stderr(output));

    let missing = sandbox.cli(&["check"]);
    assert!(
        combined(&missing).contains("`multiverse timer install`"),
        "{}",
        combined(&missing)
    );

    // Both platforms' timer files, as `timer install` writes them.
    let home = sandbox.root.join("home");
    let agents = home.join("Library/LaunchAgents");
    fs::create_dir_all(&agents).unwrap();
    fs::write(agents.join("multiverse.sweep-tick.plist"), "<plist/>\n").unwrap();
    let units = home.join(".config/systemd/user");
    fs::create_dir_all(&units).unwrap();
    for unit in ["service", "timer"] {
        fs::write(units.join(format!("multiverse-sweep-tick.{unit}")), "\n").unwrap();
    }
    let installed = sandbox.cli(&["check"]);
    assert!(
        !combined(&installed).contains("timer install"),
        "{}",
        combined(&installed)
    );
    assert_eq!(installed.status.code(), missing.status.code());

    fs::remove_dir_all(&agents).unwrap();
    fs::remove_dir_all(&units).unwrap();
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{config}\n[queue]\nenabled = false\n")).unwrap();
    let disabled = sandbox.cli(&["check"]);
    assert!(
        !combined(&disabled).contains("timer install"),
        "{}",
        combined(&disabled)
    );
    assert_eq!(disabled.status.code(), missing.status.code());
}

/// The repository fake Herdr the sandbox points `HERDR_BIN_PATH` at.
fn repository_fake_herdr(sandbox: &Sandbox) -> PathBuf {
    sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| key.to_str() == Some("HERDR_BIN_PATH"))
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .expect("the sandbox points HERDR_BIN_PATH at the repository fake")
}

/// A `HERDR_BIN_PATH` wrapper: `body` (POSIX sh, `$REAL` names the
/// repository fake) runs first; every call it does not answer is exec'd
/// to the fake unchanged.
fn herdr_wrapper(sandbox: &Sandbox, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = sandbox.root.join(name);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nREAL='{}'\n{body}\nexec \"$REAL\" \"$@\"\n",
            repository_fake_herdr(sandbox).display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// `tasks --reconcile` against `herdr` instead of the plain fake.
fn reconcile_with_herdr(sandbox: &Sandbox, herdr: &Path) -> Output {
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", herdr)
        .args(["tasks", "--reconcile"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    output
}

/// Every workspace label the fake Herdr holds; none before its first write.
fn workspace_labels(sandbox: &Sandbox) -> Vec<String> {
    let Ok(bytes) = fs::read(sandbox.root.join("fake-herdr.json")) else {
        return Vec::new();
    };
    let state: Value = serde_json::from_slice(&bytes).unwrap();
    state["workspaces"]
        .as_array()
        .map(|workspaces| {
            workspaces
                .iter()
                .filter_map(|workspace| workspace["label"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Finding 1: a start that fails after `prepare` created the writer lane
/// and before `record_dispatch` (its frozen `--input` is gone) records
/// nothing. Revert the rollback in `runner::prepare_tentative_lane` and the
/// lane and branch stay; revert `clear_crashed_lane` too and the retry is
/// refused as `already in use` on every drain.
#[test]
fn an_unrecorded_start_failure_rolls_back_and_the_retry_keeps_the_ticket_id() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    ignore_task_state(&sandbox);
    fill_fleet(&sandbox, 1);
    let input = sandbox.root.join("notes.md");
    fs::write(&input, "notes\n").unwrap();
    let task = queued_task(&dispatch(
        &sandbox,
        &[
            "Build the local feature",
            "--role",
            "builder",
            "--input",
            input.to_str().unwrap(),
            "--yes",
        ],
    ));
    fs::remove_file(&input).unwrap();
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "queue: still queued {task} for local (could not start:"
        )),
        "{text}\n{}",
        stderr(&output)
    );
    assert_eq!(waiting(&sandbox), vec![task.clone()]);
    assert!(!routing_log(&sandbox.project).contains(&format!("task={task}")));
    assert!(!sandbox
        .project
        .join(".multiverse/worktrees")
        .join(&task)
        .exists());
    assert!(!mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .branch_exists(&task)
        .unwrap());

    fs::write(&input, "notes\n").unwrap();
    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {task} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(started_pane(&sandbox.project, &task).is_some(), "{text}");
    assert!(!routing_log(&sandbox.project).contains(&format!("task={task}-2")));
    assert!(waiting(&sandbox).is_empty());
}

/// Finding 1: a task directory an unrecorded start of this very ticket
/// left (a crash between `write_brief` and `record_dispatch`) is the
/// ticket's own. Revert the pre-start discard and the ticket is refused as
/// `already in use` forever.
#[test]
fn a_tickets_own_unrecorded_leftovers_do_not_refuse_it() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    let frozen = fs::read_to_string(
        queue_dir(&sandbox)
            .join("briefs")
            .join(format!("{task}.md")),
    )
    .unwrap();
    let leftover = sandbox.project.join(".multiverse/tasks").join(&task);
    fs::create_dir_all(&leftover).unwrap();
    fs::write(leftover.join("brief.md"), "# an earlier attempt\n").unwrap();
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    assert!(
        started_pane(&sandbox.project, &task).is_some(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(
        fs::read_to_string(leftover.join("brief.md")).unwrap(),
        frozen
    );
    assert!(!routing_log(&sandbox.project).contains(&format!("task={task}-2")));
    assert!(waiting(&sandbox).is_empty());
}

/// A queued Builder ticket whose earlier start died between `prepare` and
/// `record_dispatch`: its fresh lane holds the state marker, the `--input`
/// copy, the launch id and the frozen brief, and nothing is recorded.
/// Returns the ticket's task id and that lane.
fn crashed_writer_start(sandbox: &Sandbox) -> (String, PathBuf) {
    configure(sandbox, 1, "", "");
    ignore_task_state(sandbox);
    fill_fleet(sandbox, 1);
    let input = sandbox.root.join("notes.md");
    fs::write(&input, "notes\n").unwrap();
    let task = queued_task(&dispatch(
        sandbox,
        &[
            "Build the local feature",
            "--role",
            "builder",
            "--input",
            input.to_str().unwrap(),
            "--yes",
        ],
    ));
    let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .create(&task, "HEAD")
        .unwrap()
        .path;
    let inputs = lane.join(".multiverse/inputs").join(&task);
    fs::create_dir_all(&inputs).unwrap();
    fs::copy(&input, inputs.join("notes.md")).unwrap();
    let task_dir = lane.join(".multiverse/tasks").join(&task);
    fs::create_dir_all(&task_dir).unwrap();
    mv_state::tasks::write_launch_id(&task_dir).unwrap();
    fs::copy(
        queue_dir(sandbox).join("briefs").join(format!("{task}.md")),
        task_dir.join("brief.md"),
    )
    .unwrap();
    free_fleet(sandbox);
    (task, lane)
}

/// Finding C3: revert the pre-start discard to an empty scaffold and the
/// crashed lane's own marker reads as uncommitted changes, so the ticket
/// is skipped on every drain.
#[test]
fn a_crashed_writer_start_does_not_strand_its_ticket() {
    let sandbox = Sandbox::new();
    let (task, lane) = crashed_writer_start(&sandbox);
    let old_id = mv_state::tasks::read_launch_id(&lane.join(".multiverse/tasks").join(&task));
    assert!(old_id.is_some());

    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!("queue: started {task} for local")),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(started_pane(&sandbox.project, &task).is_some(), "{text}");
    assert_ne!(
        mv_state::tasks::read_launch_id(&lane.join(".multiverse/tasks").join(&task)),
        old_id,
        "the ticket starts in a fresh lane"
    );
    assert!(!routing_log(&sandbox.project).contains(&format!("task={task}-2")));
    assert!(waiting(&sandbox).is_empty());
}

/// Finding C3's limit: only what the crashed start itself wrote is exempt.
/// Exempt by path instead of by bytes and the edited file is destroyed.
#[test]
fn a_crashed_writer_lane_with_other_content_is_kept() {
    for changed in ["marker", "brief", "input", "other"] {
        let sandbox = Sandbox::new();
        let (task, lane) = crashed_writer_start(&sandbox);
        let state = lane.join(".multiverse");
        let path = match changed {
            "marker" => state.join(".gitignore"),
            "brief" => state.join("tasks").join(&task).join("brief.md"),
            "input" => state.join("inputs").join(&task).join("notes.md"),
            _ => state.join("tasks").join(&task).join("result.md"),
        };
        fs::write(&path, "*\nsomeone's own words\n").unwrap();

        let output = reconcile(&sandbox);
        let text = stdout(&output);
        assert!(
            text.contains(&format!(
                "queue: still queued {task} for local (leftovers of an earlier start:"
            )),
            "{changed}: {text}\n{}",
            stderr(&output)
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "*\nsomeone's own words\n",
            "{changed}"
        );
        assert_eq!(
            waiting(&sandbox).as_slice(),
            std::slice::from_ref(&task),
            "{changed}"
        );
        assert!(started_pane(&sandbox.project, &task).is_none(), "{text}");
    }
}

/// Exercise both queue cleanup decisions with a log that cannot be read.
/// A directory at the log path fails even for users that ignore file modes.
fn unreadable_routing_log_keeps_queue_artifacts(into: bool, after_brief: bool) {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    let lane = into.then(|| settled_lane(&sandbox));
    let input = sandbox.root.join("notes.md");
    fs::write(&input, "input to preserve\n").unwrap();
    fill_fleet(&sandbox, 1);
    let mut args = vec![
        "Inspect the queued work",
        "--role",
        if into { "builder" } else { "scout" },
        "--input",
        input.to_str().unwrap(),
        "--yes",
    ];
    if into {
        args.extend(["--into", LANE]);
    }
    let task = queued_task(&dispatch(&sandbox, &args));
    free_fleet(&sandbox);

    let state = sandbox.project.join(".multiverse");
    let mut directories = vec![
        state.join("tasks").join(&task),
        state.join("inputs").join(&task),
    ];
    if let Some(lane) = &lane {
        directories.extend([
            lane.join(".multiverse/tasks").join(&task),
            lane.join(".multiverse/inputs").join(&task),
        ]);
    }
    let cwd = lane.as_ref().unwrap_or(&sandbox.project);
    let brief = cwd.join(".multiverse/tasks").join(&task).join("brief.md");
    let log = state.join("routing.log");
    fs::create_dir_all(&state).unwrap();
    // Before start, retain a record naming the ticket, as well as its
    // artifacts. After prepare, let the id remain available until the hook.
    let record = if after_brief { "earlier-task" } else { &task };
    fs::write(
        &log,
        format!("2025-01-01T00:00:00Z\tevent=note\ttask={record}\n"),
    )
    .unwrap();
    let saved = sandbox.root.join("readable-routing.log");
    let quote = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    let output = if after_brief {
        let paths = directories
            .iter()
            .map(|path| quote(path))
            .collect::<Vec<_>>()
            .join(" ");
        let herdr = herdr_wrapper(
            &sandbox,
            "unreadable-log-herdr.sh",
            &format!(
                "if [ -f {brief} ] && [ -f {log} ]; then\n  \
                 mv {log} {saved} || exit 1\n  mkdir {log} || exit 1\n  \
                 for directory in {paths}; do\n    mkdir -p \"$directory\" || exit 1\n    \
                 printf '%s\\n' 'artifact to preserve' > \"$directory/keep.txt\" || exit 1\n  \
                 done\nfi",
                brief = quote(&brief),
                log = quote(&log),
                saved = quote(&saved),
            ),
        );
        reconcile_with_herdr(&sandbox, &herdr)
    } else {
        for directory in &directories {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join("keep.txt"), "artifact to preserve\n").unwrap();
        }
        fs::rename(&log, &saved).unwrap();
        fs::create_dir(&log).unwrap();
        let output = sandbox.cli(&["tasks", "--reconcile"]);
        assert_code(&output, 1);
        output
    };
    let dump = format!("{}\n{}", stdout(&output), stderr(&output));
    assert!(
        fs::read_to_string(&log).is_err(),
        "the log must be unreadable: {dump}"
    );
    for directory in &directories {
        assert_eq!(
            fs::read_to_string(directory.join("keep.txt"))
                .ok()
                .as_deref(),
            Some("artifact to preserve\n"),
            "{} must survive: {dump}",
            directory.display()
        );
    }
    if after_brief {
        assert!(brief.is_file(), "the prepared brief must survive: {dump}");
        if into {
            assert_eq!(
                fs::read_to_string(cwd.join(".multiverse/inputs").join(&task).join("notes.md"))
                    .unwrap(),
                "input to preserve\n"
            );
        }
    }
    assert_eq!(waiting(&sandbox), vec![task.clone()], "{dump}");
    if !after_brief {
        assert!(
            stderr(&output).contains("routing history unreadable"),
            "{dump}"
        );
        assert!(
            stderr(&output).contains(&log.display().to_string()),
            "{dump}"
        );
        assert!(
            telemetry_for(&sandbox, &task, "skip").is_empty(),
            "no drain on scoped failure: {dump}"
        );
        return;
    }
    assert!(
        stdout(&output).contains("routing log could not be read"),
        "{dump}"
    );
    assert!(
        telemetry_for(&sandbox, &task, "skip").iter().any(|line| {
            line["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("routing log could not be read"))
        }),
        "{dump}"
    );
}

/// A damaged project keeps its artifacts while a healthy completed worker
/// is reconciled. Unknown fleet occupancy prevents either queued start.
#[test]
fn fleet_reconcile_skips_unreadable_history_and_refuses_new_admission() {
    for named in [false, true] {
        let sandbox = Sandbox::new();
        configure(&sandbox, 1, "", "");
        fill_fleet(&sandbox, 1);
        let task = queued_task(&scout(&sandbox, "Inspect the damaged project"));
        let shared = queued_task(&dispatch_in(
            &sandbox,
            &sandbox.recipient,
            &["Inspect the healthy project", "--role", "scout", "--yes"],
        ));
        free_fleet(&sandbox);
        let state = sandbox.project.join(".multiverse");
        let artifacts = state.join("tasks").join(&task);
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join("keep.txt"), "preserve").unwrap();
        let log = state.join("routing.log");
        if log.exists() {
            fs::remove_file(&log).unwrap();
        }
        fs::create_dir(&log).unwrap();
        running_lane(
            &sandbox.recipient,
            "shared",
            "healthy-task",
            "shared-scou-healthy",
        );
        finish_lane(&sandbox.recipient, "healthy-task");
        let args: &[&str] = if named {
            &["tasks", "local", "shared", "--reconcile"]
        } else {
            &["tasks", "--reconcile"]
        };
        let agents_before: Value =
            serde_json::from_slice(&sandbox.herdr(&["agent", "list"]).stdout).unwrap();
        let output = sandbox.cli_in(&sandbox.root, args);
        assert_code(&output, 1);
        let dump = format!("{}\n{}", stdout(&output), stderr(&output));
        assert!(
            stderr(&output).contains("local: routing history unreadable"),
            "{dump}"
        );
        assert!(
            routing_log(&sandbox.recipient).contains("event=result\ttask=healthy-task"),
            "{dump}"
        );
        assert_eq!(
            waiting(&sandbox),
            vec![task.clone(), shared.clone()],
            "{dump}"
        );
        assert_eq!(
            fs::read_to_string(artifacts.join("keep.txt")).unwrap(),
            "preserve"
        );
        assert!(log.is_dir());
        assert!(
            started_pane(&sandbox.recipient, &shared).is_none(),
            "unknown fleet occupancy must refuse the healthy project's new work: {dump}"
        );
        let agents_after: Value =
            serde_json::from_slice(&sandbox.herdr(&["agent", "list"]).stdout).unwrap();
        assert_eq!(
            agents_after["result"]["agents"], agents_before["result"]["agents"],
            "no Herdr start: {agents_after}\n{dump}"
        );
    }
}

/// Revert the pre-start checked decision to `unwrap_or(false)` and the
/// reader's recorded task directory is deleted before a new start is tried.
#[test]
fn an_unreadable_routing_log_before_a_reader_start_keeps_artifacts() {
    unreadable_routing_log_keeps_queue_artifacts(false, false);
}

#[test]
fn an_unreadable_routing_log_before_an_into_start_keeps_artifacts() {
    unreadable_routing_log_keeps_queue_artifacts(true, false);
}

/// Revert the failed-start checked decision to `unwrap_or(false)` and the
/// prepared task directory is deleted after the routing-log append fails.
#[test]
fn an_unreadable_routing_log_after_a_reader_prepare_keeps_artifacts() {
    unreadable_routing_log_keeps_queue_artifacts(false, true);
}

#[test]
fn an_unreadable_routing_log_after_an_into_prepare_keeps_artifacts() {
    unreadable_routing_log_keeps_queue_artifacts(true, true);
}

/// Finding 2: a new workspace whose reply names no root pane. Revert the
/// `owned_workspace` close in `finalize_dispatch_attempt` and the `local`
/// workspace is left behind with nothing recording it.
#[test]
fn a_new_workspace_with_no_root_pane_is_closed_and_the_ticket_dropped() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);
    let herdr = herdr_wrapper(
        &sandbox,
        "no-root-pane-herdr.sh",
        r#"if [ "$1" = workspace ] && [ "$2" = create ]; then
  "$REAL" "$@" | sed 's/"root_pane"/"no_root_pane"/'
  exit 0
fi"#,
    );

    let output = reconcile_with_herdr(&sandbox, &herdr);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "queue: dropped {task} for local (failed to start:"
        )),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(
        !workspace_labels(&sandbox)
            .iter()
            .any(|label| label == "local"),
        "{:?}",
        workspace_labels(&sandbox)
    );
    let log = routing_log(&sandbox.project);
    assert!(
        log.lines()
            .any(|line| line.contains(&format!("task={task}\t"))
                && line.contains("state=failed-to-start")),
        "{log}"
    );
    assert!(started_pane(&sandbox.project, &task).is_none());
    assert!(waiting(&sandbox).is_empty());
}

/// A drain stopped right after it opened a workspace for a ticket. Revert
/// `RealDispatchStore::hold_interrupts` and the `local` workspace is left
/// behind with an idle pane.
#[test]
fn an_interrupted_drain_closes_the_workspace_it_opened() {
    use std::os::unix::process::ExitStatusExt;
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);
    // The wrapper's parent is the draining `multiverse`.
    let herdr = herdr_wrapper(
        &sandbox,
        "interrupting-herdr.sh",
        r#"if [ "$1" = workspace ] && [ "$2" = create ]; then
  "$REAL" "$@"
  kill -TERM $PPID
  sleep 0.2
  exit 0
fi"#,
    );

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr)
        .args(["tasks", "--reconcile"])
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(15), "{}", stderr(&output));
    let labels = workspace_labels(&sandbox);
    assert!(!labels.iter().any(|label| label == "local"), "{labels:?}");
    let log = routing_log(&sandbox.project);
    assert!(
        log.lines()
            .any(|line| line.contains(&format!("task={task}\t"))
                && line.contains("state=failed-to-start")
                && line.ends_with("reason=dispatch interrupted")),
        "{log}"
    );
    assert!(started_pane(&sandbox.project, &task).is_none());
}

/// Finding 3: a pane listing Herdr cannot give is not "no project pane".
/// Revert `drain_pane_placement`'s `?` on the listing and the ticket opens
/// a new `local` workspace instead of waiting.
#[test]
fn a_failed_placement_listing_opens_no_workspace_and_keeps_the_ticket() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    fill_fleet(&sandbox, 1);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);
    let herdr = herdr_wrapper(
        &sandbox,
        "no-pane-list-herdr.sh",
        r#"if [ "$1" = pane ] && [ "$2" = list ]; then
  echo 'pane list unavailable' >&2
  exit 1
fi"#,
    );

    let output = reconcile_with_herdr(&sandbox, &herdr);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "queue: still queued {task} for local (placement-unknown)"
        )),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(!workspace_labels(&sandbox)
        .iter()
        .any(|label| label == "local"));
    assert!(!routing_log(&sandbox.project).contains(&format!("task={task}")));
    assert_eq!(waiting(&sandbox), vec![task.clone()]);
    assert!(telemetry_for(&sandbox, &task, "skip")
        .iter()
        .any(|line| line["reason"] == "placement-unknown"));
}

/// Finding 4: a ticket whose id the routing log already records as
/// dispatched (an earlier start whose ticket removal failed). Revert the
/// `already_started` check in `start_next` and it is refused or started a
/// second time instead of removed.
#[test]
fn a_ticket_already_recorded_as_started_is_removed_not_started_again() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 2, "", "");
    fill_fleet(&sandbox, 2);
    let task = queued_task(&scout(&sandbox, "Inspect the local project"));
    free_fleet(&sandbox);
    running_lane(&sandbox.project, "local", &task, "local-scou-sa");

    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "queue: dropped {task} for local (already-started)"
        )),
        "{text}\n{}",
        stderr(&output)
    );
    assert!(waiting(&sandbox).is_empty());
    assert_eq!(
        routing_log(&sandbox.project)
            .matches(&format!("\tevent=dispatch\ttask={task}\t"))
            .count(),
        1
    );
    assert!(started_pane(&sandbox.project, &task).is_none());
    assert!(telemetry_for(&sandbox, &task, "drop")
        .iter()
        .any(|line| line["reason"] == "already-started"));
}

/// Finding (E): `has_commits` failing must fail closed, so the start
/// skips and the leftover branch is not `worktree remove --force`'d.
/// Revert `unwrap_or(false)` and an unrelated-history leftover branch is
/// reclaimed.
#[test]
fn a_has_commits_error_skips_the_ticket_and_keeps_the_leftover_branch() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    ignore_task_state(&sandbox);
    fill_fleet(&sandbox, 1);
    let input = sandbox.root.join("notes.md");
    fs::write(&input, "notes\n").unwrap();
    let task = queued_task(&dispatch(
        &sandbox,
        &[
            "Build the local feature",
            "--role",
            "builder",
            "--input",
            input.to_str().unwrap(),
            "--yes",
        ],
    ));
    git(
        &sandbox,
        &sandbox.project,
        &["checkout", "-q", "--orphan", "tmp-orphan"],
    );
    git(
        &sandbox,
        &sandbox.project,
        &["commit", "--allow-empty", "-qm", "unrelated history"],
    );
    git(
        &sandbox,
        &sandbox.project,
        &["branch", "-m", &format!("multiverse/{task}")],
    );
    git(&sandbox, &sandbox.project, &["checkout", "-q", "main"]);
    assert!(
        mv_state::worktrees::has_commits(&sandbox.project, &task).is_err(),
        "the leftover branch has no merge-base with HEAD"
    );
    free_fleet(&sandbox);

    let output = reconcile(&sandbox);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "queue: still queued {task} for local (leftovers of an earlier start:"
        )),
        "{text}\n{}",
        stderr(&output)
    );
    assert_eq!(waiting(&sandbox), vec![task.clone()]);
    assert!(
        mv_state::worktrees::Worktrees::new(&sandbox.project)
            .unwrap()
            .branch_exists(&task)
            .unwrap(),
        "the leftover branch must survive a has_commits error"
    );
    assert!(started_pane(&sandbox.project, &task).is_none(), "{text}");
}

/// Revert: drain's corrupt-ticket warning names only the store error, so
/// the operator is not told `multiverse queue cancel <id>`.
#[test]
fn drain_warns_to_cancel_a_corrupt_ticket() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "");
    let task = "20261209-builder-aaaaaa";
    let tickets = queue_dir(&sandbox).join("tickets");
    fs::create_dir_all(&tickets).unwrap();
    let path = tickets.join(format!("000000000003-{task}.json"));
    fs::write(&path, "{").unwrap();
    let output = sandbox.cli(&["tasks", "--reconcile"]);
    let err = stderr(&output);
    assert!(
        err.contains(&format!("recover with `multiverse queue cancel {task}`")),
        "{err}"
    );
    assert!(path.exists(), "drain must not remove the corrupt ticket");
    assert!(started_pane(&sandbox.project, task).is_none());
}

/// A failed worktree preparation replaces the log after the ticket was
/// picked. The queue's failure cleanup must leave the half-created lane and
/// ticket intact, and must not wait for a FIFO writer.
#[test]
fn queued_failure_cleanup_keeps_leftovers_when_history_is_replaced() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    for replacement in ["symlink", "fifo"] {
        let sandbox = Sandbox::new();
        configure(&sandbox, 1, "", "");
        ignore_task_state(&sandbox);
        fill_fleet(&sandbox, 1);
        let task = queued_task(&dispatch(
            &sandbox,
            &[
                "Build the local project",
                "--role",
                "builder",
                "--scope",
                "README.md",
                "--yes",
            ],
        ));
        free_fleet(&sandbox);
        let other = sandbox.root.join("unrelated.log");
        fs::write(&other, "unrelated history\n").unwrap();
        let log = sandbox.project.join(".multiverse/routing.log");
        let replace = if replacement == "symlink" {
            format!("ln -s '{}' '{}'", other.display(), log.display())
        } else {
            format!("mkfifo '{}'", log.display())
        };
        let hook = sandbox.project.join(".git/hooks/post-checkout");
        fs::write(&hook, format!(
            "#!/bin/sh\ncase \"$PWD\" in\n */.multiverse/worktrees/*)\n {replace} || exit 2\n exit 1\n ;;\nesac\nexit 0\n"
        )).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = KillOnDrop::new(
            sandbox
                .command(env!("CARGO_BIN_EXE_multiverse"))
                .args(["sweep"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while !child.has_exited() {
            assert!(
                Instant::now() < deadline,
                "{replacement}: cleanup blocked on replaced history"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert_code(&output, 0);
        assert_eq!(
            waiting(&sandbox).as_slice(),
            std::slice::from_ref(&task),
            "{}\n{}",
            stdout(&output),
            stderr(&output)
        );
        assert!(
            sandbox
                .project
                .join(".multiverse/worktrees")
                .join(&task)
                .exists(),
            "{replacement}: {}",
            stderr(&output)
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "unrelated history\n");
        assert!(
            stderr(&output).contains("the routing log could not be read to prove it unrecorded"),
            "{}\n{}",
            stdout(&output),
            stderr(&output)
        );
        // The lane failed before the locks, so the skip names the history.
        assert!(
            stdout(&output).contains(&format!("queue: still queued {task} for local (")),
            "{}\n{}",
            stdout(&output),
            stderr(&output)
        );
        let agents: Value =
            serde_json::from_slice(&sandbox.herdr(&["agent", "list"]).stdout).unwrap();
        assert!(!agents["result"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["name"]
                .as_str()
                .is_some_and(|name| name.contains("buil"))));
    }
}

/// A broken history source must not look like zero occupied lanes, even
/// for an uncapped dry run or a project other than the dispatch target.
#[test]
fn direct_dispatch_refuses_unreadable_history_in_any_project() {
    for shared in [false, true] {
        for dry_run in [false, true] {
            let sandbox = Sandbox::new();
            configure(&sandbox, 10, "", "");
            let (root, project) = if shared {
                (&sandbox.recipient, "shared")
            } else {
                (&sandbox.project, "local")
            };
            let log = root.join(".multiverse/routing.log");
            fs::create_dir_all(&log).unwrap();
            let mut args = vec!["Inspect this isolated project", "--role", "scout", "--yes"];
            if dry_run {
                args.push("--dry-run");
            }
            let output = dispatch(&sandbox, &args);
            assert_code(&output, 1);
            let error = stderr(&output);
            let refusal = error
                .lines()
                .find(|line| line.contains("routing history unreadable"))
                .unwrap_or_else(|| panic!("missing history refusal: {error}"));
            let prefix = if shared {
                "while dispatching to \"local\": routing history unreadable: "
            } else {
                "project \"local\": routing history unreadable: "
            };
            assert!(refusal.starts_with(prefix), "{error}");
            assert!(error.contains(log.to_str().unwrap()), "{error}");
            assert!(error.contains(project), "{error}");
            assert!(log.is_dir());
            assert!(waiting(&sandbox).is_empty());
        }
    }
}

/// Own queues need their own history, but uncapped on-pin seats do not
/// consume fleet occupancy at either planning or final admission.
#[test]
fn own_queue_on_pin_dispatch_ignores_unreadable_foreign_history() {
    for dry_run in [false, true] {
        let sandbox = Sandbox::new();
        configure(&sandbox, 1, "", "max_lanes = 2\nseat = \"seat-a\"");
        let log = sandbox.recipient.join(".multiverse/routing.log");
        fs::create_dir_all(&log).unwrap();
        let mut args = vec!["Inspect this isolated project", "--role", "scout", "--yes"];
        if dry_run {
            args.push("--dry-run");
        }
        let output = dispatch(&sandbox, &args);
        assert_code(&output, 0);
        assert!(waiting(&sandbox).is_empty(), "{}", stdout(&output));
        if !dry_run {
            assert!(routing_log(&sandbox.project).contains("event=started"));
        }
        assert!(log.is_dir());
    }
}

#[test]
fn own_queue_on_pin_dispatch_refuses_unreadable_own_history() {
    for dry_run in [false, true] {
        let sandbox = Sandbox::new();
        configure(&sandbox, 1, "", "max_lanes = 2\nseat = \"seat-a\"");
        let log = sandbox.project.join(".multiverse/routing.log");
        fs::create_dir_all(&log).unwrap();
        let mut args = vec!["Inspect this isolated project", "--role", "scout", "--yes"];
        if dry_run {
            args.push("--dry-run");
        }
        let output = dispatch(&sandbox, &args);
        assert_code(&output, 1);
        assert!(
            stderr(&output).starts_with("project \"local\": routing history unreadable: "),
            "{}",
            stderr(&output)
        );
        assert!(log.is_dir());
        assert!(waiting(&sandbox).is_empty());
    }
}

#[test]
fn own_queue_off_pin_dispatch_refuses_unreadable_foreign_history() {
    for dry_run in [false, true] {
        let sandbox = Sandbox::new();
        configure(
            &sandbox,
            10,
            "",
            "max_lanes = 2\nseat = \"seat-a\"\nborrow_critic = true",
        );
        let log = sandbox.recipient.join(".multiverse/routing.log");
        fs::create_dir_all(&log).unwrap();
        let mut args = vec![
            "Review this isolated project",
            "--role",
            "critic",
            "--exclude-vendor",
            "vendor-a",
            "--yes",
        ];
        if dry_run {
            args.push("--dry-run");
        }
        let output = dispatch(&sandbox, &args);
        assert_code(&output, 1);
        assert!(
            stderr(&output)
                .contains("while dispatching to \"local\": routing history unreadable: "),
            "{}",
            stderr(&output)
        );
        assert!(stderr(&output).contains(log.to_str().unwrap()));
        assert!(waiting(&sandbox).is_empty());
    }
}

#[test]
fn own_queue_on_pin_seat_cap_refuses_unreadable_foreign_history() {
    let sandbox = Sandbox::new();
    configure(
        &sandbox,
        10,
        "[seats.seat-a]\nmax_lanes = 2",
        "max_lanes = 2\nseat = \"seat-a\"",
    );
    let log = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(&log).unwrap();
    let output = scout(&sandbox, "Inspect this isolated project");
    assert_code(&output, 1);
    assert!(
        stderr(&output).contains("while dispatching to \"local\": routing history unreadable: "),
        "{}",
        stderr(&output)
    );
    assert!(stderr(&output).contains(log.to_str().unwrap()));
    assert!(waiting(&sandbox).is_empty());
}

/// A failed fleet snapshot must not block an eligible own-queue ticket.
#[test]
fn own_queue_drain_starts_next_to_unreadable_foreign_history() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 1, "", "max_lanes = 1\nseat = \"seat-a\"");
    running_lane(
        &sandbox.project,
        "local",
        "20261221-scout-aaaaaa",
        "local-scou-sa",
    );
    let task = queued_task(&scout(&sandbox, "Inspect this isolated project"));
    fs::remove_file(sandbox.project.join(".multiverse/routing.log")).unwrap();
    let log = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(&log).unwrap();

    let output = reconcile(&sandbox);
    assert!(
        started_pane(&sandbox.project, &task).is_some(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(waiting(&sandbox).is_empty());
    assert!(log.is_dir());
}

#[test]
fn direct_dispatch_refuses_unreadable_history_with_project_seat_caps() {
    let sandbox = Sandbox::new();
    configure(&sandbox, 10, "", "[projects.local.seat_caps]\nseat-a = 1");
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(&log).unwrap();
    let output = dispatch(
        &sandbox,
        &[
            "Inspect this isolated project",
            "--role",
            "scout",
            "--yes",
            "--dry-run",
        ],
    );
    assert_code(&output, 1);
    assert!(stderr(&output).contains("routing history unreadable"));
    assert!(waiting(&sandbox).is_empty());
}
