//! Regression for agents repeating the relative output path after changing cwd.
//! Every CLI call uses support's fake Herdr and isolated HOME/config/state.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::PathBuf;

use support::{assert_code, Sandbox};

const TASK: &str = "20250101-builder-abcdef";

struct Fixture {
    sandbox: Sandbox,
    canonical: PathBuf,
    nested: PathBuf,
}

impl Fixture {
    fn new(status: &str) -> Self {
        let sandbox = Sandbox::new();
        fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
        assert_code(
            &sandbox
                .command("git")
                .args(["add", ".gitignore"])
                .output()
                .unwrap(),
            0,
        );
        assert_code(
            &sandbox
                .command("git")
                .args([
                    "-c",
                    "user.name=Integration Test",
                    "-c",
                    "user.email=integration@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "ignore task state",
                ])
                .output()
                .unwrap(),
            0,
        );
        let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
            .unwrap()
            .create(TASK, "HEAD")
            .unwrap()
            .path;
        let relative = PathBuf::from(".multiverse/tasks").join(TASK);
        let canonical = lane.join(&relative);
        let nested = canonical.join(&relative);
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("status"), status).unwrap();
        fs::write(
            nested.join("result.md"),
            "# Result\nCompleted in the nested directory.\n",
        )
        .unwrap();
        fs::write(sandbox.project.join(".multiverse/routing.log"), format!(
            "2025-01-01T00:00:00Z\tevent=dispatch\ttask={TASK}\trole=builder\taccount=test-seat\tbranch=multiverse/{TASK}\n\
             2025-01-01T00:01:00Z\tevent=started\ttask={TASK}\tpane=w99:p1\n"
        )).unwrap();
        Self {
            sandbox,
            canonical,
            nested,
        }
    }

    fn reconcile(&self, expected_status: &str, expected_state: &str) {
        let output = self.sandbox.cli(&["tasks", "--reconcile"]);
        assert_code(&output, 0);
        let log = fs::read_to_string(self.sandbox.project.join(".multiverse/routing.log")).unwrap();
        let results: Vec<_> = log
            .lines()
            .filter(|line| line.contains("\tevent=result\t"))
            .collect();
        assert_eq!(
            results.len(),
            1,
            "must record the real outcome rather than leave the lane stalled: {log}"
        );
        assert!(
            results[0].contains(&format!(
                "task={TASK}\tstatus={expected_status}\tstate={expected_state}\t"
            )),
            "{log}"
        );
    }
}

#[test]
fn reconcile_records_nested_only_outcomes_without_moving_or_writing_the_files() {
    // Revert mutation: return only the canonical path from tasks::task_read_path.
    for status in ["done", "blocked", "failed"] {
        let fixture = Fixture::new(status);
        let files: Vec<_> = ["status", "result.md"]
            .into_iter()
            .map(|name| {
                let path = fixture.nested.join(name);
                let bytes = fs::read(&path).unwrap();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                (path, bytes, modified)
            })
            .collect();
        fixture.reconcile(status, "reconciled");
        assert!(!fixture.canonical.join("status").exists());
        assert!(!fixture.canonical.join("result.md").exists());
        for (path, bytes, modified) in files {
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
        }
    }
}

#[test]
fn reconcile_prefers_canonical_status_when_both_files_exist() {
    // Revert mutation: prefer nested status even when the canonical entry exists.
    let fixture = Fixture::new("done");
    fs::write(fixture.canonical.join("status"), "blocked").unwrap();
    fixture.reconcile("blocked", "reconciled");
    assert_eq!(
        fs::read_to_string(fixture.nested.join("status")).unwrap(),
        "done"
    );
}

#[test]
fn reconcile_prefers_canonical_empty_result_over_nested_findings() {
    // Revert mutation: prefer nested findings over an existing empty canonical result.
    let fixture = Fixture::new("done");
    fs::write(fixture.canonical.join("status"), "done").unwrap();
    fs::write(fixture.canonical.join("result.md"), "").unwrap();
    fixture.reconcile("done", "done-without-result");
}
