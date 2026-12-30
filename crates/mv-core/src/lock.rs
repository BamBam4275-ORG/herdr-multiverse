//! Reentrant, thread-local-aware locks with bounded polling and timeout.
//! Unix uses flock; Windows uses a reserved far-byte LockFileEx range.
//!
//! Mirrors `accounts._locked_path` (`accounts.py:2801-2869`): `flock` locks
//! an *open file description*, not a process, so a second exclusive
//! acquisition from this same process on a fresh descriptor would block
//! against the first one forever rather than seeing "I already hold this."
//! A thread-local set of currently-held lock paths makes re-entering a lock
//! this thread already holds a no-op instead of a self-deadlock — only the
//! outermost [`acquire`] call holds the OS lock, and only
//! that call's [`LockGuard`] actually unlocks on drop. This is per-*thread*,
//! not per-process or global: two independent threads (or two processes)
//! still block on each other for real. Windows keys reentry by the identity
//! of a live file handle, so case and verbatim path aliases reenter too.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(not(any(unix, windows)))]
compile_error!("mv-core supports only Unix and Windows targets");

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub use platform::open_lock_file;
use platform::{check_supported, create_private_dir, create_private_dir_all};
#[cfg(windows)]
pub(crate) use windows::tighten;

/// The one conservative, process-wide default timeout every named lock in
/// the Python original uses unless a caller asks for a shorter one in
/// tests. Mirrors `accounts.LOCK_ACQUIRE_TIMEOUT_SECONDS`.
pub const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A waiter whose [`Ticket`] nobody holds open any more has died. Its
/// ticket keeps its place this long, so that one created an instant ago,
/// but not flocked yet, is never taken for a dead one.
const TICKET_DEAD_AFTER: Duration = Duration::from_secs(1);

/// A live waiter refreshes its [`Ticket`] every [`POLL_INTERVAL`]. One that
/// has not for this long is stopped, and is passed over until it resumes.
const TICKET_STOPPED_AFTER: Duration = Duration::from_secs(10);

/// How often [`Ticket::take`] retries a number, or a directory, another
/// process just took or removed.
const TICKET_ATTEMPTS: usize = 100;

/// A hold longer than this is worth a warning ([`time_hold`]): it is a
/// third of what every other caller waits before giving up.
pub const LONG_HOLD: Duration = Duration::from_secs(10);

/// A named lock could not be acquired before its bounded deadline.
///
/// Mirrors `accounts.LockAcquireTimeoutError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("timed out acquiring {lock_name} lock at {path} after {timeout:?}")]
pub struct LockAcquireTimeoutError {
    pub lock_name: String,
    pub path: PathBuf,
    pub timeout: Duration,
}

/// Everything that can go wrong acquiring a lock: either the bounded
/// deadline passed, or the filesystem itself refused (missing parent,
/// permission denied, too many open files, …).
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error(transparent)]
    Timeout(#[from] LockAcquireTimeoutError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

thread_local! {
    static HELD_LOCKS: RefCell<Vec<platform::LockKey>> = const { RefCell::new(Vec::new()) };
    /// The phases of each hold [`time_hold`] is timing on this thread.
    static HOLD_TIMERS: RefCell<HashMap<PathBuf, HoldTimer>> = RefCell::new(HashMap::new());
}

/// An acquired lock. Dropping it releases the OS-level flock — unless this
/// guard was a reentrant acquire of a lock this thread already held, in
/// which case dropping it does nothing, and the outermost guard's drop is
/// the one that actually unlocks.
pub struct LockGuard {
    held: Option<HeldLock>,
}

struct HeldLock {
    file: File,
    key: platform::LockKey,
}

impl LockGuard {
    /// The open, flocked lock file this guard holds, or `None` for a
    /// reentrant guard (one acquired while this thread already held the
    /// lock), which owns no lock-file handle of its own.
    ///
    /// Write lock-file diagnostics (a holder PID, say) through this
    /// descriptor rather than by path: the descriptor is the file the lock
    /// was actually taken on, while the path can have been swapped since.
    /// Truncate it (`set_len(0)`) before writing to replace its contents.
    /// Unix opens for append; Windows opens read/write to allow truncation.
    pub fn file(&self) -> Option<&File> {
        self.held.as_ref().map(|held| &held.file)
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            let _ = platform::unlock(&held.file);
            HELD_LOCKS.with(|locks| {
                locks.borrow_mut().retain(|key| key != &held.key);
            });
        }
    }
}

/// Acquire an exclusive, reentrant lock on `path`, polling every 50ms up to
/// `timeout`. `lock_name` names the lock in a timeout's error message only
/// (`"project"`, `"worktree"`, …) — it is not part of the lock's identity,
/// which is the exact path text on Unix and file identity on Windows.
///
/// Creates `path`'s parent directory (mode `0700` on Unix, a private DACL
/// on Windows) if it does not already exist, the same way `_locked_path` does before ever trying to open the
/// lock file itself.
pub fn acquire(path: &Path, lock_name: &str, timeout: Duration) -> Result<LockGuard, LockError> {
    check_supported()?;
    if let Some(parent) = path.parent() {
        platform::prepare_parent(parent)?;
    }

    acquire_with(path, lock_name, timeout, || open_lock_file(path))
}

/// [`acquire`], but callers waiting through this function get the lock in
/// the order they asked for it. The wait is otherwise the same: the same
/// deadline and the same timeout error. A waiter that reaches its deadline
/// behind a live one times out, even if the lock is free by then: the lock
/// is the earlier waiter's to take.
///
/// Each waiter queues a ticket file in `<path>.queue/`, a directory that
/// exists only while somebody waits. Order is a courtesy between callers of
/// this function, never part of the exclusion: a plain [`acquire`] neither
/// queues nor yields, and a waiter that cannot create a ticket just polls.
pub fn acquire_fair(
    path: &Path,
    lock_name: &str,
    timeout: Duration,
) -> Result<LockGuard, LockError> {
    check_supported()?;
    if let Some(parent) = path.parent() {
        platform::prepare_parent(parent)?;
    }

    acquire_inner(path, lock_name, timeout, true, || open_lock_file(path))
}

/// Acquire an exclusive, reentrant lock keyed by `path`, delegating how the
/// underlying lock file descriptor is opened to `open` instead of creating
/// missing parent directories or the lock file itself.
///
/// Shares the per-thread reentrancy table with [`acquire`]: if this thread
/// already holds `path`, `open` is not called and a no-op reentrant
/// [`LockGuard`] is returned. Use this when the caller must refuse rather
/// than recreate a moved or missing directory (for example by opening the
/// lock file via `openat` relative to an identity-verified directory
/// descriptor).
pub fn acquire_with<F>(
    path: &Path,
    lock_name: &str,
    timeout: Duration,
    open: F,
) -> Result<LockGuard, LockError>
where
    F: FnOnce() -> io::Result<File>,
{
    check_supported()?;
    acquire_inner(path, lock_name, timeout, false, open)
}

fn acquire_inner<F>(
    path: &Path,
    lock_name: &str,
    timeout: Duration,
    fair: bool,
    open: F,
) -> Result<LockGuard, LockError>
where
    F: FnOnce() -> io::Result<File>,
{
    let path = path.to_path_buf();
    if let Some(probe) = platform::reentry_key(&path)? {
        if HELD_LOCKS.with(|locks| locks.borrow().contains(&probe.key)) {
            return Ok(LockGuard { held: None });
        }
    }

    let file = open()?;
    platform::verify_name(&file, &path)?;
    let key = platform::lock_key(&path, &file)?;
    // A missing Windows path had no key before the open. Only the opened
    // file supplies one; no case-folded or canonicalized text is substituted.
    // Unix retains its original pre-open-only reentry check.
    #[cfg(windows)]
    if HELD_LOCKS.with(|locks| locks.borrow().contains(&key)) {
        return Ok(LockGuard { held: None });
    }

    HELD_LOCKS.with(|locks| {
        locks.borrow_mut().push(key.clone());
    });

    // Dropped on return, whether the lock was acquired or not.
    let ticket = if fair { Ticket::take(&path) } else { None };
    match flock_file(file, &path, lock_name, timeout, ticket.as_ref()) {
        Ok(file) => Ok(LockGuard {
            held: Some(HeldLock { file, key }),
        }),
        Err(err) => {
            HELD_LOCKS.with(|locks| {
                locks.borrow_mut().retain(|held| held != &key);
            });
            Err(err)
        }
    }
}

/// [`acquire`] with the fleet's one conservative default,
/// [`LOCK_ACQUIRE_TIMEOUT`].
pub fn acquire_default(path: &Path, lock_name: &str) -> Result<LockGuard, LockError> {
    acquire(path, lock_name, LOCK_ACQUIRE_TIMEOUT)
}

/// Acquire a sidecar lock with [`LOCK_ACQUIRE_TIMEOUT`], preserving the
/// permissions of existing parent directories. Missing parents are created
/// recursively with mode `0700` on Unix, applied only at creation so a
/// directory created by another writer also keeps its permissions.
///
/// Uses [`acquire_with`] for the same reentrancy and contention behavior as
/// [`acquire_default`], and [`open_lock_file`] for the lock file itself.
pub fn acquire_sidecar_preserving_parent(
    path: &Path,
    lock_name: &str,
) -> Result<LockGuard, LockError> {
    acquire_with(path, lock_name, LOCK_ACQUIRE_TIMEOUT, || {
        if let Some(parent) = path.parent() {
            create_private_dir_all(parent)?;
        }
        open_lock_file(path)
    })
}

fn flock_file(
    file: File,
    path: &Path,
    lock_name: &str,
    timeout: Duration,
    ticket: Option<&Ticket>,
) -> Result<File, LockError> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Past the deadline too: a free lock is an earlier waiter's to take.
        if ticket.is_none_or(Ticket::is_first) && platform::try_lock_exclusive(&file)? {
            // Check after the wait too: the name may have been replaced or
            // removed while this handle was waiting on the old object.
            platform::verify_name(&file, path)?;
            return Ok(file);
        }
        if remaining.is_zero() {
            return Err(LockAcquireTimeoutError {
                lock_name: lock_name.to_string(),
                path: path.to_path_buf(),
                timeout,
            }
            .into());
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

/// One waiter's place in [`acquire_fair`]'s queue: an empty file named by
/// its number, flocked and touched for as long as the waiter waits.
struct Ticket {
    file: File,
    dir: PathBuf,
    path: PathBuf,
    number: u64,
}

impl Ticket {
    /// Queue behind every ticket there is, or `None` when one cannot be
    /// created.
    fn take(lock_path: &Path) -> Option<Self> {
        let mut dir = lock_path.as_os_str().to_owned();
        dir.push(".queue");
        let dir = PathBuf::from(dir);
        for _ in 0..TICKET_ATTEMPTS {
            match create_private_dir(&dir) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return None,
                _ => {}
            }
            let last = tickets(&dir).map(|(number, _)| number).max().unwrap_or(0);
            let number = last.checked_add(1)?;
            let path = dir.join(format!("{number:020}"));
            match platform::create_ticket(&path) {
                Ok(file) => {
                    let ticket = Self {
                        file,
                        dir,
                        path,
                        number,
                    };
                    platform::hold_ticket(&ticket.file).ok()?;
                    return Some(ticket);
                }
                // Another waiter took the number, or the last one to leave
                // removed the directory.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                    ) => {}
                Err(_) => return None,
            }
        }
        None
    }

    /// Whether no live waiter is ahead. Refreshes this ticket, and removes
    /// those of dead waiters.
    fn is_first(&self) -> bool {
        let now = SystemTime::now();
        let _ = self.file.set_modified(now);
        let mut first = true;
        for (number, path) in tickets(&self.dir) {
            if number >= self.number {
                continue;
            }
            // One that is gone, or cannot be inspected, holds nobody up.
            let Ok(ticket) = platform::open_ticket(&path) else {
                continue;
            };
            let Ok(touched) = ticket.metadata().and_then(|meta| meta.modified()) else {
                continue;
            };
            // Either way round: the clock may have been set back.
            let idle = now
                .duration_since(touched)
                .unwrap_or_else(|early| early.duration());
            if idle > TICKET_DEAD_AFTER && platform::probe_shared(&ticket).is_ok() {
                let _ = platform::remove_ticket(&path, &ticket);
            } else if idle <= TICKET_STOPPED_AFTER {
                first = false;
            }
        }
        first
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = platform::remove_ticket(&self.path, &self.file);
        // Fails, as it should, while anybody else is queued.
        let _ = fs::remove_dir(&self.dir);
    }
}

/// The numbered tickets in `dir`, in no particular order.
fn tickets(dir: &Path) -> impl Iterator<Item = (u64, PathBuf)> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((entry.file_name().to_str()?.parse().ok()?, entry.path())))
}

/// Try once to take the exclusive lock on an open file, without the reentry
/// table and without waiting. `false` means that another handle has the file
/// locked. The lock ends when the last copy of this handle is closed, also if
/// the process dies.
///
/// It is the same lock that [`acquire`] takes: flock on Unix, and on Windows the
/// reserved far byte, so the contents stay readable for everyone meanwhile.
///
/// On Unix a refusal with `EACCES` counts as locked too, as in [`acquire`]. For a
/// caller that would then report a holder who may not exist, there is
/// [`try_lock_file_strict`].
pub fn try_lock_file(file: &File) -> io::Result<bool> {
    platform::try_lock_exclusive(file)
}

/// [`try_lock_file`], where `false` means only that another handle has the file
/// locked. When the system does not let this process lock the file at all, which
/// is `EACCES` on Unix, that is an error.
pub fn try_lock_file_strict(file: &File) -> io::Result<bool> {
    platform::try_lock_exclusive_strict(file)
}

/// Give back the lock that [`try_lock_file`] took through this handle, or a copy
/// of it, without waiting for the last copy to be closed.
pub fn unlock_file(file: &File) -> io::Result<()> {
    platform::unlock(file)
}

/// Whether another handle has the exclusive lock on an open file now. The
/// probe takes a shared lock for a moment and gives it back, so it can make one
/// attempt of [`try_lock_file`] elsewhere fail.
pub fn is_file_locked(file: &File) -> io::Result<bool> {
    if platform::try_lock_shared(file)? {
        let _ = platform::unlock(file);
        return Ok(false);
    }
    Ok(true)
}

/// How long a lock has been held, split into named phases.
struct HoldTimer {
    /// Each phase and when it began, in order.
    phases: Vec<(&'static str, Instant)>,
}

impl HoldTimer {
    /// What a hold that ends at `end` spent its time on, when it lasted
    /// longer than `over`.
    fn report(&self, path: &Path, end: Instant, over: Duration) -> Option<String> {
        let held = end.saturating_duration_since(self.phases.first()?.1);
        if held <= over {
            return None;
        }
        let ends = self.phases.iter().skip(1).map(|(_, began)| *began);
        let spent: Vec<(&str, Duration)> = self
            .phases
            .iter()
            .zip(ends.chain(std::iter::once(end)))
            .map(|((phase, began), ended)| (*phase, ended.saturating_duration_since(*began)))
            .collect();
        let (longest, _) = spent.iter().max_by_key(|(_, time)| *time)?;
        let phases: Vec<String> = spent
            .iter()
            .map(|(phase, time)| format!("{phase} {:.1}s", time.as_secs_f64()))
            .collect();
        Some(format!(
            "{} was held for {:.1}s, longest in {longest} ({})",
            path.display(),
            held.as_secs_f64(),
            phases.join(", ")
        ))
    }
}

/// A [`LockGuard`] whose hold is timed; see [`time_hold`].
pub struct TimedGuard {
    guard: Option<LockGuard>,
    /// `None` for a reentrant guard: the outermost one times the hold.
    path: Option<PathBuf>,
}

impl Drop for TimedGuard {
    fn drop(&mut self) {
        let end = Instant::now();
        // Unlock first, so that nobody waits for the warning.
        drop(self.guard.take());
        let Some(path) = self.path.take() else {
            return;
        };
        let timer = HOLD_TIMERS.with(|timers| timers.borrow_mut().remove(&path));
        if let Some(report) = timer.and_then(|timer| timer.report(&path, end, LONG_HOLD)) {
            eprintln!("warning: {report}");
        }
    }
}

/// Time the hold `guard` has just begun on `path`, starting in `phase`. When
/// it ends after more than [`LONG_HOLD`], stderr gets one warning naming how
/// long each phase took. [`enter_hold_phase`] starts the next phase.
pub fn time_hold(guard: LockGuard, path: &Path, phase: &'static str) -> TimedGuard {
    let path = guard.file().is_some().then(|| path.to_path_buf());
    if let Some(path) = &path {
        let timer = HoldTimer {
            phases: vec![(phase, Instant::now())],
        };
        HOLD_TIMERS.with(|timers| timers.borrow_mut().insert(path.clone(), timer));
    }
    TimedGuard {
        guard: Some(guard),
        path,
    }
}

/// Start the next phase of the hold [`time_hold`] is timing on `path`. Does
/// nothing when this thread has no such hold.
pub fn enter_hold_phase(path: &Path, phase: &'static str) {
    HOLD_TIMERS.with(|timers| {
        if let Some(timer) = timers.borrow_mut().get_mut(path) {
            timer.phases.push((phase, Instant::now()));
        }
    });
}

// These lock tests require Unix flock, modes and symlink semantics.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rustix::fs::{flock, FlockOperation};
    use rustix::io::Errno;
    use std::fs::OpenOptions;
    use std::sync::mpsc;

    #[test]
    fn reentrant_acquire_on_the_same_thread_does_not_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/lock");

        let outer = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        let inner = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        drop(inner);
        drop(outer);
    }

    #[test]
    fn a_second_thread_blocks_until_the_first_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();

        // Card `20261212-b-dd1ba7`: prove the block positively rather than
        // sleeping and checking the thread has not finished. A short
        // acquire must time out while the lock is held, and the blocking
        // acquire that follows may only return after the release is flagged.
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let path_for_thread = path.clone();
        let released_for_thread = std::sync::Arc::clone(&released);
        let handle = thread::spawn(move || {
            let contended = acquire(&path_for_thread, "test", Duration::from_millis(100));
            assert!(
                matches!(contended, Err(LockError::Timeout(_))),
                "second thread acquired a held lock"
            );
            tx.send(()).unwrap();
            let _second = acquire(&path_for_thread, "test", LOCK_ACQUIRE_TIMEOUT).unwrap();
            assert!(
                released_for_thread.load(std::sync::atomic::Ordering::SeqCst),
                "second thread acquired the lock before the first released it"
            );
        });

        rx.recv_timeout(LOCK_ACQUIRE_TIMEOUT)
            .expect("second thread never reported contention");
        released.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(guard);
        handle.join().unwrap();
    }

    #[test]
    fn a_second_acquirer_times_out_while_the_first_holds_it() {
        // Reentrancy is per-thread, so a second acquire from a *different*
        // thread is what actually contends for the OS-level flock — a
        // second acquire from this same thread would just re-enter.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();

        let path_for_thread = path.clone();
        let result =
            thread::spawn(move || acquire(&path_for_thread, "test", Duration::from_millis(100)))
                .join()
                .unwrap();

        match result {
            Err(LockError::Timeout(timeout_err)) => {
                assert_eq!(timeout_err.lock_name, "test");
                assert_eq!(timeout_err.path, path);
            }
            Ok(_guard) => panic!("expected a timeout error, acquired the lock instead"),
            Err(other) => panic!("expected a timeout error, got {other:?}"),
        }

        drop(guard);
    }

    #[test]
    fn releasing_lets_a_later_acquirer_through() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        drop(guard);

        acquire(&path, "test", Duration::from_secs(5)).unwrap();
    }

    /// Env var a re-exec'd child checks: when set, its value is the lock
    /// path to hold, and the child skips the test body entirely.
    const HOLD_MARKER_VAR: &str = "MV_CORE_LOCK_TEST_HOLD_PATH";

    fn stderr_tail(bytes: &[u8], n: usize) -> String {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }

    #[test]
    fn a_second_process_times_out_while_another_process_holds_it() {
        // This test doubles as its own helper child: re-exec'd with
        // `HOLD_MARKER_VAR` set, it holds the lock instead of asserting
        // anything, so the parent can observe real cross-process
        // contention rather than two threads in one process. It reports
        // the lock held with a ready file and keeps it until the parent
        // writes the release file, not for a fixed time.
        if let Ok(path) = std::env::var(HOLD_MARKER_VAR) {
            let path = PathBuf::from(path);
            let _guard = acquire(&path, "test", Duration::from_secs(30)).unwrap();
            fs::write(path.with_extension("ready"), b"").unwrap();
            let deadline = Instant::now() + Duration::from_secs(120);
            while !path.with_extension("release").exists() {
                assert!(
                    Instant::now() < deadline,
                    "parent never released the held lock"
                );
                thread::sleep(Duration::from_millis(5));
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .arg("--exact")
            .arg("lock::tests::a_second_process_times_out_while_another_process_holds_it")
            .arg("--nocapture")
            .env(HOLD_MARKER_VAR, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn helper child process");

        // The ready file appears only once the child holds the lock. Wait
        // however long a loaded host takes to start it, but stop at once
        // if it exits first, with its stderr in the message.
        let ready = path.with_extension("ready");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready.exists() {
            let exited = child.try_wait().unwrap();
            if exited.is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "child process never acquired the lock (exit {}); stderr tail:\n{}",
                output.status,
                stderr_tail(&output.stderr, 40)
            );
        }

        let contended = acquire(&path, "test", Duration::from_millis(300));
        fs::write(path.with_extension("release"), b"").unwrap();
        let output = child.wait_with_output().unwrap();
        match contended {
            Err(LockError::Timeout(timeout_err)) => {
                assert_eq!(timeout_err.path, path);
            }
            Ok(_guard) => panic!("acquired a lock a separate process holds"),
            Err(other) => panic!("expected a timeout error, got {other}"),
        }
        assert!(
            output.status.success(),
            "lock-holding child exited {}; stderr tail:\n{}",
            output.status,
            stderr_tail(&output.stderr, 40)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_lock_path_is_refused_and_its_target_is_untouched() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("victim");
        fs::write(&target, b"keep me\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let path = dir.path().join("lock");
        symlink(&target, &path).unwrap();

        match acquire(&path, "test", Duration::from_secs(5)) {
            Err(LockError::Io(_)) => {}
            Ok(_guard) => panic!("acquired a lock through a symlink"),
            Err(other) => panic!("expected an io error, got {other:?}"),
        }

        assert_eq!(fs::read(&target).unwrap(), b"keep me\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());

        // A refused acquire must not leave the path marked as held, or the
        // next acquire on it would silently "re-enter" without a lock.
        fs::remove_file(&path).unwrap();
        let _guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_lock_file_is_a_regular_file_at_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let _guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();

        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_lock_file_is_tightened_to_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn the_outermost_guard_exposes_its_file_and_a_reentrant_one_does_not() {
        use std::io::{Read, Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        fs::write(&path, b"stale contents\n").unwrap();

        let outer = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        let inner = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        assert!(inner.file().is_none(), "a reentrant guard holds no file");

        let mut file = outer.file().expect("the outermost guard holds the file");
        file.set_len(0).unwrap();
        file.write_all(b"1234\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"1234\n");

        let mut contents = String::new();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "1234\n");

        drop(inner);
        drop(outer);
    }

    #[test]
    fn creates_a_missing_parent_directory_at_mode_0700() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/lock");

        let _guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn acquire_with_does_not_create_missing_parents_when_opener_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let missing_parent = dir.path().join("moved-root");
        let path = missing_parent.join(".multiverse/routing.log.lock");

        let result = acquire_with(&path, "test", Duration::from_secs(5), || {
            Err(io::Error::new(io::ErrorKind::NotFound, "root moved"))
        });
        assert!(matches!(
            result,
            Err(LockError::Io(ref e)) if e.kind() == io::ErrorKind::NotFound
        ));
        assert!(
            fs::symlink_metadata(&missing_parent).is_err(),
            "acquire_with must not create missing parent directories"
        );
    }

    #[test]
    fn acquire_with_shares_reentrancy_and_contention_with_acquire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let outer = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        // Same thread re-enters without calling the opener.
        let inner = acquire_with(&path, "test", Duration::from_secs(5), || {
            panic!("reentrant acquire_with must not invoke opener")
        })
        .unwrap();
        assert!(inner.file().is_none());

        // Another thread contends against the same inode.
        let path_for_thread = path.clone();
        let contended = thread::spawn(move || {
            acquire_with(&path_for_thread, "test", Duration::from_millis(100), || {
                OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&path_for_thread)
            })
        })
        .join()
        .unwrap();
        assert!(matches!(contended, Err(LockError::Timeout(_))));

        drop(inner);
        drop(outer);
    }

    /// Env var [`a_killed_holder_process_releases_the_lock_to_a_new_process`]'s
    /// re-exec'd children check: `hold:<path>` takes the lock and keeps it
    /// until killed, `take:<path>` acquires it once and exits.
    const DEATH_MODE_VAR: &str = "MV_CORE_LOCK_TEST_DEATH_MODE";

    #[test]
    fn a_killed_holder_process_releases_the_lock_to_a_new_process() {
        // The lock is released only by `LockGuard::drop`, which a killed
        // holder never runs. The kernel closing the dead holder's
        // descriptor must still free the flock, or one crashed process
        // would lock the fleet out until a human deleted the file.
        if let Ok(mode) = std::env::var(DEATH_MODE_VAR) {
            if let Some(path) = mode.strip_prefix("hold:") {
                let path = PathBuf::from(path);
                let _guard = acquire(&path, "test", Duration::from_secs(30)).unwrap();
                fs::write(path.with_extension("ready"), b"").unwrap();
                // Never releases: only the parent's kill ends this child.
                // The deadline only stops an orphan lingering, and exits
                // without running the guard's drop either way.
                thread::sleep(Duration::from_secs(120));
                std::process::exit(3);
            }
            if let Some(path) = mode.strip_prefix("take:") {
                let path = PathBuf::from(path);
                let guard = acquire(&path, "test", Duration::from_secs(10)).unwrap();
                assert!(guard.file().is_some());
                fs::write(path.with_extension("taken"), b"").unwrap();
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let spawn_child = |mode: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("lock::tests::a_killed_holder_process_releases_the_lock_to_a_new_process")
                .arg("--nocapture")
                .env(DEATH_MODE_VAR, format!("{mode}:{}", path.display()))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("failed to spawn helper child process")
        };

        let mut holder = spawn_child("hold");
        let ready = path.with_extension("ready");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready.exists() {
            let exited = holder.try_wait().unwrap();
            if exited.is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let _ = holder.kill();
            let output = holder.wait_with_output().unwrap();
            panic!(
                "holder child never acquired the lock (exit {}); stderr tail:\n{}",
                output.status,
                stderr_tail(&output.stderr, 40)
            );
        }

        // The holder really holds it across processes before it dies.
        let contended = acquire(&path, "test", Duration::from_millis(300));
        assert!(
            matches!(contended, Err(LockError::Timeout(_))),
            "acquired a lock a live separate process holds"
        );

        holder.kill().unwrap();
        let status = holder.wait().unwrap();
        assert!(!status.success(), "holder exited cleanly instead of dying");

        let taker = spawn_child("take").wait_with_output().unwrap();
        assert!(
            taker.status.success(),
            "a new process could not take the dead holder's lock (exit {}); stderr tail:\n{}",
            taker.status,
            stderr_tail(&taker.stderr, 40)
        );
        assert!(path.with_extension("taken").exists());
    }

    #[test]
    fn a_panic_while_holding_releases_the_lock_for_this_and_other_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");

        let path_for_holder = path.clone();
        let relocked_with_own_descriptor = thread::spawn(move || {
            let unwound = std::panic::catch_unwind(|| {
                let _guard = acquire(&path_for_holder, "test", Duration::from_secs(5)).unwrap();
                panic!("holder panics while holding the lock");
            });
            assert!(unwound.is_err());
            // Unwinding dropped the guard, so this thread no longer counts
            // as a holder: acquiring again must open and flock a descriptor
            // of its own rather than hand back a no-op reentrant guard.
            let again = acquire(&path_for_holder, "test", Duration::from_secs(5)).unwrap();
            again.file().is_some()
        })
        .join()
        .unwrap();
        assert!(
            relocked_with_own_descriptor,
            "a panicked guard left its thread marked as still holding the lock"
        );

        let path_for_other = path.clone();
        thread::spawn(move || acquire(&path_for_other, "test", Duration::from_millis(500)))
            .join()
            .unwrap()
            .expect("another thread could not acquire after the holder panicked");
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_path_occupied_by_a_directory_is_an_io_error_and_left_untouched() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inside"), b"keep me\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

        match acquire(&path, "test", Duration::from_secs(5)) {
            Err(LockError::Io(err)) => {
                assert_eq!(err.raw_os_error(), Some(Errno::ISDIR.raw_os_error()));
            }
            Ok(_guard) => panic!("acquired a lock on a directory"),
            Err(other) => panic!("expected an io error, got {other:?}"),
        }

        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(path.join("inside")).unwrap(), b"keep me\n");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        // A refused open must not leave the path marked as held, or the
        // next acquire would "re-enter" without ever taking a lock.
        fs::remove_file(path.join("inside")).unwrap();
        fs::remove_dir(&path).unwrap();
        let guard = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        assert!(guard.file().is_some());
    }

    /// Wait until `count` waiters are queued on `path`.
    fn wait_for_tickets(path: &Path, count: usize) {
        let dir = path.with_extension("lock.queue");
        let deadline = Instant::now() + Duration::from_secs(60);
        while tickets(&dir).count() < count {
            assert!(Instant::now() < deadline, "waiter {count} never queued");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Revert: have `acquire_fair` take no ticket and whichever waiter polls
    /// first after the release gets the lock.
    #[test]
    fn fair_waiters_get_the_lock_in_the_order_they_asked() {
        const WAITERS: usize = 6;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.lock");
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        let held = acquire_fair(&path, "test", Duration::from_secs(5)).unwrap();
        let mut waiters = Vec::new();
        for waiter in 0..WAITERS {
            let (path_for_thread, order) = (path.clone(), std::sync::Arc::clone(&order));
            waiters.push(thread::spawn(move || {
                let _guard =
                    acquire_fair(&path_for_thread, "test", Duration::from_secs(60)).unwrap();
                order.lock().unwrap().push(waiter);
            }));
            wait_for_tickets(&path, waiter + 1);
        }
        drop(held);
        for waiter in waiters {
            waiter.join().unwrap();
        }

        assert_eq!(*order.lock().unwrap(), (0..WAITERS).collect::<Vec<_>>());
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["fleet.lock"], "no queue is left behind");
    }

    #[test]
    fn a_fair_waiter_times_out_like_any_other_and_leaves_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.lock");
        let _held = acquire(&path, "test", Duration::from_secs(5)).unwrap();

        for timeout in [Duration::ZERO, Duration::from_millis(120)] {
            let path_for_thread = path.clone();
            let (result, waited) = thread::spawn(move || {
                let started = Instant::now();
                let result = acquire_fair(&path_for_thread, "test", timeout).map(drop);
                (result, started.elapsed())
            })
            .join()
            .unwrap();
            match result {
                Err(LockError::Timeout(error)) => {
                    assert_eq!(error.path, path);
                    assert_eq!(error.timeout, timeout);
                }
                other => panic!("expected a timeout error, got {other:?}"),
            }
            assert!(waited >= timeout, "{waited:?}");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_fair_acquire_is_reentrant_and_queues_no_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.lock");
        let outer = acquire(&path, "test", Duration::from_secs(5)).unwrap();
        let inner = acquire_fair(&path, "test", Duration::ZERO).unwrap();
        assert!(inner.file().is_none());
        drop(inner);
        drop(outer);
    }

    /// A ticket ahead of every other, last touched `idle` ago, and flocked
    /// as a live waiter's is when `held`.
    fn ticket_ahead(path: &Path, idle: Duration, held: bool) -> (File, PathBuf) {
        let queue = path.with_extension("lock.queue");
        fs::create_dir_all(&queue).unwrap();
        let ticket = queue.join("1");
        let file = File::create(&ticket).unwrap();
        file.set_modified(SystemTime::now() - idle).unwrap();
        if held {
            flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        }
        (file, ticket)
    }

    /// Revert: count every ticket as live and a killed or stopped waiter
    /// holds up everybody behind it until they time out.
    #[test]
    fn a_dead_or_stopped_waiter_holds_nobody_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.lock");
        // Long enough that only skipping the ticket explains an early return.
        let patient = Duration::from_secs(600);

        let (_file, dead) = ticket_ahead(&path, Duration::from_secs(2), false);
        drop(acquire_fair(&path, "test", patient).unwrap());
        assert!(!dead.exists(), "a dead waiter's ticket is removed");

        let (_file, stopped) = ticket_ahead(&path, Duration::from_secs(3600), true);
        drop(acquire_fair(&path, "test", patient).unwrap());
        assert!(stopped.exists(), "a stopped waiter keeps its ticket");
    }

    /// Revert: skip the queue check once the deadline has passed and the
    /// later waiter takes the free lock from the live one ahead of it.
    #[test]
    fn a_waiter_at_its_deadline_never_overtakes_a_live_one_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.lock");
        let (file, ahead) = ticket_ahead(&path, Duration::ZERO, true);
        for timeout in [Duration::ZERO, Duration::from_millis(300)] {
            let started = Instant::now();
            match acquire_fair(&path, "test", timeout) {
                Err(LockError::Timeout(error)) => assert_eq!(error.timeout, timeout),
                Ok(_guard) => panic!("took the lock from the waiter ahead"),
                Err(other) => panic!("expected a timeout error, got {other:?}"),
            }
            assert!(started.elapsed() >= timeout, "{:?}", started.elapsed());
            assert!(ahead.exists());
        }

        // The lock was free all along: only the ticket was in the way.
        fs::remove_file(&ahead).unwrap();
        drop(file);
        let guard = acquire_fair(&path, "test", Duration::ZERO).unwrap();
        assert!(guard.file().is_some());
    }

    #[test]
    fn a_long_hold_reports_its_phases_and_a_short_one_nothing() {
        let began = Instant::now();
        let at = |seconds| began + Duration::from_secs(seconds);
        let timer = HoldTimer {
            phases: vec![("admission", at(0)), ("record", at(2)), ("pane", at(3))],
        };
        let path = Path::new("/state/dispatch.lock");
        assert_eq!(timer.report(path, at(10), LONG_HOLD), None);
        assert_eq!(
            timer.report(path, at(14), LONG_HOLD).as_deref(),
            Some(
                "/state/dispatch.lock was held for 14.0s, longest in pane \
                 (admission 2.0s, record 1.0s, pane 11.0s)"
            )
        );
    }

    #[test]
    fn only_the_outermost_timed_hold_collects_phases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.lock");
        let phases = || {
            HOLD_TIMERS.with(|timers| {
                timers.borrow().get(&path).map(|timer| {
                    let names = timer.phases.iter().map(|(phase, _)| *phase);
                    names.collect::<Vec<_>>()
                })
            })
        };
        enter_hold_phase(&path, "not held");
        assert_eq!(phases(), None);

        let lock = || acquire(&path, "test", Duration::from_secs(5)).unwrap();
        let outer = time_hold(lock(), &path, "admission");
        let inner = time_hold(lock(), &path, "inner");
        enter_hold_phase(&path, "pane");
        drop(inner);
        assert_eq!(phases(), Some(vec!["admission", "pane"]));
        drop(outer);
        assert_eq!(phases(), None);
        // The lock itself is free again.
        assert!(lock().file().is_some());
    }
}

#[cfg(all(test, windows))]
mod windows_tests;
