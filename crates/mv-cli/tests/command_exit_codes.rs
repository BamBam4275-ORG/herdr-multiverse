//! Card `20261206-b-696f73` (part 2): pins the exact exit code and the
//! stable message prefix of the error branches in `start`, `stop`, `sweep`,
//! `halt`, `inspect`, `result` and `status` that had no test of their own.
//! Exit 1 is an operational failure (`Failure::Operation` or
//! `Failure::Reported(ERROR)`); exit 3 is a question for the human — a
//! missing or invalid config, or an unresolvable lookup
//! (`Failure::Config` or `Failure::Reported(NEEDS_CONFIG)`). Flipping any one
//! of these branches between 1 and 3 fails a test here.
//!
//! Every run goes through the built `multiverse` binary with the sandbox's
//! temporary HOME/config/state, `HERDR_PANE_ID` removed, and
//! `HERDR_BIN_PATH` pointing at the repository's `fake-herdr` or at a
//! failing stand-in script — never the real fleet.
//!
//! Run with `cargo test -p mv-cli --test command_exit_codes --locked`.

// Only `Sandbox::new`/`command`/`herdr` and the output helpers are used; the
// rest of `support` exists for other test binaries.
#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use support::{assert_code, stderr, stdout, Sandbox};

/// The value the workspace's `.cargo/config.toml` forces into
/// `MULTIVERSE_CONFIG`; `resolve_config_path_from_env` refuses to resolve it
/// without an explicit `--config`, which is the only deterministic way to
/// reach the "could not resolve the config path" branch.
const FORBIDDEN_CONFIG: &str = "/MV_TEST_FORBID_REAL_CONFIG";

/// Runs the built binary in `cwd` with the sandbox environment, minus
/// `HERDR_PANE_ID`, after `adjust` has had a chance to override env vars.
fn run(sandbox: &Sandbox, cwd: &Path, args: &[&str], adjust: impl FnOnce(&mut Command)) -> Output {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    command
        .current_dir(cwd)
        .env_remove("HERDR_PANE_ID")
        .args(args);
    adjust(&mut command);
    command.output().expect("run built multiverse binary")
}

fn cli(sandbox: &Sandbox, args: &[&str]) -> Output {
    run(sandbox, &sandbox.project, args, |_| {})
}

fn config_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("config/config.toml")
}

fn missing_config(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("config/absent.toml")
}

/// Replaces the fixture config with text the real loader rejects.
fn write_invalid_config(sandbox: &Sandbox) {
    fs::write(config_path(sandbox), "this is = = not toml\n").unwrap();
}

/// Replaces the fixture config with one that loads but configures no project.
fn write_projectless_config(sandbox: &Sandbox) {
    fs::write(config_path(sandbox), "").unwrap();
    mv_config::load::load_config(&config_path(sandbox))
        .expect("an empty config must load so the no-projects branch is reachable");
}

/// A Herdr stand-in that fails every call, so any listing reports an error.
// Unix only, with the tests of `start` and `stop` that need it.
#[cfg(unix)]
fn failing_herdr(sandbox: &Sandbox) -> PathBuf {
    let script = sandbox.root.join("failing-herdr.sh");
    fs::write(&script, "#!/bin/sh\necho 'herdr unavailable' >&2\nexit 1\n").unwrap();
    make_executable(&script);
    script
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// A directory outside every configured project.
fn outside(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.root.join("outside");
    fs::create_dir_all(&dir).unwrap();
    dir
}

// Used by the tests of `start` and `stop` only.
#[cfg(unix)]
fn assert_stdout_starts_with(output: &Output, prefix: &str) {
    let text = stdout(output);
    assert!(
        text.starts_with(prefix),
        "stdout must start with {prefix:?}:\n{text}\nstderr:\n{}",
        stderr(output)
    );
}

fn assert_stderr_starts_with(output: &Output, prefix: &str) {
    let text = stderr(output);
    assert!(
        text.starts_with(prefix),
        "stderr must start with {prefix:?}:\n{text}\nstdout:\n{}",
        stdout(output)
    );
}

// ---------------------------------------------------------------------
// start
// Unix only: Windows refuses `start` before it reads anything.
// ---------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn start_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["start", "sandbox"], |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
    assert_stdout_starts_with(&output, "config error: no config file found at ");
}

#[cfg(unix)]
#[test]
fn start_with_an_invalid_config_exits_three() {
    let sandbox = Sandbox::new();
    write_invalid_config(&sandbox);
    let output = cli(&sandbox, &["start", "sandbox"]);
    assert_code(&output, 3);
    assert_stdout_starts_with(&output, "config error: ");
}

#[cfg(unix)]
#[test]
fn start_with_an_unresolvable_config_path_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["start", "sandbox"], |c| {
        c.env("MULTIVERSE_CONFIG", FORBIDDEN_CONFIG);
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: could not resolve the config path: ");
}

#[cfg(unix)]
#[test]
fn start_with_no_projects_configured_exits_three() {
    let sandbox = Sandbox::new();
    write_projectless_config(&sandbox);
    let output = cli(&sandbox, &["start", "--all"]);
    assert_code(&output, 3);
    assert_eq!(stdout(&output), "No projects configured.\n");
}

#[cfg(unix)]
#[test]
fn start_refuses_all_temporary_projects_with_exit_one() {
    let sandbox = Sandbox::new();
    // Every fixture project lives under the sandbox root; making that root the
    // child's temp dir makes them all temporary on any host.
    let output = run(&sandbox, &sandbox.project, &["start", "sandbox"], |c| {
        c.env_remove("MULTIVERSE_ALLOW_TEMP_PROJECTS")
            .env("TMPDIR", &sandbox.root);
    });
    assert_code(&output, 1);
    assert_stdout_starts_with(&output, "refusing to create workspaces or start agents: ");
}

#[cfg(unix)]
#[test]
fn start_all_combined_with_named_projects_exits_one() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["start", "--all", "sandbox"]);
    assert_code(&output, 1);
    assert_eq!(
        stderr(&output),
        "cannot combine --all with named projects\n"
    );
}

#[cfg(unix)]
#[test]
fn start_reseed_without_targets_exits_one() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["start", "--reseed"]);
    assert_code(&output, 1);
    assert_eq!(
        stderr(&output),
        "start --reseed requires project names or --all\n"
    );
}

#[cfg(unix)]
#[test]
fn start_an_unknown_project_exits_three() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["start", "does-not-exist"]);
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "no such project: does-not-exist; configured: ");
}

#[cfg(unix)]
#[test]
fn start_names_the_hub_fix_when_the_unconfigured_hub_is_requested() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["start", "multiverse"]);
    assert_code(&output, 3);
    let text = stderr(&output);
    assert!(text.starts_with("no such project: multiverse; "), "{text}");
    assert!(text.contains("add [projects.multiverse]"), "{text}");
}

#[cfg(unix)]
#[test]
fn start_a_named_project_with_herdr_unreachable_exits_one() {
    let sandbox = Sandbox::new();
    let herdr = failing_herdr(&sandbox);
    let output = run(&sandbox, &sandbox.project, &["start", "sandbox"], |c| {
        c.env("HERDR_BIN_PATH", &herdr);
    });
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, "could not list workspaces: ");
}

#[cfg(unix)]
#[test]
fn bare_start_outside_a_project_with_herdr_unreachable_exits_one() {
    let sandbox = Sandbox::new();
    let herdr = failing_herdr(&sandbox);
    let output = run(&sandbox, &outside(&sandbox), &["start"], |c| {
        c.env("HERDR_BIN_PATH", &herdr);
    });
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, "could not list workspaces: ");
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
}

// ---------------------------------------------------------------------
// stop
// Unix only: closing a workspace's agents is not supported on Windows yet.
// ---------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn stop_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["stop"], |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
    assert_stdout_starts_with(&output, "config error: no config file found at ");
}

#[cfg(unix)]
#[test]
fn stop_with_an_invalid_config_exits_three() {
    let sandbox = Sandbox::new();
    write_invalid_config(&sandbox);
    let output = cli(&sandbox, &["stop"]);
    assert_code(&output, 3);
    assert_stdout_starts_with(&output, "config error: ");
}

#[cfg(unix)]
#[test]
fn stop_with_an_unresolvable_config_path_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["stop"], |c| {
        c.env("MULTIVERSE_CONFIG", FORBIDDEN_CONFIG);
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: could not resolve the config path: ");
}

#[cfg(unix)]
#[test]
fn stop_with_no_matching_project_exits_one() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["stop", "does-not-exist"]);
    assert_code(&output, 1);
    assert_eq!(stderr(&output), "stop: no matching project\n");
}

#[cfg(unix)]
#[test]
fn stop_with_herdr_unreachable_keeps_the_project_and_exits_one() {
    let sandbox = Sandbox::new();
    let herdr = failing_herdr(&sandbox);
    let output = run(&sandbox, &sandbox.project, &["stop", "sandbox"], |c| {
        c.env("HERDR_BIN_PATH", &herdr);
    });
    assert_code(&output, 1);
    let text = stdout(&output);
    assert!(text.starts_with("  sandbox"), "{text}");
    assert!(
        text.contains("KEPT \u{2014} sandbox: could not reach Herdr (workspace list)"),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn stop_reports_a_failed_workspace_close_and_exits_one() {
    let sandbox = Sandbox::new();
    sandbox.herdr(&[
        "workspace",
        "create",
        "--label",
        "sandbox",
        "--cwd",
        sandbox.project.to_str().unwrap(),
        "--no-focus",
    ]);
    // Every call reaches the repository fake except `workspace close`.
    let real = sandbox
        .command("true")
        .get_envs()
        .find_map(|(key, value)| (key == "HERDR_BIN_PATH").then(|| PathBuf::from(value.unwrap())))
        .expect("Sandbox::command must export HERDR_BIN_PATH");
    let wrapper = sandbox.root.join("close-fails-herdr.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1\" = workspace ] && [ \"$2\" = close ]; then\n  echo 'close refused' >&2\n  exit 1\nfi\nexec \"{}\" \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    make_executable(&wrapper);
    let output = run(&sandbox, &sandbox.project, &["stop", "sandbox"], |c| {
        c.env("HERDR_BIN_PATH", &wrapper);
    });
    assert_code(&output, 1);
    let text = stdout(&output);
    assert!(text.contains("FAILED \u{2014} "), "{text}");
    assert!(text.ends_with("\nclosed 0 of 1\n"), "{text}");
}

// ---------------------------------------------------------------------
// sweep
// ---------------------------------------------------------------------

#[test]
fn sweep_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["sweep", "--dry-run"], |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
    assert_eq!(
        stderr(&output),
        "config error: no fleet state configured; run `multiverse doctor`\n"
    );
}

#[test]
fn sweep_with_an_invalid_config_exits_three() {
    let sandbox = Sandbox::new();
    write_invalid_config(&sandbox);
    let output = cli(&sandbox, &["sweep", "--dry-run"]);
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: ");
}

#[test]
fn sweep_with_no_projects_configured_exits_three() {
    let sandbox = Sandbox::new();
    write_projectless_config(&sandbox);
    let output = cli(&sandbox, &["sweep", "--dry-run"]);
    assert_code(&output, 3);
    assert_eq!(
        stderr(&output),
        "config error: no fleet state configured; run `multiverse doctor`\n"
    );
}

#[test]
fn sweep_with_an_unresolvable_config_path_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["sweep", "--dry-run"], |c| {
        c.env("MULTIVERSE_CONFIG", FORBIDDEN_CONFIG);
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: could not resolve the config path: ");
}

// ---------------------------------------------------------------------
// halt
// ---------------------------------------------------------------------

#[test]
fn halt_on_with_an_unwritable_state_dir_exits_one() {
    let sandbox = Sandbox::new();
    let state_file = sandbox.root.join("state-is-a-file");
    fs::write(&state_file, "").unwrap();
    let output = run(&sandbox, &sandbox.project, &["halt", "on"], |c| {
        c.env("MULTIVERSE_STATE_DIR", &state_file);
    });
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, "could not write halt state: ");
}

#[test]
fn halt_off_when_the_marker_cannot_be_removed_exits_one() {
    let sandbox = Sandbox::new();
    // A directory where the marker file belongs: `remove_file` fails with
    // something other than NotFound.
    fs::create_dir_all(sandbox.root.join("runtime/halt")).unwrap();
    let output = cli(&sandbox, &["halt", "off"]);
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, "could not clear halt state: ");
}

#[test]
fn halt_with_an_unresolvable_config_path_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["halt", "status"], |c| {
        c.env("MULTIVERSE_CONFIG", FORBIDDEN_CONFIG);
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: could not resolve the config path: ");
}

// ---------------------------------------------------------------------
// inspect
// ---------------------------------------------------------------------

const INSPECT: &[&str] = &[
    "inspect",
    "README.md",
    "--reason",
    "pin exit codes",
    "--lines",
    "1",
];

#[test]
fn inspect_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, INSPECT, |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: no config file found at ");
}

#[test]
fn inspect_with_an_invalid_config_exits_three() {
    let sandbox = Sandbox::new();
    write_invalid_config(&sandbox);
    let output = cli(&sandbox, INSPECT);
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: ");
}

#[test]
fn inspect_outside_a_configured_project_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &outside(&sandbox), INSPECT, |_| {});
    assert_code(&output, 3);
    assert_eq!(
        stderr(&output),
        "config error: inspect must run from inside a configured project\n"
    );
}

#[test]
fn inspect_with_a_malformed_line_range_exits_one() {
    let sandbox = Sandbox::new();
    let output = cli(
        &sandbox,
        &[
            "inspect",
            "README.md",
            "--reason",
            "pin exit codes",
            "--lines",
            "one",
        ],
    );
    assert_code(&output, 1);
    assert_eq!(
        stderr(&output),
        "inspect: --lines must be START:END, N, or N-M\n"
    );
}

#[test]
fn inspect_refused_by_the_gateway_exits_one() {
    let sandbox = Sandbox::new();
    let output = cli(
        &sandbox,
        &["inspect", "README.md", "--reason", " ", "--lines", "1"],
    );
    assert_code(&output, 1);
    assert_eq!(stderr(&output), "inspect requires a nonblank --reason\n");
}

// ---------------------------------------------------------------------
// result
// ---------------------------------------------------------------------

const TASK: &str = "20250101-builder-abcdef";

fn task_dir(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.project.join(".multiverse/tasks").join(TASK);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn result_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["result", TASK], |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: ");
}

#[test]
fn result_with_an_unresolvable_config_path_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["result", TASK], |c| {
        c.env("MULTIVERSE_CONFIG", FORBIDDEN_CONFIG);
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: cannot resolve config path: ");
}

#[test]
fn result_outside_a_configured_project_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &outside(&sandbox), &["result", TASK], |_| {});
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: no configured project contains ");
}

#[test]
fn result_with_no_status_file_exits_one() {
    let sandbox = Sandbox::new();
    task_dir(&sandbox);
    let output = cli(&sandbox, &["result", TASK]);
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, &format!("task '{TASK}' has no status file. "));
}

#[test]
fn result_with_an_unrecognized_status_exits_one() {
    let sandbox = Sandbox::new();
    fs::write(task_dir(&sandbox).join("status"), "donedone\n").unwrap();
    let output = cli(&sandbox, &["result", TASK]);
    assert_code(&output, 1);
    assert_stderr_starts_with(
        &output,
        &format!("task '{TASK}' has an unrecognized status ('donedone'); "),
    );
}

#[test]
fn result_with_an_invalid_task_id_exits_one() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["result", "../escape"]);
    assert_code(&output, 1);
    assert_eq!(stderr(&output), "invalid task id\n");
}

#[test]
fn result_with_an_empty_result_file_exits_one() {
    let sandbox = Sandbox::new();
    let dir = task_dir(&sandbox);
    fs::write(dir.join("status"), "done\n").unwrap();
    fs::write(dir.join("result.md"), "").unwrap();
    let output = cli(&sandbox, &["result", TASK]);
    assert_code(&output, 1);
    assert_eq!(stderr(&output), "task result is empty\n");
}

// ---------------------------------------------------------------------
// status (tests only — `status.rs` itself is owned by another lane)
// ---------------------------------------------------------------------

#[test]
fn status_without_json_or_write_prints_the_text_view_and_exits_zero() {
    let sandbox = Sandbox::new();
    let output = cli(&sandbox, &["status"]);
    assert_code(&output, 0);
    assert_eq!(
        stdout(&output),
        "projects:\n  sandbox  fleet queue\n  recipient  fleet queue\n"
    );
    assert_eq!(stderr(&output), "");
}

#[test]
fn status_text_view_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["status"], |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
}

#[test]
fn status_write_under_read_only_exits_one() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["status", "--write"], |c| {
        c.env("MULTIVERSE_READ_ONLY", "1");
    });
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, "status --write refreshes usage providers ");
}

#[test]
fn status_without_a_config_file_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["status", "--json"], |c| {
        c.env("MULTIVERSE_CONFIG", missing_config(&sandbox));
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: ");
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
}

#[test]
fn status_with_an_invalid_config_exits_three() {
    let sandbox = Sandbox::new();
    write_invalid_config(&sandbox);
    let output = cli(&sandbox, &["status", "--json"]);
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: ");
}

#[test]
fn status_with_an_unresolvable_config_path_exits_three() {
    let sandbox = Sandbox::new();
    let output = run(&sandbox, &sandbox.project, &["status", "--json"], |c| {
        c.env("MULTIVERSE_CONFIG", FORBIDDEN_CONFIG);
    });
    assert_code(&output, 3);
    assert_stderr_starts_with(&output, "config error: could not resolve the config path: ");
}

#[test]
fn status_write_with_an_unusable_snapshot_dir_exits_one() {
    let sandbox = Sandbox::new();
    // A regular file where the snapshot directory belongs.
    fs::write(sandbox.root.join("runtime/status"), "").unwrap();
    let output = cli(&sandbox, &["status", "--write"]);
    assert_code(&output, 1);
    assert_stderr_starts_with(&output, "could not write status snapshot: ");
}
