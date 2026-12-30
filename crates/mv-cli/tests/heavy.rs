//! Process-level heavy admission checks. Every command has isolated HOME,
//! config, runtime state and a refusing fake Herdr; no live fleet is reachable.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use mv_config::load::LaneRemote;
use mv_engine::runner::{write_ssh_guard, BuildHostGuard, BuildHostRule, SshGuard};
use mv_state::heavy_store::ResolvedBuildHost;
use serde_json::Value;
use tempfile::TempDir;

const HANG_GUARD: Duration = Duration::from_secs(120);

struct Sandbox {
    root: TempDir,
}

impl Sandbox {
    fn new(extra: &str) -> Self {
        let sandbox = Self {
            root: tempfile::tempdir().unwrap(),
        };
        for directory in ["home", "config", "project"] {
            fs::create_dir(sandbox.path(directory)).unwrap();
        }
        fs::write(sandbox.path("fake-herdr"), "#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(
            sandbox.path("fake-herdr"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::write(
            sandbox.path("config/config.toml"),
            format!(
                "[projects.sandbox]\npath = {:?}\n{extra}\n",
                sandbox.path("project")
            ),
        )
        .unwrap();
        sandbox
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_multiverse"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("HERDR_BIN_PATH", self.path("fake-herdr"))
            .env("HERDR_PLUGIN_CONFIG_DIR", self.path("config"))
            .env("HERDR_PLUGIN_STATE_DIR", self.path("plugin-state"))
            .env("MULTIVERSE_CONFIG", self.path("config/config.toml"))
            // Deliberately different: heavy and status must share MULTIVERSE_STATE_DIR.
            .env("MULTIVERSE_STATE_DIR", self.path("state"))
            .env(
                "HANG_GUARD_POLLS",
                (HANG_GUARD.as_millis() / 20).to_string(),
            )
            .current_dir(self.path("project"))
            .args(args);
        command
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn status(&self) -> Value {
        let output = self.cli(&["heavy", "status", "--json"]);
        code(&output, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn status_text(&self) -> String {
        let output = self.cli(&["heavy", "status"]);
        code(&output, 0);
        String::from_utf8(output.stdout).unwrap()
    }

    fn fleet_status(&self) -> Value {
        let output = self.cli(&["status", "--json"]);
        code(&output, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn add_project(&self, name: &str, relative: &str) {
        fs::create_dir_all(self.path(relative)).unwrap();
        let config = self.path("config/config.toml");
        let mut text = fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "\n[projects.{name}]\npath = {:?}\n",
            self.path(relative)
        ));
        fs::write(config, text).unwrap();
    }

    fn spawn(&self, args: &[&str]) -> Running {
        self.spawn_in(args, "project")
    }

    fn spawn_in(&self, args: &[&str], relative: &str) -> Running {
        self.spawn_command(self.command(args).current_dir(self.path(relative)))
    }

    fn spawn_command(&self, command: &mut Command) -> Running {
        let stderr = tempfile::Builder::new()
            .prefix("helper-stderr-")
            .tempfile_in(self.root.path())
            .unwrap()
            .into_temp_path();
        // Descendants may outlive the wrapper, so never wait for pipe EOF.
        let child = command
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
            .spawn()
            .unwrap();
        Running(Some(child), stderr)
    }

    fn hold(&self, name: &str) -> Gate {
        self.hold_pool("local", name)
    }

    fn hold_pool(&self, pool: &str, name: &str) -> Gate {
        self.hold_pool_in(pool, name, "project")
    }

    fn hold_pool_in(&self, pool: &str, name: &str, relative: &str) -> Gate {
        let started = self.path(&format!("{name}-started"));
        let release = self.path(&format!("{name}-release"));
        let gate = Gate { release, running: self.spawn_in(&["heavy", "run", "--pool", pool, "--label", name, "--", "sh", "-c",
            "printf '%s' $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; n=0; while [ ! -f \"$2\" ]; do n=$((n+1)); [ \"$n\" -lt \"$HANG_GUARD_POLLS\" ] || exit 98; sleep 0.02; done",
            "gate", started.to_str().unwrap(), self.path(&format!("{name}-release")).to_str().unwrap()], relative) };
        until(|| started.exists());
        gate
    }

    fn wait_for_waiters(&self, count: usize) {
        until(|| {
            self.status()["pools"][0]["waiting"]
                .as_array()
                .unwrap()
                .len()
                == count
        });
    }
}

struct Running(Option<Child>, tempfile::TempPath);
impl Running {
    fn pid(&self) -> rustix::process::Pid {
        let raw = i32::try_from(self.0.as_ref().unwrap().id()).unwrap();
        rustix::process::Pid::from_raw(raw).unwrap()
    }
    fn wait(&mut self) -> std::process::ExitStatus {
        let status = self.0.take().unwrap().wait().unwrap();
        self.report_failure(status);
        status
    }
    fn report_failure(&self, status: std::process::ExitStatus) {
        if status.success() {
            return;
        }
        let stderr = match fs::read(&self.1) {
            Ok(stderr) => stderr,
            Err(error) => {
                eprintln!("child exited {status}: could not read stderr: {error}");
                return;
            }
        };
        let text = String::from_utf8_lossy(&stderr);
        let mut tail: Vec<_> = text.lines().rev().take(40).collect();
        tail.reverse();
        eprintln!(
            "child exited {status}: stderr (last 40 lines): {}",
            tail.join("\n")
        );
    }
    fn kill(&mut self) {
        self.0.as_mut().unwrap().kill().unwrap();
        self.wait();
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            if let Ok(status) = child.wait() {
                self.report_failure(status);
            }
        }
    }
}
struct Gate {
    release: PathBuf,
    running: Running,
}
impl Gate {
    fn release(&self) {
        fs::write(&self.release, "").unwrap();
    }
}
impl Drop for Gate {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, "");
    }
}

fn until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for test event"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn code(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
fn local(snapshot: &Value) -> &Value {
    &snapshot["pools"][0]
}

fn remote_pool(snapshot: &Value) -> &Value {
    snapshot["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["pool"] == "remote")
        .expect("remote pool")
}

// Revert the guard, move it after probe/enqueue, or ignore either lane signal:
// refusal must still leave no SSH calls, queue directory, or child output.
#[test]
fn lane_remote_refuse_stops_remote_and_auto_before_ssh_or_queueing() {
    const TASK: &str = "20261229-builder-abcdef";
    for pool in ["remote", "auto"] {
        for from_env in [true, false] {
            let sandbox = Sandbox::new(
                "[heavy]\nbuild_host = 'fixture-host'\nlane_remote = 'refuse'\nremote_probe = true\nremote_max_load = 48\n",
            );
            let stub_bin = stub_ssh_load(&sandbox);
            let mut command = sandbox.command(&[
                "heavy",
                "run",
                "--pool",
                pool,
                "--wait",
                "1s",
                "--",
                "sh",
                "-c",
                "printf forbidden; touch child-started",
            ]);
            command.env("PATH", &stub_bin);
            if from_env {
                command.env("MULTIVERSE_TASK_ID", TASK);
            } else {
                let lane = sandbox.path(&format!("project/.multiverse/worktrees/{TASK}/src"));
                fs::create_dir_all(&lane).unwrap();
                command.current_dir(lane);
            }
            let output = command.output().unwrap();
            code(&output, 1);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(TASK) && stderr.contains("lane_remote = \"refuse\""),
                "{stderr}"
            );
            assert!(output.stdout.is_empty());
            assert!(!sandbox.path("ssh-calls").exists());
            assert!(
                !sandbox.path("state/heavy").exists(),
                "must never take a ticket"
            );
            assert!(!sandbox.path("project/child-started").exists());
        }
    }
}

// Removing the default-allow warning, making it noisy on stdout, or changing
// the wrapped exit code must fail these assertions.
#[test]
fn lane_remote_allow_warns_once_and_preserves_stdout_and_exit_code() {
    for setting in ["", "lane_remote = 'allow'\n"] {
        let sandbox = Sandbox::new(&format!("[heavy]\nbuild_host = 'fixture-host'\n{setting}"));
        let stub_bin = stub_ssh_load(&sandbox);
        for pool in ["remote", "auto"] {
            let output = sandbox
                .command(&[
                    "heavy",
                    "run",
                    "--pool",
                    pool,
                    "--",
                    "/bin/sh",
                    "-c",
                    "printf child-output; exit 7",
                ])
                .env("PATH", &stub_bin)
                .env("MULTIVERSE_TASK_ID", "20261229-builder-abcdef")
                .output()
                .unwrap();
            code(&output, 7);
            assert_eq!(output.stdout, b"child-output");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches("heavy: warning:").count(), 1, "{stderr}");
            assert!(stderr.contains("20261229-builder-abcdef"), "{stderr}");
            assert!(!sandbox.path("ssh-calls").exists());
        }
    }
}

// Reverting project precedence must fail both directions, including cwd-based
// lane detection under a project's worktree rather than only at its root.
#[test]
fn project_lane_remote_overrides_the_fleet_in_both_directions() {
    for (fleet, project, expected) in [("allow", "refuse", 1), ("refuse", "allow", 0)] {
        let sandbox = Sandbox::new(&format!(
            "lane_remote = '{project}'\n[heavy]\nbuild_host = 'fixture-host'\nlane_remote = '{fleet}'\n"
        ));
        let lane = sandbox.path("project/.multiverse/worktrees/20261229-builder-abcdef/src");
        fs::create_dir_all(&lane).unwrap();
        let stub_bin = stub_ssh_load(&sandbox);
        let output = sandbox
            .command(&[
                "heavy",
                "run",
                "--pool",
                "auto",
                "--",
                "/bin/sh",
                "-c",
                "printf child-output",
            ])
            .current_dir(lane)
            .env("PATH", &stub_bin)
            .output()
            .unwrap();
        code(&output, expected);
        assert_eq!(
            output.stdout.as_slice(),
            if expected == 0 {
                b"child-output".as_slice()
            } else {
                b"".as_slice()
            }
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.contains("heavy: warning:"),
            expected == 0,
            "{stderr}"
        );
        assert!(!sandbox.path("ssh-calls").exists());
        if expected == 1 {
            assert!(!sandbox.path("state/heavy").exists());
        }
    }
}

// An over-broad guard would refuse these or add a lane warning. --task is
// ticket metadata and must not turn an operator command into a lane call.
#[test]
fn lane_remote_refuse_leaves_local_auto_local_and_nexus_runs_unchanged() {
    for host in ["", "build_host = 'fixture-host'\n"] {
        let sandbox = Sandbox::new(&format!("[heavy]\nlane_remote = 'refuse'\n{host}"));
        let stub_bin = stub_ssh_load(&sandbox);
        for (pool, lane) in [
            ("local", true),
            ("auto", host.is_empty()),
            ("remote", false),
        ] {
            if pool == "remote" && host.is_empty() {
                continue;
            }
            let mut command = sandbox.command(&[
                "heavy",
                "run",
                "--pool",
                pool,
                "--task",
                "20261229-builder-123456",
                "--",
                "/bin/sh",
                "-c",
                "printf child-output",
            ]);
            command.env("PATH", &stub_bin);
            if lane {
                command.env("MULTIVERSE_TASK_ID", "20261229-builder-abcdef");
            }
            let output = command.output().unwrap();
            code(&output, 0);
            assert_eq!(output.stdout, b"child-output");
            assert!(!String::from_utf8_lossy(&output.stderr).contains("heavy: warning:"));
            assert!(!sandbox.path("ssh-calls").exists());
        }
    }
}

const LANE_TASK: &str = "20261229-builder-abcdef";

/// Fleet, `sandbox` and `other` policies, with `elsewhere/` outside both
/// projects.
fn lane_policy_sandbox(fleet: &str, own: &str, other: &str) -> Sandbox {
    let sandbox = Sandbox::new(&format!(
        "lane_remote = '{own}'\n[heavy]\nbuild_host = 'fixture-host'\nlane_remote = '{fleet}'\n"
    ));
    sandbox.add_project("other", "other");
    let config = sandbox.path("config/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{text}lane_remote = '{other}'\n")).unwrap();
    fs::create_dir(sandbox.path("elsewhere")).unwrap();
    sandbox
}

/// A remote run by a lane with `cwd` and, if given, an exported project.
fn lane_remote_run(sandbox: &Sandbox, project: Option<&str>, cwd: &str) -> Output {
    let mut command = sandbox.command(&[
        "heavy",
        "run",
        "--pool",
        "remote",
        "--",
        "/bin/sh",
        "-c",
        "printf child-output",
    ]);
    command
        .env("PATH", stub_ssh_load(sandbox))
        .env("MULTIVERSE_TASK_ID", LANE_TASK)
        .current_dir(sandbox.path(cwd));
    if let Some(project) = project {
        command.env("MULTIVERSE_PROJECT", project);
    }
    command.output().unwrap()
}

fn assert_lane_remote(sandbox: &Sandbox, output: &Output, refused: bool, case: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(i32::from(refused)),
        "{case}: {stderr}"
    );
    let child_output: &[u8] = if refused { b"" } else { b"child-output" };
    assert_eq!(output.stdout, child_output, "{case}");
    assert_eq!(
        stderr.contains("heavy: warning:"),
        !refused,
        "{case}: {stderr}"
    );
    assert_eq!(
        stderr.contains("lane_remote = \"refuse\""),
        refused,
        "{case}: {stderr}"
    );
    assert!(!sandbox.path("ssh-calls").exists(), "{case}");
    assert_eq!(sandbox.path("state/heavy").exists(), !refused, "{case}");
}

// Taking the policy from cwd again fails here: outside every project the
// allowed lane is refused, and inside `other` both directions flip.
#[test]
fn lane_remote_follows_the_lanes_own_project_from_any_cwd() {
    for (fleet, own, refused) in [("allow", "refuse", true), ("refuse", "allow", false)] {
        for cwd in ["elsewhere", "other", "project"] {
            // `other` always disagrees with the lane's own project.
            let sandbox = lane_policy_sandbox(fleet, own, fleet);
            let output = lane_remote_run(&sandbox, Some("sandbox"), cwd);
            let case = format!("fleet {fleet}, project {own}, cwd {cwd}");
            assert_lane_remote(&sandbox, &output, refused, &case);
        }
    }
}

// An unknown project must take a refusal from anywhere in the config. Using
// only the fleet value, or cwd for a name that matches nothing, fails here;
// so does dropping the cwd fallback of lanes without the variable.
#[test]
fn lane_remote_refuses_an_unknown_project_when_anything_refuses() {
    let gone = Some("renamed-away");
    for (project, cwd, fleet, own, other, refused) in [
        (gone, "elsewhere", "allow", "refuse", "allow", true),
        (gone, "elsewhere", "refuse", "allow", "allow", true),
        (gone, "elsewhere", "allow", "allow", "allow", false),
        (gone, "other", "allow", "refuse", "allow", true),
        (gone, "other", "refuse", "allow", "allow", true),
        (Some(""), "other", "allow", "refuse", "allow", true),
        (None, "elsewhere", "allow", "refuse", "allow", true),
        (None, "elsewhere", "refuse", "allow", "allow", true),
        (None, "elsewhere", "allow", "allow", "allow", false),
        (None, "other", "refuse", "refuse", "allow", false),
        (None, "other", "allow", "allow", "refuse", true),
    ] {
        let sandbox = lane_policy_sandbox(fleet, own, other);
        let output = lane_remote_run(&sandbox, project, cwd);
        let case =
            format!("variable {project:?}, cwd {cwd}, fleet {fleet}, own {own}, other {other}");
        assert_lane_remote(&sandbox, &output, refused, &case);
    }
}

// Checking the policy before the config or arguments turns these exits into 1
// under refuse, and warns about remote use that never happens under allow.
#[test]
fn lane_remote_leaves_config_and_argument_errors_alone() {
    const HOST: &str = "build_host = 'fixture-host'\nremote_probe = true\n";
    for policy in ["allow", "refuse"] {
        for (heavy, flag, expected) in [
            ("", None, 3),
            (
                "build_host = 'fixture-host'\nremote_slots = 0\nremote_probe = true\n",
                None,
                3,
            ),
            (HOST, Some(["--wait", "nonsense"]), 2),
            (HOST, Some(["--task", "not/an/id"]), 2),
            (HOST, Some(["--label", " "]), 2),
        ] {
            let sandbox = Sandbox::new(&format!("[heavy]\nlane_remote = '{policy}'\n{heavy}"));
            let mut args = vec!["heavy", "run", "--pool", "remote"];
            args.extend(flag.iter().flatten());
            args.extend(["--", "touch", "must-not-exist"]);
            let output = sandbox
                .command(&args)
                .env("PATH", path_with_stub(&stub_ssh_load(&sandbox)))
                .env("MULTIVERSE_TASK_ID", LANE_TASK)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let case = format!("{policy}, {heavy:?}, {flag:?}: {stderr}");
            assert_eq!(output.status.code(), Some(expected), "{case}");
            assert!(!stderr.contains("heavy: warning:"), "{case}");
            assert!(!stderr.contains("lane_remote"), "{case}");
            assert!(!sandbox.path("ssh-calls").exists(), "{case}");
            assert!(!sandbox.path("state/heavy").exists(), "{case}");
            assert!(!sandbox.path("project/must-not-exist").exists(), "{case}");
        }
    }
}

// Printing the warning before the probe reports a remote use that failed.
#[test]
fn lane_remote_allow_does_not_warn_when_the_build_host_is_unreachable() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_probe = true\n");
    let stub = stub_ssh_g(&sandbox, "127.0.0.1", port);
    let output = sandbox
        .command(&["heavy", "run", "--pool", "remote", "--", "true"])
        .env("PATH", path_with_stub(&stub))
        .env("MULTIVERSE_TASK_ID", LANE_TASK)
        .output()
        .unwrap();
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("build_host fixture-host unreachable"),
        "{stderr}"
    );
    assert!(!stderr.contains("heavy: warning:"), "{stderr}");
}

// Treating an empty id as no lane lets the project-root run through; taking
// the name from the variable alone loses the task in the worktree run.
#[test]
fn an_empty_task_id_is_still_a_lane_and_takes_its_name_from_cwd() {
    for (policy, refused) in [("allow", false), ("refuse", true)] {
        for (cwd, name) in [
            (
                format!("project/.multiverse/worktrees/{LANE_TASK}"),
                LANE_TASK,
            ),
            ("project".into(), ""),
        ] {
            let sandbox = lane_policy_sandbox(policy, policy, policy);
            fs::create_dir_all(sandbox.path(&cwd)).unwrap();
            let output = sandbox
                .command(&["heavy", "run", "--pool", "remote", "--"])
                .args(["/bin/sh", "-c", "printf child-output"])
                .env("PATH", stub_ssh_load(&sandbox))
                .env("MULTIVERSE_TASK_ID", "")
                .current_dir(sandbox.path(&cwd))
                .output()
                .unwrap();
            let case = format!("{policy}, cwd {cwd}");
            assert_lane_remote(&sandbox, &output, refused, &case);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("task {name:?}")),
                "{case}: {stderr}"
            );
        }
    }
}

// The project is registered through one symlink and the lane entered through
// another. Trusting PWD, or comparing the registered path unresolved, loses
// the task or the project; the allowed direction then turns into a refusal.
#[test]
fn a_symlinked_cwd_still_finds_the_lane_and_its_project() {
    for (fleet, own, refused) in [("allow", "refuse", true), ("refuse", "allow", false)] {
        let sandbox = lane_policy_sandbox(fleet, own, fleet);
        let lane = sandbox.path(&format!("project/.multiverse/worktrees/{LANE_TASK}/src"));
        fs::create_dir_all(&lane).unwrap();
        let registered = sandbox.path("registered");
        std::os::unix::fs::symlink(sandbox.path("project"), &registered).unwrap();
        let link = sandbox.path("elsewhere/lane");
        std::os::unix::fs::symlink(&lane, &link).unwrap();
        let config = sandbox.path("config/config.toml");
        let text = fs::read_to_string(&config).unwrap();
        let direct = format!("path = {:?}", sandbox.path("project"));
        assert!(text.contains(&direct), "{text}");
        fs::write(
            &config,
            text.replace(&direct, &format!("path = {registered:?}")),
        )
        .unwrap();
        let output = sandbox
            .command(&["heavy", "run", "--pool", "remote", "--"])
            .args(["/bin/sh", "-c", "printf child-output"])
            .env("PATH", stub_ssh_load(&sandbox))
            .env("PWD", &link)
            .current_dir(&link)
            .output()
            .unwrap();
        let case = format!("fleet {fleet}, project {own}");
        assert_lane_remote(&sandbox, &output, refused, &case);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(LANE_TASK),
            "{case}"
        );
    }
}

fn stub_ssh_g(sandbox: &Sandbox, host: &str, port: u16) -> PathBuf {
    let stub_bin = sandbox.path("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let ssh = stub_bin.join("ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"-G\" ]; then\n  printf '%s\\n' \"hostname {host}\" \"port {port}\"\n  exit 0\nfi\necho 'ssh session attempted' >&2\nexit 97\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    stub_bin
}

/// A fake `ssh` that logs its arguments and answers with `load`'s content, or
/// fails like a dropped connection while that file does not exist.
fn stub_ssh_load(sandbox: &Sandbox) -> PathBuf {
    let stub_bin = sandbox.path("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let ssh = stub_bin.join("ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncat '{}' 2>/dev/null || exit 255\n",
            sandbox.path("ssh-calls").display(),
            sandbox.path("load").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    stub_bin
}

/// A fake `ssh` that never returns a load reading. `query_service_output` kills
/// it when the remaining `--wait` budget expires.
fn stub_ssh_hang(sandbox: &Sandbox) -> PathBuf {
    let stub_bin = sandbox.path("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let ssh = stub_bin.join("ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec sleep 30\n",
            sandbox.path("ssh-calls").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    stub_bin
}

/// The lane guard's build host wrappers, written by the production generator
/// around a fake `ssh` that answers `-G`, logs every other call and prints a
/// load average. Returns the guard directory.
fn lane_ssh_guard(sandbox: &Sandbox, policy: LaneRemote) -> PathBuf {
    let real_bin = sandbox.path("real-bin");
    fs::create_dir_all(&real_bin).unwrap();
    let ssh = real_bin.join("ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nif [ \"$1\" = -G ]; then\n  printf 'hostname 192.0.2.7\\nport 22\\n'\n  exit 0\nfi\nprintf '%s\\n' \"$*\" >> '{}'\necho '0.10 0.20 0.30 1/1 1'\n",
            sandbox.path("ssh-calls").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let guard = sandbox
        .root
        .path()
        .canonicalize()
        .unwrap()
        .join("lane-guard/guard-bin");
    let ssh_guard = SshGuard {
        build_host: Some(BuildHostGuard {
            rule: BuildHostRule {
                alias: "fixture-host".into(),
                policy,
            },
            resolved: ResolvedBuildHost {
                hostname: "192.0.2.7".into(),
                port: 22,
            },
        }),
        production: Vec::new(),
        ssh,
        scp: real_bin.join("scp"),
        sftp: real_bin.join("sftp"),
    };
    write_ssh_guard(&guard, &ssh_guard).unwrap();
    guard
}

// In a lane, `heavy run` and the command it starts find the wrapper as `ssh`.
// Fails if the wrapper ignores MULTIVERSE_HEAVY_HOST (a second warning, or a
// refusal after `heavy run` allowed the run), or if the load probe does not
// set it (under a `refuse` wrapper the load is unreadable and the run waits
// until it times out).
#[test]
fn a_lanes_allowed_remote_run_passes_the_ssh_wrapper_and_warns_once() {
    for wrapper in [LaneRemote::Allow, LaneRemote::Refuse] {
        let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_load = 48\n");
        let guard = lane_ssh_guard(&sandbox, wrapper);
        let output = sandbox
            .command(&[
                "heavy",
                "run",
                "--pool",
                "remote",
                "--wait",
                "10s",
                "--",
                "/bin/sh",
                "-c",
                "ssh \"$MULTIVERSE_HEAVY_HOST\" true",
            ])
            .env("PATH", path_with_stub(&guard))
            .env("MULTIVERSE_TASK_ID", LANE_TASK)
            .output()
            .unwrap();
        code(&output, 0);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
        assert!(stderr.contains("heavy: warning:"), "{stderr}");
        let calls = fs::read_to_string(sandbox.path("ssh-calls")).unwrap();
        assert_eq!(calls.lines().count(), 2, "{calls}");
        assert_eq!(calls.lines().last(), Some("fixture-host true"));
    }
}

// A local run is not a way round the setting. Fails if `heavy run` leaves an
// inherited MULTIVERSE_HEAVY_HOST in a local child's environment.
#[test]
fn a_lanes_local_run_still_meets_the_ssh_wrapper() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nlane_remote = 'refuse'\n");
    let guard = lane_ssh_guard(&sandbox, LaneRemote::Refuse);
    let output = sandbox
        .command(&[
            "heavy",
            "run",
            "--pool",
            "local",
            "--",
            "ssh",
            "fixture-host",
            "true",
        ])
        .env("PATH", path_with_stub(&guard))
        .env("MULTIVERSE_TASK_ID", LANE_TASK)
        .env("MULTIVERSE_HEAVY_HOST", "stale-alias")
        .output()
        .unwrap();
    code(&output, 2);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("lane_remote = \"refuse\""), "{stderr}");
    assert!(!sandbox.path("ssh-calls").exists());
}

/// Replace the fake build host's load atomically, so no reader sees half of it.
fn set_load(sandbox: &Sandbox, load: &str) {
    fs::write(sandbox.path("load.new"), load).unwrap();
    fs::rename(sandbox.path("load.new"), sandbox.path("load")).unwrap();
}

fn path_with_stub(stub_bin: &Path) -> String {
    format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn exit_codes_signals_and_spawn_failures_pass_through() {
    let sandbox = Sandbox::new("");
    for expected in [0, 1, 2, 3, 7, 255] {
        code(
            &sandbox.cli(&[
                "heavy",
                "run",
                "--",
                "sh",
                "-c",
                &format!("exit {expected}"),
            ]),
            expected,
        );
    }
    code(
        &sandbox.cli(&["heavy", "run", "--", "sh", "-c", "kill -TERM $$"]),
        143,
    );
    code(
        &sandbox.cli(&["heavy", "run", "--", "/no-such-heavy-command"]),
        1,
    );
    assert_eq!(local(&sandbox.status())["held"], 0);
    assert!(local(&sandbox.status())["waiting"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn status_under_read_only_creates_nothing_and_run_still_joins_the_queue() {
    let sandbox = Sandbox::new("");
    let snapshot = sandbox
        .command(&["heavy", "status", "--json"])
        .env("MULTIVERSE_READ_ONLY", "1")
        .output()
        .unwrap();
    code(&snapshot, 0);
    let snapshot: Value = serde_json::from_slice(&snapshot.stdout).unwrap();
    assert_eq!(local(&snapshot)["capacity"], 1);
    assert_eq!(local(&snapshot)["held"], 0);
    assert!(!sandbox.path("state").exists());
    assert!(!sandbox.path("plugin-state").exists());
    let ran = sandbox
        .command(&["heavy", "run", "--", "touch", "allowed-under-read-only"])
        .env("MULTIVERSE_READ_ONLY", "1")
        .output()
        .unwrap();
    code(&ran, 0);
    assert!(sandbox.path("project/allowed-under-read-only").exists());
    assert!(sandbox.path("state/heavy").exists());
}

#[test]
fn a_non_writable_state_dir_names_the_heavy_queue_grant() {
    let sandbox = Sandbox::new("");
    let state = sandbox.path("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = Restore(state.clone());
    let output = sandbox.cli(&["heavy", "run", "--", "true"]);
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let heavy = state.join("heavy");
    assert!(stderr.contains(&heavy.display().to_string()), "{stderr}");
    assert!(
        stderr.contains("the lane lacks the heavy-queue grant"),
        "{stderr}"
    );
}

#[test]
fn heavy_slot_appears_in_status_with_multiverse_state_dir() {
    let sandbox = Sandbox::new("");
    let mut holder = sandbox.hold("shared-job");
    let heavy = sandbox.status();
    assert_eq!(local(&heavy)["held"], 1);
    assert_eq!(local(&heavy)["holders"][0]["label"], "shared-job");

    let output = sandbox.cli(&["status", "--json"]);
    code(&output, 0);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    let pools = status["fleet"]["heavy_slots"]["pools"].as_array().unwrap();
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0]["pool"], "local");
    assert_eq!(pools[0]["held"], 1);
    assert_eq!(pools[0]["holders"][0]["label"], "shared-job");
    assert_eq!(
        pools[0]["holders"][0]["request_id"],
        local(&heavy)["holders"][0]["request_id"]
    );
    assert!(sandbox.path("state/heavy").exists());
    assert!(!sandbox.path("plugin-state").exists());

    holder.release();
    assert!(holder.running.wait().success());
    assert_eq!(local(&sandbox.status())["held"], 0);
}

#[test]
fn busy_and_timeout_do_not_execute_the_command() {
    let sandbox = Sandbox::new("");
    let mut holder = sandbox.hold("holder");
    let before = sandbox.status();
    assert_eq!(local(&before)["held"], 1);
    for wait in ["--no-wait", "--wait"] {
        let mut args = vec!["heavy", "run", wait];
        if wait == "--wait" {
            args.push("1s");
        }
        args.extend(["--", "touch", "must-not-exist"]);
        let output = sandbox.cli(&args);
        code(&output, 1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("heavy:")
                && stderr.contains("timed out")
                && stderr.contains("position 1"),
            "{stderr}"
        );
        assert!(!sandbox.path("project/must-not-exist").exists());
    }
    holder.release();
    assert!(holder.running.wait().success());
}

#[test]
fn waiters_are_visible_and_admitted_in_fifo_order() {
    let sandbox = Sandbox::new("[heavy]\nper_project_waiting = 2\n");
    let mut holder = sandbox.hold("holder");
    let mut first = sandbox.spawn(&[
        "heavy",
        "run",
        "--wait",
        "10s",
        "--label",
        "first",
        "--task",
        "20250101-builder-abcdef",
        "--",
        "sh",
        "-c",
        "echo first >> order",
    ]);
    sandbox.wait_for_waiters(1);
    let mut second = sandbox.spawn(&[
        "heavy",
        "run",
        "--wait",
        "10s",
        "--label",
        "second",
        "--",
        "sh",
        "-c",
        "echo second >> order",
    ]);
    sandbox.wait_for_waiters(2);
    let snapshot = sandbox.status();
    assert_eq!(local(&snapshot)["holders"][0]["label"], "holder");
    assert_eq!(local(&snapshot)["waiting"][0]["label"], "first");
    assert_eq!(local(&snapshot)["waiting"][0]["position"], 1);
    assert_eq!(local(&snapshot)["waiting"][0]["role"], "builder");
    assert_eq!(local(&snapshot)["waiting"][0]["project"], "sandbox");
    assert_eq!(local(&snapshot)["waiting"][1]["label"], "second");
    assert_eq!(local(&snapshot)["waiting"][1]["position"], 2);
    assert!(!sandbox.path("project/order").exists());
    holder.release();
    assert!(holder.running.wait().success());
    assert!(first.wait().success());
    assert!(second.wait().success());
    assert_eq!(
        fs::read_to_string(sandbox.path("project/order")).unwrap(),
        "first\nsecond\n"
    );
}

#[test]
fn concurrent_command_intervals_do_not_overlap() {
    let sandbox = Sandbox::new("");
    let script = "mkdir active || exit 91; echo start >> intervals; sleep 0.2; echo end >> intervals; rmdir active";
    let spawn = || sandbox.spawn(&["heavy", "run", "--wait", "120s", "--", "sh", "-c", script]);
    let mut first = spawn();
    let mut second = spawn();
    assert!(first.wait().success());
    assert!(second.wait().success());
    assert_eq!(
        fs::read_to_string(sandbox.path("project/intervals")).unwrap(),
        "start\nend\nstart\nend\n"
    );
}

#[test]
fn default_label_uses_only_executable_and_first_argument() {
    let sandbox = Sandbox::new("");
    let tool = sandbox.path("tool");
    let started = sandbox.path("label-ready");
    let release = sandbox.path("label-release");
    fs::write(&tool, "#!/bin/sh\nprintf '%s' $$ > \"$READY\"\nn=0; while [ ! -f \"$RELEASE\" ]; do n=$((n+1)); [ \"$n\" -lt \"$HANG_GUARD_POLLS\" ] || exit 98; sleep 0.02; done\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let mut gate = Gate {
        release: release.clone(),
        running: sandbox.spawn_command(
            sandbox
                .command(&[
                    "heavy",
                    "run",
                    "--",
                    tool.to_str().unwrap(),
                    "check",
                    "sensitive-extra",
                ])
                .env("READY", &started)
                .env("RELEASE", &release),
        ),
    };
    until(|| started.exists());
    assert_eq!(
        local(&sandbox.status())["holders"][0]["label"],
        "tool check"
    );
    gate.release();
    assert!(gate.running.wait().success());
}

#[test]
fn killing_wrapper_keeps_slot_until_its_inheriting_child_exits() {
    let sandbox = Sandbox::new("");
    let mut holder = sandbox.hold("holder");
    holder.running.kill();
    let output = sandbox.cli(&["heavy", "run", "--no-wait", "--", "touch", "overlap"]);
    code(&output, 1); // Falsifier: removing fd inheritance admits this command.
    assert!(!sandbox.path("project/overlap").exists());
    let snapshot = sandbox.status();
    assert_eq!(local(&snapshot)["held"], 1);
    assert_eq!(local(&snapshot)["orphaned"], true);
    assert_eq!(local(&snapshot)["external"], false);
    let text = sandbox.status_text();
    assert!(text.contains("; orphaned"), "{text}");
    assert!(!text.contains("; external"), "{text}");
    let feed = sandbox.fleet_status();
    let feed_local = &feed["fleet"]["heavy_slots"]["pools"][0];
    assert_eq!(feed_local["held"], 1);
    assert_eq!(feed_local["orphaned"], true);
    assert_eq!(feed_local["external"], false);
    holder.release();
    until(|| local(&sandbox.status())["held"] == 0);
    code(
        &sandbox.cli(&["heavy", "run", "--no-wait", "--", "true"]),
        0,
    );
}

/// An orphan (wrapper killed, its inheriting child still holding the slot,
/// its ticket gone) names its last admission in `heavy status` text and
/// JSON and in the feed, with the recorded process group. The group is only
/// probed with signal 0: the surviving child, which traps every catchable
/// signal, never sees one.
#[test]
fn an_orphaned_slot_names_its_last_admission_and_process_group() {
    use std::os::unix::process::CommandExt;
    let sandbox = Sandbox::new("");
    let started = sandbox.path("orphan-started");
    let release = sandbox.path("orphan-release");
    let signalled = sandbox.path("orphan-signalled");
    let script = "trap 'echo signalled >> \"$3\"' HUP INT QUIT USR1 USR2 TERM ALRM; \
        printf '%s' $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; n=0; while [ ! -f \"$2\" ]; do n=$((n+1)); \
        [ \"$n\" -lt \"$HANG_GUARD_POLLS\" ] || exit 98; sleep 0.02; done";
    let task = "20261221-builder-abcdef";
    let wrapper = sandbox.spawn_command(
        sandbox
            .command(&[
                "heavy",
                "run",
                "--task",
                task,
                "--label",
                "orphan-job",
                "--",
                "sh",
                "-c",
                script,
                "gate",
                started.to_str().unwrap(),
                release.to_str().unwrap(),
                signalled.to_str().unwrap(),
            ])
            // Its own group, so the recorded pgid is the wrapper's pid and
            // the probe cannot see this test's own group.
            .process_group(0),
    );
    until(|| started.exists());
    let wrapper_pid = wrapper.pid().as_raw_nonzero().get();
    let mut gate = Gate {
        release,
        running: wrapper,
    };
    gate.running.kill();
    let child: i32 = fs::read_to_string(&started).unwrap().parse().unwrap();

    let snapshot = sandbox.status();
    let pool = local(&snapshot);
    assert_eq!(pool["held"], 1);
    assert_eq!(pool["orphaned"], true);
    assert_eq!(pool["holders"], serde_json::json!([]));
    let orphan = &pool["orphans"][0];
    assert_eq!(pool["orphans"].as_array().unwrap().len(), 1);
    assert_eq!(orphan["slot"], 0);
    assert_eq!(orphan["project"], "sandbox");
    assert_eq!(orphan["task"], task);
    assert_eq!(orphan["role"], "builder");
    assert_eq!(orphan["label"], "orphan-job");
    assert_eq!(orphan["pid"], wrapper_pid);
    assert_eq!(orphan["pgid"], wrapper_pid);
    assert_eq!(orphan["pgid_alive"], true, "the child is still in it");
    assert!(orphan["age_s"].is_u64());
    assert!(orphan["request_id"].as_str().unwrap().starts_with("h-"));
    let project = fs::canonicalize(sandbox.path("project")).unwrap();
    assert_eq!(orphan["cwd"], project.to_str().unwrap());
    assert!(
        orphan["slot_lock"]
            .as_str()
            .unwrap()
            .ends_with("/heavy/local.slot.lock"),
        "{orphan}"
    );

    let text = sandbox.status_text();
    assert!(text.contains("; orphaned"), "{text}");
    assert!(
        text.contains(&format!(
            "orphan slot 0: orphan-job (project sandbox, task {task}; admitted "
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "pgid {wrapper_pid} (alive); wrapper pid {wrapper_pid}"
        )),
        "{text}"
    );
    assert!(text.contains(&format!("ps -g {wrapper_pid}")), "{text}");

    let feed = sandbox.fleet_status();
    let feed_orphan = &feed["fleet"]["heavy_slots"]["pools"][0]["orphans"][0];
    for key in [
        "request_id",
        "project",
        "task",
        "role",
        "label",
        "pgid",
        "pgid_alive",
    ] {
        assert_eq!(feed_orphan[key], orphan[key], "{key}");
    }
    assert!(feed_orphan.get("cwd").is_none(), "the feed emits no path");
    assert!(
        feed_orphan.get("pid").is_none(),
        "the feed emits no wrapper pid"
    );

    // Read-only by design: three probes later the child is alive and was
    // never signalled.
    let child_pid = rustix::process::Pid::from_raw(child).unwrap();
    assert!(rustix::process::test_kill_process(child_pid).is_ok());
    assert!(!signalled.exists(), "a status probe signalled the holder");

    gate.release();
    until(|| local(&sandbox.status())["held"] == 0);
    assert_eq!(local(&sandbox.status())["orphans"], serde_json::json!([]));
    assert!(!signalled.exists());
}

/// A bounded remote run starts its command in a new process group, so the
/// holder record is updated to that group after the spawn: an orphan it
/// leaves is attributed to the child's group, not the wrapper's.
#[test]
fn a_bounded_remote_orphan_records_the_childs_own_process_group() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_runtime = '1h'\n");
    let mut gate = sandbox.hold_pool("remote", "grouped");
    let child: u64 = fs::read_to_string(sandbox.path("grouped-started"))
        .unwrap()
        .parse()
        .unwrap();
    let wrapper = u64::try_from(gate.running.pid().as_raw_nonzero().get()).unwrap();
    let holder = sandbox.path("state/heavy/remote.holder.json");
    // The wrapper records the group just after the spawn; wait for it
    // before killing the wrapper, which would otherwise race that write.
    until(|| {
        fs::read(&holder)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|record| record["pgid"] == child)
    });
    gate.running.kill();
    let snapshot = sandbox.status();
    let orphan = &remote_pool(&snapshot)["orphans"][0];
    assert_eq!(orphan["label"], "grouped");
    assert_eq!(orphan["pid"], wrapper);
    assert_eq!(orphan["pgid"], child);
    assert_ne!(orphan["pgid"], orphan["pid"]);
    assert_eq!(orphan["pgid_alive"], true);
    gate.release();
    until(|| remote_pool(&sandbox.status())["held"] == 0);
}

#[test]
fn killing_the_wrapped_child_releases_the_slot() {
    let sandbox = Sandbox::new("");
    let pid_path = sandbox.path("child-pid");
    let mut wrapper = sandbox.spawn(&[
        "heavy",
        "run",
        "--",
        "sh",
        "-c",
        "printf '%s' $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; exec sleep 30",
        "child",
        pid_path.to_str().unwrap(),
    ]);
    until(|| fs::read_to_string(&pid_path).is_ok_and(|s| !s.is_empty()));
    let pid = fs::read_to_string(pid_path)
        .unwrap()
        .parse::<i32>()
        .unwrap();
    // Only this test's tracked wrapper child, never a name/pattern lookup.
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert_eq!(wrapper.wait().code(), Some(143));
    code(
        &sandbox.cli(&["heavy", "run", "--no-wait", "--", "true"]),
        0,
    );
}

#[test]
fn remote_without_build_host_exits_3_and_never_runs_locally() {
    // Falsifier: a remote request must never fall back to local execution.
    let sandbox = Sandbox::new("");
    let output = sandbox.cli(&[
        "heavy",
        "run",
        "--pool",
        "remote",
        "--",
        "touch",
        "forbidden",
    ]);
    code(&output, 3);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("build_host"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!sandbox.path("project/forbidden").exists());
    assert!(!sandbox.path("state").exists());

    // local_slots = 0 disables local; remote_slots = 0 disables remote and
    // auto (with build_host set) must not fall back to local.
    let local_off = Sandbox::new("[heavy]\nlocal_slots = 0\nbuild_host = 'build-alias'");
    let local_out = local_off.cli(&["heavy", "run", "--", "touch", "forbidden"]);
    code(&local_out, 3);
    assert!(String::from_utf8_lossy(&local_out.stderr).contains("build_host"));
    assert!(!local_off.path("project/forbidden").exists());
    assert!(!local_off.path("state").exists());

    let remote_off = Sandbox::new("[heavy]\nremote_slots = 0\nbuild_host = 'build-alias'");
    for pool in ["remote", "auto"] {
        let out = remote_off.cli(&["heavy", "run", "--pool", pool, "--", "touch", "forbidden"]);
        code(&out, 3);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("remote_slots"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(!remote_off.path("project/forbidden").exists());
    assert!(!remote_off.path("state").exists());
}

#[test]
fn auto_resolves_to_remote_with_build_host_and_exports_env_without_ssh() {
    // local_slots = 0 proves auto resolved to remote rather than local; a
    // refusing stub ssh on PATH proves the wrapper never invokes ssh itself.
    let sandbox = Sandbox::new("[heavy]\nlocal_slots = 0\nbuild_host = 'remote-build-alias'");
    let stub_bin = sandbox.path("stub-bin");
    fs::create_dir(&stub_bin).unwrap();
    let ssh_marker = sandbox.path("ssh-was-invoked");
    fs::write(
        stub_bin.join("ssh"),
        format!("#!/bin/sh\ntouch {:?}\nexit 97\n", ssh_marker),
    )
    .unwrap();
    fs::set_permissions(stub_bin.join("ssh"), fs::Permissions::from_mode(0o700)).unwrap();
    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    for pool in ["auto", "remote"] {
        let output = sandbox
            .command(&[
                "heavy",
                "run",
                "--pool",
                pool,
                "--",
                "sh",
                "-c",
                "printf '%s' \"${MULTIVERSE_HEAVY_HOST:-UNSET}\"",
            ])
            .env("PATH", &path_env)
            .output()
            .unwrap();
        code(&output, 0);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "remote-build-alias"
        );
    }
    assert!(!ssh_marker.exists(), "wrapper must never invoke ssh itself");

    // Without build_host, auto resolves to local and does not leak any
    // pre-existing MULTIVERSE_HEAVY_HOST into the child.
    let local_only = Sandbox::new("");
    let output = local_only
        .command(&[
            "heavy",
            "run",
            "--pool",
            "auto",
            "--",
            "sh",
            "-c",
            "printf '%s' \"${MULTIVERSE_HEAVY_HOST:-UNSET}\"",
        ])
        .env("MULTIVERSE_HEAVY_HOST", "stale-alias")
        .output()
        .unwrap();
    code(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "UNSET");
}

#[test]
fn local_and_remote_hold_slots_concurrently_and_both_appear_in_status() {
    let host_lock = tempfile::tempdir().unwrap();
    let lock_path = host_lock.path().join("host.lock");
    let sandbox = Sandbox::new(&format!(
        "[heavy]\nbuild_host = 'canary-remote-alias'\nhost_lock = {:?}\n",
        lock_path
    ));
    let mut local_holder = sandbox.hold_pool("local", "local-job");
    // Remote must admit concurrently even while local holds both its slot and host_lock.
    let mut remote_holder = sandbox.hold_pool("remote", "remote-job");

    let local_busy = sandbox.cli(&[
        "heavy",
        "run",
        "--pool",
        "local",
        "--no-wait",
        "--",
        "touch",
        "local-overlap",
    ]);
    code(&local_busy, 1);
    assert!(String::from_utf8_lossy(&local_busy.stderr).contains("local"));
    assert!(!sandbox.path("project/local-overlap").exists());

    let remote_busy = sandbox.cli(&[
        "heavy",
        "run",
        "--pool",
        "remote",
        "--no-wait",
        "--",
        "touch",
        "remote-overlap",
    ]);
    code(&remote_busy, 1);
    assert!(String::from_utf8_lossy(&remote_busy.stderr).contains("remote"));
    assert!(!sandbox.path("project/remote-overlap").exists());

    // `heavy status --json` shows both pools and never emits the build_host alias.
    let heavy_json_out = sandbox.cli(&["heavy", "status", "--json"]);
    code(&heavy_json_out, 0);
    let heavy_json_text = String::from_utf8_lossy(&heavy_json_out.stdout);
    assert!(!heavy_json_text.contains("canary-remote-alias"));
    let heavy_json: Value = serde_json::from_str(&heavy_json_text).unwrap();
    let pools = heavy_json["pools"].as_array().unwrap();
    assert_eq!(pools.len(), 2);
    assert_eq!(pools[0]["pool"], "local");
    assert_eq!(pools[0]["held"], 1);
    assert_eq!(pools[0]["holders"][0]["label"], "local-job");
    assert_eq!(pools[1]["pool"], "remote");
    assert_eq!(pools[1]["held"], 1);
    assert_eq!(pools[1]["holders"][0]["label"], "remote-job");

    // `heavy status` text and `--pool remote` filter.
    let heavy_text_out = sandbox.cli(&["heavy", "status"]);
    code(&heavy_text_out, 0);
    let heavy_text = String::from_utf8_lossy(&heavy_text_out.stdout);
    assert!(heavy_text.contains("heavy: local held 1/1"), "{heavy_text}");
    assert!(
        heavy_text.contains("heavy: remote held 1/1"),
        "{heavy_text}"
    );
    assert!(!heavy_text.contains("canary-remote-alias"));

    let remote_only_out = sandbox.cli(&["heavy", "status", "--pool", "remote", "--json"]);
    code(&remote_only_out, 0);
    let remote_only: Value = serde_json::from_slice(&remote_only_out.stdout).unwrap();
    assert_eq!(remote_only["pools"].as_array().unwrap().len(), 1);
    assert_eq!(remote_only["pools"][0]["pool"], "remote");

    // Both commands use the same state directory without per-command overrides.
    // Both pools appear concurrently without leaking build_host.
    let status_out = sandbox.cli(&["status", "--json"]);
    code(&status_out, 0);
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(!status_text.contains("canary-remote-alias"));
    let status_doc: Value = serde_json::from_str(&status_text).unwrap();
    let feed_pools = status_doc["fleet"]["heavy_slots"]["pools"]
        .as_array()
        .unwrap();
    assert_eq!(feed_pools.len(), 2);
    assert_eq!(feed_pools[0]["pool"], "local");
    assert_eq!(feed_pools[0]["held"], 1);
    assert_eq!(feed_pools[0]["holders"][0]["label"], "local-job");
    assert_eq!(feed_pools[1]["pool"], "remote");
    assert_eq!(feed_pools[1]["held"], 1);
    assert_eq!(feed_pools[1]["holders"][0]["label"], "remote-job");

    local_holder.release();
    remote_holder.release();
    assert!(local_holder.running.wait().success());
    assert!(remote_holder.running.wait().success());
    let after = sandbox.status();
    assert_eq!(after["pools"][0]["held"], 0);
    assert_eq!(after["pools"][1]["held"], 0);
}

/// A waiter that queued under `remote_slots = 1` must take a slot added by
/// raising the setting, instead of sitting idle until `--wait` expires.
#[test]
fn a_queued_remote_waiter_uses_slots_added_by_raising_capacity() {
    let sandbox = Sandbox::new(
        "[heavy]\nbuild_host = 'fixture-host'\nremote_slots = 1\nper_project_held = 2\n",
    );
    let mut holder = sandbox.hold_pool("remote", "holder");
    let mut waiter = sandbox.spawn(&[
        "heavy", "run", "--pool", "remote", "--wait", "2m", "--label", "waiter", "--", "touch",
        "admitted",
    ]);
    until(|| {
        remote_pool(&sandbox.status())["waiting"]
            .as_array()
            .unwrap()
            .len()
            == 1
    });
    assert!(
        !sandbox.path("project/admitted").exists(),
        "waiter started before capacity rose"
    );

    let config_path = sandbox.path("config/config.toml");
    let text = fs::read_to_string(&config_path).unwrap();
    let raised = text.replace("remote_slots = 1", "remote_slots = 2");
    assert_ne!(text, raised, "fixture must contain remote_slots = 1");
    fs::write(sandbox.path("config/config.toml.new"), raised).unwrap();
    fs::rename(sandbox.path("config/config.toml.new"), &config_path).unwrap();

    until(|| sandbox.path("project/admitted").exists());
    assert_eq!(waiter.wait().code(), Some(0));
    let snapshot = sandbox.status();
    let pool = remote_pool(&snapshot);
    assert_eq!(pool["capacity"], 2);
    assert_eq!(pool["held"], 1);
    assert!(pool["waiting"].as_array().unwrap().is_empty());
    holder.release();
    assert!(holder.running.wait().success());
}

#[test]
fn ctrl_c_and_sigterm_to_wrapper_stop_child_and_release_slot() {
    use rustix::process::{kill_process, test_kill_process, Pid, Signal};

    let sandbox = Sandbox::new("");
    for (name, signal, expected_code) in
        [("sigint", Signal::INT, 130), ("sigterm", Signal::TERM, 143)]
    {
        let pid_path = sandbox.path(&format!("{name}-child-pid"));
        let mut wrapper = sandbox.spawn(&[
            "heavy",
            "run",
            "--label",
            name,
            "--",
            "sh",
            "-c",
            "printf '%s' $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; exec sleep 30",
            "child",
            pid_path.to_str().unwrap(),
        ]);
        until(|| fs::read_to_string(&pid_path).is_ok_and(|s| !s.is_empty()));
        assert_eq!(local(&sandbox.status())["held"], 1);
        let child_raw = fs::read_to_string(&pid_path)
            .unwrap()
            .parse::<i32>()
            .unwrap();
        let child_pid = Pid::from_raw(child_raw).unwrap();

        // Signal only the wrapper PID (not the process group): the wrapper must
        // forward SIGINT/SIGTERM to its tracked child and wait to reap it.
        kill_process(wrapper.pid(), signal).unwrap();
        assert_eq!(wrapper.wait().code(), Some(expected_code));
        assert!(
            test_kill_process(child_pid).is_err(),
            "child {child_raw} must have exited after {name} to wrapper"
        );
        let snapshot = sandbox.status();
        assert_eq!(local(&snapshot)["held"], 0);
        assert_eq!(local(&snapshot)["orphaned"], false);
        code(
            &sandbox.cli(&["heavy", "run", "--no-wait", "--", "true"]),
            0,
        );
    }

    // SIGINT while waiting in the queue withdraws the waiter without running the command.
    let mut holder = sandbox.hold("holder");
    let mut waiter = sandbox.spawn(&[
        "heavy",
        "run",
        "--wait",
        "30s",
        "--label",
        "queued",
        "--",
        "touch",
        "must-not-run",
    ]);
    sandbox.wait_for_waiters(1);
    kill_process(waiter.pid(), Signal::INT).unwrap();
    assert_eq!(waiter.wait().code(), Some(130));
    assert!(local(&sandbox.status())["waiting"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(!sandbox.path("project/must-not-run").exists());
    holder.release();
    assert!(holder.running.wait().success());
}

#[test]
fn labels_are_short_redacted_and_never_scan_past_flags() {
    let sandbox = Sandbox::new("");
    let started = sandbox.path("label-started");
    let release = sandbox.path("label-release");
    // Unlabelled, unlike `hold`: the label under test is the one derived
    // from argv. The holder stays until released, not for a fixed sleep a
    // slow `status` subprocess could outlast.
    let mut unlabelled = Gate {
        release: release.clone(),
        running: sandbox.spawn(&[
            "heavy",
            "run",
            "--",
            "sh",
            "-c",
            "touch \"$1\"; n=0; while [ ! -f \"$2\" ]; do n=$((n+1)); [ \"$n\" -lt 3000 ] || exit 98; sleep 0.02; done",
            "secret-argv",
            started.to_str().unwrap(),
            release.to_str().unwrap(),
        ]),
    };
    until(|| started.exists());
    assert_eq!(local(&sandbox.status())["holders"][0]["label"], "sh");
    unlabelled.release();
    assert!(unlabelled.running.wait().success());
    let mut holder = sandbox.hold("token=secret-value");
    let snapshot = sandbox.status().to_string();
    assert!(!snapshot.contains("secret-value"), "{snapshot}");
    holder.release();
    assert!(holder.running.wait().success());
}

#[test]
fn optional_host_lock_is_inherited_and_status_does_not_create_it() {
    use rustix::fs::{flock, FlockOperation};
    let sandbox = Sandbox::new("");
    let lock_path = sandbox.path("host.lock");
    fs::write(
        sandbox.path("config/config.toml"),
        format!(
            "[projects.sandbox]\npath = {:?}\n[heavy]\nhost_lock = {:?}\n",
            sandbox.path("project"),
            lock_path
        ),
    )
    .unwrap();
    let idle = sandbox.status();
    assert_eq!(local(&idle)["held"], 0);
    assert_eq!(local(&idle)["orphaned"], false);
    assert_eq!(local(&idle)["external"], false);
    assert!(!lock_path.exists());
    let file = fs::File::create(&lock_path).unwrap();
    flock(&file, FlockOperation::LockExclusive).unwrap();
    let heavy_snap = sandbox.status();
    let heavy_local = local(&heavy_snap);
    assert_eq!(heavy_local["held"], 1);
    assert_eq!(heavy_local["orphaned"], false);
    assert_eq!(heavy_local["external"], true);
    assert!(heavy_local["holders"].as_array().unwrap().is_empty());
    let text = sandbox.status_text();
    assert!(text.contains("; external (outside holder)"), "{text}");
    assert!(!text.contains("; orphaned"), "{text}");
    let feed = sandbox.fleet_status();
    let feed_local = &feed["fleet"]["heavy_slots"]["pools"][0];
    assert_eq!(feed_local["held"], heavy_local["held"]);
    assert_eq!(feed_local["orphaned"], heavy_local["orphaned"]);
    assert_eq!(feed_local["external"], heavy_local["external"]);
    assert_eq!(feed_local["holders"], heavy_local["holders"]);
    code(
        &sandbox.cli(&["heavy", "run", "--no-wait", "--", "touch", "overlap"]),
        1,
    );
    assert!(!sandbox.path("project/overlap").exists());
    drop(file);
    let mut holder = sandbox.hold("host-holder");
    holder.running.kill();
    let file = fs::File::open(&lock_path).unwrap();
    assert!(flock(&file, FlockOperation::NonBlockingLockExclusive).is_err());
    let orphan_heavy = sandbox.status();
    assert_eq!(local(&orphan_heavy)["held"], 1);
    assert_eq!(local(&orphan_heavy)["orphaned"], true);
    assert_eq!(local(&orphan_heavy)["external"], false);
    let orphan_text = sandbox.status_text();
    assert!(orphan_text.contains("; orphaned"), "{orphan_text}");
    assert!(!orphan_text.contains("; external"), "{orphan_text}");
    let orphan_feed = sandbox.fleet_status();
    let orphan_feed_local = &orphan_feed["fleet"]["heavy_slots"]["pools"][0];
    assert_eq!(orphan_feed_local["held"], 1);
    assert_eq!(orphan_feed_local["orphaned"], true);
    assert_eq!(orphan_feed_local["external"], false);
    holder.release();
    until(|| flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok());
}

#[test]
fn malformed_state_is_an_error_and_bad_arguments_create_no_state() {
    let sandbox = Sandbox::new("");
    for args in [
        vec!["heavy", "run", "--wait", "NaN", "--", "true"],
        vec!["heavy", "run", "--task", "../bad", "--", "true"],
        vec!["heavy", "run", "--wait", "1s", "--no-wait", "--", "true"],
        vec!["heavy", "run", "--label", "", "--", "true"],
    ] {
        code(&sandbox.cli(&args), 2);
        assert!(!sandbox.path("state").exists());
    }
    fs::create_dir_all(sandbox.path("state/heavy/tickets/local")).unwrap();
    fs::write(
        sandbox.path("state/heavy/tickets/local/000000000001-h-bad.json"),
        "not json",
    )
    .unwrap();
    let output = sandbox.cli(&["heavy", "status", "--json"]);
    code(&output, 1);
    assert!(output.stdout.is_empty());
}

#[test]
fn task_id_comes_from_the_worktree_cwd_unless_task_is_passed() {
    let sandbox = Sandbox::new("");
    let lane = sandbox.path("project/.multiverse/worktrees/20260101-builder-aaaaaa/sub");
    fs::create_dir_all(&lane).unwrap();
    let holder = sandbox.hold("holder");

    let mut from_cwd = sandbox.spawn_command(
        sandbox
            .command(&[
                "heavy", "run", "--wait", "600s", "--label", "from-cwd", "--", "true",
            ])
            .current_dir(&lane),
    );
    sandbox.wait_for_waiters(1);
    let status = sandbox.status();
    let waiting = &local(&status)["waiting"][0];
    assert_eq!(waiting["task"], "20260101-builder-aaaaaa");
    assert_eq!(waiting["role"], "builder");
    from_cwd.kill();
    sandbox.wait_for_waiters(0);

    let mut outside = sandbox.spawn(&[
        "heavy", "run", "--wait", "600s", "--label", "outside", "--", "true",
    ]);
    sandbox.wait_for_waiters(1);
    assert!(local(&sandbox.status())["waiting"][0]["task"].is_null());
    outside.kill();
    sandbox.wait_for_waiters(0);

    let mut over = sandbox.spawn_command(
        sandbox
            .command(&[
                "heavy",
                "run",
                "--wait",
                "600s",
                "--task",
                "20260101-critic-bbbbbb",
                "--label",
                "override",
                "--",
                "true",
            ])
            .current_dir(&lane),
    );
    sandbox.wait_for_waiters(1);
    let status = sandbox.status();
    let waiting = &local(&status)["waiting"][0];
    assert_eq!(waiting["task"], "20260101-critic-bbbbbb");
    assert_eq!(waiting["role"], "critic");
    over.kill();
    holder.release();
}

#[test]
fn status_text_shows_two_of_two_held_on_a_capacity_two_pool() {
    let sandbox = Sandbox::new("[heavy]\nlocal_slots = 2\nper_project_held = 2\n");
    let mut holder_a = sandbox.hold("job-a");
    let mut holder_b = sandbox.hold("job-b");
    let status = sandbox.status();
    let pool = local(&status);
    assert_eq!(pool["capacity"], 2);
    assert_eq!(pool["held"], 2);
    assert_eq!(pool["holders"].as_array().unwrap().len(), 2);
    let text = sandbox.status_text();
    assert!(text.contains("heavy: local held 2/2"), "{text}");
    assert!(text.contains("  holder job-a"), "{text}");
    assert!(text.contains("  holder job-b"), "{text}");
    holder_a.release();
    holder_b.release();
    assert!(holder_a.running.wait().success());
    assert!(holder_b.running.wait().success());
}

#[test]
fn project_caps_refuse_second_waiter_without_affecting_other_projects_or_pools() {
    let sandbox = Sandbox::new("[heavy]\nlocal_slots = 2\nbuild_host = 'build-alias'\n");
    sandbox.add_project("other", "other");
    let mut holder = sandbox.hold("nexus-job");
    let lane = "project/.multiverse/worktrees/20260101-builder-abcdef";
    fs::create_dir_all(sandbox.path(lane)).unwrap();
    let mut waiting = sandbox.spawn_in(
        &[
            "heavy", "run", "--wait", "30s", "--label", "lane-job", "--", "true",
        ],
        lane,
    );
    sandbox.wait_for_waiters(1);
    let refused = sandbox.cli(&["heavy", "run", "--", "touch", "refused"]);
    code(&refused, 1);
    let error = String::from_utf8_lossy(&refused.stderr);
    for text in [
        "sandbox",
        "local",
        "held 1/1",
        "waiting 1/1",
        "per-project cap",
        "multiverse heavy grant sandbox",
    ] {
        assert!(error.contains(text), "{error}");
    }
    assert!(!sandbox.path("project/refused").exists());
    sandbox.wait_for_waiters(1);
    let mut other = sandbox.hold_pool_in("local", "other-job", "other");
    let mut remote = sandbox.hold_pool("remote", "remote-job");
    let status = sandbox.status();
    let projects = status["pools"][0]["projects"].as_array().unwrap();
    let project = projects
        .iter()
        .find(|project| project["project"] == "sandbox")
        .unwrap();
    assert_eq!(project["held"], 1);
    assert_eq!(project["waiting"], 1);
    assert_eq!(project["held_cap"], 1);
    assert_eq!(project["waiting_cap"], 1);
    assert!(project["grant"].is_null());
    assert!(sandbox
        .status_text()
        .contains("project sandbox held 1/1; waiting 1/1"));
    waiting.kill();
    holder.release();
    other.release();
    remote.release();
    assert!(holder.running.wait().success());
    assert!(other.running.wait().success());
    assert!(remote.running.wait().success());
}

#[test]
fn racing_cli_requests_allow_exactly_one_waiter_per_project() {
    let sandbox = Sandbox::new("");
    let mut holder = sandbox.hold("holder");
    let args = ["heavy", "run", "--wait", "30s", "--", "true"];
    let mut contenders = [sandbox.spawn(&args), sandbox.spawn(&args)];
    until(|| {
        contenders
            .iter_mut()
            .any(|running| running.0.as_mut().unwrap().try_wait().unwrap().is_some())
    });
    let codes: Vec<_> = contenders
        .iter_mut()
        .map(|running| {
            running
                .0
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .map(|status| status.code())
        })
        .collect();
    assert_eq!(
        codes.iter().filter(|code| **code == Some(Some(1))).count(),
        1
    );
    assert_eq!(codes.iter().filter(|code| code.is_none()).count(), 1);
    sandbox.wait_for_waiters(1);
    holder.release();
    assert!(holder.running.wait().success());
    let mut codes: Vec<_> = contenders
        .iter_mut()
        .map(|running| running.wait().code())
        .collect();
    codes.sort();
    assert_eq!(codes, [Some(0), Some(1)]);
}

#[test]
fn heavy_grants_are_audited_replaced_expired_and_revoked() {
    let sandbox = Sandbox::new("[heavy]\nlocal_slots = 2\nbuild_host = 'build-alias'\n");
    sandbox.add_project("multiverse", "hub");
    let mut holder = sandbox.hold("holder");
    let mut waiter = sandbox.spawn(&[
        "heavy", "run", "--wait", "30s", "--label", "waiter", "--", "true",
    ]);
    sandbox.wait_for_waiters(1);
    code(
        &sandbox.cli(&["heavy", "run", "--no-wait", "--", "true"]),
        1,
    );
    code(
        &sandbox.cli(&["heavy", "grant", "sandbox", "--slots", "1", "--for", "1h"]),
        0,
    );
    assert!(waiter.wait().success());
    let grant_path = sandbox.path("state/heavy/grants/sandbox.json");
    let grant: Value = serde_json::from_slice(&fs::read(&grant_path).unwrap()).unwrap();
    assert_eq!(grant["local_slots"], 1);
    assert_eq!(grant["remote_slots"], 1);
    let status = sandbox.status();
    let project = status["pools"][0]["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == "sandbox")
        .unwrap();
    assert_eq!(project["held_cap"], 2);
    assert_eq!(project["waiting_cap"], 2);
    assert_eq!(project["grant"]["expires_at"], grant["expires_at"]);
    let text = sandbox.status_text();
    assert!(
        text.contains("grant local +1, remote +1; expires"),
        "{text}"
    );
    let log = sandbox.path("hub/.multiverse/mail/routing.log");
    let audit = fs::read_to_string(&log).unwrap();
    assert_eq!(audit.lines().count(), 1);
    assert!(audit.contains("event=heavy-grant"), "{audit}");
    assert!(audit.contains("project=sandbox"), "{audit}");
    code(
        &sandbox.cli(&[
            "heavy", "grant", "sandbox", "--slots", "2", "--pool", "remote", "--for", "24h",
        ]),
        0,
    );
    let mut grant: Value = serde_json::from_slice(&fs::read(&grant_path).unwrap()).unwrap();
    assert_eq!(grant["local_slots"], 0);
    assert_eq!(grant["remote_slots"], 2);
    grant["expires_at"] = Value::String("2000-01-01T00:00:00Z".into());
    fs::write(&grant_path, serde_json::to_vec(&grant).unwrap()).unwrap();
    let status = sandbox.status();
    let project = status["pools"][0]["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == "sandbox")
        .unwrap();
    assert!(project["grant"].is_null());
    assert_eq!(project["held_cap"], 1);
    assert!(!grant_path.exists());
    for revoke in [vec!["--revoke"], vec!["--slots", "0"]] {
        code(
            &sandbox.cli(&["heavy", "grant", "sandbox", "--slots", "1", "--for", "1h"]),
            0,
        );
        let mut args = vec!["heavy", "grant", "sandbox"];
        args.extend(revoke);
        code(&sandbox.cli(&args), 0);
        assert!(!grant_path.exists());
    }
    let audit = fs::read_to_string(&log).unwrap();
    assert_eq!(audit.lines().count(), 6);
    assert_eq!(
        audit
            .lines()
            .filter(|line| line.contains("action=revoke"))
            .count(),
        2
    );
    holder.release();
    assert!(holder.running.wait().success());
}

#[test]
fn heavy_grant_audit_failure_warns_without_undoing_the_grant() {
    let sandbox = Sandbox::new("");
    let output = sandbox.cli(&["heavy", "grant", "sandbox", "--slots", "1", "--for", "1h"]);
    code(&output, 0);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("warning:") && error.contains("hub routing log"),
        "{error}"
    );
    assert!(sandbox.path("state/heavy/grants/sandbox.json").exists());
}

#[test]
fn heavy_grant_and_cap_validation_preserve_usage_and_config_exit_codes() {
    let sandbox = Sandbox::new("");
    for args in [
        vec!["heavy", "grant", "sandbox", "--slots", "1"],
        vec!["heavy", "grant", "sandbox", "--slots", "1", "--for", "25h"],
        vec!["heavy", "grant", "sandbox", "--slots", "1", "--for", "0s"],
        vec!["heavy", "grant", "sandbox", "--slots", "9", "--for", "1h"],
        vec!["heavy", "grant", "sandbox", "--slots", "-1", "--for", "1h"],
        vec!["heavy", "grant", "sandbox", "--revoke", "--slots", "1"],
        vec!["heavy", "grant", "sandbox", "--for", "1h"],
    ] {
        code(&sandbox.cli(&args), 2);
        assert!(!sandbox.path("state").exists());
    }
    code(
        &sandbox.cli(&["heavy", "grant", "sandbox", "--slots", "8", "--for", "1h"]),
        0,
    );
    for key in ["per_project_held", "per_project_waiting"] {
        for value in ["9", "-1", "true"] {
            let config = Sandbox::new(&format!("[heavy]\n{key} = {value}\n"));
            code(&config.cli(&["heavy", "run", "--", "true"]), 3);
            assert!(!config.path("state").exists());
        }
    }
}

#[test]
fn unconfigured_working_directory_bypasses_zero_project_caps() {
    let sandbox = Sandbox::new("[heavy]\nper_project_held = 0\nper_project_waiting = 0\n");
    code(&sandbox.cli(&["heavy", "run", "--", "true"]), 1);
    let output = sandbox
        .command(&["heavy", "run", "--", "true"])
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    code(&output, 0);
}

#[test]
fn local_min_free_holds_without_a_slot_and_times_out_naming_the_floor() {
    let sandbox = Sandbox::new("[heavy]\nlocal_min_free = '1000T'\n");
    let mut waiter = sandbox.spawn(&[
        "heavy",
        "run",
        "--wait",
        "2s",
        "--label",
        "disk-wait",
        "--",
        "touch",
        "must-not-exist",
    ]);
    let mut snapshot = Value::Null;
    until(|| {
        snapshot = sandbox.status();
        local(&snapshot)["waiting"].as_array().unwrap().len() == 1
    });
    assert_eq!(local(&snapshot)["held"], 0);
    assert_eq!(local(&snapshot)["waiting"][0]["label"], "disk-wait");
    assert_eq!(local(&snapshot)["waiting"][0]["position"], 1);
    assert_eq!(local(&snapshot)["local_min_free"], 1000u64 << 40);
    assert!(local(&snapshot)["local_free"].as_u64().is_some());
    let path = local(&snapshot)["local_free_path"].as_str().unwrap();
    assert!(!path.is_empty(), "{path}");
    let text = sandbox.status_text();
    assert!(text.contains("local_min_free 1000T"), "{text}");
    assert!(text.contains("free on"), "{text}");
    let status = waiter.wait();
    assert_eq!(status.code(), Some(1));
    let stderr = fs::read_to_string(&waiter.1).unwrap();
    assert!(
        stderr.contains("timed out")
            && stderr.contains("local free space")
            && stderr.contains("floor 1000T")
            && stderr.contains("position 1"),
        "{stderr}"
    );
    assert!(!sandbox.path("project/must-not-exist").exists());
    assert_eq!(local(&sandbox.status())["held"], 0);
}

#[test]
fn local_min_free_does_not_affect_remote_runs() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nlocal_min_free = '1000T'\n");
    code(
        &sandbox.cli(&[
            "heavy",
            "run",
            "--pool",
            "remote",
            "--",
            "touch",
            "remote-ok",
        ]),
        0,
    );
    assert!(sandbox.path("project/remote-ok").exists());
    let snapshot = sandbox.status();
    let pools = snapshot["pools"].as_array().unwrap();
    let local_pool = pools.iter().find(|pool| pool["pool"] == "local").unwrap();
    let remote_pool = pools.iter().find(|pool| pool["pool"] == "remote").unwrap();
    assert_eq!(local_pool["local_min_free"], 1000u64 << 40);
    assert!(remote_pool.get("local_min_free").is_none());
}

#[test]
fn malformed_local_min_free_is_a_config_error() {
    for value in ["'nope'", "20", "true", "'0G'", "''"] {
        let sandbox = Sandbox::new(&format!("[heavy]\nlocal_min_free = {value}\n"));
        let output = sandbox.cli(&["heavy", "run", "--", "true"]);
        code(&output, 3);
        assert!(!sandbox.path("state").exists());
    }
}

#[test]
fn remote_max_runtime_kills_the_group_releases_the_slot_and_names_the_bound() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_runtime = '1s'\n");
    let mut holder = sandbox.spawn(&[
        "heavy", "run", "--pool", "remote", "--label", "slow", "--", "sleep", "30",
    ]);
    until(|| remote_pool(&sandbox.status())["held"].as_u64() == Some(1));
    let mut waiter = sandbox.spawn(&[
        "heavy", "run", "--pool", "remote", "--label", "next", "--", "touch", "admitted",
    ]);
    until(|| {
        remote_pool(&sandbox.status())["waiting"]
            .as_array()
            .unwrap()
            .len()
            == 1
    });
    let holder_status = holder.wait();
    assert_eq!(holder_status.code(), Some(1));
    let stderr = fs::read_to_string(&holder.1).unwrap();
    assert!(
        stderr.contains("remote run exceeded remote_max_runtime 1s after") && stderr.contains("s"),
        "{stderr}"
    );
    assert_eq!(waiter.wait().code(), Some(0));
    assert!(sandbox.path("project/admitted").exists());
    assert_eq!(remote_pool(&sandbox.status())["held"], 0);
}

#[test]
fn remote_max_runtime_is_ignored_for_local_runs() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_runtime = '1s'\n");
    let started = Instant::now();
    code(
        &sandbox.cli(&["heavy", "run", "--pool", "local", "--", "sleep", "2"]),
        0,
    );
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "local run was cut short by remote_max_runtime"
    );
}

fn has_remote_runtime_observation(pool: &Value) -> bool {
    let holder = &pool["holders"][0];
    pool["held"].as_u64() == Some(1)
        && holder["remote_max_runtime_s"].as_u64().is_some()
        && holder["over_bound"].as_bool().is_some()
        && holder["age_s"].as_u64().is_some()
}

#[test]
fn remote_runtime_observation_requires_holder_metadata() {
    let reserved = serde_json::json!({"held": 1, "orphaned": true, "holders": []});
    assert!(!has_remote_runtime_observation(&reserved));
    let complete = serde_json::json!({
        "held": 1,
        "holders": [{"remote_max_runtime_s": 1, "over_bound": false, "age_s": 0}]
    });
    assert!(has_remote_runtime_observation(&complete));
    for field in ["remote_max_runtime_s", "over_bound", "age_s"] {
        let mut incomplete = complete.clone();
        incomplete["holders"][0]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(!has_remote_runtime_observation(&incomplete), "{field}");
    }
}

#[test]
fn heavy_status_shows_remote_holder_age_against_the_bound() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_runtime = '1s'\n");
    let mut holder = sandbox.spawn(&[
        "heavy",
        "run",
        "--pool",
        "remote",
        "--label",
        "slow",
        "--",
        "sh",
        "-c",
        "trap '' TERM; sleep 30",
    ]);
    // Retain each observation: the runtime limit can reap the holder before
    // another status subprocess gets to read it. A locked slot can precede
    // holder publication, so retain only observations with runtime metadata.
    let mut under = Value::Null;
    let mut over = Value::Null;
    let mut over_text = String::new();
    until(|| {
        let snapshot = sandbox.status();
        let pool = remote_pool(&snapshot);
        if has_remote_runtime_observation(pool) {
            if under.is_null() {
                under = snapshot.clone();
            }
            if pool["holders"][0]["over_bound"].as_bool() == Some(true) {
                over = snapshot;
            }
        }
        let text = sandbox.status_text();
        if text.contains("over bound") {
            over_text = text;
        }
        !under.is_null() && !over.is_null() && !over_text.is_empty()
    });
    let holder_json = &remote_pool(&under)["holders"][0];
    assert_eq!(holder_json["remote_max_runtime_s"], 1);
    assert!(holder_json["over_bound"].as_bool().is_some());
    assert!(holder_json["age_s"].as_u64().is_some());
    let holder_json = &remote_pool(&over)["holders"][0];
    assert_eq!(holder_json["remote_max_runtime_s"], 1);
    assert_eq!(holder_json["over_bound"], true);
    assert!(holder_json["age_s"].as_u64().unwrap() >= 1);
    assert!(over_text.contains("/ 1s"), "{over_text}");
    assert!(over_text.contains("over bound"), "{over_text}");
    let holder_status = holder.wait();
    assert_eq!(holder_status.code(), Some(1));
}

#[test]
fn remote_probe_refuses_a_closed_port_without_taking_a_slot() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_probe = true\n");
    let stub = stub_ssh_g(&sandbox, "127.0.0.1", port);
    let started = Instant::now();
    let output = sandbox
        .command(&[
            "heavy",
            "run",
            "--pool",
            "remote",
            "--",
            "touch",
            "must-not-exist",
        ])
        .env("PATH", path_with_stub(&stub))
        .output()
        .unwrap();
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "build_host fixture-host unreachable (127.0.0.1:{port}:"
        )),
        "{stderr}"
    );
    assert!(!sandbox.path("project/must-not-exist").exists());
    assert!(!sandbox.path("state").exists());
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "probe did not refuse fast: {:?}",
        started.elapsed()
    );
}

#[test]
fn remote_probe_admits_a_listening_local_port() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_probe = true\n");
    let stub = stub_ssh_g(&sandbox, "127.0.0.1", port);
    let output = sandbox
        .command(&[
            "heavy",
            "run",
            "--pool",
            "remote",
            "--",
            "touch",
            "probed-ok",
        ])
        .env("PATH", path_with_stub(&stub))
        .output()
        .unwrap();
    code(&output, 0);
    assert!(sandbox.path("project/probed-ok").exists());
    drop(listener);
}

/// Without the load check the head takes the slot at once on an overloaded
/// build host, its own preflight refuses, and it queues again from the back.
#[test]
fn a_loaded_build_host_keeps_the_remote_queue_in_order_until_the_load_drops() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_load = 48\n");
    let path = path_with_stub(&stub_ssh_load(&sandbox));
    set_load(&sandbox, "60.12 53.90 40.01 3/912 4242\n");
    let ran = sandbox.path("project/ran");
    let start = |label: &str| {
        let args = [
            "heavy",
            "run",
            "--pool",
            "remote",
            "--wait",
            "2m",
            "--label",
            label,
            "--",
            "sh",
            "-c",
            "printf '%s ' \"$1\" >> ran",
            "sh",
            label,
        ];
        sandbox.spawn_command(sandbox.command(&args).env("PATH", &path))
    };
    let waiting = |count: usize| {
        until(|| {
            assert!(!ran.exists(), "a run started over the load limit");
            let snapshot = sandbox.status();
            let pool = remote_pool(&snapshot);
            pool["held"] == 0 && pool["waiting"].as_array().unwrap().len() == count
        });
    };
    let mut head = start("head");
    waiting(1);
    let mut behind = start("behind");
    waiting(2);
    until(|| {
        assert!(!ran.exists(), "a run started over the load limit");
        fs::read_to_string(&head.1)
            .unwrap()
            .contains("waiting for build host load (5-minute load 53.90, limit 48; position 1)")
    });
    let snapshot = sandbox.status();
    let pool = remote_pool(&snapshot);
    assert_eq!(pool["held"], 0);
    assert_eq!(pool["waiting"][0]["label"], "head");
    assert_eq!(pool["waiting"][1]["label"], "behind");

    set_load(&sandbox, "9.00 12.00 30.00 1/900 4300\n");
    assert_eq!(head.wait().code(), Some(0));
    assert_eq!(behind.wait().code(), Some(0));
    assert_eq!(fs::read_to_string(&ran).unwrap(), "head behind ");
    assert_eq!(remote_pool(&sandbox.status())["held"], 0);
}

#[test]
fn an_over_limit_or_unreadable_load_refuses_no_wait_without_taking_a_slot() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_load = 48\n");
    let path = path_with_stub(&stub_ssh_load(&sandbox));
    let run = |pool: &str, wait: &[&str]| {
        let mut args = vec!["heavy", "run", "--pool", pool];
        args.extend_from_slice(wait);
        args.extend_from_slice(&["--", "touch", pool]);
        sandbox.command(&args).env("PATH", &path).output().unwrap()
    };
    let refused = |wait: &[&str], reason: &str| {
        let output = run("remote", wait);
        code(&output, 1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(reason), "{stderr}");
        assert!(!sandbox.path("project/remote").exists());
        assert_eq!(remote_pool(&sandbox.status())["held"], 0);
    };
    // A local run never reads the build host's load.
    code(&run("local", &["--no-wait"]), 0);
    assert!(!sandbox.path("ssh-calls").exists());

    // --no-wait's remaining budget is already zero, so the probe is not started.
    refused(
        &["--no-wait"],
        "build host load (load unread: ssh timed out after 0s, limit 48; position 1)",
    );
    assert!(!sandbox.path("ssh-calls").exists());
    set_load(&sandbox, "60.12 48.01 40.01 3/912 4242\n");
    refused(
        &["--wait", "1s"],
        "build host load (5-minute load 48.01, limit 48; position 1)",
    );
    set_load(&sandbox, "60.12 48.00 40.01 3/912 4242\n");
    code(&run("remote", &["--wait", "1s"]), 0);
    assert!(sandbox.path("project/remote").exists());
    let calls = fs::read_to_string(sandbox.path("ssh-calls")).unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");
    assert!(
        calls
            .lines()
            .all(|call| call.contains("BatchMode=yes") && call.contains(" fixture-host ")),
        "{calls}"
    );
}

#[test]
fn a_stalled_load_probe_does_not_overrun_the_wait_deadline() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_load = 48\n");
    let path = path_with_stub(&stub_ssh_hang(&sandbox));
    let started = Instant::now();
    let output = sandbox
        .command(&[
            "heavy",
            "run",
            "--pool",
            "remote",
            "--wait",
            "1s",
            "--",
            "touch",
            "must-not-exist",
        ])
        .env("PATH", path)
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timed out after 1s waiting for build host load")
            && stderr.contains("ssh timed out"),
        "{stderr}"
    );
    assert!(!sandbox.path("project/must-not-exist").exists());
    assert_eq!(remote_pool(&sandbox.status())["held"], 0);
    assert!(
        elapsed < Duration::from_secs(3),
        "stalled probe overran --wait 1s: {elapsed:?}"
    );
}

#[test]
fn a_stalled_load_probe_does_not_delay_no_wait() {
    let sandbox = Sandbox::new("[heavy]\nbuild_host = 'fixture-host'\nremote_max_load = 48\n");
    let path = path_with_stub(&stub_ssh_hang(&sandbox));
    let started = Instant::now();
    let output = sandbox
        .command(&[
            "heavy",
            "run",
            "--pool",
            "remote",
            "--no-wait",
            "--",
            "touch",
            "must-not-exist",
        ])
        .env("PATH", path)
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    code(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timed out after 0s (--no-wait) waiting for build host load")
            && stderr.contains("ssh timed out after 0s"),
        "{stderr}"
    );
    assert!(!sandbox.path("project/must-not-exist").exists());
    assert_eq!(remote_pool(&sandbox.status())["held"], 0);
    assert!(
        elapsed < Duration::from_secs(1),
        "stalled probe delayed --no-wait: {elapsed:?}"
    );
}

#[test]
fn an_unset_or_off_load_limit_never_contacts_the_build_host() {
    for setting in ["", "remote_max_load = 'off'\n"] {
        let sandbox = Sandbox::new(&format!("[heavy]\nbuild_host = 'fixture-host'\n{setting}"));
        let path = path_with_stub(&stub_ssh_load(&sandbox));
        let output = sandbox
            .command(&["heavy", "run", "--pool", "remote", "--", "touch", "ok"])
            .env("PATH", &path)
            .output()
            .unwrap();
        code(&output, 0);
        assert!(sandbox.path("project/ok").exists());
        assert!(!sandbox.path("ssh-calls").exists());
    }
}

#[test]
fn malformed_remote_runtime_and_probe_are_config_errors() {
    for setting in [
        "remote_max_runtime = 'nope'",
        "remote_max_runtime = 60",
        "remote_max_runtime = true",
        "remote_max_runtime = '0s'",
        "remote_probe = 'true'",
        "remote_probe = 1",
        "remote_max_load = 0",
        "remote_max_load = '48'",
    ] {
        let sandbox = Sandbox::new(&format!(
            "[heavy]\nbuild_host = 'fixture-host'\n{setting}\n"
        ));
        let output = sandbox.cli(&["heavy", "run", "--pool", "remote", "--", "true"]);
        code(&output, 3);
        assert!(!sandbox.path("state").exists());
    }
}
