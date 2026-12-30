//! Card `20261220-b-9f452d`: a plain `multiverse dispatch` that fails
//! after `prepare` / `write_brief` and before `record_dispatch` writes no
//! routing-log line, so nothing later reconciles what it created. It must
//! roll back its own task directory and fresh, clean writer lane (branch
//! and base ref included), the way a drained queue ticket's unrecorded
//! start already does, and must leave a lane holding commits, uncommitted
//! changes, or a live pane, a lane whose pane listing Herdr cannot give,
//! and every recorded failed start exactly as they are.
//!
//! Failure seams, all inside the sandbox: a `post-checkout` hook that
//! fails `git worktree add` after it created the lane and branch (the
//! half-successful `Worktrees::create`), and a read-only routing log that
//! fails `record_dispatch` itself, after the brief exists.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

fn git(sandbox: &Sandbox, cwd: &Path, args: &[&str]) -> String {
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
    stdout(&output)
}

/// Keep task state out of the project's Git status, as a real project
/// does, so only what a test plants reads as uncommitted work.
fn ignore_task_state(sandbox: &Sandbox) {
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    git(sandbox, &sandbox.project, &["add", ".gitignore"]);
    git(
        sandbox,
        &sandbox.project,
        &["commit", "-qm", "ignore task state"],
    );
}

fn dump(output: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    )
}

fn dispatch_with(sandbox: &Sandbox, herdr: Option<&Path>, role: &str, extra: &[&str]) -> Output {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    if let Some(herdr) = herdr {
        command.env("HERDR_BIN_PATH", herdr);
    }
    command
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Inspect the sandbox project",
            "--role",
            role,
            "--no-reconcile",
            "--timeout",
            "5",
        ])
        .args(extra)
        .output()
        .unwrap()
}

/// The id a `--yes` dispatch of the same material will mint.
fn predicted_task(sandbox: &Sandbox, role: &str) -> String {
    let output = dispatch_with(sandbox, None, role, &["--dry-run"]);
    stdout(&output)
        .lines()
        .find_map(|line| line.strip_prefix("CARD  ").map(str::to_string))
        .unwrap_or_else(|| panic!("expected CARD line in:\n{}", dump(&output)))
}

fn lane_path(sandbox: &Sandbox, task: &str) -> PathBuf {
    sandbox.project.join(".multiverse/worktrees").join(task)
}

fn branch_exists(sandbox: &Sandbox, task: &str) -> bool {
    mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .branch_exists(task)
        .unwrap()
}

fn base_ref_exists(sandbox: &Sandbox, task: &str) -> bool {
    !git(
        sandbox,
        &sandbox.project,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("refs/multiverse/base/{task}"),
        ],
    )
    .trim()
    .is_empty()
}

fn routing_log(sandbox: &Sandbox) -> String {
    fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap_or_default()
}

/// A `post-checkout` hook that runs `body` inside a freshly added lane and
/// then fails, so `git worktree add` exits non-zero after it has already
/// registered the lane and created its branch — and before `create`
/// records the base ref.
fn failing_checkout_hook(sandbox: &Sandbox, body: &str) {
    let hooks = sandbox.project.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncase \"$PWD\" in\n  */.multiverse/worktrees/*)\n{body}\n    exit 1\n    ;;\nesac\nexit 0\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Makes the routing log read-only, so `record_dispatch`'s append fails
/// after `prepare` and `write_brief`. `false` when this process ignores
/// file modes (uid 0), where the seam cannot fail anything.
fn read_only_routing_log(sandbox: &Sandbox) -> bool {
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        &log,
        "2025-01-01T00:00:00Z\tevent=note\ttask=20250101-scout-000000\n",
    )
    .unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new().append(true).open(&log).is_ok() {
        fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).unwrap();
        eprintln!("skipping: this process can append to a 0o444 file (e.g. uid 0)");
        return false;
    }
    true
}

/// A `HERDR_BIN_PATH` wrapper: `body` (POSIX sh, `$REAL` names the
/// repository fake) runs first; every call it does not answer is exec'd
/// to the fake unchanged.
fn herdr_wrapper(sandbox: &Sandbox, name: &str, body: &str) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| key.to_str() == Some("HERDR_BIN_PATH"))
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .expect("the sandbox points HERDR_BIN_PATH at the repository fake");
    let path = sandbox.root.join(name);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nREAL='{}'\n{body}\nexec \"$REAL\" \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Half-successful `Worktrees::create`: the lane and branch exist, no base
/// ref, no routing record. Remove the rollback in the ordinary dispatch
/// path and both stay with nothing that will ever reclaim them.
#[test]
fn a_half_created_lane_is_rolled_back_when_nothing_was_recorded() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    failing_checkout_hook(&sandbox, "");

    let output = dispatch_with(&sandbox, None, "builder", &["--yes"]);
    assert_code(&output, 1);
    assert!(
        stderr(&output).contains("worktree create"),
        "{}",
        dump(&output)
    );
    assert!(!routing_log(&sandbox).contains(&format!("task={task}")));
    assert!(!lane_path(&sandbox, &task).exists(), "{}", dump(&output));
    assert!(!branch_exists(&sandbox, &task), "{}", dump(&output));
    assert!(!base_ref_exists(&sandbox, &task));
    assert!(!sandbox
        .project
        .join(".multiverse/tasks")
        .join(&task)
        .exists());
}

/// A writer whose `record_dispatch` fails after the lane, its base ref and
/// the lane's brief all exist. Remove the rollback and all three stay.
#[test]
fn a_writer_lane_with_its_brief_is_rolled_back_when_record_dispatch_fails() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    if !read_only_routing_log(&sandbox) {
        return;
    }

    let input = sandbox.root.join("notes.md");
    fs::write(&input, "dispatch input\n").unwrap();
    let output = dispatch_with(
        &sandbox,
        None,
        "builder",
        &["--yes", "--input", input.to_str().unwrap()],
    );
    assert_code(&output, 1);
    assert!(stderr(&output).contains("routing log"), "{}", dump(&output));
    assert!(!lane_path(&sandbox, &task).exists(), "{}", dump(&output));
    assert!(!branch_exists(&sandbox, &task), "{}", dump(&output));
    assert!(!base_ref_exists(&sandbox, &task));
    // Another project's lane guard key is never derived here; this one's
    // own guard was never installed (it is installed after the record).
    let guard = mv_engine::runner::lane_guard_task_dir(
        &sandbox.root.join("runtime"),
        &sandbox.project,
        &task,
    )
    .unwrap();
    assert!(!guard.exists());
}

/// A reader's task directory in the shared checkout, brief written, with
/// `record_dispatch` failing. Remove the rollback and the directory stays,
/// invisible to `tasks --reconcile` and sweep (they read routing records).
#[test]
fn a_readers_task_directory_is_removed_when_record_dispatch_fails() {
    let sandbox = Sandbox::new();
    let task = predicted_task(&sandbox, "scout");
    if !read_only_routing_log(&sandbox) {
        return;
    }

    let output = dispatch_with(&sandbox, None, "scout", &["--yes"]);
    assert_code(&output, 1);
    assert!(stderr(&output).contains("routing log"), "{}", dump(&output));
    assert!(
        !sandbox
            .project
            .join(".multiverse/tasks")
            .join(&task)
            .exists(),
        "{}",
        dump(&output)
    );
    // The shared checkout itself, and its unrelated state, stay.
    assert!(sandbox.project.join("README.md").exists());
    assert!(routing_log(&sandbox).contains("task=20250101-scout-000000"));
}

/// A lane that already holds a commit is never removed, even unrecorded.
#[test]
fn a_lane_holding_a_commit_is_kept() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    failing_checkout_hook(
        &sandbox,
        "    git -c user.name=Hook -c user.email=hook@example.invalid -c commit.gpgsign=false \
         commit -q --allow-empty -m 'hook work' || exit 2",
    );

    let output = dispatch_with(&sandbox, None, "builder", &["--yes"]);
    assert_code(&output, 1);
    assert!(lane_path(&sandbox, &task).exists(), "{}", dump(&output));
    assert!(branch_exists(&sandbox, &task), "{}", dump(&output));
    assert!(
        stderr(&output).contains("already holds commits"),
        "{}",
        dump(&output)
    );
}

/// A lane with uncommitted work outside `.multiverse/` is never removed.
/// Without the dirty check `worktree remove --force` would discard it.
#[test]
fn a_lane_with_uncommitted_changes_is_kept() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    failing_checkout_hook(&sandbox, "    echo 'not ours' > stray.txt");

    let output = dispatch_with(&sandbox, None, "builder", &["--yes"]);
    assert_code(&output, 1);
    let lane = lane_path(&sandbox, &task);
    assert_eq!(
        fs::read_to_string(lane.join("stray.txt")).unwrap_or_default(),
        "not ours\n",
        "{}",
        dump(&output)
    );
    assert!(branch_exists(&sandbox, &task));
    assert!(
        stderr(&output).contains("uncommitted changes"),
        "{}",
        dump(&output)
    );
}

/// A hook's unrelated task state is not dispatch-owned scaffolding, even
/// when the project ignores `.multiverse/`. Each path must stop cleanup
/// independently; the other task's directory is not this attempt's.
#[test]
fn unrelated_multiverse_files_keep_the_lane() {
    for ignored in [false, true] {
        for relative in [
            ".multiverse/not-owned.txt",
            ".multiverse/tasks/another-task/brief.md",
        ] {
            let sandbox = Sandbox::new();
            if ignored {
                ignore_task_state(&sandbox);
            }
            let task = predicted_task(&sandbox, "builder");
            failing_checkout_hook(
                &sandbox,
                &format!(
                    "    mkdir -p .multiverse/tasks/another-task\n    echo 'not ours' > {relative}"
                ),
            );

            let output = dispatch_with(&sandbox, None, "builder", &["--yes"]);
            assert_code(&output, 1);
            let lane = lane_path(&sandbox, &task);
            assert!(lane.exists(), "{}", dump(&output));
            assert_eq!(
                fs::read_to_string(lane.join(relative)).unwrap(),
                "not ours\n",
                "{}",
                dump(&output)
            );
            assert!(branch_exists(&sandbox, &task));
            assert!(
                stderr(&output).contains("warning: dispatch:")
                    && stderr(&output).contains("uncommitted changes"),
                "{}",
                dump(&output)
            );
        }
    }
}

/// The expected brief bytes come from the launch, not a later directory
/// snapshot that would mistake another writer's edits for our scaffold.
#[test]
fn a_modified_dispatch_brief_keeps_the_lane() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    if !read_only_routing_log(&sandbox) {
        return;
    }
    let lane = lane_path(&sandbox, &task);
    let brief = lane.join(".multiverse/tasks").join(&task).join("brief.md");
    let herdr = herdr_wrapper(
        &sandbox,
        "modify-brief-herdr.sh",
        &format!(
            "if [ -f {brief} ]; then echo 'unrelated edit' >> {brief}; fi",
            brief = sh_quote(&brief),
        ),
    );

    let output = dispatch_with(&sandbox, Some(&herdr), "builder", &["--yes"]);
    assert_code(&output, 1);
    assert!(lane.exists(), "{}", dump(&output));
    assert!(fs::read_to_string(&brief)
        .unwrap()
        .contains("unrelated edit"));
    assert!(branch_exists(&sandbox, &task));
    assert!(
        stderr(&output).contains("warning: dispatch:")
            && stderr(&output).contains("uncommitted changes"),
        "{}",
        dump(&output)
    );
}

/// The parent repository can still check branch ancestry, but the lane's
/// damaged git pointer makes its status unknowable. Never force-remove it.
#[test]
fn a_lane_is_kept_when_git_status_fails() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    failing_checkout_hook(
        &sandbox,
        "    printf 'gitdir: missing-git-directory\\n' > .git",
    );

    let output = dispatch_with(&sandbox, None, "builder", &["--yes"]);
    assert_code(&output, 1);
    let lane = lane_path(&sandbox, &task);
    assert!(lane.exists(), "{}", dump(&output));
    assert_eq!(
        fs::read_to_string(lane.join(".git")).unwrap(),
        "gitdir: missing-git-directory\n"
    );
    assert!(branch_exists(&sandbox, &task));
    assert!(
        stderr(&output).contains("warning: dispatch:")
            && stderr(&output).contains("git status in lane:"),
        "{}",
        dump(&output)
    );
}

/// Make the append-failure seam unreadable too, after the brief exists.
/// Neither a reader's task directory nor a writer's lane may be removed
/// without proof that the log does not record this task.
#[test]
fn an_unreadable_routing_log_keeps_all_artifacts() {
    for role in ["scout", "builder"] {
        let sandbox = Sandbox::new();
        ignore_task_state(&sandbox);
        let task = predicted_task(&sandbox, role);
        if !read_only_routing_log(&sandbox) {
            return;
        }
        let cwd = if role == "builder" {
            lane_path(&sandbox, &task)
        } else {
            sandbox.project.clone()
        };
        let brief = cwd.join(".multiverse/tasks").join(&task).join("brief.md");
        let log = sandbox.project.join(".multiverse/routing.log");
        let herdr = herdr_wrapper(
            &sandbox,
            "unreadable-log-herdr.sh",
            &format!(
                "if [ -f {brief} ]; then chmod 000 {log}; fi",
                brief = sh_quote(&brief),
                log = sh_quote(&log),
            ),
        );

        let output = dispatch_with(&sandbox, Some(&herdr), role, &["--yes"]);
        let unreadable = fs::read(&log).is_err();
        fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(unreadable, "the hook must make the log unreadable");
        assert_code(&output, 1);
        assert!(brief.exists(), "{}", dump(&output));
        assert!(
            stderr(&output).contains("warning: dispatch:")
                && stderr(&output).contains("routing log could not be read"),
            "{}",
            dump(&output)
        );
        if role == "builder" {
            assert!(cwd.exists());
            assert!(branch_exists(&sandbox, &task));
            assert!(base_ref_exists(&sandbox, &task));
        }
    }
}

/// A lane some live pane has as its working directory is never removed.
#[test]
fn a_lane_a_live_pane_is_inside_is_kept() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    failing_checkout_hook(&sandbox, "");
    let lane = lane_path(&sandbox, &task);
    let herdr = herdr_wrapper(
        &sandbox,
        "live-pane-herdr.sh",
        &format!(
            "if [ \"$1\" = pane ] && [ \"$2\" = list ] && [ -d {lane} ]; then\n  \
             printf '%s\\n' '{{\"id\":\"cli:pane:list\",\"result\":{{\"panes\":[{{\"pane_id\":\"w9:p9\",\"cwd\":\"'{lane}'\"}}]}}}}'\n  \
             exit 0\nfi",
            lane = sh_quote(&lane)
        ),
    );

    let output = dispatch_with(&sandbox, Some(&herdr), "builder", &["--yes"]);
    assert_code(&output, 1);
    assert!(lane.exists(), "{}", dump(&output));
    assert!(branch_exists(&sandbox, &task));
    assert!(
        stderr(&output).contains("a live pane is inside lane"),
        "{}",
        dump(&output)
    );
}

/// A pane listing Herdr cannot give is uncertainty, not "no pane": keep.
#[test]
fn a_lane_is_kept_when_herdr_cannot_list_panes() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    failing_checkout_hook(&sandbox, "");
    let lane = lane_path(&sandbox, &task);
    let herdr = herdr_wrapper(
        &sandbox,
        "no-pane-list-herdr.sh",
        &format!(
            "if [ \"$1\" = pane ] && [ \"$2\" = list ] && [ -d {lane} ]; then\n  \
             echo 'pane list unavailable' >&2\n  exit 1\nfi",
            lane = sh_quote(&lane)
        ),
    );

    let output = dispatch_with(&sandbox, Some(&herdr), "builder", &["--yes"]);
    assert_code(&output, 1);
    assert!(lane.exists(), "{}", dump(&output));
    assert!(branch_exists(&sandbox, &task));
    assert!(
        stderr(&output).contains("could not list panes"),
        "{}",
        dump(&output)
    );
}

/// A start that fails after `record_dispatch` is a recorded failed start:
/// its lane, brief and routing record are kept for inspection and
/// re-dispatch, untouched by the unrecorded rollback.
#[test]
fn a_recorded_failed_start_keeps_its_lane() {
    let sandbox = Sandbox::new();
    ignore_task_state(&sandbox);
    let task = predicted_task(&sandbox, "builder");
    let herdr = herdr_wrapper(
        &sandbox,
        "fail-start-herdr.sh",
        "case \" $* \" in\n  *\" agent start \"*|*\" pane run \"*launch.sh*)\n    \
         printf '%s\\n' '{\"id\":\"cli:agent:start\",\"error\":{\"code\":\"agent_not_ready\",\"message\":\"not ready\"}}' >&2\n    \
         exit 1\n    ;;\nesac",
    );

    let output = dispatch_with(&sandbox, Some(&herdr), "builder", &["--yes"]);
    assert_code(&output, 1);
    let log = routing_log(&sandbox);
    assert!(
        log.lines()
            .any(|line| line.contains(&format!("task={task}\t"))
                && line.contains("state=failed-to-start")),
        "{log}\n{}",
        dump(&output)
    );
    let lane = lane_path(&sandbox, &task);
    assert!(lane.exists(), "{}", dump(&output));
    assert!(lane
        .join(".multiverse/tasks")
        .join(&task)
        .join("brief.md")
        .exists());
    assert!(branch_exists(&sandbox, &task));
    assert!(base_ref_exists(&sandbox, &task));
}
