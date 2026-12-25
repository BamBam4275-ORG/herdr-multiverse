//! Card `20261224-b-493def`: `lane_setup` leads its own process group, so a
//! signal sent to `multiverse dispatch` must be passed on to that group, and
//! dispatch must still die by the signal, as it does with no handler. Once
//! setup has ended the signal must have its default action again.

#[allow(dead_code)]
mod support;

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use mv_core::test_support::private_tempdir;
use rustix::io::Errno;
use rustix::process::{kill_process, test_kill_process_group, Pid, Signal};
use support::{assert_code, KillOnDrop, Sandbox, HANG_GUARD};

/// Records its process group once a grandchild that ignores SIGINT and
/// SIGTERM is running, then waits for it. The grandchild ends by itself after
/// about 60 s, which is longer than [`GROUP_GONE`].
const SETUP: &str = r#"dir=$1
trap 'echo INT > "$dir/signal"; exit 1' INT
trap 'echo TERM > "$dir/signal"; exit 1' TERM
(
    trap '' INT TERM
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
        let output = sandbox.root.join("dispatch.out");
        let file = File::create(&output).unwrap();
        let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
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
        self.child.wait_with_output().unwrap().status.signal()
    }
}

#[test]
fn a_signal_during_lane_setup_ends_its_whole_group_and_dispatch() {
    for (signal, name) in [(Signal::INT, "INT"), (Signal::TERM, "TERM")] {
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
    }
}

/// `signal-hook` leaves a signal ignored once its handlers are unregistered,
/// so a dispatch that only dropped its flags could no longer be interrupted.
/// The fake Herdr parks on the first call after setup, for at most 30 s.
#[test]
fn a_signal_after_lane_setup_still_ends_dispatch() {
    let sandbox = Sandbox::new();
    let dir = private_tempdir();
    let done = dir.path().join("setup-done");
    let parked = dir.path().join("parked");
    let release = dir.path().join("release");
    configure(&sandbox, &format!(": > '{}'", done.display()));
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| key.to_str() == Some("HERDR_BIN_PATH"))
        .and_then(|(_, value)| value)
        .map(PathBuf::from)
        .expect("the sandbox points HERDR_BIN_PATH at the repository fake");
    let herdr = dir.path().join("herdr");
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nif [ -e '{done}' ]; then\n  : > '{parked}'\n  i=0\n  \
             while [ ! -e '{release}' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done\n\
             fi\nexec '{real}' \"$@\"\n",
            done = done.display(),
            parked = parked.display(),
            release = release.display(),
            real = real.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&herdr, fs::Permissions::from_mode(0o700)).unwrap();

    let mut dispatch = Dispatch::spawn(&sandbox, Some(&herdr));
    dispatch.wait_for(&parked);
    let ended_by = dispatch.interrupt(Signal::INT);
    fs::write(&release, "").unwrap();

    assert_eq!(ended_by, Some(Signal::INT.as_raw()));
}
