//! Card `20261205-b-7bc954`: a re-dispatch (`--from-revise` / `--into`)
//! whose derived id already has a failed-to-start leftover must mint a
//! `-N` suffix instead of dying with `File exists (os error 17)`.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

const SOURCE: &str = "20250101-builder-abcdef";

struct Lane {
    sandbox: Sandbox,
    path: PathBuf,
}

impl Lane {
    fn settled() -> Self {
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
        let path = mv_state::worktrees::Worktrees::new(&sandbox.project)
            .unwrap()
            .create(SOURCE, "HEAD")
            .unwrap()
            .path;
        let task_dir = path.join(".multiverse/tasks").join(SOURCE);
        fs::create_dir_all(&task_dir).unwrap();
        let mut brief = mv_engine::brief::Brief::new(
            SOURCE,
            "Builder",
            "test-seat",
            &path,
            "Continue the previous work",
        );
        brief.write_scope = "declared".into();
        brief.result_path = format!(".multiverse/tasks/{SOURCE}/result.md");
        brief.status_path = format!(".multiverse/tasks/{SOURCE}/status");
        fs::write(task_dir.join("brief.md"), brief.render()).unwrap();
        fs::write(
            task_dir.join("result.md"),
            "# Previous result\n\nCompleted.\n",
        )
        .unwrap();
        fs::write(task_dir.join("status"), "blocked\n").unwrap();
        fs::write(
            task_dir.join("revise"),
            "crates/mv-cli/src/commands/dispatch.rs: mint a fresh id on failed-to-start re-dispatch\n",
        )
        .unwrap();
        fs::write(
            sandbox.project.join(".multiverse/routing.log"),
            format!(
                "2025-01-01T00:00:00Z\tevent=dispatch\ttask={SOURCE}\trole=builder\taccount=test-seat\t\
                 agent=sandbox-buil-test\tbranch=multiverse/{SOURCE}\n\
                 2025-01-01T00:01:00Z\tevent=started\ttask={SOURCE}\tpane=w9:p9\n\
                 2025-01-01T00:02:00Z\tevent=result\ttask={SOURCE}\tstatus=blocked\tstate=idle\trevisions=0\n"
            ),
        )
        .unwrap();
        Self { sandbox, path }
    }

    fn fake_herdr(&self) -> PathBuf {
        let output = self
            .sandbox
            .command("sh")
            .args(["-c", "printf %s \"$HERDR_BIN_PATH\""])
            .output()
            .unwrap();
        PathBuf::from(stdout(&output))
    }

    fn sh_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    fn fail_start_herdr(&self) -> PathBuf {
        let real = self.fake_herdr();
        let path = self.sandbox.root.join("fail-start-herdr.sh");
        // `mv_herdr::run` strips `HERDR_*` from the child, so a wrapper
        // that `exec`s fake-herdr must re-export the isolated state the
        // same way `runner.rs`/`council.rs` fixtures do. Error envelope
        // on stderr, matching Herdr (`agent_not_ready`).
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n\
                 export HERDR_BIN_PATH={bin}\n\
                 export MV_FAKE_HERDR_STATE={state}\n\
                 export HOME={home}\n\
                 export HERDR_PLUGIN_CONFIG_DIR={config}\n\
                 export HERDR_PLUGIN_STATE_DIR={runtime}\n\
                 case \" $* \" in\n\
                   *\" agent start \"*|*\" pane run \"*launch.sh*)\n\
                     printf '%s\\n' '{{\"id\":\"cli:agent:start\",\"error\":{{\"code\":\"agent_not_ready\",\"message\":\"agy not ready\"}}}}' >&2\n\
                     exit 1\n\
                     ;;\n\
                 esac\n\
                 exec {bin} \"$@\"\n",
                bin = Self::sh_quote(&real),
                state = Self::sh_quote(&self.sandbox.root.join("fake-herdr.json")),
                home = Self::sh_quote(&self.sandbox.root.join("home")),
                config = Self::sh_quote(&self.sandbox.root.join("config")),
                runtime = Self::sh_quote(&self.sandbox.root.join("runtime")),
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn dispatch(&self, herdr: &Path, extra: &[&str]) -> Output {
        self.sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("HERDR_BIN_PATH", herdr)
            .args([
                "dispatch",
                self.sandbox.project.to_str().unwrap(),
                "--role",
                "builder",
                "--no-reconcile",
                "--timeout",
                "5",
            ])
            .args(extra)
            .output()
            .unwrap()
    }

    fn lane_task_dirs(&self) -> Vec<String> {
        let tasks = self.path.join(".multiverse/tasks");
        fs::read_dir(&tasks)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != SOURCE)
            .collect()
    }
}

fn dump(output: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    )
}

fn card_id(output: &Output) -> String {
    stdout(output)
        .lines()
        .find_map(|line| line.strip_prefix("CARD  ").map(str::to_string))
        .unwrap_or_else(|| panic!("expected CARD line in:\n{}", dump(output)))
}

fn dispatched_task(output: &Output) -> String {
    stdout(output)
        .lines()
        .find_map(|line| line.strip_prefix("  task ").map(str::to_string))
        .unwrap_or_else(|| panic!("expected task line in:\n{}", dump(output)))
}

/// Failed start under `--from-revise`, then a second `--from-revise --yes`
/// mints a fresh id instead of colliding with the leftover task directory.
#[test]
fn from_revise_after_failed_start_mints_a_fresh_id() {
    let lane = Lane::settled();
    let predicted =
        card_id(&lane.dispatch(&lane.fake_herdr(), &["--from-revise", SOURCE, "--dry-run"]));
    assert_ne!(predicted, SOURCE);

    let failed = lane.dispatch(
        &lane.fail_start_herdr(),
        &["--from-revise", SOURCE, "--yes"],
    );
    assert_code(&failed, 1);
    let first_err = format!("{}{}", stdout(&failed), stderr(&failed));
    assert!(
        !first_err.contains("File exists"),
        "first failed start must not itself be the collision:\n{first_err}"
    );
    let leftover = lane.path.join(".multiverse/tasks").join(&predicted);
    assert!(
        leftover.join("brief.md").exists(),
        "failed start must leave the derived id's task dir: {leftover:?}\n{}",
        dump(&failed)
    );
    let log = fs::read_to_string(lane.sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        log.contains(&format!("task={predicted}")) && log.contains("state=failed-to-start"),
        "failed start must record failed-to-start for {predicted}: {log}"
    );

    let second = lane.dispatch(&lane.fake_herdr(), &["--from-revise", SOURCE, "--yes"]);
    assert_code(&second, 0);
    let minted = dispatched_task(&second);
    assert_eq!(minted, format!("{predicted}-2"), "{}", stdout(&second));
    assert!(lane
        .path
        .join(".multiverse/tasks")
        .join(&minted)
        .join("brief.md")
        .exists());
    assert!(
        leftover.join("brief.md").exists(),
        "leftovers stay in place"
    );
}

/// `--into` a clean settled lane twice: the first attempt fails to start,
/// the second mints `-2` instead of `File exists (os error 17)`.
#[test]
fn into_a_clean_lane_twice_after_failed_start_mints_a_fresh_id() {
    let lane = Lane::settled();
    let predicted = card_id(&lane.dispatch(
        &lane.fake_herdr(),
        &["Continue the previous work", "--into", SOURCE, "--dry-run"],
    ));
    assert_ne!(predicted, SOURCE);

    let failed = lane.dispatch(
        &lane.fail_start_herdr(),
        &["Continue the previous work", "--into", SOURCE, "--yes"],
    );
    assert_code(&failed, 1);
    let first_err = format!("{}{}", stdout(&failed), stderr(&failed));
    assert!(
        !first_err.contains("File exists"),
        "first failed start must not itself be the collision:\n{first_err}"
    );

    let second = lane.dispatch(
        &lane.fake_herdr(),
        &["Continue the previous work", "--into", SOURCE, "--yes"],
    );
    let second_err = format!("{}{}", stdout(&second), stderr(&second));
    assert_code(&second, 0);
    assert!(
        !second_err.contains("File exists"),
        "second --into must not collide:\n{second_err}"
    );
    let minted = dispatched_task(&second);
    assert_eq!(minted, format!("{predicted}-2"), "{second_err}");
    let log = fs::read_to_string(lane.sandbox.project.join(".multiverse/routing.log")).unwrap();
    let retry = log
        .lines()
        .find(|line| line.contains(&format!("\tevent=dispatch\ttask={minted}\t")))
        .unwrap_or_else(|| panic!("no dispatch record for {minted}:\n{log}"));
    assert!(
        retry.contains(&format!(
            "\tretry_of={predicted}\tretry_reason=\"{predicted} was recorded failed, \
             failed-to-start ("
        )),
        "{retry}"
    );
    assert!(
        stderr(&second).contains(&format!("dispatch: {minted} is a retry of {predicted}: ")),
        "{second_err}"
    );
    let mut extra = lane.lane_task_dirs();
    extra.sort();
    assert!(
        extra.contains(&predicted) && extra.contains(&format!("{predicted}-2")),
        "lane task dirs after two --into attempts: {extra:?}"
    );
}
