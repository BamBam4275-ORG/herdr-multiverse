//! Project-declared ignored output must pass the same prune and summary gates.

// Unix only: not ported yet. Removing worktrees works on Windows; see
// `windows_removal_tests` in mv-state.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;

use support::{assert_code, stdout, Sandbox};

fn seed_merged_lane(sandbox: &Sandbox, roster: &str, ignored_path: &str) -> std::path::PathBuf {
    fs::write(
        sandbox.project.join(".gitignore"),
        ".multiverse/\nsite/\nprivate/\n",
    )
    .unwrap();
    for args in [
        vec!["add", ".gitignore"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "ignore generated output",
        ],
    ] {
        assert_code(&sandbox.command("git").args(args).output().unwrap(), 0);
    }
    let task = "20261218-builder-aaaaaa";
    let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .create(task, "HEAD")
        .unwrap();
    let state = sandbox.project.join(".multiverse");
    fs::write(state.join("roster.toml"), roster).unwrap();
    let task_dir = state.join("tasks").join(task);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("status"), "done\n").unwrap();
    fs::write(task_dir.join("result.md"), "checked\n").unwrap();
    fs::write(
        state.join("routing.log"),
        format!(
            "2026-12-18T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\tbranch=multiverse/{task}\n\
             2026-12-18T00:01:00+00:00\tevent=result\ttask={task}\tstatus=done\tstate=done\trevisions=0\tpane=w1:p1\n"
        ),
    )
    .unwrap();
    let output = lane.path.join(ignored_path);
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::write(output, "lane output\n").unwrap();
    lane.path
}

#[test]
fn prune_uses_roster_regenerable_paths_and_reclaimable_agrees() {
    let sandbox = Sandbox::new();
    let lane = seed_merged_lane(
        &sandbox,
        "[lane_setup]\nregenerable = [\"site/\"]\n",
        "site/index.html",
    );
    let reclaimable = sandbox.cli(&["tasks", "sandbox", "--no-reconcile", "--reclaimable"]);
    assert_code(&reclaimable, 0);
    let text = stdout(&reclaimable);
    assert!(text.contains("stale bookkeeping"), "{text}");
    assert!(!text.contains("unrescued"), "{text}");

    let preview = sandbox.cli(&[
        "worktrees",
        sandbox.project.to_str().unwrap(),
        "--prune",
        "--dry-run",
    ]);
    assert_code(&preview, 0);
    let text = stdout(&preview);
    assert!(text.contains("[clean]  holds nothing"), "{text}");
    assert!(
        text.contains("    would delete 1 ignored path(s): site/\n    would remove\n"),
        "{text}"
    );
    assert!(lane.join("site/index.html").exists());

    let output = sandbox.cli(&[
        "worktrees",
        sandbox.project.to_str().unwrap(),
        "--prune",
        "--yes",
    ]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains("skipped (regenerable) site/index.html"),
        "{text}"
    );
    assert!(!text.contains("rescued index.html"), "{text}");
    assert!(!lane.exists());
    assert!(!sandbox.project.join("site/index.html").exists());
}

/// Fails when an ignored file that nothing declares regenerable goes before
/// `--yes`, when the plan does not name it, or when the run calls it
/// regenerable.
#[test]
fn prune_names_undeclared_or_nonmatching_ignored_output_and_takes_it_only_with_yes() {
    for (roster, ignored_path, named) in [
        ("", "site/index.html", "site/"),
        (
            "[lane_setup]\nregenerable = [\"site/\"]\n",
            "private/notes.txt",
            "private/",
        ),
    ] {
        let sandbox = Sandbox::new();
        let lane = seed_merged_lane(&sandbox, roster, ignored_path);
        let path = sandbox.project.to_str().unwrap();
        let output = sandbox.cli(&["worktrees", path, "--prune"]);
        assert_code(&output, 0);
        let text = stdout(&output);
        assert!(text.contains("[clean, 1 ignored file(s)]"), "{text}");
        let line = format!("    would delete 1 ignored path(s): {named}\n");
        assert!(text.contains(&line), "{text}");
        assert!(lane.join(ignored_path).exists());

        let output = sandbox.cli(&["worktrees", path, "--prune", "--yes"]);
        assert_code(&output, 0);
        let text = stdout(&output);
        assert!(!text.contains("skipped (regenerable)"), "{text}");
        assert!(!lane.exists(), "{text}");
    }
}
