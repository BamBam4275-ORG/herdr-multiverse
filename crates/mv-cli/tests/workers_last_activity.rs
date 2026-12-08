//! Card `20261206-b-be9f17`: `workers --json` rows carry `last_activity`,
//! the newest of the lane branch's commit time and the lane's task/worktree
//! file mtimes, as RFC 3339 UTC — or `null` when none is known. Driven end
//! to end against the repository's `fake-herdr`, whose call log proves the
//! field costs no Herdr call beyond the `agent list` and per-pane
//! `pane read` that `workers` already makes.
//!
//! Run with `cargo test -p mv-cli --test workers_last_activity --locked`.

// See `reclaim_pane_label.rs`: each integration binary compiles `support`
// fresh, so helpers other binaries use would otherwise warn here.
#[allow(dead_code)]
mod support;

use std::collections::BTreeSet;
use std::fs;

use serde_json::Value;
use support::{assert_code, stdout, Sandbox};

const BUILDER_TASK: &str = "20261206-builder-aaaaaa";
const SCOUT_TASK: &str = "20261206-scout-bbbbbb";

/// Starts one fake-Herdr agent named `name` in its own workspace and
/// returns its pane id. These setup calls are not logged.
fn start_agent(sandbox: &Sandbox, label: &str, name: &str) -> String {
    let workspace = sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        label,
        "--cwd",
        sandbox.project.to_str().unwrap(),
    ]);
    let workspace: Value = serde_json::from_slice(&workspace.stdout).expect("JSON reply");
    let pane = workspace["result"]["root_pane"]["pane_id"]
        .as_str()
        .expect("workspace create returns a root pane id")
        .to_string();
    sandbox.herdr(&["agent", "start", name, "--pane", &pane, "--kind", "codex"]);
    pane
}

fn git(sandbox: &Sandbox, args: &[&str], date: Option<&str>) {
    let mut command = sandbox.command("git");
    command.args([
        "-c",
        "user.name=Integration Test",
        "-c",
        "user.email=integration@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ]);
    command.args(args);
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    assert_code(&command.output().unwrap(), 0);
}

#[test]
fn workers_json_reports_last_activity_and_makes_no_extra_herdr_call() {
    let sandbox = Sandbox::new();
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("kind = \"codex\"", "kind = \"codex\"\nshort = \"ts\"");
    fs::write(&config_path, config).unwrap();

    let builder_pane = start_agent(&sandbox, "lane-builder", "sandbox-buil-ts");
    let scout_pane = start_agent(&sandbox, "lane-scout", "sandbox-scou-ts");

    // The Builder's lane branch has one commit at a pinned, non-UTC time
    // and no worktree or task files, so that commit is its only signal.
    // The Scout has no branch and no task files at all.
    let branch = format!("multiverse/{BUILDER_TASK}");
    git(&sandbox, &["checkout", "-q", "-b", &branch], None);
    git(
        &sandbox,
        &["commit", "-q", "--allow-empty", "-m", "lane work"],
        Some("2026-01-02T03:04:05-05:00"),
    );
    git(&sandbox, &["checkout", "-q", "main"], None);

    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "2025-01-01T00:00:00+00:00\tevent=dispatch\ttask={BUILDER_TASK}\tproject=sandbox\trole=builder\taccount=test-seat\tpool=codex:integration\toutcome=chain-primary\tagent=sandbox-buil-ts\tbranch={branch}\n\
             2025-01-01T00:01:00+00:00\tevent=started\ttask={BUILDER_TASK}\tpane={builder_pane}\n\
             2025-01-01T00:00:00+00:00\tevent=dispatch\ttask={SCOUT_TASK}\tproject=sandbox\trole=scout\taccount=test-seat\tpool=codex:integration\toutcome=chain-primary\tagent=sandbox-scou-ts\n\
             2025-01-01T00:01:00+00:00\tevent=started\ttask={SCOUT_TASK}\tpane={scout_pane}\n"
        ),
    )
    .unwrap();

    let calls_path = sandbox.root.join("calls.jsonl");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_CALLS", &calls_path)
        .args(["workers", "--read-only", "--json"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let row = |task: &str| {
        report["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task"] == task)
            .unwrap_or_else(|| panic!("no row for {task}: {}", stdout(&output)))
            .clone()
    };

    let builder = row(BUILDER_TASK);
    let stamp = builder["last_activity"]
        .as_str()
        .unwrap_or_else(|| panic!("builder last_activity must be a string: {builder}"));
    assert_eq!(stamp, "2026-01-02T08:04:05+00:00");
    let parsed = mv_core::time::parse_flexible(stamp).expect("RFC 3339");
    assert_eq!(parsed.offset(), time::UtcOffset::UTC);

    let scout = row(SCOUT_TASK);
    assert_eq!(
        scout["last_activity"],
        Value::Null,
        "no branch and no files must be null, never 0 or epoch: {scout}"
    );

    // Exactly the calls `workers` already made before this field existed:
    // one `agent list`, then one `pane read <pane> --lines 200` per listed
    // pane (the fake also lists its own seeded agents; this unlogged
    // listing is the baseline).
    let listing: Value = serde_json::from_slice(&sandbox.herdr(&["agent", "list"]).stdout).unwrap();
    let expected: BTreeSet<Vec<String>> = listing["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|agent| agent["pane_id"].as_str())
        .filter(|pane| !pane.is_empty())
        .map(|pane| {
            ["pane", "read", pane, "--lines", "200"]
                .map(String::from)
                .to_vec()
        })
        .collect();
    assert!(expected.iter().any(|read| read[2] == builder_pane));
    assert!(expected.iter().any(|read| read[2] == scout_pane));
    let calls: Vec<Vec<String>> = fs::read_to_string(&calls_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(calls[0], ["agent", "list"], "{calls:?}");
    assert_eq!(
        calls.len(),
        1 + expected.len(),
        "no extra Herdr call: {calls:?}"
    );
    let reads: BTreeSet<Vec<String>> = calls[1..].iter().cloned().collect();
    assert_eq!(reads, expected, "{calls:?}");
}
