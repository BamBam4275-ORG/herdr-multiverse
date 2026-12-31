//! Single-seat surfaces (card `20261207-b-d23ee9`): plain `status` and the
//! board show a pinned project's single-vendor-review flag and any borrowed
//! Critics, and `add`/`new --seat` pin a newly registered project.
//!
//! Every run uses the repository's fake Herdr, a temporary config, state,
//! HOME and project, and an environment with no pane or socket variables —
//! never the real fleet.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

const CONFIG_HEAD: &str = "# operator note: keep this comment\n";

/// Two seats on two vendors and three projects: `project-a` pinned to
/// `seat-a` (single-vendor review), `project-b` pinned to `seat-b` with
/// `borrow_critic`, and an ordinary fleet-queue `project-c`.
fn write_config(sandbox: &Sandbox) {
    let project_c = sandbox.root.join("project-c");
    fs::create_dir_all(&project_c).unwrap();
    let config = format!(
        r#"{CONFIG_HEAD}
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

[projects.project-a]
path = '{project_a}'
seat = "seat-a"   # pinned

[projects.project-a.chains]
scout = ["seat-a"]

[projects.project-b]
path = '{project_b}'
seat = "seat-b"
borrow_critic = true

[projects.project-b.chains]
scout = ["seat-b"]

[projects.project-c]
path = '{project_c}'

[projects.project-c.chains]
scout = ["seat-a", "seat-b"]

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
codex = "gpt-test"
"#,
        codex_home = sandbox.root.join("codex-home").display(),
        project_a = sandbox.project.display(),
        project_b = sandbox.recipient.display(),
        project_c = project_c.display(),
    );
    fs::write(config_path(sandbox), config).unwrap();
}

fn config_path(sandbox: &Sandbox) -> std::path::PathBuf {
    sandbox.root.join("config/config.toml")
}

fn cli(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .env("COLUMNS", "400")
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

/// One borrowed-Critic dispatch record, the shape dispatch writes.
fn seed_borrowed_critic(root: &Path, project: &str, task: &str) {
    let log = root.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut text = fs::read_to_string(&log).unwrap_or_default();
    text.push_str(&format!(
        "{when}\tevent=dispatch\ttask={task}\tproject={project}\trole=critic\t\
         account=seat-a\tpool=codex:a\toutcome=chain-primary\treason=\t\
         agent={project}-crit-1\tbranch=\tborrowed_critic=true\n",
        when = mv_core::time::now_stamp(),
    ));
    fs::write(log, text).unwrap();
}

fn git_repo(sandbox: &Sandbox, name: &str) -> std::path::PathBuf {
    let dir = sandbox.root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let mut git = sandbox.command("git");
    git.current_dir(&dir).args(["init", "-q", "-b", "main"]);
    assert_code(&git.output().unwrap(), 0);
    dir
}

/// The block `add` inserted for `[projects.<name>]` (its table and chains
/// table, up to the next non-project header), and `after` with that block
/// cut out — which must be the config exactly as it was before.
fn split_new_block(after: &str, name: &str) -> (String, String) {
    let start = after
        .find(&format!("\n[projects.{name}]\n"))
        .expect("new table present");
    let end = after[start + 1..]
        .find("\n[roles.")
        .map_or(after.len(), |offset| start + 1 + offset);
    (
        after[start..end].to_owned(),
        format!("{}{}", &after[..start], &after[end..]),
    )
}

/// The text of `[projects.<name>]`'s own body, up to the next header.
fn project_body(config: &str, name: &str) -> String {
    let header = format!("[projects.{name}]\n");
    let start = config.find(&header).expect("table present") + header.len();
    let rest = &config[start..];
    rest[..rest.find("\n[").unwrap_or(rest.len())].to_owned()
}

/// The entry of `name` in `status --json`: how the program itself reads the
/// config.
fn status_of(sandbox: &Sandbox, name: &str) -> serde_json::Value {
    let status = cli(sandbox, &["status", "--json"]);
    assert_code(&status, 0);
    let status: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    status["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["name"] == name)
        .unwrap()
        .clone()
}

#[test]
fn plain_status_shows_single_vendor_review_and_borrowed_critics() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    seed_borrowed_critic(&sandbox.recipient, "project-b", "20261207-critic-aaaaaa");
    let output = cli(&sandbox, &["status"]);
    assert_code(&output, 0);
    assert_eq!(
        stdout(&output),
        "projects:\n\
         \x20 project-a  seat seat-a · own queue (max 2 lanes) · single-vendor review\n\
         \x20 project-b  seat seat-b · own queue (max 2 lanes) · critic may borrow\n\
         \x20   borrowed critic: 20261207-critic-aaaaaa\n\
         \x20 project-c  fleet queue\n"
    );
    assert_eq!(stderr(&output), "");
}

#[test]
fn board_review_card_shows_single_vendor_review_and_borrowed_critics() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    seed_borrowed_critic(&sandbox.recipient, "project-b", "20261207-critic-aaaaaa");
    let board = cli(&sandbox, &["board", "--all", "--read-only"]);
    assert_code(&board, 0);
    let text = stdout(&board);
    assert!(text.contains("REVIEW"), "{text}");
    assert!(
        text.contains("project-a  seat-a · single-vendor review"),
        "{text}"
    );
    assert!(
        text.contains("project-b  seat-b · critic may borrow"),
        "{text}"
    );
    assert!(
        text.contains("project-b  1 borrowed critic · latest 20261207-critic-aaaaaa"),
        "{text}"
    );
    // project-c is unpinned with no borrowed Critic: no REVIEW line.
    assert!(!text.contains("project-c  seat"), "{text}");
    assert!(!text.contains("project-c  1 borrowed"), "{text}");
}

#[test]
fn add_with_seat_writes_only_the_seat_key_and_keeps_comments() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let repo = git_repo(&sandbox, "project-d");
    let before = fs::read_to_string(config_path(&sandbox)).unwrap();
    let output = cli(
        &sandbox,
        &[
            "add",
            repo.to_str().unwrap(),
            "--name",
            "project-d",
            "--seat",
            "seat-b",
        ],
    );
    assert_code(&output, 0);
    let after = fs::read_to_string(config_path(&sandbox)).unwrap();
    let (block, rest) = split_new_block(&after, "project-d");
    assert_eq!(rest, before, "existing text, comments included, is kept");
    assert!(after.contains("seat = \"seat-a\"   # pinned"), "{after}");
    let body = project_body(&after, "project-d");
    assert_eq!(
        body.lines().filter(|l| !l.trim().is_empty()).count(),
        2,
        "path and seat only:\n{body}"
    );
    assert!(body.contains("seat = \"seat-b\""), "{body}");
    assert!(!block.contains("queue"), "{block}");
    assert!(!block.contains("max_lanes"), "{block}");
    let project = status_of(&sandbox, "project-d");
    assert_eq!(project["seat"], "seat-b");
    assert_eq!(project["queue"], "own");
    assert_eq!(project["single_vendor_review"], true);
}

#[test]
fn add_dry_run_with_seat_previews_the_seat_and_writes_nothing() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let repo = git_repo(&sandbox, "project-d");
    let before = fs::read(config_path(&sandbox)).unwrap();
    let output = cli(
        &sandbox,
        &[
            "add",
            repo.to_str().unwrap(),
            "--seat",
            "seat-a",
            "--dry-run",
        ],
    );
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("[projects.project-d]\npath = "),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("\nseat = \"seat-a\"\n"),
        "{}",
        stdout(&output)
    );
    assert_eq!(fs::read(config_path(&sandbox)).unwrap(), before);
}

#[test]
fn add_with_an_unknown_seat_exits_2_and_leaves_config_byte_identical() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let repo = git_repo(&sandbox, "project-d");
    let before = fs::read(config_path(&sandbox)).unwrap();
    let output = cli(
        &sandbox,
        &["add", repo.to_str().unwrap(), "--seat", "seat-z"],
    );
    assert_code(&output, 2);
    assert_eq!(
        stderr(&output),
        "error: --seat \"seat-z\" is not a configured seat; known seats: seat-a, seat-b\n"
    );
    assert_eq!(fs::read(config_path(&sandbox)).unwrap(), before);
}

#[test]
fn new_with_an_unknown_seat_exits_2_before_creating_anything() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let target = sandbox.root.join("project-e");
    let before = fs::read(config_path(&sandbox)).unwrap();
    let output = cli(
        &sandbox,
        &[
            "new",
            "project-e",
            "--path",
            target.to_str().unwrap(),
            "--seat",
            "seat-z",
            "--yes",
        ],
    );
    assert_code(&output, 2);
    assert!(
        stderr(&output).contains("--seat \"seat-z\" is not a configured seat"),
        "{}",
        stderr(&output)
    );
    assert!(!target.exists());
    assert_eq!(fs::read(config_path(&sandbox)).unwrap(), before);
}

#[test]
fn new_with_seat_registers_the_project_pinned() {
    let sandbox = Sandbox::new();
    write_config(&sandbox);
    let target = sandbox.root.join("project-e");
    let plan = cli(
        &sandbox,
        &[
            "new",
            "project-e",
            "--path",
            target.to_str().unwrap(),
            "--seat",
            "seat-a",
            "--dry-run",
        ],
    );
    assert_code(&plan, 0);
    assert!(
        stdout(&plan).contains("in config.toml (seat = \"seat-a\")"),
        "{}",
        stdout(&plan)
    );
    let before = fs::read_to_string(config_path(&sandbox)).unwrap();
    let output = cli(
        &sandbox,
        &[
            "new",
            "project-e",
            "--path",
            target.to_str().unwrap(),
            "--seat",
            "seat-a",
            "--yes",
        ],
    );
    assert_code(&output, 0);
    let after = fs::read_to_string(config_path(&sandbox)).unwrap();
    let (block, rest) = split_new_block(&after, "project-e");
    assert_eq!(rest, before, "existing text, comments included, is kept");
    let body = project_body(&after, "project-e");
    assert!(body.contains("seat = \"seat-a\""), "{body}");
    assert!(!block.contains("queue"), "{block}");
    #[cfg(unix)]
    {
        let config = mv_config::load::load_config(&config_path(&sandbox)).unwrap();
        let placement = config.placement("project-e");
        assert_eq!(placement.seat.as_deref(), Some("seat-a"));
        assert!(placement.is_own_queue());
    }
    let project = status_of(&sandbox, "project-e");
    assert_eq!(project["seat"], "seat-a");
    assert_eq!(project["queue"], "own");
    // Windows makes and registers the project, and says what it left out.
    if cfg!(windows) {
        let text = stdout(&output);
        assert!(
            text.contains(
                "note: project-e was created and registered, but did not start: \
                 starting a Nexus is not supported on Windows yet"
            ),
            "{text}"
        );
    }
}
