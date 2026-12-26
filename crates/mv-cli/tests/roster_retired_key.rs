//! Finding A17: a retired role key in one project's `.multiverse/roster.toml`
//! blocks that project only. `check`, `dispatch` and `board` report it there,
//! and every other project keeps working. Card `20261225-b-c4c71b`: `doctor`
//! reports the block and exits 1; `start`/`up` warn, leave that Nexus
//! unopened, and still start the healthy project.
#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use mv_core::test_support::private_tempdir;
use support::{assert_code, stderr, stdout, Sandbox};
use tempfile::TempDir;

const RETIRED: &str = "\"fixer\" is a retired role key";

/// Two git projects beside the sandbox's own: `alpha`, whose roster still
/// says `fixer`, and `bravo`, whose roster is current.
struct Fixture {
    sandbox: Sandbox,
    projects: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            sandbox: Sandbox::new(),
            projects: private_tempdir(),
        };
        let config_path = fixture.sandbox.root.join("config/config.toml");
        let mut config = fs::read_to_string(&config_path).unwrap();
        for (name, role) in [("alpha", "fixer"), ("bravo", "builder")] {
            let root = fixture.project(name);
            fs::create_dir_all(root.join(".multiverse")).unwrap();
            for args in [
                &["init", "-q", "-b", "main"][..],
                &[
                    "-c",
                    "user.name=Integration Test",
                    "-c",
                    "user.email=integration@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "fixture",
                ][..],
            ] {
                let mut git = fixture.sandbox.command("git");
                git.current_dir(&root).args(args);
                assert_code(&git.output().unwrap(), 0);
            }
            write_roster(&root, role);
            config.push_str(&format!(
                "\n[projects.{name}]\npath = '{}'\n\n[projects.{name}.chains]\nscout = [\"test-seat\"]\n",
                root.display()
            ));
        }
        config.push_str(&format!(
            "\n[accounts.nexus-seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{codex_home}'\npool = \"codex:nexus\"\ninteractive = true\n",
            codex_home = fixture.sandbox.root.join("codex-home").display(),
        ));
        fs::write(&config_path, config).unwrap();
        fs::copy(
            &config_path,
            fixture
                .sandbox
                .root
                .join("home/.config/multiverse/config.toml"),
        )
        .unwrap();
        let gitconfig = fixture.sandbox.root.join("home/.gitconfig");
        let mut gitconfig_text = fs::read_to_string(&gitconfig).unwrap();
        gitconfig_text
            .push_str("[user]\nname = Integration Test\nemail = integration@example.invalid\n");
        fs::write(gitconfig, gitconfig_text).unwrap();
        fixture
    }

    fn project(&self, name: &str) -> PathBuf {
        self.projects.path().join(name)
    }

    fn dispatch(&self, name: &str, mode: &str) -> Output {
        self.sandbox.cli(&[
            "dispatch",
            self.project(name).to_str().unwrap(),
            "Read the fixture",
            "--role",
            "scout",
            "--timeout",
            "5",
            mode,
        ])
    }
}

fn write_roster(project: &Path, role: &str) {
    fs::write(
        project.join(".multiverse/roster.toml"),
        format!("[chains]\n{role} = [\"test-seat\"]\n"),
    )
    .unwrap();
}

fn workspace_is_open(sandbox: &Sandbox, label: &str) -> bool {
    let workspaces = stdout(&sandbox.herdr(&["workspace", "list"]));
    let workspaces: serde_json::Value = serde_json::from_str(&workspaces).unwrap();
    workspaces["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["label"] == label)
}

fn assert_skipped_blocked(text: &str) {
    assert!(text.contains("skipped"), "{text}");
    assert!(text.contains("project \"alpha\" is blocked: "), "{text}");
    assert!(text.contains(RETIRED), "{text}");
    assert!(text.contains("run: multiverse config migrate"), "{text}");
    assert!(!text.contains("project \"bravo\" is blocked"), "{text}");
}

#[test]
fn check_reports_the_blocked_project_and_passes_once_it_is_migrated() {
    let fixture = Fixture::new();
    let output = fixture.sandbox.cli(&["check"]);
    assert_code(&output, 3);
    let text = stdout(&output);
    assert!(text.contains("project \"alpha\" is blocked: "), "{text}");
    assert!(text.contains(RETIRED), "{text}");
    assert!(text.contains("run: multiverse config migrate"), "{text}");
    // The report itself still covers the fleet.
    assert!(text.contains("  bravo: "), "{text}");
    assert!(!text.contains("project \"bravo\" is blocked"), "{text}");

    write_roster(&fixture.project("alpha"), "builder");
    let output = fixture.sandbox.cli(&["check"]);
    assert_code(&output, 0);
    assert!(
        !stdout(&output).contains("is blocked"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn dispatch_refuses_the_blocked_project_and_starts_the_other() {
    let fixture = Fixture::new();
    for mode in ["--dry-run", "--yes"] {
        let output = fixture.dispatch("alpha", mode);
        assert_code(&output, 3);
        let text = stderr(&output);
        assert!(text.contains("project \"alpha\" is blocked: "), "{text}");
        assert!(text.contains(RETIRED), "{text}");
        assert!(text.contains("run: multiverse config migrate"), "{text}");
    }
    let alpha = fixture.project("alpha").join(".multiverse");
    assert!(!alpha.join("tasks").exists());
    assert!(!alpha.join("routing.log").exists());

    let output = fixture.dispatch("bravo", "--yes");
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("Dispatched"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn council_refuses_the_blocked_project() {
    let fixture = Fixture::new();
    let alpha = fixture.project("alpha");
    let output = fixture.sandbox.cli(&[
        "council",
        alpha.to_str().unwrap(),
        "Review the fixture",
        "--yes",
    ]);
    assert_code(&output, 3);
    assert!(stderr(&output).contains(RETIRED), "{}", stderr(&output));
}

#[test]
fn board_names_the_blocked_project_and_still_renders_the_fleet() {
    let fixture = Fixture::new();
    let board = |scope: &str| {
        let output = fixture
            .sandbox
            .cli(&["board", scope, "--read-only", "--no-color"]);
        assert_code(&output, 0);
        stdout(&output)
    };
    // Whole, at the 80-column width a pipe gets.
    let line = "alpha: blocked: roster.toml: retired role key \"fixer\"; run `multiverse check`";
    for scope in ["--all", "alpha"] {
        let text = board(scope);
        assert!(text.lines().any(|seen| seen == line), "{scope}: {text}");
    }
    let text = board("bravo");
    assert!(!text.contains("retired role key"), "{text}");
}

#[test]
fn doctor_reports_the_blocked_project_and_exits_nonzero() {
    let fixture = Fixture::new();
    let output = fixture.sandbox.cli(&["doctor"]);
    assert_code(&output, 1);
    let text = stdout(&output);
    assert!(text.contains("project \"alpha\" is blocked: "), "{text}");
    assert!(text.contains(RETIRED), "{text}");
    assert!(text.contains("run: multiverse config migrate"), "{text}");
    assert!(!text.contains("project \"bravo\" is blocked"), "{text}");
    assert!(
        !text.contains("\u{2717} config parses"),
        "fleet config still parses: {text}"
    );

    write_roster(&fixture.project("alpha"), "builder");
    let output = fixture.sandbox.cli(&["doctor"]);
    assert_code(&output, 0);
    assert!(
        !stdout(&output).contains("is blocked"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn start_warns_skips_blocked_and_starts_the_healthy_one() {
    let fixture = Fixture::new();
    let output = fixture.sandbox.cli(&["start", "alpha", "bravo"]);
    assert_code(&output, 0);
    assert_skipped_blocked(&stdout(&output));
    assert!(
        !workspace_is_open(&fixture.sandbox, "alpha"),
        "blocked alpha must not open a Nexus"
    );
    assert!(
        workspace_is_open(&fixture.sandbox, "bravo"),
        "healthy bravo must still start"
    );
}

#[test]
fn up_warns_skips_blocked_and_starts_the_healthy_one() {
    let fixture = Fixture::new();
    let output = fixture.sandbox.cli(&["up", "alpha", "bravo"]);
    assert_code(&output, 0);
    assert_skipped_blocked(&stdout(&output));
    assert!(
        !workspace_is_open(&fixture.sandbox, "alpha"),
        "blocked alpha must not open a Nexus"
    );
    assert!(
        workspace_is_open(&fixture.sandbox, "bravo"),
        "healthy bravo must still start"
    );
}
