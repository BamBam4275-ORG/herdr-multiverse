//! Reentrant, thread-local-aware `flock` (LOCK_EX|LOCK_NB, bounded poll
//! and timeout) over `rustix::fs`.
//!
//! Mirrors `accounts._locked_path` (`accounts.py:2801-2869`): `flock` locks
//! an *open file description*, not a process, so a second exclusive
//! acquisition from this same process on a fresh descriptor would block
//! against the first one forever rather than seeing "I already hold this."
//! A thread-local set of currently-held lock paths makes re-entering a lock
//! this thread already holds a no-op instead of a self-deadlock — only the
//! outermost [`acquire`] call opens a descriptor and flocks it, and only
//! that call's [`LockGuard`] actually unlocks on drop. This is per-*thread*,
//! not per-process or global: two independent threads (or two processes)
//! still block on each other for real.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;

/// The one conservative, process-wide default timeout every named lock in
/// the Python original uses unless a caller asks for a shorter one in
/// tests. Mirrors `accounts.LOCK_ACQUIRE_TIMEOUT_SECONDS`.
pub const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

const POLL_INTERVAL: Duration = Duration::from_millis(50);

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
    static HELD_LOCKS: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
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
    path: PathBuf,
}

impl LockGuard {
    /// The open, flocked lock file this guard holds, or `None` for a
    /// reentrant guard (one acquired while this thread already held the
    /// lock), which opened no descriptor of its own.
    ///
    /// Write lock-file diagnostics (a holder PID, say) through this
    /// descriptor rather than by path: the descriptor is the file the lock
    /// was actually taken on, while the path can have been swapped for a
    /// symlink since. The file was opened for append, so truncate it
    /// (`set_len(0)`) before writing to replace its contents.
    pub fn file(&self) -> Option<&File> {
        self.held.as_ref().map(|held| &held.file)
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            let _ = flock(&held.file, FlockOperation::Unlock);
            HELD_LOCKS.with(|locks| {
                locks.borrow_mut().remove(&held.path);
            });
        }
    }
}

/// Acquire an exclusive, reentrant lock on `path`, polling every 50ms up to
/// `timeout`. `lock_name` names the lock in a timeout's error message only
/// (`"project"`, `"worktree"`, …) — it is not part of the lock's identity,
/// which is `path` alone.
///
/// Creates `path`'s parent directory (mode `0700`) if it does not already
/// exist, the same way `_locked_path` does before ever trying to open the
/// lock file itself.
pub fn acquire(path: &Path, lock_name: &str, timeout: Duration) -> Result<LockGuard, LockError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        set_owner_only(parent)?;
    }

    acquire_with(path, lock_name, timeout, || open_lock_file(path))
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
    let path = path.to_path_buf();
    let already_held = HELD_LOCKS.with(|locks| locks.borrow().contains(&path));
    if already_held {
        return Ok(LockGuard { held: None });
    }

    let file = open()?;

    HELD_LOCKS.with(|locks| {
        locks.borrow_mut().insert(path.clone());
    });

    match flock_file(file, &path, lock_name, timeout) {
        Ok(file) => Ok(LockGuard {
            held: Some(HeldLock { file, path }),
        }),
        Err(err) => {
            HELD_LOCKS.with(|locks| {
                locks.borrow_mut().remove(&path);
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
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(parent)?;
        }
        open_lock_file(path)
    })
}

fn flock_file(
    file: File,
    path: &Path,
    lock_name: &str,
    timeout: Duration,
) -> Result<File, LockError> {
    let deadline = Instant::now() + timeout;
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(file),
            // `EWOULDBLOCK` and `EAGAIN` are the same value on every target
            // this workspace builds for, so matching both is a redundant
            // pattern the compiler rejects; `EAGAIN` alone covers both.
            // `EACCES` is included because some systems with mandatory
            // locking enabled can also report a held `flock` that way.
            Err(Errno::AGAIN) | Err(Errno::ACCESS) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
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
            Err(errno) => return Err(io::Error::from(errno).into()),
        }
    }
}

/// Open (creating if needed) the lock file itself, refusing to follow a
/// symlink at `path` on unix (`O_NOFOLLOW`, which fails with `ELOOP`), so a
/// symlink swapped in after a caller's own lexical check cannot redirect
/// the lock — or its mode change — onto another file. The `0600` mode is
/// applied to the opened descriptor (`fchmod`), never by path, and is
/// best-effort: a filesystem that refuses it still gets a working lock.
///
/// The file is opened read + append and is neither truncated nor locked
/// here: [`acquire`] flocks it, and a caller that keeps its own lock
/// (`mv-state`'s non-blocking sweep lock, say) can reuse this opener and
/// then truncate (`set_len(0)`) before writing a marker through the
/// returned descriptor. Missing parent directories are not created.
#[cfg(unix)]
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    use rustix::fs::{fchmod, Mode, OFlags};
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let _ = fchmod(&file, Mode::from_raw_mode(0o600));
    Ok(file)
}

/// Open (creating if needed) the lock file itself, read + append; see the
/// unix variant for the symlink refusal and `0600` mode applied there.
#[cfg(not(unix))]
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
}

#[cfg(unix)]
fn set_owner_only(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_owner_only(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
