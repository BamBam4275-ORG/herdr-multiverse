//! Council admission obeys seat ceilings, project seat caps and own queues
//! (card `20261207-b-25b1e7`), the same limits dispatch already applies
//! (card `20261207-b-540d0a`).
//!
//! Every run uses the repository's fake Herdr (or a wrapper that answers
//! only `agent list` and defers everything else to it), a temporary config,
//! state, HOME and project — never the real fleet. A real `--yes` convene
//! runs with `HERDR_PANE_ID` unset: admission still runs under the fleet
//! lock, and an admitted seat then fails to start with "dispatch requires
//! HERDR_PANE_ID" before any pane or routing-log record exists. That
//! failure is the observable proof a council was admitted; a refused one
//! never reaches it.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

/// Three seats on three vendors (`vendor-a`, `vendor-b`, `vendor-c`, from
/// each pool's prefix). `council-home` is the sandbox project, with
/// `placement` in its table and `chain` as its council chain; `shared` is
/// an ordinary fleet-queue project in the recipient checkout.
fn write_config(sandbox: &Sandbox, top: &str, placement: &str, chain: &str, tail: &str) {
    let config = format!(
        r#"{top}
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

[accounts.seat-c]
kind = "codex"
short = "sc"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "vendor-c:1"

[projects.council-home]
path = '{project}'
{placement}

[projects.council-home.chains]
council = [{chain}]

[projects.shared]
path = '{recipient}'

[projects.shared.chains]
scout = ["seat-a", "seat-b"]

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
codex = "gpt-test"

[roles.council]
write_scope = "none"

[roles.council.models]
codex = "gpt-test"
{tail}
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    );
    let path = sandbox.root.join("config/config.toml");
    fs::write(&path, config).unwrap();
    mv_config::load::load_config(&path).expect("council fixture must be valid");
}

const ALL_THREE: &str = r#""seat-a", "seat-b", "seat-c""#;
const TWO: &str = r#""seat-a", "seat-b""#;

/// `council` with no pane, against `herdr` when given (else the sandbox's
/// own fake Herdr).
fn council(sandbox: &Sandbox, herdr: Option<&Path>, extra: &[&str]) -> Output {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    command.env_remove("HERDR_PANE_ID");
    if let Some(herdr) = herdr {
        command.env("HERDR_BIN_PATH", herdr);
    }
    command
        .args([
            "council",
            sandbox.project.to_str().unwrap(),
            "Which design should we keep?",
            "--timeout",
            "5",
        ])
        .args(extra)
        .output()
        .expect("run built multiverse binary")
}

fn would_ask(output: &Output) -> String {
    stdout(output)
        .lines()
        .find_map(|line| line.trim().strip_prefix("Would ask ").map(str::to_string))
        .unwrap_or_default()
}

fn lane_record(project: &str, seat: &str, pool: &str, tag: &str, n: usize) -> String {
    let when = mv_core::time::now_stamp();
    let task = format!("20261207-scout-{tag}{n:04}");
    format!(
        "{when}\tevent=dispatch\ttask={task}\tproject={project}\trole=scout\t\
         account={seat}\tpool={pool}\toutcome=chain-primary\treason=\t\
         agent={project}-scou-{tag}{n}\tbranch=\n"
    )
}

/// Appends `count` unrecorded worker lanes on `seat` to `root`'s routing
/// log, each dispatched now under its own agent name
/// (`{project}-scou-{tag}{n}`), so each holds a fleet slot through its
/// startup grace whether or not Herdr lists it.
fn seed_lanes(root: &Path, project: &str, seat: &str, pool: &str, count: usize, tag: &str) {
    let log = root.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut text = fs::read_to_string(&log).unwrap_or_default();
    for n in 0..count {
        text.push_str(&lane_record(project, seat, pool, tag, n));
    }
    fs::write(log, text).unwrap();
}

/// One unrecorded worker dispatch dated 2020, with a task directory and
/// no status file. Past every account's default 600s startup grace, so
/// only a successful live listing that omits `agent` frees its
/// project-ceiling slot.
fn seed_stale_unrecorded(root: &Path, project: &str, seat: &str, pool: &str, agent: &str) {
    let task = "20200101-builder-aaaaaa";
    fs::create_dir_all(root.join(".multiverse/tasks").join(task)).unwrap();
    let log = root.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut text = fs::read_to_string(&log).unwrap_or_default();
    text.push_str(&format!(
        "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask={task}\tproject={project}\t\
         role=builder\taccount={seat}\tpool={pool}\toutcome=chain-primary\treason=\t\
         agent={agent}\tbranch=\n"
    ));
    fs::write(log, text).unwrap();
}

/// A `HERDR_BIN_PATH` wrapper whose `agent list` always exits non-zero;
/// every other call still goes to the sandbox's fake Herdr.
fn herdr_list_fails(sandbox: &Sandbox) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    let script = sandbox.root.join("failing-list-herdr.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n\
               echo 'herdr: socket unavailable' >&2\n\
               exit 1\n\
             fi\n\
             exec '{real}' \"$@\"\n",
            real = real.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn agent_list_payload(working: &[&str]) -> String {
    let agents = working
        .iter()
        .enumerate()
        .map(|(n, name)| {
            serde_json::json!({
                "name": name,
                "agent_status": "working",
                "pane_id": format!("w52:p{}", n + 10),
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "id": "cli:agent:list",
        "result": { "type": "agent_list", "agents": agents },
    })
    .to_string()
}

/// A `HERDR_BIN_PATH` wrapper that answers `agent list` with `working`
/// agents named `working`, and hands every other call to the sandbox's
/// fake Herdr.
fn herdr_listing(sandbox: &Sandbox, working: &[&str]) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    let listing = sandbox.root.join("agent-list.json");
    fs::write(&listing, agent_list_payload(working)).unwrap();
    let script = sandbox.root.join("listing-herdr.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n\
               cat '{listing}'\n\
               exit 0\n\
             fi\n\
             exec '{real}' \"$@\"\n",
            listing = listing.display(),
            real = real.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

struct ConveneHerdr {
    script: PathBuf,
    list_calls: PathBuf,
    other_calls: PathBuf,
}

impl ConveneHerdr {
    fn list_call_count(&self) -> usize {
        fs::read_to_string(&self.list_calls)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    fn other_calls(&self) -> String {
        fs::read_to_string(&self.other_calls).unwrap_or_default()
    }
}

/// A `HERDR_BIN_PATH` wrapper that answers the first two `agent list` calls
/// (`RealEngine::plan` and `RealEngine::convene`'s initial `resolve`, both
/// before the fleet lock) with `before`, then switches on the third call
/// (the authoritative `admit` recheck inside `convene_with_admission`,
/// under the fleet lock) to `after` — optionally appending a pre-rendered
/// routing-log line to `append_on_convene.0` on that third call right
/// before `limited_seats` runs. Every non-`agent list` invocation is
/// recorded in `other_calls` before delegating to the sandbox's fake Herdr.
fn herdr_filling_at_convene(
    sandbox: &Sandbox,
    before: &[&str],
    after: &[&str],
    append_on_convene: Option<(&Path, &str)>,
) -> ConveneHerdr {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    let before_json = sandbox.root.join("agent-list-before.json");
    let after_json = sandbox.root.join("agent-list-after.json");
    let list_calls = sandbox.root.join("agent-list-calls");
    let other_calls = sandbox.root.join("herdr-other-calls");
    fs::write(&before_json, agent_list_payload(before)).unwrap();
    fs::write(&after_json, agent_list_payload(after)).unwrap();

    let append_block = match append_on_convene {
        Some((log_path, line)) => {
            fs::create_dir_all(log_path.parent().unwrap()).unwrap();
            let snippet = sandbox.root.join("convene-lane.log");
            fs::write(&snippet, line).unwrap();
            format!(
                "  if [ \"$count\" -eq 3 ]; then\n\
                   cat '{snippet}' >> '{log_path}'\n\
                 fi\n",
                snippet = snippet.display(),
                log_path = log_path.display(),
            )
        }
        None => String::new(),
    };

    let script = sandbox.root.join("convene-herdr.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n\
               count=0\n\
               if [ -f '{list_calls}' ]; then\n\
                 count=$(cat '{list_calls}')\n\
               fi\n\
               count=$((count + 1))\n\
               printf '%s\\n' \"$count\" > '{list_calls}'\n\
             {append_block}\
               if [ \"$count\" -ge 3 ]; then\n\
                 cat '{after_json}'\n\
               else\n\
                 cat '{before_json}'\n\
               fi\n\
               exit 0\n\
             fi\n\
             printf '%s\\n' \"$*\" >> '{other_calls}'\n\
             exec '{real}' \"$@\"\n",
            list_calls = list_calls.display(),
            after_json = after_json.display(),
            before_json = before_json.display(),
            other_calls = other_calls.display(),
            real = real.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    ConveneHerdr {
        script,
        list_calls,
        other_calls,
    }
}

/// Admitted: every seat got past admission and failed only at its start.
fn assert_admitted(output: &Output) {
    let text = stdout(output);
    assert!(
        text.contains("dispatch requires HERDR_PANE_ID"),
        "admission must pass and each seat fail only at start\nstdout:\n{text}\nstderr:\n{}",
        stderr(output)
    );
    let diagnostic = stderr(output);
    assert!(!diagnostic.contains("max_concurrent"), "{diagnostic}");
    assert!(!diagnostic.contains("own queue"), "{diagnostic}");
}

/// Revert check: read only the `accounts limit` state cap in council's
/// `seat_from_account` again (drop `seat_limit`'s `[seats] max_lanes`
/// term), and `seat-a` reads uncapped and is seated: 3 councillors.
#[test]
fn a_seat_at_its_seats_max_lanes_is_not_seated() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "",
        "",
        ALL_THREE,
        "\n[seats.seat-a]\nmax_lanes = 1\n",
    );
    seed_stale_unrecorded(
        &sandbox.recipient,
        "shared",
        "seat-a",
        "vendor-a:1",
        "shared-scou-f0",
    );

    // Control: with the lane not live, `seat-a` has room and is seated.
    let idle = herdr_listing(&sandbox, &[]);
    let roomy = council(&sandbox, Some(&idle), &["--dry-run"]);
    assert_code(&roomy, 0);
    assert_eq!(
        would_ask(&roomy),
        "3 councillors: seat-a, seat-b, seat-c.",
        "{}",
        stdout(&roomy)
    );

    // One live lane on `seat-a` in another project fills its ceiling.
    let busy = herdr_listing(&sandbox, &["shared-scou-f0"]);
    let full = council(&sandbox, Some(&busy), &["--dry-run"]);
    assert_code(&full, 0);
    assert_eq!(
        would_ask(&full),
        "2 councillors: seat-b, seat-c.",
        "{}",
        stdout(&full)
    );
}

/// Revert check: drop the `bind_project_seat_cap` call from council's
/// `limited_seats`, and `seat-a` (no fleet-wide limit at all) is seated
/// past this project's own cap: 3 councillors.
#[test]
fn a_projects_seat_caps_entry_binds_its_council() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "", "seat_caps = { seat-a = 1 }", ALL_THREE, "");

    let roomy = council(&sandbox, None, &["--dry-run"]);
    assert_code(&roomy, 0);
    assert_eq!(
        would_ask(&roomy),
        "3 councillors: seat-a, seat-b, seat-c.",
        "{}",
        stdout(&roomy)
    );

    // A lane on `seat-a` in another project leaves this project's cap free.
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "vendor-a:1", 1, "f");
    let elsewhere = council(&sandbox, None, &["--dry-run"]);
    assert_code(&elsewhere, 0);
    assert_eq!(
        would_ask(&elsewhere),
        "3 councillors: seat-a, seat-b, seat-c."
    );

    // One of this project's own lanes on `seat-a` fills its cap.
    seed_lanes(
        &sandbox.project,
        "council-home",
        "seat-a",
        "vendor-a:1",
        1,
        "p",
    );
    let full = council(&sandbox, None, &["--dry-run"]);
    assert_code(&full, 0);
    assert_eq!(
        would_ask(&full),
        "2 councillors: seat-b, seat-c.",
        "{}",
        stdout(&full)
    );
}

/// Revert check: send an own-queue project's council through the fleet's
/// plain `capacity_or_raise` again (no `own_queue_capacity_inputs`), and
/// the first convene is refused `workers 1/1` by a fleet it does not use.
#[test]
fn an_own_queue_council_is_admitted_while_the_fleet_is_full_and_refused_at_its_own_max_lanes() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 1",
        "queue = \"own\"\nmax_lanes = 2",
        TWO,
        "",
    );
    // The shared fleet is full: one fleet lane at max_concurrent = 1.
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "vendor-a:1", 1, "f");

    let admitted = council(&sandbox, None, &["--yes"]);
    assert_code(&admitted, 1);
    assert_admitted(&admitted);

    // One own lane plus a two-seat council is over max_lanes = 2.
    seed_lanes(
        &sandbox.project,
        "council-home",
        "seat-b",
        "vendor-b:1",
        1,
        "o",
    );
    let refused = council(&sandbox, None, &["--yes"]);
    assert_code(&refused, 1);
    let diagnostic = stderr(&refused);
    assert!(
        diagnostic.contains("own queue council-home 1/2:")
            && diagnostic.contains("the project's max_lanes is 2; nothing was started"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("max_concurrent"), "{diagnostic}");
    assert!(
        !stdout(&refused).contains("dispatch requires HERDR_PANE_ID"),
        "{}",
        stdout(&refused)
    );
}

/// Revert check: drop the foreign-seat `check_fleet_capacity` call from
/// council's `check_council_capacity`, and the last convene below is
/// admitted onto a full fleet through the pinned project's own queue.
#[test]
fn a_pinned_project_convenes_a_cross_vendor_council_whose_foreign_seat_obeys_the_fleet_cap() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "", "seat = \"seat-a\"", TWO, "");

    let preview = council(&sandbox, None, &["--dry-run"]);
    assert_code(&preview, 0);
    assert_eq!(
        would_ask(&preview),
        "2 councillors: seat-a, seat-b.",
        "{}",
        stdout(&preview)
    );
    let admitted = council(&sandbox, None, &["--yes"]);
    assert_code(&admitted, 1);
    assert_admitted(&admitted);

    // The foreign seat (`seat-b`) is borrowed from a now-full fleet.
    write_config(&sandbox, "max_concurrent = 1", "seat = \"seat-a\"", TWO, "");
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "vendor-a:1", 1, "f");
    let refused = council(&sandbox, None, &["--yes"]);
    assert_code(&refused, 1);
    let diagnostic = stderr(&refused);
    assert!(
        diagnostic.contains(
            "workers 1/1: 1 agent(s) already running and max_concurrent is 1; nothing was started"
        ),
        "{diagnostic}"
    );
    assert!(
        !stdout(&refused).contains("dispatch requires HERDR_PANE_ID"),
        "{}",
        stdout(&refused)
    );
}

/// Revert check: remove or bypass the convene-time `limited_seats` recheck
/// in `RealEngine::convene`'s `admit` closure (e.g. skip `limited_seats` /
/// `recheck_seat_availability` under the fleet lock or reuse `resolved.seats`
/// from before the lock), and `seat-a` is never skipped when its `[seats]`
/// `max_lanes` fills after planning — it reaches start and prints
/// `FAILED — seat-a: Refused: dispatch requires HERDR_PANE_ID` instead of
/// `seat-a: SKIPPED at convene time:`.
#[test]
fn a_seats_max_lanes_limit_filled_after_planning_skips_the_seat_at_convene_time() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 10",
        "",
        ALL_THREE,
        "\n[seats.seat-a]\nmax_lanes = 1\n",
    );
    seed_stale_unrecorded(
        &sandbox.recipient,
        "shared",
        "seat-a",
        "vendor-a:1",
        "shared-scou-f0",
    );

    // Empty during `plan` (call 1) and `convene`'s initial `resolve` (call 2),
    // then full on the authoritative under-lock `admit` recheck (call 3).
    let herdr = herdr_filling_at_convene(&sandbox, &[], &["shared-scou-f0"], None);
    let output = council(&sandbox, Some(&herdr.script), &["--yes"]);
    assert_code(&output, 1);
    assert!(
        herdr.list_call_count() >= 3,
        "expected convene-time admit listing (call >= 3), got {}",
        herdr.list_call_count()
    );
    assert_eq!(herdr.other_calls(), "", "no councillor pane may be started");
    assert!(!sandbox.project.join(".multiverse/tasks").exists());

    let text = stdout(&output);
    assert!(
        text.contains("  seat-a (vendor-a)")
            && text.contains("  seat-b (vendor-b)")
            && text.contains("  seat-c (vendor-c)"),
        "all three seats must have been planned before the limit filled\n{text}"
    );
    let expected_skip = "  seat-a: SKIPPED at convene time: every seat in the Council chain \
        for 'council-home' is at capacity (seat-a: at cap: 1/1 open agents \
        (`accounts limit seat-a <n>` / `accounts limit seat-a --off` to change it)); \
        retry on a later tick.";
    assert!(text.contains(expected_skip), "stdout:\n{text}");
    assert!(
        !text.contains("FAILED — seat-a:"),
        "skipped seat must never reach start\n{text}"
    );
    assert!(
        text.contains("  FAILED — seat-b: Refused: dispatch requires HERDR_PANE_ID")
            && text.contains("  FAILED — seat-c: Refused: dispatch requires HERDR_PANE_ID"),
        "remaining two vendors must proceed to start\n{text}"
    );
}

/// Revert check: remove or bypass the convene-time `limited_seats` recheck
/// (or drop `bind_project_seat_cap` inside `limited_seats`), and `seat-a` —
/// which has no fleet-wide limit at all, only this project's `seat_caps` —
/// is never skipped when an own lane lands after planning and instead
/// reaches start (`FAILED — seat-a: Refused: dispatch requires HERDR_PANE_ID`).
#[test]
fn a_projects_seat_caps_limit_filled_after_planning_skips_the_seat_at_convene_time() {
    let sandbox = Sandbox::new();
    // `seat-b`'s non-binding `max_lanes = 5` triggers `agent list` inside
    // `admit` immediately before `limited_seats` runs under the fleet lock,
    // giving the fake Herdr a deterministic hook to append a `council-home`
    // lane on `seat-a` after planning has finished. `seat-a` itself has no
    // fleet-wide ceiling — only `seat_caps = { seat-a = 1 }`.
    write_config(
        &sandbox,
        "max_concurrent = 10",
        "seat_caps = { seat-a = 1 }",
        ALL_THREE,
        "\n[seats.seat-b]\nmax_lanes = 5\n",
    );
    let project_log = sandbox.project.join(".multiverse/routing.log");
    let lane = lane_record("council-home", "seat-a", "vendor-a:1", "p", 0);
    let herdr = herdr_filling_at_convene(&sandbox, &[], &[], Some((&project_log, &lane)));

    let output = council(&sandbox, Some(&herdr.script), &["--yes"]);
    assert_code(&output, 1);
    assert!(
        herdr.list_call_count() >= 3,
        "expected convene-time admit hook (call >= 3), got {}",
        herdr.list_call_count()
    );
    assert_eq!(herdr.other_calls(), "", "no councillor pane may be started");
    assert!(!sandbox.project.join(".multiverse/tasks").exists());

    let text = stdout(&output);
    assert!(
        text.contains("  seat-a (vendor-a)")
            && text.contains("  seat-b (vendor-b)")
            && text.contains("  seat-c (vendor-c)"),
        "all three seats must have been planned before the project cap filled\n{text}"
    );
    let expected_skip = "  seat-a: SKIPPED at convene time: every seat in the Council chain \
        for 'council-home' is at capacity (seat-a: at cap: 1/1 open agents \
        (`accounts limit seat-a <n>` / `accounts limit seat-a --off` to change it)); \
        retry on a later tick.";
    assert!(text.contains(expected_skip), "stdout:\n{text}");
    assert!(
        !text.contains("FAILED — seat-a:"),
        "skipped seat must never reach start\n{text}"
    );
    assert!(
        text.contains("  FAILED — seat-b: Refused: dispatch requires HERDR_PANE_ID")
            && text.contains("  FAILED — seat-c: Refused: dispatch requires HERDR_PANE_ID"),
        "remaining two vendors must proceed to start\n{text}"
    );
}

/// Revert check: either let the capped seat proceed (drop
/// `bind_project_seat_cap` in `limited_seats`) or permit an undersized
/// council (lower `MINIMUM_COUNCILLORS` below 2 in `council::seat`), and
/// this two-vendor council is admitted and reaches start (exit 1 with
/// `dispatch requires HERDR_PANE_ID`) instead of refusing below quorum with
/// exit 3.
#[test]
fn a_two_vendor_council_refuses_below_quorum_when_one_seat_is_at_its_project_seat_cap() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 10",
        "seat_caps = { seat-a = 1 }",
        TWO,
        "",
    );
    seed_lanes(
        &sandbox.project,
        "council-home",
        "seat-a",
        "vendor-a:1",
        1,
        "p",
    );
    let herdr = herdr_filling_at_convene(&sandbox, &[], &[], None);

    let refused = council(&sandbox, Some(&herdr.script), &["--yes"]);
    assert_code(&refused, 3);
    assert_eq!(
        stderr(&refused).trim(),
        "cannot seat a council: a council needs at least 2 distinct vendors and only 1 \
         could be seated (vendor-b). every seat in the Council chain for 'council-home' \
         is at capacity or excluded by design (seat-a: at cap: 1/1 open agents \
         (`accounts limit seat-a <n>` / `accounts limit seat-a --off` to change it); \
         seat-b: vendor 'vendor-b' excluded); retry on a later tick. A Council is seated \
         for disagreement, so a seat is never filled with a second account of a vendor \
         already present — three seats of one vendor is one opinion rendered three times. \
         Either make another vendor available, or dispatch Seer and call it what it is."
    );
    assert_eq!(
        stdout(&refused),
        "",
        "below-quorum plan refusal must print no roster and start nothing"
    );
    assert_eq!(herdr.other_calls(), "", "no councillor pane may be started");
    assert!(!sandbox.project.join(".multiverse/tasks").exists());
}

/// Revert check: either bypass the convene-time `limited_seats` recheck in
/// `RealEngine::convene`'s `admit` closure (letting capped `seat-a` proceed)
/// or relax `too_small_after_skipping` / `MINIMUM_COUNCILLORS` (permitting
/// the 1-vendor council to convene), and `convene` reaches `start_dispatch`
/// (exit 1 with `dispatch requires HERDR_PANE_ID` on stdout) instead of
/// refusing below quorum with exit 3 before any councillor starts.
#[test]
fn a_two_vendor_council_refuses_below_quorum_at_convene_time_when_one_seat_fills_after_planning() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 10",
        "",
        TWO,
        "\n[seats.seat-a]\nmax_lanes = 1\n",
    );
    seed_stale_unrecorded(
        &sandbox.recipient,
        "shared",
        "seat-a",
        "vendor-a:1",
        "shared-scou-f0",
    );

    // Both seats are free during planning (calls 1 and 2); `seat-a` fills on
    // the under-lock `admit` recheck (call 3), leaving only `vendor-b`.
    let herdr = herdr_filling_at_convene(&sandbox, &[], &["shared-scou-f0"], None);
    let refused = council(&sandbox, Some(&herdr.script), &["--yes"]);
    assert_code(&refused, 3);
    assert_eq!(
        herdr.list_call_count(),
        3,
        "admit must refuse on call 3 before reaching capacity/start"
    );
    assert_eq!(
        stderr(&refused).trim(),
        "a council needs at least 2 distinct vendors and only 1 could be seated \
         (vendor-b). Seat(s) unavailable by convene time: seat-a (every seat in the \
         Council chain for 'council-home' is at capacity (seat-a: at cap: 1/1 open \
         agents (`accounts limit seat-a <n>` / `accounts limit seat-a --off` to change \
         it)); retry on a later tick.). A Council is seated for disagreement, so a seat \
         is never filled with a second account of a vendor already present — three seats \
         of one vendor is one opinion rendered three times. Either make another vendor \
         available, or dispatch Seer and call it what it is."
    );
    let text = stdout(&refused);
    assert!(
        text.contains("  seat-a (vendor-a)") && text.contains("  seat-b (vendor-b)"),
        "both seats must have been planned before convene-time refusal\n{text}"
    );
    assert!(
        !text.contains("dispatch requires HERDR_PANE_ID") && !text.contains("FAILED —"),
        "no councillor may start after convene-time quorum refusal\n{text}"
    );
    assert_eq!(herdr.other_calls(), "", "no councillor pane may be started");
    assert!(!sandbox.project.join(".multiverse/tasks").exists());
}

/// Card `20261210-b-7777ca`. A two-vendor council is `batch_count = 2`, so
/// `max_slots = 2` is the project ceiling a 2020 unrecorded dispatch fills
/// when counted and exactly admits when freed. `max_concurrent = 10` keeps
/// the fleet cap from firing first. Revert check: pass `None` instead of
/// the listing at `fleet_capacity_inputs` and this convene is
/// refused `project already has 1 agent(s) running and its ceiling is 2`.
#[test]
fn a_stale_unrecorded_dispatch_does_not_fill_the_project_ceiling_when_the_listing_is_empty() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "max_concurrent = 10", "max_slots = 2", TWO, "");
    seed_stale_unrecorded(
        &sandbox.project,
        "council-home",
        "seat-a",
        "vendor-a:1",
        "council-home-buil-st",
    );

    let idle = herdr_listing(&sandbox, &[]);
    let admitted = council(&sandbox, Some(&idle), &["--yes"]);
    assert_code(&admitted, 1);
    assert_admitted(&admitted);
}

/// Companion: the same stale task with `agent list` exiting non-zero must
/// still refuse (fail closed). Revert check: treat a failed listing as an
/// empty one and this convene is admitted.
#[test]
fn a_stale_unrecorded_dispatch_still_fills_the_project_ceiling_when_the_listing_fails() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "max_concurrent = 10", "max_slots = 2", TWO, "");
    seed_stale_unrecorded(
        &sandbox.project,
        "council-home",
        "seat-a",
        "vendor-a:1",
        "council-home-buil-st",
    );

    let down = herdr_list_fails(&sandbox);
    let refused = council(&sandbox, Some(&down), &["--yes"]);
    assert_code(&refused, 1);
    let diagnostic = stderr(&refused);
    assert!(
        diagnostic.contains(
            "project already has 1 agent(s) running and its ceiling is 2; nothing was started"
        ),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("max_concurrent"), "{diagnostic}");
    assert!(
        !stdout(&refused).contains("dispatch requires HERDR_PANE_ID"),
        "{}",
        stdout(&refused)
    );
}
