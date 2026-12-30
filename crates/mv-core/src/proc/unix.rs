//! Process identity, safe signaling of process groups we created, and the
//! one bounded subprocess runner (and `git` command builder) every crate
//! shares.
//!
//! Operator rule: production and tests may signal only a process we started
//! and still track by pid, or the process group we created with
//! `process_group(0)` for that child (`pgid == child pid > 1`). Never by
//! user, name, or pattern. A pid is never formatted into a string for an
//! external `kill` binary.
//!
//! `std::process::Child::kill` signals only the direct child. Group kill
//! is not in std; this module uses rustix `kill(-pid, SIGKILL)` after the
//! checks below. rustix is already a workspace dependency, so there is no
//! `libc` crate, no `unsafe`, and no `/bin/kill` subprocess.
//!
//! [`GroupChild::finish`] signals the group even after its leader exited,
//! when only a leftover descendant still holds an output pipe. It notices
//! that exit without reaping ([`has_exited`]), so the leader's pid, and with
//! it the group id, cannot be reused until the group has been signalled.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{getpgid, kill_process_group, waitid, WaitId, WaitIdOptions};

pub use rustix::process::{Pid, Signal};

/// The real user id of the calling process.
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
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

/// Kill the process group of `child`, which we spawned with
/// `process_group(0)` and have not yet reaped, then wait so it cannot
/// linger as a zombie.
///
/// Returns [`KillOwnGroupError::AlreadyReaped`] without signaling when
/// `try_wait` shows the child is already gone. Returns
/// [`KillOwnGroupError::ForbiddenPid`] / [`KillOwnGroupError::NotGroupLeader`]
/// without signaling when the pid cannot be proven to be our own group
/// leader. On success the `Child` has been waited.
pub fn kill_own_group(child: &mut Child) -> Result<(), KillOwnGroupError> {
    if child.try_wait()?.is_some() {
        return Err(KillOwnGroupError::AlreadyReaped(child.id()));
    }
    let pid = child.id();
    kill_own_group_pid(pid)?;
    let _ = child.wait();
    Ok(())
}

/// The pid checks and group kill used by [`kill_own_group`], exposed so
/// tests can prove pid 0 and pid 1 are refused before any signal is sent.
pub fn kill_own_group_pid(pid: u32) -> Result<(), KillOwnGroupError> {
    let rustix_pid = own_group_leader_pid(pid)?;
    kill_process_group(rustix_pid, Signal::KILL).map_err(io_from_rustix)?;
    Ok(())
}

/// Validate that `pid` is a process-group leader we created (`pgid == pid`
/// and `pid > 1`) and still exists enough for `getpgid` to answer.
pub fn own_group_leader_pid(pid: u32) -> Result<Pid, KillOwnGroupError> {
    if pid <= 1 {
        return Err(KillOwnGroupError::ForbiddenPid(pid));
    }
    let pid_i32 = i32::try_from(pid).map_err(|_| KillOwnGroupError::PidOverflow(pid))?;
    if pid_i32 <= 1 {
        return Err(KillOwnGroupError::ForbiddenPid(pid));
    }
    let rustix_pid = Pid::from_raw(pid_i32).ok_or(KillOwnGroupError::ForbiddenPid(pid))?;
    if rustix_pid.is_init() {
        return Err(KillOwnGroupError::ForbiddenPid(pid));
    }
    let pgid = getpgid(Some(rustix_pid)).map_err(io_from_rustix)?;
    if pgid != rustix_pid {
        return Err(KillOwnGroupError::NotGroupLeader {
            pid,
            pgid: Some(pgid.as_raw_pid()),
        });
    }
    Ok(rustix_pid)
}

fn io_from_rustix(err: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(err.raw_os_error())
}

/// Whether `child` has exited, without reaping it: its pid stays reserved
/// until the caller waits, so its process group can still be signalled. An
/// error once `child` has been waited for.
pub fn has_exited(child: &Child) -> io::Result<bool> {
    Ok(exit_success(child)?.is_some())
}

/// [`has_exited`], with whether the exit was a zero one. `None` while
/// `child` is still running.
pub fn exit_success(child: &Child) -> io::Result<Option<bool>> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(WaitId::Pid(signalable_pid(child.id())?), options) {
        Ok(status) => Ok(status.map(|status| status.exit_status() == Some(0))),
        Err(rustix::io::Errno::INTR) => Ok(None),
        Err(error) => Err(io_from_rustix(error)),
    }
}

/// Signal the process group of `child`, spawned with `process_group(0)` and
/// not yet waited for. Unlike [`kill_own_group`] this also reaches what an
/// already exited leader left running: unreaped, its pid still names the
/// group we created, even where `getpgid` no longer answers for it (macOS).
pub fn signal_unreaped_group(child: &Child, signal: Signal) {
    // An error here means it was reaped, and its pid may be someone else's.
    if has_exited(child).is_ok() {
        if let Ok(pid) = signalable_pid(child.id()) {
            let _ = kill_process_group(pid, signal);
        }
    }
}

/// [`signal_unreaped_group`] with `SIGKILL`, and the child itself should its
/// group not be its own. The caller still has to wait for it.
pub fn kill_unreaped_group(child: &mut Child) {
    signal_unreaped_group(child, Signal::KILL);
    let _ = child.kill();
}

fn signalable_pid(pid: u32) -> io::Result<Pid> {
    i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 1)
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other(format!("pid {pid} is not a child process")))
}

/// Longest pause between two looks at a running child; short enough that a
/// test deadline under 30ms is observed promptly.
const MAX_POLL: Duration = Duration::from_millis(5);
/// First pause, doubled up to `MAX_POLL`: most `git` calls end within it.
const MIN_POLL: Duration = Duration::from_micros(500);
/// How long the readers get to reach end of file once the group is killed.
/// Only a descendant that left the group can still hold a pipe by then.
const DRAIN_AFTER_KILL: Duration = Duration::from_secs(2);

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

/// A child that leads its own process group, so a deadline can stop
/// everything it started without signalling ours.
#[derive(Debug)]
pub struct GroupChild {
    child: Child,
}

impl GroupChild {
    /// Spawn `command` as the leader of a new process group. The caller sets
    /// up its stdio; [`Self::finish`] serves whichever pipes that created.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        Self::spawn_with(command, |command| command.spawn())
    }

    /// [`Self::spawn`] through the caller's own `spawn` step, for one that
    /// retries or has its own error type. It must spawn the `command` it is
    /// given, which already carries the new process group.
    pub fn spawn_with<E>(
        command: &mut Command,
        spawn: impl FnOnce(&mut Command) -> Result<Child, E>,
    ) -> Result<Self, E> {
        command.process_group(0);
        spawn(command).map(|child| Self { child })
    }

    /// Feed `input` to a piped stdin, drain every piped output stream and
    /// wait for the child, all within `limits`.
    ///
    /// The deadline covers a descendant that outlives the child and keeps an
    /// inherited pipe open, not only the child itself. When it passes, the
    /// whole group is killed; a descendant that moved to another group is
    /// left alone and its pipe abandoned.
    pub fn finish(mut self, input: Option<Vec<u8>>, limits: Limits) -> io::Result<BoundedOutput> {
        let pid = self.child.id();
        let deadline = limits
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        if let (Some(input), Some(mut stdin)) = (input, self.child.stdin.take()) {
            // On its own thread: a child that writes before it has read all
            // of its input would otherwise deadlock with us.
            thread::spawn(move || {
                let _ = stdin.write_all(&input);
            });
        }
        let (open, ended) = mpsc::channel();
        let stdout = self
            .child
            .stdout
            .take()
            .map(|pipe| Stream::read(pipe, limits.stdout, open.clone()));
        let stderr = self
            .child
            .stderr
            .take()
            .map(|pipe| Stream::read(pipe, limits.stderr, open.clone()));
        drop(open);
        let mut pipes = Pipes {
            ended,
            drained: false,
        };

        let exited = match self.settle(&mut pipes, deadline) {
            Ok(exited) => exited,
            Err(error) => {
                kill_unreaped_group(&mut self.child);
                let _ = self.child.wait();
                return Err(error);
            }
        };
        if !(exited && pipes.drained) {
            if !limits.term_grace.is_zero() {
                signal_unreaped_group(&self.child, Signal::TERM);
                let _ = self.settle(&mut pipes, Some(Instant::now() + limits.term_grace));
            }
            kill_unreaped_group(&mut self.child);
        }
        let status = self.child.wait()?;
        let give_up = Instant::now() + DRAIN_AFTER_KILL;
        while !pipes.drained && Instant::now() < give_up {
            pipes.pause(MAX_POLL);
        }

        let (stdout, stdout_truncated) = stdout.map(Stream::take).unwrap_or_default();
        let (stderr, stderr_truncated) = stderr.map(Stream::take).unwrap_or_default();
        Ok(BoundedOutput {
            pid,
            status: exited.then_some(status),
            stdout,
            stderr,
            truncated: stdout_truncated || stderr_truncated,
        })
    }

    /// Wait, without reaping, until the child has exited and its pipes have
    /// ended, or until `deadline`. Returns whether the child has exited.
    fn settle(&self, pipes: &mut Pipes, deadline: Option<Instant>) -> io::Result<bool> {
        let mut step = MIN_POLL;
        loop {
            let exited = has_exited(&self.child)?;
            if exited && pipes.drained {
                return Ok(true);
            }
            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if left == Some(Duration::ZERO) {
                return Ok(exited);
            }
            if pipes.pause(left.map_or(step, |left| step.min(left))) {
                // End of output usually means the child is exiting now.
                step = MIN_POLL;
            } else {
                step = (step * 2).min(MAX_POLL);
            }
        }
    }
}

/// Run `command` in its own process group with `input` on stdin (none reads
/// as empty) and both output streams captured. See [`GroupChild::finish`].
pub fn run_bounded(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limits: Limits,
) -> io::Result<BoundedOutput> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    GroupChild::spawn(command)?.finish(input, limits)
}

/// The output pipes of one child, seen from the waiting thread.
struct Pipes {
    /// Every reader owns a sender and drops it at end of file, so this
    /// disconnects once all of them are done. Nothing is ever sent.
    ended: mpsc::Receiver<()>,
    drained: bool,
}

impl Pipes {
    /// Sleep for `pause`, or until every pipe has ended. Returns whether
    /// that happened just now.
    fn pause(&mut self, pause: Duration) -> bool {
        if self.drained {
            thread::sleep(pause);
            return false;
        }
        self.drained = matches!(
            self.ended.recv_timeout(pause),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        self.drained
    }
}

/// One output pipe being drained on its own thread into a shared buffer, so
/// the waiting thread can take what arrived without joining a reader that a
/// leftover descendant keeps blocked.
struct Stream {
    kept: Arc<Mutex<Kept>>,
}

impl Stream {
    fn read(
        mut pipe: impl Read + Send + 'static,
        capture: Capture,
        open: mpsc::Sender<()>,
    ) -> Self {
        let kept = Arc::new(Mutex::new(Kept::new(capture)));
        let shared = Arc::clone(&kept);
        thread::spawn(move || {
            let _open = open;
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        let mut kept = lock_kept(&shared);
                        if kept.abandoned {
                            break;
                        }
                        kept.push(&chunk[..count]);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self { kept }
    }

    /// What was kept, and whether bytes past the limit were dropped. A
    /// reader still blocked on its pipe stops at the next bytes it gets.
    fn take(self) -> (Vec<u8>, bool) {
        let mut kept = lock_kept(&self.kept);
        kept.abandoned = true;
        kept.take()
    }
}

fn lock_kept(kept: &Mutex<Kept>) -> MutexGuard<'_, Kept> {
    kept.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The bytes of one stream that its [`Capture`] keeps.
struct Kept {
    capture: Capture,
    bytes: Vec<u8>,
    truncated: bool,
    abandoned: bool,
}

impl Kept {
    fn new(capture: Capture) -> Self {
        Self {
            capture,
            bytes: Vec::new(),
            truncated: false,
            abandoned: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        match self.capture {
            Capture::All => self.bytes.extend_from_slice(chunk),
            Capture::First(max) => {
                let take = max.saturating_sub(self.bytes.len()).min(chunk.len());
                self.bytes.extend_from_slice(&chunk[..take]);
                self.truncated |= take < chunk.len();
            }
            Capture::Last(max) => {
                self.bytes.extend_from_slice(chunk);
                // Trimmed only at twice the limit, so each byte kept is
                // moved about once however long the stream is.
                if self.bytes.len() >= max.saturating_mul(2) {
                    self.keep_newest(max);
                }
            }
        }
    }

    fn keep_newest(&mut self, max: usize) {
        let excess = self.bytes.len().saturating_sub(max);
        self.bytes.drain(..excess);
    }

    fn take(&mut self) -> (Vec<u8>, bool) {
        if let Capture::Last(max) = self.capture {
            self.keep_newest(max);
        }
        (std::mem::take(&mut self.bytes), self.truncated)
    }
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
#[path = "../../../../tests/support/manifest_dir.rs"]
mod manifest_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn kill_own_group_pid_refuses_pid_0_and_pid_1() {
        assert!(matches!(
            kill_own_group_pid(0),
            Err(KillOwnGroupError::ForbiddenPid(0))
        ));
        assert!(matches!(
            own_group_leader_pid(0),
            Err(KillOwnGroupError::ForbiddenPid(0))
        ));
        assert!(matches!(
            kill_own_group_pid(1),
            Err(KillOwnGroupError::ForbiddenPid(1))
        ));
        assert!(matches!(
            own_group_leader_pid(1),
            Err(KillOwnGroupError::ForbiddenPid(1))
        ));
    }

    #[test]
    fn kill_own_group_pid_refuses_a_pid_that_does_not_fit_in_i32() {
        assert!(matches!(
            kill_own_group_pid(u32::MAX),
            Err(KillOwnGroupError::PidOverflow(u32::MAX))
        ));
    }

    #[test]
    fn kill_own_group_refuses_an_already_reaped_child() {
        let mut child = Command::new("true")
            .process_group(0)
            .spawn()
            .expect("spawn true");
        let _ = child.wait().expect("reap true");
        assert!(matches!(
            kill_own_group(&mut child),
            Err(KillOwnGroupError::AlreadyReaped(_))
        ));
    }

    #[test]
    fn kill_own_group_refuses_a_non_group_leader() {
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep in this process group");
        let err = kill_own_group(&mut child).expect_err("must refuse");
        assert!(
            matches!(err, KillOwnGroupError::NotGroupLeader { .. }),
            "{err}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn kill_own_group_kills_a_process_group_we_created() {
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn sleep in its own group");
        kill_own_group(&mut child).expect("group kill of our child");
        assert!(
            child.try_wait().expect("already waited").is_some(),
            "child must be reaped"
        );
    }

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn pid_in(bytes: &[u8]) -> Pid {
        let text = String::from_utf8_lossy(bytes);
        Pid::from_raw(text.trim().parse().expect("a pid")).expect("a positive pid")
    }

    /// Wait for init to reap a killed orphan; its own `sleep 60` outlasts
    /// this, so a missed kill still fails.
    fn assert_gone(pid: Pid) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while rustix::process::test_kill_process(pid).is_ok() {
            assert!(Instant::now() < deadline, "pid {pid:?} is still running");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn has_exited_reports_an_exit_without_reaping_the_child() {
        let mut child = sh("exit 3").spawn().expect("spawn sh");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !has_exited(&child).expect("child is ours") {
            assert!(Instant::now() < deadline, "sh never exited");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(has_exited(&child).expect("still waitable"));
        assert_eq!(child.wait().expect("reap sh").code(), Some(3));
        assert!(has_exited(&child).is_err(), "a reaped pid must not answer");
    }

    #[test]
    fn run_bounded_captures_both_streams_the_status_and_stdin() {
        let output = run_bounded(
            &mut sh("cat; echo oops >&2; exit 7"),
            Some(b"fed".to_vec()),
            Limits::within(Duration::from_secs(60)),
        )
        .expect("run sh");
        assert_eq!(output.status.and_then(|status| status.code()), Some(7));
        assert_eq!(output.stdout, b"fed");
        assert_eq!(output.stderr, b"oops\n");
        assert!(!output.truncated);
    }

    /// Input larger than a pipe buffer, echoed back while it is still being
    /// written, deadlocks a runner that writes before it reads.
    #[test]
    fn run_bounded_feeds_and_drains_more_than_a_pipe_buffer() {
        let input = vec![b'x'; 1024 * 1024];
        let output = run_bounded(
            &mut sh("cat"),
            Some(input.clone()),
            Limits::within(Duration::from_secs(60)),
        )
        .expect("run cat");
        assert!(output.status.is_some_and(|status| status.success()));
        assert!(output.stdout == input, "{} bytes", output.stdout.len());
    }

    /// Finding A10: the child exits at once, but its background `sleep`
    /// inherited the pipes. Joining the readers would take its 60 seconds.
    #[test]
    fn run_bounded_stops_a_leftover_descendant_that_holds_the_pipes() {
        let started = Instant::now();
        let output = run_bounded(
            &mut sh("sleep 60 & echo $!; exit 4"),
            None,
            Limits::within(Duration::from_secs(5)),
        )
        .expect("run sh");
        assert!(started.elapsed() < Duration::from_secs(50));
        // The child itself was in time, so its result is kept.
        assert_eq!(output.status.and_then(|status| status.code()), Some(4));
        assert_gone(pid_in(&output.stdout));
    }

    #[test]
    fn run_bounded_kills_the_whole_group_of_a_child_past_its_deadline() {
        let started = Instant::now();
        let output = run_bounded(
            &mut sh("sleep 60 & echo $!; wait"),
            None,
            Limits::within(Duration::from_secs(5)),
        )
        .expect("run sh");
        assert!(started.elapsed() < Duration::from_secs(50));
        assert!(output.status.is_none(), "{:?}", output.status);
        assert_gone(pid_in(&output.stdout));
        assert!(output.finished().is_none());
    }

    #[test]
    fn run_bounded_lets_a_child_clean_up_on_term_before_the_kill() {
        let output = run_bounded(
            &mut sh("trap 'echo cleaned; exit 0' TERM; echo ready; while :; do sleep 0.05; done"),
            None,
            Limits {
                term_grace: Duration::from_secs(30),
                ..Limits::within(Duration::from_secs(5))
            },
        )
        .expect("run sh");
        assert!(output.status.is_none(), "past its deadline all the same");
        assert_eq!(output.stdout, b"ready\ncleaned\n");
    }

    #[test]
    fn capture_first_flags_dropped_bytes() {
        let mut kept = Kept::new(Capture::First(16));
        kept.push(&[b'a'; 10]);
        assert!(!kept.truncated);
        kept.push(&[b'b'; 90]);
        let (bytes, truncated) = kept.take();
        assert_eq!(bytes, b"aaaaaaaaaabbbbbb");
        assert!(truncated);
        let mut exact = Kept::new(Capture::First(16));
        exact.push(&[b'a'; 16]);
        assert_eq!(exact.take(), (vec![b'a'; 16], false));
    }

    /// Trimming at twice the limit must still return exactly the newest
    /// bytes, whether the last read lands under, at or past that point.
    #[test]
    fn capture_last_keeps_exactly_the_newest_bytes_across_many_reads() {
        let max = 10_000;
        for len in [
            0, 9_999usize, 10_000, 10_001, 19_999, 20_000, 20_001, 100_003,
        ] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut kept = Kept::new(Capture::Last(max));
            for chunk in data.chunks(8192) {
                kept.push(chunk);
                assert!(kept.bytes.len() < 2 * max, "{len} bytes");
            }
            let (bytes, truncated) = kept.take();
            assert_eq!(bytes, data[len.saturating_sub(max)..], "{len} bytes");
            assert!(!truncated);
        }
    }

    #[test]
    fn git_calls_that_grow_with_the_project_get_a_longer_deadline() {
        for args in [
            &["merge", "--abort"][..],
            &["worktree", "add"],
            &["cherry", "HEAD", "branch"],
            &["diff", "--name-only", "HEAD", "branch"],
            &["status", "--porcelain"],
            &["ls-files", "--others", "--ignored"],
        ] {
            assert_eq!(git_timeout(args), LONG_GIT_TIMEOUT, "{args:?}");
        }
        for args in [&["rev-parse", "HEAD"][..], &["merge-base", "a", "b"], &[]] {
            assert_eq!(git_timeout(args), GIT_TIMEOUT, "{args:?}");
        }
    }

    #[test]
    fn git_command_drops_every_inherited_repository_location() {
        let command = git_command();
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .filter_map(|(name, _)| name.to_str())
            .collect();
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ] {
            assert!(removed.contains(&name), "{name} is inherited");
        }
        assert_eq!(removed.len(), GIT_LOCATION_VARS.len());
        assert!(!removed.iter().any(|name| name.starts_with("GIT_CONFIG")));
    }

    #[test]
    fn crates_never_invoke_pkill_killall_or_raw_bin_kill_outside_this_module() {
        let crates = manifest_dir::resolve(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("crates");
        let pkill = format!("Command::new(\"{}\")", "pkill");
        let killall = format!("Command::new(\"{}\")", "killall");
        let bin_kill = format!("/{}/kill", "bin");
        let kill_cmd = format!("Command::new(\"{}\")", "kill");
        let kill_u = format!("\"{}\"", "-u");
        let mut hits = Vec::new();
        walk_rs(&crates, &mut |path, source| {
            if path.ends_with("proc.rs") || path.ends_with("proc/unix.rs") {
                return;
            }
            for (line_no, line) in source.lines().enumerate() {
                if line.contains(&pkill)
                    || line.contains(&killall)
                    || line.contains(&bin_kill)
                    || line.contains(&kill_cmd)
                    || (line.contains("\"kill\"") && line.contains(&kill_u))
                {
                    hits.push(format!("{}:{}: {line}", path.display(), line_no + 1));
                }
            }
        });
        assert!(
            hits.is_empty(),
            "forbidden kill/pkill/killall call sites:\n{}",
            hits.join("\n")
        );
    }

    fn walk_rs(dir: &Path, visit: &mut impl FnMut(&Path, &str)) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk_rs(&path, visit);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                if let Ok(source) = std::fs::read_to_string(&path) {
                    visit(&path, &source);
                }
            }
        }
    }
}
