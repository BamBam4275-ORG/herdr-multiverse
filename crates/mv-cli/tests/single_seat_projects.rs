//! Single-seat projects, own queues, and per-project seat caps (card
//! `20261207-b-540d0a`).
//!
//! Every run uses the repository's fake Herdr, a temporary config, state,
//! HOME and project, and an environment with no pane or socket variables —
//! never the real fleet. Lanes are seeded as unrecorded routing-log
//! dispatches stamped "now", so they hold their seat through the startup
//! grace whether or not Herdr lists them.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

/// Two seats on two vendors: `seat-a` (vendor `codex`) and `seat-b`
/// (vendor `chatgpt`). `pinned` lives in the sandbox project and lists
/// `seat-b` first in every chain, so only the pin can put it on `seat-a`;
/// `shared` is an ordinary fleet-queue project in the recipient checkout.
fn write_config(sandbox: &Sandbox, top: &str, pinned: &str, shared: &str, tail: &str) {
    let config = format!(
        r#"{top}
[accounts.seat-a]
kind = "codex"
short = "sa"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:a"

[accounts.seat-b]
kind = "codex"
short = "sb"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "chatgpt:b"

[projects.pinned]
path = '{project}'
{pinned}

[projects.pinned.chains]
scout = ["seat-b", "seat-a"]
builder = ["seat-b", "seat-a"]
critic = ["seat-b", "seat-a"]

[projects.shared]
path = '{recipient}'
{shared}

[projects.shared.chains]
scout = ["seat-a", "seat-b"]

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
{tail}
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
        recipient = sandbox.recipient.display(),
    );
    fs::write(sandbox.root.join("config/config.toml"), config).unwrap();
}

fn cli(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

fn dry_run(sandbox: &Sandbox, root: &Path, role: &str, extra: &[&str]) -> Output {
    let mut args = vec![
        "dispatch",
        root.to_str().unwrap(),
        "Inspect the placement fixture",
        "--role",
        role,
        "--dry-run",
    ];
    args.extend_from_slice(extra);
    cli(sandbox, &args)
}

/// Appends `count` unrecorded worker lanes on `seat` to `root`'s routing
/// log, each dispatched now under its own agent name.
fn seed_lanes(root: &Path, project: &str, seat: &str, pool: &str, count: usize, tag: &str) {
    let log = root.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut text = fs::read_to_string(&log).unwrap_or_default();
    let when = mv_core::time::now_stamp();
    for n in 0..count {
        let task = format!("20261207-scout-{tag}{n:04}");
        text.push_str(&format!(
            "{when}\tevent=dispatch\ttask={task}\tproject={project}\trole=scout\t\
             account={seat}\tpool={pool}\toutcome=chain-primary\treason=\t\
             agent={project}-scou-{tag}{n}\tbranch=\n"
        ));
    }
    fs::write(log, text).unwrap();
}

fn selected(output: &Output) -> String {
    stdout(output)
        .lines()
        .find_map(|line| line.trim().strip_prefix("selected").map(str::trim))
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_pinned_project_never_dispatches_to_another_seat_even_with_prefer_and_fleet_prefer() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "", "seat = \"seat-a\"", "", "");
    assert_code(&cli(&sandbox, &["accounts", "prefer", "seat-b"]), 0);

    for role in ["scout", "builder"] {
        let output = dry_run(&sandbox, &sandbox.project, role, &["--prefer", "seat-b"]);
        assert_code(&output, 0);
        assert_eq!(selected(&output), "seat-a", "{}", stdout(&output));
        assert!(stdout(&output).contains("pinned      seat-a"));
        assert!(
            stderr(&output).contains("--prefer ignored"),
            "{}",
            stderr(&output)
        );
    }
    // The unpinned project still honours the same preference.
    let shared = dry_run(
        &sandbox,
        &sandbox.recipient,
        "scout",
        &["--prefer", "seat-b"],
    );
    assert_code(&shared, 0);
    assert_eq!(selected(&shared), "seat-b");
}

#[test]
fn a_pinned_project_at_its_seat_cap_refuses_naming_the_seat_and_never_borrows() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "", "seat = \"seat-a\"", "", "");
    assert_code(&cli(&sandbox, &["accounts", "limit", "seat-a", "1"]), 0);
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "codex:a", 1, "f");

    let output = dry_run(&sandbox, &sandbox.project, "scout", &[]);
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains("pinned to seat \"seat-a\"") && diagnostic.contains("seat cap 1"),
        "{diagnostic}"
    );
    assert!(!stdout(&output).contains("selected"), "{}", stdout(&output));

    // The unpinned project with the same chain order falls back instead.
    let shared = dry_run(&sandbox, &sandbox.recipient, "scout", &[]);
    assert_code(&shared, 0);
    assert_eq!(selected(&shared), "seat-b");
}

#[test]
fn a_seat_ceiling_of_four_with_three_fleet_lanes_admits_exactly_one_pinned_lane() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 10",
        "seat = \"seat-a\"",
        "",
        "\n[seats.seat-a]\nmax_lanes = 4\n",
    );
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "codex:a", 3, "f");

    let first = dry_run(&sandbox, &sandbox.project, "scout", &[]);
    assert_code(&first, 0);
    assert_eq!(selected(&first), "seat-a");

    // That one lane is now running: the seat is at 4/4 across projects.
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "p");
    let second = dry_run(&sandbox, &sandbox.project, "scout", &[]);
    assert_code(&second, 1);
    assert!(
        stderr(&second).contains("seat cap 4, 4 open across all projects"),
        "{}",
        stderr(&second)
    );
}

#[test]
fn own_queue_lanes_do_not_count_toward_the_fleet_max_concurrent() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "max_concurrent = 1", "seat = \"seat-a\"", "", "");
    // The fleet is at max_concurrent with one ordinary lane.
    seed_lanes(&sandbox.recipient, "shared", "seat-b", "chatgpt:b", 1, "f");
    let fleet_full = dry_run(&sandbox, &sandbox.recipient, "scout", &[]);
    assert_code(&fleet_full, 3);
    assert!(
        stderr(&fleet_full).contains("workers 1/1"),
        "{}",
        stderr(&fleet_full)
    );

    // The own-queue project still dispatches within its max_lanes (2).
    let own = dry_run(&sandbox, &sandbox.project, "scout", &[]);
    assert_code(&own, 0);
    assert_eq!(selected(&own), "seat-a");

    // Its own lanes never fill the fleet either: workers stays 1/1.
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "p");
    let workers = cli(&sandbox, &["workers", "--read-only"]);
    assert_code(&workers, 0);
    let text = stdout(&workers);
    assert!(text.contains("workers 1/1"), "{text}");
    assert!(
        text.contains("own queues (not counted in workers/max_concurrent): pinned 1/2 on seat-a"),
        "{text}"
    );

    // At its own max_lanes the own queue refuses, naming its own queue.
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "q");
    let own_full = dry_run(&sandbox, &sandbox.project, "scout", &[]);
    assert_code(&own_full, 3);
    let diagnostic = stderr(&own_full);
    assert!(diagnostic.contains("own queue pinned 2/2"), "{diagnostic}");
    assert!(!diagnostic.contains("max_concurrent"), "{diagnostic}");
}

#[test]
fn a_fleet_project_is_not_refused_for_own_queue_lanes() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "max_concurrent = 1", "seat = \"seat-a\"", "", "");
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 2, "p");
    let shared = dry_run(
        &sandbox,
        &sandbox.recipient,
        "scout",
        &["--prefer", "seat-b"],
    );
    assert_code(&shared, 0);
    assert_eq!(selected(&shared), "seat-b");
}

#[test]
fn a_project_seat_cap_lower_than_the_global_ceiling_wins() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 10",
        "seat = \"seat-a\"\nseat_caps = { seat-a = 1 }",
        "seat_caps = { seat-a = 1 }",
        "\n[seats.seat-a]\nmax_lanes = 4\n",
    );
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "p");
    let pinned = dry_run(&sandbox, &sandbox.project, "scout", &[]);
    assert_code(&pinned, 1);
    assert!(
        stderr(&pinned).contains("project cap 1, 1 open in this project"),
        "{}",
        stderr(&pinned)
    );

    // An unpinned fleet project falls through its chain past its full cap.
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "codex:a", 1, "f");
    let shared = dry_run(&sandbox, &sandbox.recipient, "scout", &[]);
    assert_code(&shared, 0);
    assert_eq!(selected(&shared), "seat-b");
}

#[test]
fn a_pinned_critic_reviews_on_its_seat_unless_it_may_borrow() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "", "seat = \"seat-a\"", "", "");
    let same = dry_run(
        &sandbox,
        &sandbox.project,
        "critic",
        &["--exclude-vendor", "codex"],
    );
    assert_code(&same, 0);
    assert_eq!(selected(&same), "seat-a");
    assert!(
        stdout(&same).contains("single_vendor_review=true"),
        "{}",
        stdout(&same)
    );

    write_config(
        &sandbox,
        "",
        "seat = \"seat-a\"\nborrow_critic = true",
        "",
        "",
    );
    let borrowed = dry_run(
        &sandbox,
        &sandbox.project,
        "critic",
        &["--exclude-vendor", "codex"],
    );
    assert_code(&borrowed, 0);
    assert_eq!(selected(&borrowed), "seat-b");
    assert!(!stdout(&borrowed).contains("single_vendor_review"));
    assert!(stdout(&borrowed).contains("borrowed_critic=true"));
    // Feed the real dry-run record shape to the status reader without
    // launching a pane (this lane requires HERDR_PANE_ID to stay unset).
    let report = stdout(&borrowed);
    let record = report
        .lines()
        .find(|line| line.contains("\tevent=dispatch\t"))
        .unwrap()
        .trim();
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!("{record}\n"),
    )
    .unwrap();
    let status = cli(&sandbox, &["status", "--json"]);
    assert_code(&status, 0);
    let status: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    let project = status["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "pinned")
        .unwrap();
    assert_eq!(project["borrowed_critics"][0]["borrowed_critic"], true);
    assert!(project["borrowed_critics"][0]["task"]
        .as_str()
        .unwrap()
        .contains("critic"));

    // A non-Critic may never exclude its only seat's vendor.
    let builder = dry_run(
        &sandbox,
        &sandbox.project,
        "builder",
        &["--exclude-vendor", "codex"],
    );
    assert_code(&builder, 1);
    assert!(stderr(&builder).contains("pinned to seat \"seat-a\""));
}

#[test]
fn accounts_limit_writes_state_only_and_leaves_config_byte_identical() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "# operator comment kept verbatim\n",
        "seat = \"seat-a\"  # pinned\nseat_caps = { seat-a = 1 }",
        "",
        "\n[seats.seat-a]\nmax_lanes = 4\n",
    );
    let config = sandbox.root.join("config/config.toml");
    let before = fs::read(&config).unwrap();
    assert_code(&cli(&sandbox, &["accounts", "limit", "seat-a", "2"]), 0);
    assert_code(&cli(&sandbox, &["accounts", "limit", "seat-a", "--off"]), 0);
    assert_code(&cli(&sandbox, &["accounts", "limit", "seat-a", "3"]), 0);
    assert_eq!(fs::read(&config).unwrap(), before);
    assert_eq!(
        mv_engine::seatstate::get_cap(&sandbox.root.join("runtime"), "seat-a").unwrap(),
        Some(3)
    );
}

#[test]
fn workers_and_status_show_seat_caps_project_caps_and_own_queues() {
    let sandbox = Sandbox::new();
    write_config(
        &sandbox,
        "max_concurrent = 3",
        "seat = \"seat-a\"\nmax_lanes = 3\nseat_caps = { seat-a = 2 }",
        "seat_caps = { seat-b = 1 }",
        "\n[seats.seat-a]\nmax_lanes = 4\n",
    );
    assert_code(&cli(&sandbox, &["accounts", "limit", "seat-b", "2"]), 0);
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "p");
    seed_lanes(&sandbox.recipient, "shared", "seat-a", "codex:a", 1, "f");

    let text = stdout(&cli(&sandbox, &["workers", "--read-only"]));
    assert!(text.contains("workers 1/3"), "{text}");
    assert!(
        text.contains("seat caps (all projects): seat-a 2/4  seat-b 0/2"),
        "{text}"
    );
    assert!(
        text.contains("project seat caps: pinned on seat-a 1/2 (pinned); shared on seat-b 0/1"),
        "{text}"
    );
    assert!(text.contains("pinned 1/3 on seat-a"), "{text}");

    let json: serde_json::Value = serde_json::from_str(&stdout(&cli(
        &sandbox,
        &["workers", "--json", "--read-only"],
    )))
    .unwrap();
    assert_eq!(json["worker_count"], 1);
    assert_eq!(
        json["seat_caps"],
        serde_json::json!([
            {"cap": 4, "name": "seat-a", "open": 2},
            {"cap": 2, "name": "seat-b", "open": 0}
        ])
    );
    assert_eq!(
        json["own_queues"],
        serde_json::json!([{"max_lanes": 3, "name": "pinned", "open": 1, "seat": "seat-a"}])
    );
    assert_eq!(json["project_seat_caps"][0]["project"], "pinned");
    assert_eq!(json["project_seat_caps"][0]["open"], 1);
    assert_eq!(json["project_seat_caps"][0]["cap"], 2);

    let status = cli(&sandbox, &["status", "--json"]);
    assert_code(&status, 0);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    let pinned = doc["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "pinned")
        .unwrap();
    assert_eq!(pinned["seat"], "seat-a");
    assert_eq!(pinned["queue"], "own");
    assert_eq!(pinned["max_lanes"], 3);
    assert_eq!(pinned["seat_caps"], serde_json::json!({"seat-a": 2}));
    assert_eq!(pinned["single_vendor_review"], true);
    assert_eq!(
        pinned["seat_lanes"],
        serde_json::json!([{"seat": "seat-a", "used": 1, "cap": 2}])
    );
    let shared = doc["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "shared")
        .unwrap();
    assert_eq!(shared["queue"], "fleet");
    assert_eq!(shared["max_lanes"], serde_json::Value::Null);
    assert_eq!(shared["single_vendor_review"], false);
    assert_eq!(
        doc["fleet"]["own_queues"],
        serde_json::json!([{"project": "pinned", "used": 1, "max_lanes": 3, "seat": "seat-a"}])
    );
    let seat_a = doc["seats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "seat-a")
        .unwrap();
    assert_eq!(seat_a["max_lanes"], 4);
    assert_eq!(seat_a["effective_cap"], 4);
}

#[test]
fn a_config_without_placement_keys_prints_workers_exactly_as_before() {
    let sandbox = Sandbox::new();
    write_config(&sandbox, "", "", "", "");
    let text = stdout(&cli(&sandbox, &["workers", "--read-only"]));
    assert!(!text.contains("seat caps"), "{text}");
    assert!(!text.contains("own queues"), "{text}");
    let json = stdout(&cli(&sandbox, &["workers", "--json", "--read-only"]));
    assert!(!json.contains("own_queues"), "{json}");
    assert!(!json.contains("seat_caps"), "{json}");
}

#[test]
fn bad_placement_config_exits_3() {
    let sandbox = Sandbox::new();
    for (pinned, tail) in [
        ("seat = \"no-such-seat\"", ""),
        ("queue = \"sometimes\"", ""),
        ("max_lanes = 2", ""),
        ("seat_caps = { seat-a = 0 }", ""),
        ("", "\n[seats.no-such-seat]\nmax_lanes = 1\n"),
        ("", "\n[seats.seat-a]\nmax_lanes = -1\n"),
    ] {
        write_config(&sandbox, "", pinned, "", tail);
        for args in [
            vec!["workers", "--read-only"],
            vec![
                "dispatch",
                sandbox.project.to_str().unwrap(),
                "Inspect",
                "--role",
                "scout",
                "--dry-run",
            ],
        ] {
            let output = cli(&sandbox, &args);
            assert_code(&output, 3);
            assert!(
                stderr(&output).contains("config"),
                "{pinned:?}/{tail:?}: {}",
                stderr(&output)
            );
        }
    }
}

#[test]
fn status_board_and_workers_agree_on_fleet_usage_with_an_active_own_queue() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    write_config(&sandbox, "max_concurrent = 3", "seat = \"seat-a\"", "", "");
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "p");
    seed_lanes(&sandbox.recipient, "shared", "seat-b", "chatgpt:b", 1, "f");
    for (root, old, new) in [
        (&sandbox.project, "pinned-scou-p0", "pinned-scou-sa"),
        (&sandbox.recipient, "shared-scou-f0", "shared-scou-sb"),
    ] {
        let log = root.join(".multiverse/routing.log");
        fs::write(&log, fs::read_to_string(&log).unwrap().replace(old, new)).unwrap();
    }
    let fake = sandbox.root.join("read-only-herdr.sh");
    fs::write(&fake, r#"#!/bin/sh
case "$1 $2" in
  'agent list') printf '%s' '{"result":{"agents":[{"pane_id":"w1:p1","name":"pinned-scou-sa","agent_status":"working"},{"pane_id":"w1:p2","name":"shared-scou-sb","agent_status":"working"}]}}' ;;
  *) printf '%s' '{"result":{}}' ;;
esac
"#).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str]| {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH")
            .env("HERDR_BIN_PATH", &fake)
            .args(args)
            .output()
            .unwrap()
    };
    let workers = run(&["workers", "--json", "--read-only"]);
    assert_code(&workers, 0);
    let workers: serde_json::Value = serde_json::from_str(&stdout(&workers)).unwrap();
    assert_eq!(workers["worker_count"], 1);
    let status = run(&["status", "--json"]);
    assert_code(&status, 0);
    let status: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(status["fleet"]["workers"], workers["worker_count"]);
    assert_eq!(status["fleet"]["working"], 1);
    assert_eq!(status["fleet"]["own_queues"][0]["used"], 1);
    let board = run(&["board", "--all", "--read-only"]);
    assert_code(&board, 0);
    let text = stdout(&board);
    assert!(text.contains("1 held / 3 cap"), "{text}");
    assert!(text.contains("1 working"), "{text}");
    assert!(text.contains("fleet 1/3"), "{text}");
}

/// Card `20261207-b-4cee5a`: workers, `status --json`, and a dispatch
/// fleet-cap refusal agree on one mixed fleet — a Nexus pane, an idle
/// pane, a recorded still-listed pane, and an own-queue lane. The refusal
/// names the two fleet task ids it counted.
#[test]
fn workers_status_and_dispatch_agree_on_a_mixed_fleet_and_refusal_lists_counted_ids() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    write_config(&sandbox, "max_concurrent = 2", "seat = \"seat-a\"", "", "");
    let when = mv_core::time::now_stamp();
    fs::create_dir_all(sandbox.recipient.join(".multiverse")).unwrap();
    fs::write(
        sandbox.recipient.join(".multiverse/routing.log"),
        format!(
            "{when}\tevent=dispatch\ttask=20261207-scout-aaaaaa\tproject=shared\trole=scout\t\
             account=seat-b\tpool=chatgpt:b\toutcome=chain-primary\treason=\t\
             agent=shared-scou-sb\tbranch=\n\
             {when}\tevent=started\ttask=20261207-scout-aaaaaa\tpane=w1:p1\n\
             {when}\tevent=dispatch\ttask=20261207-scout-bbbbbb\tproject=shared\trole=scout\t\
             account=seat-b\tpool=chatgpt:b\toutcome=chain-primary\treason=\t\
             agent=shared-scou-sb-2\tbranch=\n\
             {when}\tevent=started\ttask=20261207-scout-bbbbbb\tpane=w1:p2\n\
             {when}\tevent=dispatch\ttask=20261207-scout-cccccc\tproject=shared\trole=scout\t\
             account=seat-b\tpool=chatgpt:b\toutcome=chain-primary\treason=\t\
             agent=shared-scou-sb-3\tbranch=\n\
             {when}\tevent=started\ttask=20261207-scout-cccccc\tpane=w1:p3\n\
             {when}\tevent=result\ttask=20261207-scout-cccccc\tstatus=done\tstate=done\tpane=w1:p3\n"
        ),
    )
    .unwrap();
    seed_lanes(&sandbox.project, "pinned", "seat-a", "codex:a", 1, "p");
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::write(
        &log,
        fs::read_to_string(&log)
            .unwrap()
            .replace("pinned-scou-p0", "pinned-scou-sa"),
    )
    .unwrap();

    let fake = sandbox.root.join("mixed-fleet-herdr.sh");
    fs::write(
        &fake,
        r#"#!/bin/sh
case "$1 $2" in
  'agent list') printf '%s' '{"result":{"agents":[{"pane_id":"w1:p1","name":"shared-scou-sb","agent_status":"working"},{"pane_id":"w1:p2","name":"shared-scou-sb-2","agent_status":"idle"},{"pane_id":"w1:p3","name":"shared-scou-sb-3","agent_status":"done"},{"pane_id":"w1:p4","name":"shared","agent_status":"working"},{"pane_id":"w1:p5","name":"pinned-scou-sa","agent_status":"working"}]}}' ;;
  *) printf '%s' '{"result":{}}' ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str]| {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH")
            .env("HERDR_BIN_PATH", &fake)
            .args(args)
            .output()
            .unwrap()
    };

    let workers = run(&["workers", "--json", "--read-only"]);
    assert_code(&workers, 0);
    let workers: serde_json::Value = serde_json::from_str(&stdout(&workers)).unwrap();
    assert_eq!(workers["worker_count"], 2, "{workers}");

    let status = run(&["status", "--json"]);
    assert_code(&status, 0);
    let status: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(status["fleet"]["workers"], workers["worker_count"]);
    assert_eq!(status["fleet"]["working"], 1, "{status}");
    assert_eq!(status["fleet"]["own_queues"][0]["used"], 1, "{status}");

    let board = run(&["board", "--all", "--read-only"]);
    assert_code(&board, 0);
    let text = stdout(&board);
    assert!(text.contains("2 held / 2 cap"), "{text}");
    assert!(text.contains("1 working"), "{text}");

    let refused = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &fake)
        .args([
            "dispatch",
            sandbox.recipient.to_str().unwrap(),
            "Inspect the mixed fleet fixture",
            "--role",
            "scout",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_code(&refused, 3);
    let diagnostic = stderr(&refused);
    assert!(
        diagnostic.contains(
            "workers 2/2: 2 agent(s) already running and max_concurrent is 2; nothing was started\n\
             counted: 20261207-scout-aaaaaa, 20261207-scout-bbbbbb"
        ),
        "{diagnostic}"
    );
    assert!(
        !diagnostic.contains("20261207-scout-cccccc")
            && !diagnostic.contains("pinned-scou-sa")
            && !diagnostic.contains("shared-scou-sb"),
        "{diagnostic}"
    );
}
