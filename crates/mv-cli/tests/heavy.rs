//! Process-level heavy admission checks. Every command has isolated HOME,
//! config, runtime state and a refusing fake Herdr; no live fleet is reachable.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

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

    fn spawn(&self, args: &[&str]) -> Running {
        Running(Some(
            self.command(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        ))
    }

    fn hold(&self, name: &str) -> Gate {
        self.hold_pool("local", name)
    }

    fn hold_pool(&self, pool: &str, name: &str) -> Gate {
        let started = self.path(&format!("{name}-started"));
        let release = self.path(&format!("{name}-release"));
        let gate = Gate { release, running: self.spawn(&["heavy", "run", "--pool", pool, "--label", name, "--", "sh", "-c",
            "printf '%s' $$ > \"$1\"; n=0; while [ ! -f \"$2\" ]; do n=$((n+1)); [ \"$n\" -lt 1000 ] || exit 98; sleep 0.02; done",
            "gate", started.to_str().unwrap(), self.path(&format!("{name}-release")).to_str().unwrap()]) };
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

struct Running(Option<Child>);
impl Running {
    fn pid(&self) -> rustix::process::Pid {
        let raw = i32::try_from(self.0.as_ref().unwrap().id()).unwrap();
        rustix::process::Pid::from_raw(raw).unwrap()
    }
    fn wait(&mut self) -> std::process::ExitStatus {
        self.0.take().unwrap().wait().unwrap()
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
            let _ = child.wait();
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
    let sandbox = Sandbox::new("");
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
    let mut first = sandbox.spawn(&["heavy", "run", "--wait", "10s", "--", "sh", "-c", script]);
    let mut second = sandbox.spawn(&["heavy", "run", "--wait", "10s", "--", "sh", "-c", script]);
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
    fs::write(&tool, "#!/bin/sh\nprintf '%s' $$ > \"$READY\"\nn=0; while [ ! -f \"$RELEASE\" ]; do n=$((n+1)); [ \"$n\" -lt 1000 ] || exit 98; sleep 0.02; done\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let mut gate = Gate {
        release: release.clone(),
        running: Running(Some(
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
                .env("RELEASE", &release)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )),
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
        "printf '%s' $$ > \"$1\"; exec sleep 30",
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
            "printf '%s' $$ > \"$1\"; exec sleep 30",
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
    let pid = sandbox.path("label-started");
    let mut running = sandbox.spawn(&[
        "heavy",
        "run",
        "--",
        "sh",
        "-c",
        "touch \"$1\"; exec sleep 2",
        "secret-argv",
        pid.to_str().unwrap(),
    ]);
    until(|| pid.exists());
    assert_eq!(local(&sandbox.status())["holders"][0]["label"], "sh");
    assert!(running.wait().success());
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

    let mut from_cwd = Running(Some(
        sandbox
            .command(&[
                "heavy", "run", "--wait", "10s", "--label", "from-cwd", "--", "true",
            ])
            .current_dir(&lane)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ));
    sandbox.wait_for_waiters(1);
    let status = sandbox.status();
    let waiting = &local(&status)["waiting"][0];
    assert_eq!(waiting["task"], "20260101-builder-aaaaaa");
    assert_eq!(waiting["role"], "builder");
    from_cwd.kill();
    sandbox.wait_for_waiters(0);

    let mut outside = sandbox.spawn(&[
        "heavy", "run", "--wait", "10s", "--label", "outside", "--", "true",
    ]);
    sandbox.wait_for_waiters(1);
    assert!(local(&sandbox.status())["waiting"][0]["task"].is_null());
    outside.kill();
    sandbox.wait_for_waiters(0);

    let mut over = Running(Some(
        sandbox
            .command(&[
                "heavy",
                "run",
                "--wait",
                "10s",
                "--task",
                "20260101-critic-bbbbbb",
                "--label",
                "override",
                "--",
                "true",
            ])
            .current_dir(&lane)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ));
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
    let sandbox = Sandbox::new("[heavy]\nlocal_slots = 2\n");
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
