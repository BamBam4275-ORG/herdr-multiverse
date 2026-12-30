//! Card `20261219-b-888291`: a brief that cites task ids of this project
//! gets each cited task's `result.md` copied into the new task's own
//! directory as a read-only snapshot, listed in a "Cited task results"
//! section; `--dry-run` lists the ids without copying.
//!
//! Every run uses the repository's fake Herdr (`HERDR_BIN_PATH`) and the
//! isolated sandbox: temporary HOME, config, state, and project checkouts.
//! Never the real fleet.

// Unix only: its tests start agents and set file modes.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use support::{assert_code, stdout, Sandbox};

const SCOUT: &str = "20261218-scout-3b8ed7";
const BUILDER: &str = "20261218-builder-aaaaaa";
const MISSING: &str = "20261218-critic-0f0f0f";
const LARGE: &str = "20261218-scout-111111";
const ESCAPING: &str = "20261218-scout-222222";

fn write_result(task_root: &Path, id: &str, text: &[u8]) -> PathBuf {
    let dir = task_root.join(".multiverse/tasks").join(id);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("result.md");
    fs::write(&path, text).unwrap();
    path
}

/// A main-checkout scout result, and a builder result inside a lane worktree.
fn seed_results(sandbox: &Sandbox) {
    write_result(
        &sandbox.project,
        SCOUT,
        b"# Scout findings\nmain checkout\n",
    );
    write_result(
        &sandbox.project.join(".multiverse/worktrees").join(BUILDER),
        BUILDER,
        b"# Builder result\nlane worktree\n",
    );
}

fn dispatch_builder(sandbox: &Sandbox, task: &str, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "dispatch",
        sandbox.project.to_str().unwrap(),
        task,
        "--role",
        "builder",
        "--no-reconcile",
        "--timeout",
        "5",
    ];
    args.extend_from_slice(extra);
    sandbox.cli(&args)
}

/// The new lane's own task directory (the only lane not seeded above).
fn new_task_dir(sandbox: &Sandbox) -> (String, PathBuf) {
    let lanes = sandbox.project.join(".multiverse/worktrees");
    let lane = fs::read_dir(&lanes)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name != BUILDER)
        .expect("dispatch must create its own lane");
    let dir = lanes.join(&lane).join(".multiverse/tasks").join(&lane);
    (lane, dir)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn cited_main_checkout_and_lane_results_are_copied_read_only_and_listed() {
    let sandbox = Sandbox::new();
    seed_results(&sandbox);
    let output = dispatch_builder(
        &sandbox,
        &format!(
            "Act on scout task {SCOUT}'s findings, then extend `{BUILDER}`; also see {MISSING}."
        ),
        &["--yes"],
    );
    assert_code(&output, 0);
    let (task, dir) = new_task_dir(&sandbox);

    let scout_copy = dir.join(format!("cited/{SCOUT}.result.md"));
    let builder_copy = dir.join(format!("cited/{BUILDER}.result.md"));
    assert_eq!(
        fs::read_to_string(&scout_copy).unwrap(),
        "# Scout findings\nmain checkout\n"
    );
    assert_eq!(
        fs::read_to_string(&builder_copy).unwrap(),
        "# Builder result\nlane worktree\n"
    );
    assert_eq!(mode(&scout_copy), 0o400);
    assert_eq!(mode(&builder_copy), 0o400);
    assert!(!dir.join(format!("cited/{MISSING}.result.md")).exists());

    let brief = fs::read_to_string(dir.join("brief.md")).unwrap();
    let section = brief
        .find("## Cited task results (read-only copies)\n")
        .expect("brief must carry the cited-results section");
    assert!(section > brief.find("## Context already established").unwrap());
    assert!(section < brief.find("\n## Write scope\n").unwrap());
    for expected in [
        format!(
            "- `.multiverse/tasks/{task}/cited/{SCOUT}.result.md` — {SCOUT}'s result.md, from the main checkout\n"
        ),
        format!(
            "- `.multiverse/tasks/{task}/cited/{BUILDER}.result.md` — {BUILDER}'s result.md, from lane `{BUILDER}`\n"
        ),
        format!(
            "- {MISSING} — not found: no result.md under this project's main checkout or lane worktrees\n"
        ),
    ] {
        assert!(brief.contains(&expected), "missing {expected:?} in:\n{brief}");
    }
    // The originals are untouched.
    assert_eq!(
        fs::read_to_string(
            sandbox
                .project
                .join(format!(".multiverse/tasks/{SCOUT}/result.md"))
        )
        .unwrap(),
        "# Scout findings\nmain checkout\n"
    );
}

#[test]
fn oversized_results_are_truncated_and_escaping_symlinks_are_refused() {
    let sandbox = Sandbox::new();
    let large = vec![b'x'; 300 * 1024];
    write_result(&sandbox.project, LARGE, &large);
    let secret = sandbox.root.join("outside-secret.md");
    fs::write(&secret, "outside the project\n").unwrap();
    let escaping = sandbox.project.join(".multiverse/tasks").join(ESCAPING);
    fs::create_dir_all(&escaping).unwrap();
    std::os::unix::fs::symlink(&secret, escaping.join("result.md")).unwrap();

    let output = dispatch_builder(
        &sandbox,
        &format!("Use {LARGE} and {ESCAPING}."),
        &["--yes"],
    );
    assert_code(&output, 0);
    let (_task, dir) = new_task_dir(&sandbox);

    let copy = fs::read(dir.join(format!("cited/{LARGE}.result.md"))).unwrap();
    assert!(copy.starts_with(&large[..256 * 1024]));
    assert!(!copy.starts_with(&large[..256 * 1024 + 1]));
    let note = String::from_utf8_lossy(&copy[256 * 1024..]);
    assert!(
        note.contains(&format!(
            "truncated — this copy holds the first 262144 of 307200 bytes of {LARGE}'s result.md"
        )),
        "{note}"
    );
    assert!(!dir.join(format!("cited/{ESCAPING}.result.md")).exists());

    let brief = fs::read_to_string(dir.join("brief.md")).unwrap();
    assert!(brief.contains("; truncated to its first 262144 of 307200 bytes\n"));
    assert!(brief.contains(&format!(
        "- {ESCAPING} — not copied: its result.md resolves outside this project\n"
    )));
    assert!(!brief.contains("outside the project\n"));
}

#[test]
fn dry_run_previews_cited_copies_without_writing_them() {
    let sandbox = Sandbox::new();
    seed_results(&sandbox);
    let before = sandbox.snapshot();
    let output = dispatch_builder(
        &sandbox,
        &format!("Build on {SCOUT} and {BUILDER}; {MISSING} too."),
        &["--dry-run"],
    );
    assert_code(&output, 0);
    let report = stdout(&output);
    assert!(
        report.contains(&format!(
            "/cited/{SCOUT}.result.md   (read-only copy of {SCOUT}'s result.md, from the main checkout)"
        )),
        "{report}"
    );
    assert!(report.contains(&format!(
        "/cited/{BUILDER}.result.md   (read-only copy of {BUILDER}'s result.md, from lane `{BUILDER}`)"
    )));
    assert!(report.contains("## Cited task results (read-only copies)"));
    assert!(report.contains(&format!("- {MISSING} — not found:")));
    assert_eq!(sandbox.snapshot(), before, "a dry run must write nothing");
}

#[test]
fn a_brief_citing_no_task_ids_has_no_cited_section() {
    let sandbox = Sandbox::new();
    seed_results(&sandbox);
    // Backlog card ids share the date-role-hex shape (role `b`) but are cards.
    let output = dispatch_builder(&sandbox, "Implement card 20261219-b-888291", &["--yes"]);
    assert_code(&output, 0);
    let (_task, dir) = new_task_dir(&sandbox);
    let brief = fs::read_to_string(dir.join("brief.md")).unwrap();
    assert!(!brief.contains("## Cited task results"));
    assert!(!dir.join("cited").exists());
}

/// A queued ticket resolves its citations when it actually launches: the
/// cited result is written only after the enqueue, and the drained launch
/// still copies it (and lists it, instead of "not found").
#[test]
fn a_queued_dispatch_copies_cited_results_at_launch_not_at_enqueue() {
    let sandbox = Sandbox::new();
    let config = sandbox.root.join("config/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("max_concurrent = 1\n{text}")).unwrap();
    // One running lane in the other project fills the one-slot fleet.
    let busy = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(busy.parent().unwrap()).unwrap();
    fs::write(
        &busy,
        format!(
            "{}\tevent=dispatch\ttask=20261218-scout-ffffff\tproject=recipient\trole=scout\t\
             account=test-seat\tpool=codex:integration\tagent=recipient-scou-ffffff\n",
            mv_core::time::now_stamp()
        ),
    )
    .unwrap();

    let output = sandbox.dispatch(
        &format!("Summarise {SCOUT}'s findings"),
        &["--yes", "--no-reconcile"],
    );
    assert_code(&output, 0);
    let task = stdout(&output)
        .lines()
        .find_map(|line| line.strip_prefix("queued "))
        .and_then(|rest| rest.split_once(" position "))
        .map(|(task, _)| task.to_string())
        .unwrap_or_else(|| panic!("not queued:\n{}", stdout(&output)));
    let task_dir = sandbox.project.join(".multiverse/tasks").join(&task);
    assert!(!task_dir.exists());

    write_result(&sandbox.project, SCOUT, b"written after the enqueue\n");
    fs::remove_file(&busy).unwrap();
    let drained = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&drained, 0);
    assert!(
        stdout(&drained).contains(&format!("queue: started {task}")),
        "{}",
        stdout(&drained)
    );

    let copy = task_dir.join(format!("cited/{SCOUT}.result.md"));
    assert_eq!(
        fs::read_to_string(&copy).unwrap(),
        "written after the enqueue\n"
    );
    assert_eq!(mode(&copy), 0o400);
    let brief = fs::read_to_string(task_dir.join("brief.md")).unwrap();
    assert!(brief.contains(&format!(
        "- `.multiverse/tasks/{task}/cited/{SCOUT}.result.md` — {SCOUT}'s result.md, from the main checkout\n"
    )));
    assert!(!brief.contains("not found"));
}
