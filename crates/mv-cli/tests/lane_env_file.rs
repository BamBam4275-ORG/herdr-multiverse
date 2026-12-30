//! Project lane environment delivery and refusal, using only fake Herdr.

// Unix only: the lane environment file is Unix only, and so are its modes.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use support::{assert_code, stderr, stdout, Sandbox};

const SECRET: &str = "sekret-VALUE-123";

fn configure(sandbox: &Sandbox, content: &[u8], mode: u32) -> PathBuf {
    let env_file = sandbox.root.join("lane.env");
    fs::write(&env_file, content).unwrap();
    fs::set_permissions(&env_file, fs::Permissions::from_mode(mode)).unwrap();
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap().replace(
        "[projects.sandbox]",
        &format!(
            "[projects.sandbox]\nlane_env_file = '{}'",
            env_file.display()
        ),
    );
    fs::write(path, config).unwrap();
    env_file
}

fn cli(sandbox: &Sandbox, args: &[&str]) -> std::process::Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MV_FAKE_HERDR_COMMAND_KIND", "codex")
        .env("MV_FAKE_HERDR_CALLS", sandbox.root.join("calls.jsonl"))
        .args(args)
        .output()
        .unwrap()
}

fn dispatch(sandbox: &Sandbox, task: &str, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "dispatch",
        sandbox.project.to_str().unwrap(),
        task,
        "--role",
        "scout",
        "--timeout",
        "5",
    ];
    args.extend_from_slice(extra);
    cli(sandbox, &args)
}

#[test]
fn invalid_lane_env_refuses_before_any_sandbox_changes() {
    for case in [
        "mode",
        "symlink",
        "key",
        "reserved",
        "reserved_git",
        "value",
        "entries",
        "size",
        "utf8",
        "directory",
        "missing",
    ] {
        let sandbox = Sandbox::new();
        let content = match case {
            "key" => format!("bad={SECRET}\n"),
            "reserved" => format!("PATH={SECRET}\n"),
            "reserved_git" => format!("GIT_SSH_COMMAND={SECRET}\n"),
            "value" => format!("TOKEN={SECRET};echo\n"),
            "entries" => (0..65).map(|i| format!("KEY_{i}={SECRET}\n")).collect(),
            "size" => format!("TOKEN={SECRET}{}\n", "a".repeat(65536)),
            _ => format!("TOKEN={SECRET}\n"),
        };
        let path = configure(
            &sandbox,
            content.as_bytes(),
            if case == "mode" { 0o644 } else { 0o600 },
        );
        match case {
            "symlink" => {
                let target = sandbox.root.join("target.env");
                fs::rename(&path, &target).unwrap();
                symlink(target, &path).unwrap();
            }
            "utf8" => fs::write(&path, b"TOKEN=\xff\n").unwrap(),
            "directory" => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            "missing" => {
                fs::remove_file(&path).unwrap();
            }
            _ => {}
        }
        let before = sandbox.snapshot();
        for args in [
            vec!["--dry-run"],
            vec!["--yes"],
            vec!["--yes", "--into", "20250101-builder-abcdef"],
            vec!["--yes", "--wait-for-seat"],
        ] {
            let output = dispatch(&sandbox, "Inspect the layout", &args);
            assert_code(&output, 3);
            let message = stderr(&output);
            assert!(
                message.contains(path.to_str().unwrap()),
                "{case}: {message}"
            );
            assert!(message.contains("line "), "{case}: {message}");
            assert!(!message.contains(SECRET));
            assert!(!stdout(&output).contains(SECRET));
            assert_eq!(sandbox.snapshot(), before, "{case}: refusal changed files");
        }
    }
}

fn command_route(sandbox: &Sandbox) {
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap().replace(
        "pool = \"codex:integration\"",
        "pool = \"codex:integration\"\ncommand = \"codex\"",
    );
    fs::write(path, config).unwrap();
}

fn assert_no_values(sandbox: &Sandbox, env_file: &std::path::Path) {
    let excluded = env_file.strip_prefix(&sandbox.root).unwrap();
    for (path, bytes) in sandbox.snapshot() {
        if path != excluded {
            assert!(
                !bytes
                    .windows(SECRET.len())
                    .any(|part| part == SECRET.as_bytes()),
                "value leaked into {}",
                path.display()
            );
        }
    }
}

/// Card 20261218-b-ff0aed: `text` sources a per-launch snapshot in the private
/// fleet-state `lane-env` directory, never the live configured file, and that
/// snapshot was removed once the launch finished. Returns the sourced path.
fn assert_sourced_released_snapshot(
    sandbox: &Sandbox,
    text: &str,
    env_file: &std::path::Path,
) -> String {
    let dir = sandbox.root.join("runtime/lane-env");
    assert!(!text.contains(&format!(". '{}'", env_file.display())));
    let start = text
        .find(&format!(". '{}/", dir.display()))
        .expect("launch must source a lane-env snapshot")
        + 3;
    let sourced = &text[start..start + text[start..].find('\'').unwrap()];
    assert!(
        !std::path::Path::new(sourced).exists(),
        "snapshot left behind"
    );
    assert!(text.contains(&format!(
        "if [ -r '{sourced}' ] && set -a && . '{sourced}'; then set +a;"
    )));
    assert!(text.contains("multiverse: cannot source lane environment snapshot"));
    let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o700);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    sourced.to_owned()
}

/// Every logged Herdr call, then every `launch.sh` the project's tasks hold:
/// a seat with no `command` has its setup line typed, or written to
/// `launch.sh` when its native args are too long to type.
fn typed_and_sourced(sandbox: &Sandbox) -> String {
    let mut text = fs::read_to_string(sandbox.root.join("calls.jsonl")).unwrap();
    for directory in sandbox.task_dirs() {
        if let Ok(script) = fs::read_to_string(directory.join("launch.sh")) {
            text.push_str(&script);
        }
    }
    text
}

#[test]
fn valid_lane_env_preview_and_launch_contain_only_the_path() {
    let sandbox = Sandbox::new();
    let env_file = configure(
        &sandbox,
        format!("# private\nTOKEN={SECRET}\nEMPTY=\n").as_bytes(),
        0o600,
    );
    command_route(&sandbox);
    let before = sandbox.snapshot();
    let dry = dispatch(&sandbox, "Inspect the layout", &["--dry-run"]);
    assert_code(&dry, 0);
    assert_eq!(sandbox.snapshot(), before);
    assert!(!stdout(&dry).contains(SECRET));
    assert!(!stderr(&dry).contains(SECRET));
    let preview = stdout(&dry);
    let line = preview
        .lines()
        .find(|line| line.contains(" && unset MULTIVERSE_NEXUS_TOKEN && "))
        .unwrap()
        .trim_start();
    assert!(line.contains(&format!(
        "if [ -r '{}' ] && set -a && . '{}'; then set +a;",
        env_file.display(),
        env_file.display()
    )));

    let real = dispatch(&sandbox, "Inspect the layout", &["--yes", "--no-reconcile"]);
    assert_code(&real, 0);
    assert!(!stdout(&real).contains(SECRET));
    assert!(!stderr(&real).contains(SECRET));
    let tasks = sandbox.task_dirs();
    assert_eq!(tasks.len(), 1);
    // Runtime provider permission arguments follow the preview's native
    // arguments. The shared launch setup and command must match exactly,
    // except that the launch sources its private snapshot of the validated
    // bytes where the preview names the configured path.
    let script = fs::read_to_string(tasks[0].join("launch.sh")).unwrap();
    let snapshot = assert_sourced_released_snapshot(&sandbox, &script, &env_file);
    // The first line sources the lane guard setup, which puts guard-bin first
    // on PATH; the launch line follows it unchanged.
    let (guard, launch) = script.split_once('\n').unwrap();
    let guard_bin = mv_engine::runner::lane_guard_task_dir(
        &sandbox.root.join("runtime"),
        &sandbox.project,
        tasks[0].file_name().unwrap().to_str().unwrap(),
    )
    .unwrap()
    .join("guard-bin");
    let setup_path = guard_bin.join("lane-env.sh");
    assert_eq!(guard, format!(". '{}'", setup_path.display()));
    assert!(setup_path.is_file(), "{}", setup_path.display());
    let setup = fs::read_to_string(&setup_path).unwrap();
    let path_line = format!(
        "case ${{PATH-}} in '{0}'|'{0}':*) ;; *) PATH='{0}'\"${{PATH:+:$PATH}}\" ;; esac; \
         export PATH",
        guard_bin.display()
    );
    assert_eq!(setup.lines().last(), Some(path_line.as_str()), "{setup}");
    assert!(launch.starts_with(&line.replace(env_file.to_str().unwrap(), &snapshot)));
    assert_no_values(&sandbox, &env_file);
}

#[test]
fn a_seat_without_a_command_sources_the_path_after_clearing_nexus_token() {
    let sandbox = Sandbox::new();
    let env_file = configure(&sandbox, format!("TOKEN={SECRET}\n").as_bytes(), 0o600);
    let dry = dispatch(&sandbox, "Inspect the layout", &["--dry-run"]);
    assert_code(&dry, 0);
    assert!(stdout(&dry).contains("MULTIVERSE_NEXUS_TOKEN"));
    let real = dispatch(&sandbox, "Inspect the layout", &["--yes", "--no-reconcile"]);
    assert_code(&real, 0);
    let state = typed_and_sourced(&sandbox);
    assert!(state.contains("set -a && . "));
    assert!(!state.contains(SECRET));
    assert_sourced_released_snapshot(&sandbox, &state, &env_file);
    assert_no_values(&sandbox, &env_file);
}

#[test]
fn check_reports_only_the_path_key_count_or_validation_error() {
    let sandbox = Sandbox::new();
    let path = configure(
        &sandbox,
        format!("TOKEN={SECRET}\nEMPTY=\n").as_bytes(),
        0o600,
    );
    let check = || {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("MULTIVERSE_READ_ONLY", "1")
            .arg("check")
            .output()
            .unwrap()
    };
    let output = check();
    assert!(stdout(&output).contains(&format!("lane_env_file: {} (2 keys)", path.display())));
    assert!(!stdout(&output).contains(SECRET));
    assert!(!stderr(&output).contains(SECRET));
    fs::write(&path, format!("TOKEN={SECRET};invalid\n")).unwrap();
    let output = check();
    assert!(stdout(&output).contains(&format!("lane_env_file {}: line 1:", path.display())));
    assert!(!stdout(&output).contains(SECRET));
    assert!(!stderr(&output).contains(SECRET));
    assert_no_values(&sandbox, &path);
}

#[test]
fn into_launch_sources_the_project_environment() {
    let sandbox = Sandbox::new();
    let env_file = configure(&sandbox, format!("TOKEN={SECRET}\n").as_bytes(), 0o600);
    command_route(&sandbox);
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    for args in [
        vec!["add", ".gitignore"],
        vec![
            "-c",
            "user.name=Integration Test",
            "-c",
            "user.email=integration@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "ignore task state",
        ],
    ] {
        assert_code(&sandbox.command("git").args(args).output().unwrap(), 0);
    }
    let original = "20250101-builder-abcdef";
    let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .create(original, "HEAD")
        .unwrap()
        .path;
    let previous = lane.join(".multiverse/tasks").join(original);
    fs::create_dir_all(&previous).unwrap();
    fs::write(previous.join("status"), "done\n").unwrap();
    fs::write(previous.join("result.md"), "Completed.\n").unwrap();
    fs::write(sandbox.project.join(".multiverse/routing.log"), format!("2025-01-01T00:00:00Z\tevent=dispatch\ttask={original}\trole=builder\taccount=test-seat\n2025-01-01T00:01:00Z\tevent=result\ttask={original}\tstatus=done\n")).unwrap();
    let output = cli(
        &sandbox,
        &[
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Update the fixture",
            "--role",
            "builder",
            "--scope",
            "README.md",
            "--yes",
            "--no-reconcile",
            "--into",
            original,
            "--wait-for-seat",
            "--timeout",
            "5",
        ],
    );
    assert_code(&output, 0);
    let scripts: Vec<_> = fs::read_dir(lane.join(".multiverse/tasks"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("launch.sh"))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(scripts.len(), 1);
    assert_sourced_released_snapshot(
        &sandbox,
        &fs::read_to_string(&scripts[0]).unwrap(),
        &env_file,
    );
    assert_no_values(&sandbox, &env_file);
}

#[test]
fn queued_launch_revalidates_the_file_and_keeps_values_out_of_queue_records() {
    let sandbox = Sandbox::new();
    let env_file = configure(&sandbox, format!("TOKEN={SECRET}\n").as_bytes(), 0o600);
    let config = sandbox.root.join("config/config.toml");
    fs::write(
        &config,
        format!(
            "max_concurrent = 1\n{}",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    let occupied = sandbox.recipient.join(".multiverse/routing.log");
    fs::create_dir_all(occupied.parent().unwrap()).unwrap();
    fs::write(&occupied, format!("{}\tevent=dispatch\ttask=20250101-scout-abcdef\tproject=recipient\trole=scout\taccount=test-seat\tpool=codex:integration\tagent=recipient-scou-test\n", mv_core::time::now_stamp())).unwrap();
    let queued = dispatch(
        &sandbox,
        "Inspect queued fixture",
        &["--yes", "--no-reconcile"],
    );
    assert_code(&queued, 0);
    let output = stdout(&queued);
    let task = output
        .lines()
        .find_map(|line| line.strip_prefix("queued "))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    assert_no_values(&sandbox, &env_file);
    fs::remove_file(occupied).unwrap();
    fs::write(&env_file, format!("TOKEN={SECRET};invalid\n")).unwrap();
    let refused = cli(&sandbox, &["tasks", "--reconcile"]);
    assert_code(&refused, 0);
    assert!(!sandbox
        .project
        .join(".multiverse/tasks")
        .join(task)
        .exists());
    assert!(!stdout(&refused).contains(SECRET));
    assert!(!stderr(&refused).contains(SECRET));
    assert_no_values(&sandbox, &env_file);
    fs::write(&env_file, format!("TOKEN={SECRET}\n")).unwrap();
    let started = cli(&sandbox, &["tasks", "--reconcile"]);
    assert_code(&started, 0);
    assert!(
        stdout(&started).contains(&format!("queue: started {task}")),
        "{}",
        stdout(&started)
    );
    let calls = typed_and_sourced(&sandbox);
    assert!(calls.contains("set -a && . "));
    assert_sourced_released_snapshot(&sandbox, &calls, &env_file);
    assert_no_values(&sandbox, &env_file);
}
