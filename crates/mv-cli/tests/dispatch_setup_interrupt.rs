//! A signal sent to `multiverse dispatch` before its lane is recorded as
//! started must leave no pane behind: dispatch closes it, records the lane
//! `failed-to-start`, and still dies by the signal, as it does with no
//! handler. Once the lane is recorded as started the signal ends dispatch
//! alone.
//!
//! Card `20261224-b-493def`: `lane_setup` leads its own process group, so the
//! signal must be passed on to that group too.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mv_core::test_support::private_tempdir;
use rustix::io::Errno;
use rustix::process::{kill_process, test_kill_process_group, Pid, Signal};
use serde_json::Value;
use support::{assert_code, KillOnDrop, Sandbox, HANG_GUARD};

/// Records its process group once a grandchild that ignores every signal
/// sent here is running, then waits for it. The grandchild ends by itself after
/// about 60 s, which is longer than [`GROUP_GONE`].
const SETUP: &str = r#"dir=$1
trap 'echo HUP > "$dir/signal"; exit 1' HUP
trap 'echo INT > "$dir/signal"; exit 1' INT
trap 'echo TERM > "$dir/signal"; exit 1' TERM
(
    trap '' HUP INT TERM
    : > "$dir/grandchild"
    i=0
    while [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
) &
while [ ! -e "$dir/grandchild" ]; do sleep 0.1; done
echo $$ > "$dir/group.tmp"
mv "$dir/group.tmp" "$dir/group"
wait
"#;

/// How long the setup group may outlive dispatch.
const GROUP_GONE: Duration = Duration::from_secs(20);

/// Give the sandbox project `command` as its `lane_setup`, and keep task
/// state out of its Git status.
fn configure(sandbox: &Sandbox, command: &str) {
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path).unwrap().replace(
        "[projects.sandbox]\n",
        &format!("[projects.sandbox]\nlane_setup = \"{command}\"\n"),
    );
    fs::write(path, config).unwrap();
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
}

/// A writer dispatch in the background, with its output in a file so a
/// process it leaves behind cannot hold the test on a pipe.
struct Dispatch {
    child: KillOnDrop,
    pid: Pid,
    output: PathBuf,
}

impl Dispatch {
    fn spawn(sandbox: &Sandbox, herdr: Option<&Path>) -> Self {
        let command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
        Self::spawn_with(sandbox, command, herdr, &[])
    }

    fn spawn_with(
        sandbox: &Sandbox,
        mut command: Command,
        herdr: Option<&Path>,
        extra: &[&str],
    ) -> Self {
        let output = sandbox.root.join("dispatch.out");
        let file = File::create(&output).unwrap();
        if let Some(herdr) = herdr {
            command.env("HERDR_BIN_PATH", herdr);
        }
        let child = command
            .env("MV_FAKE_HERDR_COMMAND_KIND", "codex")
            .args([
                "dispatch",
                sandbox.project.to_str().unwrap(),
                "Update the fixture",
                "--role",
                "builder",
                "--scope",
                "README.md",
                "--yes",
                "--no-reconcile",
                "--timeout",
                "5",
            ])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file.try_clone().unwrap()))
            .stderr(Stdio::from(file))
            .spawn()
            .unwrap();
        Self {
            pid: Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap(),
            child: KillOnDrop::new(child),
            output,
        }
    }

    fn wait_for(&mut self, marker: &Path) {
        let guard = Instant::now() + HANG_GUARD;
        while !marker.exists() {
            assert!(
                !self.child.has_exited(),
                "dispatch exited before {}:\n{}",
                marker.display(),
                fs::read_to_string(&self.output).unwrap()
            );
            assert!(Instant::now() < guard, "no {}", marker.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Send `signal` to dispatch alone and return the signal that ended it.
    fn interrupt(mut self, signal: Signal) -> Option<i32> {
        assert!(!self.child.has_exited());
        kill_process(self.pid, signal).unwrap();
        self.ended_by()
    }

    /// Wait for dispatch and return the signal that ended it, if one did.
    fn ended_by(self) -> Option<i32> {
        self.child.wait_with_output().unwrap().status.signal()
    }
}

/// The signals dispatch cleans up after. One this test run itself ignores
/// (SIGHUP under `nohup`, SIGINT in a background job of a script) is left
/// out: dispatch inherits that, and then rightly ignores it too.
fn signals() -> Vec<(Signal, &'static str)> {
    let mut signals = vec![
        (Signal::HUP, "HUP"),
        (Signal::INT, "INT"),
        (Signal::TERM, "TERM"),
    ];
    signals.retain(|(_, name)| {
        !Command::new("/bin/sh")
            .args(["-c", &format!("kill -{name} $$")])
            .status()
            .unwrap()
            .success()
    });
    assert!(!signals.is_empty());
    signals
}

/// The repository fake Herdr the sandbox points `HERDR_BIN_PATH` at.
fn repository_fake_herdr(sandbox: &Sandbox) -> PathBuf {
    sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| key.to_str() == Some("HERDR_BIN_PATH"))
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .expect("the sandbox points HERDR_BIN_PATH at the repository fake")
}

/// The fake Herdr, running `then` (POSIX sh) once, after answering the first
/// call for which the sh condition `when` holds. `$PPID` is dispatch.
fn herdr_that(sandbox: &Sandbox, dir: &Path, when: &str, then: &str) -> PathBuf {
    let herdr = dir.join("herdr");
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nif {when} && mkdir '{once}' 2>/dev/null; then\n  \
             '{real}' \"$@\"\n  code=$?\n  {then}\n  exit $code\nfi\n\
             exec '{real}' \"$@\"\n",
            once = dir.join("once").display(),
            real = repository_fake_herdr(sandbox).display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&herdr, fs::Permissions::from_mode(0o700)).unwrap();
    herdr
}

/// The one lane's pane, from the routing log's `event=pane` line, and the log.
fn recorded_pane(sandbox: &Sandbox) -> (String, String) {
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    let pane = log
        .lines()
        .find(|line| line.contains("\tevent=pane\t"))
        .and_then(|line| {
            line.split('\t')
                .find_map(|field| field.strip_prefix("pane="))
        })
        .unwrap_or_else(|| panic!("no pane recorded: {log}"))
        .to_owned();
    (pane, log)
}

fn pane_is_open(sandbox: &Sandbox, pane: &str) -> bool {
    let state = fs::read(sandbox.root.join("fake-herdr.json")).unwrap();
    let state: Value = serde_json::from_slice(&state).unwrap();
    state["panes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|open| open["pane_id"] == pane)
}

fn assert_cleaned_up(sandbox: &Sandbox, context: &str) {
    let (pane, log) = recorded_pane(sandbox);
    assert!(!pane_is_open(sandbox, &pane), "{context}: {pane} is open");
    assert!(
        log.lines().any(|line| {
            line.contains("\tstate=failed-to-start\t")
                && line.contains(&format!("\tpane={pane}\t"))
                && line.ends_with("\treason=dispatch interrupted")
        }),
        "{context}: {log}"
    );
    assert!(!log.contains("\tevent=started\t"), "{context}: {log}");
}

/// Herdr sends the signal itself as it answers one call of each phase, so
/// where dispatch is when it arrives does not depend on timing.
#[test]
fn a_signal_in_any_phase_before_started_closes_the_pane_and_records_it() {
    let signals = signals();
    for (index, call) in ["pane split", "pane run", "pane read", "agent prompt"]
        .into_iter()
        .enumerate()
    {
        let (signal, name) = signals[index % signals.len()];
        let sandbox = Sandbox::new();
        let dir = private_tempdir();
        configure(&sandbox, ":");
        let herdr = herdr_that(
            &sandbox,
            dir.path(),
            &format!("[ \"$1 $2\" = '{call}' ]"),
            &format!("kill -{name} $PPID; sleep 0.2"),
        );
        let dispatch = Dispatch::spawn(&sandbox, Some(&herdr));
        assert_eq!(dispatch.ended_by(), Some(signal.as_raw()), "{name}, {call}");
        assert_cleaned_up(&sandbox, &format!("{name}, {call}"));
    }
}

/// The first Herdr call after the started record is `--wait`'s own.
#[test]
fn a_signal_after_the_lane_started_ends_dispatch_and_keeps_the_pane() {
    let sandbox = Sandbox::new();
    let dir = private_tempdir();
    configure(&sandbox, ":");
    let log = sandbox.project.join(".multiverse/routing.log");
    let herdr = herdr_that(
        &sandbox,
        dir.path(),
        &format!("grep -q event=started '{}' 2>/dev/null", log.display()),
        "kill -TERM $PPID; sleep 0.2",
    );
    let command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    let dispatch = Dispatch::spawn_with(&sandbox, command, Some(&herdr), &["--wait"]);
    assert_eq!(dispatch.ended_by(), Some(Signal::TERM.as_raw()));

    let (pane, log) = recorded_pane(&sandbox);
    assert!(pane_is_open(&sandbox, &pane), "{log}");
    assert!(!log.contains("failed-to-start"), "{log}");
}

/// `nohup multiverse dispatch` survives a closed terminal. Revert
/// `starts_ignored` and the handler replaces the ignored SIGHUP.
#[test]
fn a_dispatch_started_with_sighup_ignored_keeps_ignoring_it() {
    let sandbox = Sandbox::new();
    let dir = private_tempdir();
    configure(&sandbox, ":");
    let herdr = herdr_that(
        &sandbox,
        dir.path(),
        "[ \"$1 $2\" = 'pane split' ]",
        "kill -HUP $PPID; sleep 0.2",
    );
    let mut command = sandbox.command("/bin/sh");
    command.args([
        "-c",
        "trap '' HUP; exec \"$0\" \"$@\"",
        env!("CARGO_BIN_EXE_multiverse"),
    ]);
    let dispatch = Dispatch::spawn_with(&sandbox, command, Some(&herdr), &[]);
    let output = dispatch.output.clone();
    assert_eq!(dispatch.ended_by(), None);

    assert!(dir.path().join("once").exists(), "SIGHUP was never sent");
    let (pane, log) = recorded_pane(&sandbox);
    assert!(pane_is_open(&sandbox, &pane), "{log}");
    assert!(
        log.contains("\tevent=started\t"),
        "{log}\n{}",
        fs::read_to_string(output).unwrap()
    );
}

#[test]
fn a_signal_during_lane_setup_ends_its_whole_group_and_dispatch() {
    for (signal, name) in signals() {
        let sandbox = Sandbox::new();
        let dir = private_tempdir();
        let script = dir.path().join("setup.sh");
        fs::write(&script, SETUP).unwrap();
        configure(
            &sandbox,
            &format!("exec sh '{}' '{}'", script.display(), dir.path().display()),
        );

        let mut dispatch = Dispatch::spawn(&sandbox, None);
        let group_file = dir.path().join("group");
        dispatch.wait_for(&group_file);
        let group = fs::read_to_string(&group_file).unwrap();
        let group = Pid::from_raw(group.trim().parse().unwrap()).unwrap();
        assert!(test_kill_process_group(group).is_ok());

        assert_eq!(dispatch.interrupt(signal), Some(signal.as_raw()));

        let deadline = Instant::now() + GROUP_GONE;
        while test_kill_process_group(group) != Err(Errno::SRCH) {
            assert!(Instant::now() < deadline, "{name}: setup group still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
        let received = fs::read_to_string(dir.path().join("signal")).unwrap();
        assert_eq!(received.trim(), name);
        assert_cleaned_up(&sandbox, name);
    }
}

/// The first call after setup does not return for 30 s. Dispatch must not
/// wait for it: whoever sent the signal may follow it with a KILL.
#[test]
fn a_signal_during_a_slow_herdr_call_after_lane_setup_still_ends_dispatch() {
    for (signal, name) in signals() {
        let sandbox = Sandbox::new();
        let dir = private_tempdir();
        let done = dir.path().join("setup-done");
        let release = dir.path().join("release");
        configure(&sandbox, &format!(": > '{}'", done.display()));
        let herdr = herdr_that(
            &sandbox,
            dir.path(),
            &format!("[ -e '{}' ]", done.display()),
            &format!(
                "i=0; while [ ! -e '{}' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done",
                release.display()
            ),
        );

        let mut dispatch = Dispatch::spawn(&sandbox, Some(&herdr));
        dispatch.wait_for(&dir.path().join("once"));
        let ended_by = dispatch.interrupt(signal);
        fs::write(&release, "").unwrap();

        assert_eq!(ended_by, Some(signal.as_raw()), "{name}");
        assert_cleaned_up(&sandbox, &format!("{name}, slow call"));
    }
}
