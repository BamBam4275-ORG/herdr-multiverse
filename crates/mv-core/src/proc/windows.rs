//! Windows process operations refuse until child identity and group lifetime are ported.
//! Command builders and bounds only configure values and remain usable.
//! Infallible Unix operations return errors here instead of guessing an identity or skipping a signal.

use std::ffi::OsStr;
use std::io;
use std::process::{Child, Command, ExitStatus, Output};
use std::time::Duration;

/// A Windows process id. It does not certify ownership of a child or group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pid(u32);

impl Pid {
    /// Construct a positive process id without making a process query.
    pub fn from_raw(pid: u32) -> Option<Self> {
        (pid != 0).then_some(Self(pid))
    }
    /// The numeric id, without making a process query.
    pub fn as_raw_pid(self) -> u32 {
        self.0
    }
}

/// Requested Unix-style group action. Neither action is implemented on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

impl Signal {
    /// Request graceful termination.
    pub const TERM: Self = Self::Term;
    /// Request forced termination.
    pub const KILL: Self = Self::Kill;
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "process operations are not supported on Windows yet",
    )
}

/// Refuse rather than fabricate a Unix uid.
pub fn current_uid() -> io::Result<u32> {
    Err(unsupported())
}

/// Why [`kill_own_group`] refused to send a signal.
#[derive(Debug, thiserror::Error)]
pub enum KillOwnGroupError {
    /// pid 0 is the caller's process group; pid 1 is init, and
    /// `kill(-1, …)` is "every process we can signal".
    #[error("pid {0} is not a killable own-group leader (must be > 1)")]
    ForbiddenPid(u32),
    /// A pid that does not fit in `i32` cannot be a Unix pgid we pass to
    /// `kill(-pid, …)`.
    #[error("pid {0} does not fit in a signed process id")]
    PidOverflow(u32),
    /// `try_wait` already reaped this `Child`, so the numeric pid may now
    /// belong to someone else.
    #[error("child pid {0} has already been reaped; refusing to signal a possibly reused pid")]
    AlreadyReaped(u32),
    /// The child is not the leader of its own process group, so a group
    /// kill would hit whatever group it was born into — often ours.
    #[error(
        "child pid {pid} is not its own process-group leader (pgid {pgid:?}); refusing group kill"
    )]
    NotGroupLeader { pid: u32, pgid: Option<i32> },
    /// `getpgid` or the group kill itself failed after the pid checks
    /// passed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Refuse without querying, signalling or reaping the child.
pub fn kill_own_group(_child: &mut Child) -> Result<(), KillOwnGroupError> {
    Err(unsupported().into())
}
/// Refuse without looking up or signalling the numeric process id.
pub fn kill_own_group_pid(_pid: u32) -> Result<(), KillOwnGroupError> {
    Err(unsupported().into())
}
/// Refuse rather than certify a numeric id as an owned group leader.
pub fn own_group_leader_pid(_pid: u32) -> Result<Pid, KillOwnGroupError> {
    Err(unsupported().into())
}
/// Refuse without reaping or otherwise querying the child.
pub fn has_exited(_child: &Child) -> io::Result<bool> {
    Err(unsupported())
}
/// Refuse without reaping or otherwise querying the child.
pub fn exit_success(_child: &Child) -> io::Result<Option<bool>> {
    Err(unsupported())
}
/// Refuse without signalling the child. Unlike Unix, refusal is fallible.
pub fn signal_unreaped_group(_child: &Child, _signal: Signal) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse without signalling the child. Unlike Unix, refusal is fallible.
pub fn kill_unreaped_group(_child: &mut Child) -> io::Result<()> {
    Err(unsupported())
}

/// How much of one output stream [`GroupChild::finish`] keeps. The stream is
/// always read to its end, so a chatty child never blocks on a full pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// Every byte.
    All,
    /// The oldest bytes up to this many; more sets
    /// [`BoundedOutput::truncated`].
    First(usize),
    /// The newest bytes up to this many. Dropping older ones is what the
    /// caller asked for, so it is not reported as truncation.
    Last(usize),
}

/// The bounds on one [`GroupChild::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Deadline for the child to exit and its output to end; `None` waits
    /// for both as long as they take.
    pub timeout: Option<Duration>,
    /// At the deadline, how long the group has to act on `SIGTERM` before
    /// `SIGKILL`. Zero kills at once.
    pub term_grace: Duration,
    pub stdout: Capture,
    pub stderr: Capture,
}

impl Limits {
    /// Keep all output and kill the group outright after `timeout`.
    pub fn within(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
            term_grace: Duration::ZERO,
            stdout: Capture::All,
            stderr: Capture::All,
        }
    }

    /// The bounds of a `git` call: all output, `timeout`, and a chance to
    /// remove its lock files before it is killed.
    pub fn git(timeout: Duration) -> Self {
        Self {
            term_grace: GIT_TERM_GRACE,
            ..Self::within(timeout)
        }
    }
}

/// What [`GroupChild::finish`] collected.
#[derive(Debug)]
pub struct BoundedOutput {
    /// The direct child, already reaped.
    pub pid: u32,
    /// The child's own exit status, or `None` when the deadline passed
    /// first and its group was killed. A child that exited in time keeps
    /// its status even if a descendant then held a pipe to the deadline.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Whether a [`Capture::First`] stream had more bytes than its limit.
    pub truncated: bool,
}

impl BoundedOutput {
    /// The output of a child that exited in time, or `None` for one that
    /// had to be killed.
    pub fn finished(self) -> Option<Output> {
        self.status.map(|status| Output {
            status,
            stdout: self.stdout,
            stderr: self.stderr,
        })
    }
}

/// A process group cannot be created on Windows yet.
#[derive(Debug)]
pub struct GroupChild {
    _private: (),
}

impl GroupChild {
    /// Refuse before spawning the command.
    pub fn spawn(_command: &mut Command) -> io::Result<Self> {
        Err(unsupported())
    }
    /// Refuse without calling the caller's spawn callback.
    pub fn spawn_with<E: From<io::Error>>(
        _command: &mut Command,
        _spawn: impl FnOnce(&mut Command) -> Result<Child, E>,
    ) -> Result<Self, E> {
        Err(unsupported().into())
    }
    /// Refuse without sending input, waiting or signalling.
    pub fn finish(self, _input: Option<Vec<u8>>, _limits: Limits) -> io::Result<BoundedOutput> {
        Err(unsupported())
    }
}

/// Refuse before configuring stdio or spawning a subprocess.
pub fn run_bounded(
    _command: &mut Command,
    _input: Option<Vec<u8>>,
    _limits: Limits,
) -> io::Result<BoundedOutput> {
    Err(unsupported())
}

/// Deadline for one ordinary `git` call. Far above what any of them needs,
/// so it only ever ends one that is stuck.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Deadline for the `git` calls whose honest cost grows with the project: a
/// merge or a worktree checkout, with the hooks they run, `cherry`'s
/// patch-ids over a long history, and `diff`, `status` and `ls-files`, which
/// can walk or read a whole tree through its filters.
pub const LONG_GIT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The deadline for `git <args>`, where `args` starts at the subcommand.
pub fn git_timeout(args: &[&str]) -> Duration {
    match args.first() {
        Some(&("merge" | "worktree" | "cherry" | "diff" | "status" | "ls-files")) => {
            LONG_GIT_TIMEOUT
        }
        _ => GIT_TIMEOUT,
    }
}

/// What a `git` past its deadline gets between `SIGTERM` and `SIGKILL`: it
/// removes its own `*.lock` files on the first and cannot on the second.
pub const GIT_TERM_GRACE: Duration = Duration::from_secs(5);

/// The variables through which an enclosing `git` (a hook, an alias, a
/// `rebase --exec`) tells its children which repository, index and object
/// store to use: `git rev-parse --local-env-vars`, without the `GIT_CONFIG*`
/// ones, which carry the operator's settings rather than a location.
const GIT_LOCATION_VARS: [&str; 12] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_NO_REPLACE_OBJECTS",
];

/// A `git` command that finds its repository from its own directory or `-C`
/// alone, never from the environment this process was started in.
pub fn git_command() -> Command {
    git_command_at("git")
}

/// [`git_command`] for an explicit `git` program.
pub fn git_command_at(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    clear_git_location(&mut command);
    command
}

/// Stop `command`, or any `git` it runs, from inheriting another
/// repository's location from this process's environment.
pub fn clear_git_location(command: &mut Command) {
    for name in GIT_LOCATION_VARS {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    struct TestChild(Child);

    impl Drop for TestChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn refused<T>(result: io::Result<T>) {
        let error = match result {
            Ok(_) => panic!("unported process operation succeeded"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("not supported on Windows yet"));
    }

    #[test]
    #[ignore = "child fixture, invoked only by the refusal test"]
    fn refusal_child() {
        if std::env::var_os("MV_CORE_WINDOWS_REFUSAL_CHILD").is_none() {
            return;
        }
        println!("MV_CORE_REFUSAL_READY");
        io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn child_entry_points_refuse_without_signalling_or_reaping() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        std::fs::write(&marker, b"unchanged").unwrap();
        // Spawn the fixture directly through std, never through an unported primitive.
        let mut child = TestChild(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "proc::windows::tests::refusal_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("MV_CORE_WINDOWS_REFUSAL_CHILD", "1")
                .current_dir(dir.path())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut output = BufReader::new(child.0.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(
                output.read_line(&mut line).unwrap(),
                0,
                "child never became ready"
            );
            if line.contains("MV_CORE_REFUSAL_READY") {
                break;
            }
        }
        assert!(child.0.try_wait().unwrap().is_none());
        refused(has_exited(&child.0));
        refused(exit_success(&child.0));
        refused(signal_unreaped_group(&child.0, Signal::TERM));
        refused(signal_unreaped_group(&child.0, Signal::KILL));
        refused(kill_unreaped_group(&mut child.0));
        match kill_own_group(&mut child.0) {
            Err(KillOwnGroupError::Io(error)) => refused::<()>(Err(error)),
            _ => panic!("expected an unsupported error"),
        }
        // No real GroupChild can exist yet, so exercise finish from inside its module.
        refused(GroupChild { _private: () }.finish(None, Limits::within(Duration::ZERO)));
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "refusal changed the child"
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"unchanged");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let output = BoundedOutput {
            pid: child.0.id(),
            status: None,
            stdout: vec![],
            stderr: vec![],
            truncated: false,
        };
        assert!(output.finished().is_none());
    }
}
