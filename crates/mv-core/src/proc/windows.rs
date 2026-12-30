//! Running child processes on Windows.
//!
//! A [`GroupChild`] is born inside a job object of its own, so the child and
//! everything it starts can be stopped together.
//!
//! What takes a std [`Child`] still refuses: std started it outside any job of
//! ours, so nothing says which processes belong to it. What takes a bare process number, or answers with a
//! Unix uid, refuses for good reason: Windows may give the number of an ended
//! process to a stranger.
//!
//! Infallible Unix operations return errors here instead of guessing an
//! identity or skipping a signal.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::windows::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Output};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use mv_win::{JobChild, Pipes};

// Keep the platform name comparison available without a direct mv-win
// dependency in callers of the process boundary.
pub use mv_win::{environment_name_eq, environment_name_has_prefix};

use super::{ChildStream, ChildStreams};

pub mod lane;
pub mod suite;
pub mod table;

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

/// Requested Unix-style group action. Windows has no counterpart to `Term`, and
/// nothing here acts on either.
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

/// Refuse without querying, signalling or reaping the child: std started it, so
/// it is in no job that would name its descendants.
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

/// How long the job gets to disappear, and then the readers to reach end of
/// file, once it is killed. Only a process outside the job can still hold a
/// pipe by then.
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
    /// Has no effect on Windows. On Unix it is the time between `SIGTERM` and
    /// `SIGKILL`; Windows has no `SIGTERM` that reaches every child, and
    /// waiting without having asked for anything would only move the deadline.
    /// The job is always killed at `timeout`.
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

    /// The bounds of a `git` call: all output and `timeout`. On Windows a
    /// `git` past its deadline cannot remove its `*.lock` files, so they may
    /// stay behind. See [`Limits::term_grace`].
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
    /// The direct child, for messages only: it has ended, or has been killed
    /// and is ending, so its number may soon be someone else's.
    pub pid: u32,
    /// The child's own exit status, or `None` when the deadline passed
    /// first and its job was killed. A child that exited in time keeps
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

/// A child in a job of its own, so a deadline can stop everything it started
/// without touching anything else. Dropping it kills the whole job.
#[derive(Debug)]
pub struct GroupChild {
    child: JobChild,
}

impl GroupChild {
    /// Start `command` in a job of its own, with `streams` as its stdio;
    /// [`Self::finish`] serves whichever of them are pipes. A caller that
    /// retries may spawn the same `command` again.
    ///
    /// The program, arguments, folder and environment changes are taken from
    /// `command`. A `.bat` or `.cmd` program is refused, and a bare program
    /// name is never looked for in the current folder; see [`JobChild::spawn`].
    ///
    /// A [`Command`] does not let anyone read back `env_clear`, `raw_arg` or
    /// `creation_flags`, so `command` must not use them: they would be lost
    /// without an error. Stdio set on `command` is replaced, as on Unix.
    pub fn spawn(command: &mut Command, streams: ChildStreams) -> io::Result<Self> {
        let pipes = Pipes {
            stdin: is_pipe(streams.stdin),
            stdout: is_pipe(streams.stdout),
            stderr: is_pipe(streams.stderr),
        };
        JobChild::spawn(command, pipes).map(|child| Self { child })
    }

    /// Feed `input` to a piped stdin, drain every piped output stream and
    /// wait for the child, all within `limits`.
    ///
    /// The deadline covers a descendant that outlives the child and keeps an
    /// inherited pipe open, not only the child itself. When it passes, the
    /// whole job is killed.
    ///
    /// Unlike on Unix, nothing the child started survives this call: a
    /// descendant that holds no pipe is killed as soon as the child is done.
    pub fn finish(self, input: Option<Vec<u8>>, limits: Limits) -> io::Result<BoundedOutput> {
        self.run_to_end(input, limits).map(|(output, _)| output)
    }

    /// [`Self::finish`], and whether both output pipes reached their end, which
    /// they do only once every process that held them is gone.
    fn run_to_end(
        mut self,
        input: Option<Vec<u8>>,
        limits: Limits,
    ) -> io::Result<(BoundedOutput, bool)> {
        let deadline = limits
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let left = || deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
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

        // An early return drops the child, which kills its job.
        let code = self.child.wait(left())?;
        let mut drained = pipes_ended(&ended, left());
        if code.is_none() || !drained {
            self.child.kill_all()?;
            self.child.wait(Some(DRAIN_AFTER_KILL))?;
            drained = pipes_ended(&ended, Some(DRAIN_AFTER_KILL));
        }

        let (stdout, stdout_truncated) = stdout.map(Stream::take).unwrap_or_default();
        let (stderr, stderr_truncated) = stderr.map(Stream::take).unwrap_or_default();
        let output = BoundedOutput {
            pid: self.child.id(),
            status: code.map(ExitStatus::from_raw),
            stdout,
            stderr,
            truncated: stdout_truncated || stderr_truncated,
        };
        Ok((output, drained))
    }
}

/// Run `command` in a job of its own with `input` on stdin (none reads as
/// empty) and both output streams captured. See [`GroupChild::spawn`] for what
/// `command` may contain, and [`GroupChild::finish`].
pub fn run_bounded(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limits: Limits,
) -> io::Result<BoundedOutput> {
    let stdin = if input.is_some() {
        ChildStream::Piped
    } else {
        ChildStream::Null
    };
    GroupChild::spawn(command, ChildStreams::capture(stdin))?.finish(input, limits)
}

fn is_pipe(stream: ChildStream) -> bool {
    match stream {
        ChildStream::Piped => true,
        ChildStream::Null => false,
    }
}

/// Wait for at most `timeout` until every reader is done. Each owns a sender
/// and drops it at end of file, so the channel then disconnects. Nothing is
/// ever sent.
fn pipes_ended(ended: &mpsc::Receiver<()>, timeout: Option<Duration>) -> bool {
    match timeout {
        None => ended.recv().is_err(),
        Some(timeout) => ended.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Disconnected),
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

/// What a `git` past its deadline gets between `SIGTERM` and `SIGKILL` on Unix.
/// Has no effect on Windows; see [`Limits::term_grace`].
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

/// [`git_command`] for an explicit `git` program. It also copes with paths of
/// more than 260 characters, which Git for Windows leaves out unless
/// [`core.longpaths`](https://github.com/git-for-windows/git/blob/main/Documentation/config/core.adoc)
/// is set. Any `git` that this one starts is told, too.
pub fn git_command_at(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.args(["-c", "core.longpaths=true"]);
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
    use std::io::{BufRead, BufReader};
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

    /// Held by every test that starts a process. A child that std starts
    /// inherits each inheritable handle of that moment, so side by side it
    /// could keep another test's pipes open.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    fn one_at_a_time() -> MutexGuard<'static, ()> {
        ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the test binary does when it is started as a child.
    const MODE: &str = "MV_CORE_WINDOWS_TEST_CHILD";
    /// How long a `hold` child lives if nothing stops it: far longer than any
    /// deadline below, so one that was not killed fails its test.
    const HOLD: Duration = Duration::from_secs(120);
    const OUTPUTS: ChildStreams = ChildStreams::capture(ChildStream::Null);
    /// A byte that the test runner itself never prints.
    const FILL: u8 = 1;

    /// This test binary, set to run only [`bounded_child`] in `mode`.
    fn fixture(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "proc::windows::tests::bounded_child"])
            .args(["--ignored", "--nocapture"])
            .env(MODE, mode);
        command
    }

    fn numbered(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    #[ignore = "child fixture, started only by the bounded run tests"]
    fn bounded_child() {
        let Ok(mode) = std::env::var(MODE) else {
            return;
        };
        match mode.as_str() {
            "hold" => {
                println!("\n@ready");
                thread::sleep(HOLD);
            }
            // The grandchild shares this child's output pipes and is the one
            // that says it is ready.
            "parent" => {
                let mut grandchild = fixture("hold").spawn().unwrap();
                grandchild.wait().unwrap();
            }
            "orphan" => {
                let mut grandchild = fixture("hold").spawn().unwrap();
                assert!(grandchild.try_wait().unwrap().is_none());
                std::process::exit(4);
            }
            // Writes while it still reads, to both streams.
            "echo" => {
                let mut chunk = [0u8; 4096];
                loop {
                    let count = io::stdin().read(&mut chunk).unwrap();
                    if count == 0 {
                        break;
                    }
                    io::stderr().write_all(&chunk[..count]).unwrap();
                    io::stdout().write_all(&chunk[..count]).unwrap();
                }
                io::stdout().flush().unwrap();
                std::process::exit(7);
            }
            len => {
                let bytes = numbered(len.parse().unwrap());
                io::stderr().write_all(&bytes).unwrap();
                std::process::exit(0);
            }
        }
    }

    fn says_ready(output: &BoundedOutput) -> bool {
        String::from_utf8_lossy(&output.stdout).contains("@ready")
    }

    /// Fails if only the direct child is killed: the grandchild said it was
    /// ready through the output pipe, so the pipe ends only when it is gone.
    /// Fails too if `term_grace` moves the deadline.
    #[test]
    fn a_grandchild_dies_when_the_deadline_passes() {
        let _alone = one_at_a_time();
        let started = Instant::now();
        let limits = Limits {
            term_grace: HOLD,
            ..Limits::within(Duration::from_secs(10))
        };
        let child = GroupChild::spawn(&mut fixture("parent"), OUTPUTS).unwrap();
        let (output, drained) = child.run_to_end(None, limits).unwrap();
        assert!(says_ready(&output), "no grandchild in time: {output:?}");
        assert!(drained, "the grandchild still holds the pipes");
        assert!(output.status.is_none(), "{:?}", output.status);
        assert!(started.elapsed() < HOLD / 2);
        assert!(output.finished().is_none());
    }

    /// Fails if the wait ends with the child and leaves the grandchild, or if
    /// the result of a child that was itself in time is lost.
    #[test]
    fn a_leftover_grandchild_that_holds_the_pipes_dies_at_the_deadline() {
        let _alone = one_at_a_time();
        let child = GroupChild::spawn(&mut fixture("orphan"), OUTPUTS).unwrap();
        let limits = Limits::within(Duration::from_secs(10));
        let (output, drained) = child.run_to_end(None, limits).unwrap();
        assert!(says_ready(&output), "no grandchild in time: {output:?}");
        assert!(drained, "the grandchild still holds the pipes");
        assert_eq!(output.status.and_then(|status| status.code()), Some(4));
    }

    /// Fails at the deadline if input is written before output is read, or if
    /// one stream is read before the other: each is far more than a pipe
    /// holds. Fails too if bytes or the exit code are lost.
    #[test]
    fn a_big_input_and_two_big_outputs_do_not_block() {
        let _alone = one_at_a_time();
        let input = vec![FILL; 1024 * 1024];
        let output = run_bounded(
            &mut fixture("echo"),
            Some(input.clone()),
            Limits::within(Duration::from_secs(60)),
        )
        .unwrap();
        assert_eq!(output.status.and_then(|status| status.code()), Some(7));
        assert!(output.stderr == input, "{} bytes", output.stderr.len());
        // The test runner adds its own lines to stdout.
        let echoed = output.stdout.iter().filter(|&&byte| byte == FILL).count();
        assert_eq!(echoed, input.len());
        assert!(!output.truncated);
    }

    /// Fails if `First` keeps other bytes than the oldest or does not say that
    /// it dropped some, or if `Last` keeps other bytes than the newest or
    /// calls that truncation. Only stderr is compared: the test runner writes
    /// to stdout.
    #[test]
    fn first_and_last_captures_truncate_as_on_unix() {
        let _alone = one_at_a_time();
        for len in [16, 100_003] {
            let sent = numbered(len);
            for (capture, kept, truncated) in [
                (Capture::First(16), &sent[..16], len > 16),
                (
                    Capture::Last(10_000),
                    &sent[len.saturating_sub(10_000)..],
                    false,
                ),
            ] {
                let limits = Limits {
                    stderr: capture,
                    ..Limits::within(Duration::from_secs(60))
                };
                let output = run_bounded(&mut fixture(&len.to_string()), None, limits).unwrap();
                assert!(output.status.is_some_and(|status| status.success()));
                assert!(output.stderr == kept, "{capture:?} of {len} bytes");
                assert_eq!(output.truncated, truncated, "{capture:?} of {len} bytes");
            }
        }
    }

    /// Fails if the streams asked for are not the ones the child gets: a stream
    /// that is null must stay empty here and must still take what the child
    /// writes, or the child ends with a panic instead of its own code. The
    /// command's own stdio must not matter, and the same command must be
    /// good for a second start, since callers retry.
    #[test]
    fn spawn_gives_the_streams_asked_for_and_can_be_repeated() {
        let _alone = one_at_a_time();
        let mut command = fixture("100");
        command.stdout(Stdio::inherit()).stderr(Stdio::null());
        for (stderr, len) in [(ChildStream::Piped, 100), (ChildStream::Null, 0)] {
            let streams = ChildStreams {
                stderr,
                ..ChildStreams::NULL
            };
            let output = GroupChild::spawn(&mut command, streams)
                .unwrap()
                .finish(None, Limits::within(Duration::from_secs(60)))
                .unwrap();
            assert!(output.status.is_some_and(|status| status.success()));
            assert_eq!(output.stderr, numbered(len));
            assert!(output.stdout.is_empty(), "{output:?}");
        }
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
        let _alone = one_at_a_time();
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
