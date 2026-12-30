//! Windows behavior tests. Each assertion names the regression it detects.

use super::*;
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::io::AsHandle;
use std::sync::mpsc;

fn private_root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    mv_win::create_private_dir(&dir.path().join("state")).unwrap();
    dir
}

fn path(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("state/fleet.lock")
}

/// Fails for whole-file locking, missing truncation access or a loose new DACL.
#[test]
fn diagnostic_text_is_readable_and_rewritable_under_a_private_hold() {
    let dir = private_root();
    let path = path(&dir);
    let held = acquire(&path, "test", Duration::ZERO).unwrap();
    let mut file = held.file().unwrap();
    file.write_all(b"old holder text").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"old holder text");
    file.set_len(0).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    let facts = mv_win::access_facts(file.as_handle()).unwrap();
    assert!(facts.private, "the lock was not private from creation");
    assert_eq!(facts.owner, mv_win::Owner::CurrentUser);
    assert_eq!(file.metadata().unwrap().len(), 3, "locking grew the file");
}

/// Fails if a spelling becomes a second lock key, opens again or queues on reentry.
#[test]
fn case_verbatim_and_hard_link_aliases_reenter_without_calling_the_opener() {
    let dir = private_root();
    let path = path(&dir);
    let outer = acquire(&path, "test", Duration::ZERO).unwrap();
    let verbatim = fs::canonicalize(&path).unwrap();
    let ordinary = PathBuf::from(verbatim.to_str().unwrap().trim_start_matches(r"\\?\"));
    let upper = ordinary.with_file_name("FLEET.LOCK");
    let lower = PathBuf::from(ordinary.to_str().unwrap().to_ascii_lowercase());
    let hard_link = path.with_file_name("alias.lock");
    fs::hard_link(&path, &hard_link).unwrap();
    for alias in [ordinary, lower, upper, verbatim, hard_link] {
        let inner = acquire_with(&alias, "test", Duration::ZERO, || {
            panic!("an alias called its opener instead of reentering")
        })
        .unwrap();
        assert!(inner.file().is_none(), "an alias took a second OS hold");
    }
    let inner = acquire_fair(&path, "test", Duration::ZERO).unwrap();
    assert!(inner.file().is_none());
    assert!(
        !path.with_extension("lock.queue").exists(),
        "reentry queued"
    );
    drop(outer);
    assert!(acquire(&path, "test", Duration::ZERO)
        .unwrap()
        .file()
        .is_some());
}

/// Fails if a missing path gets a lexical key or acquire_with creates missing parents.
#[test]
fn missing_path_uses_the_created_identity_and_a_refused_opener_creates_nothing() {
    let dir = private_root();
    let missing = dir.path().join("missing/parent/lock");
    assert!(matches!(
        acquire_with(&missing, "test", Duration::ZERO, || Err(io::Error::new(
            io::ErrorKind::NotFound,
            "refused opener"
        ))),
        Err(LockError::Io(_))
    ));
    assert!(!dir.path().join("missing").exists());
    let held = acquire(&missing, "test", Duration::ZERO).unwrap();
    assert!(
        held.file().is_some(),
        "missing path got a fictional held key"
    );
    assert!(acquire(&missing, "test", Duration::ZERO)
        .unwrap()
        .file()
        .is_none());
    let first_parent = dir.path().join("missing");
    for parent in [missing.parent().unwrap(), first_parent.as_path()] {
        let handle = mv_win::open_for_access_query(parent).unwrap();
        assert!(mv_win::access_facts(handle.as_handle()).unwrap().private);
    }
}

/// Fails if tightening an existing folder takes away the access that files in
/// it inherited from there, or leaves new files in it without a usable list.
#[test]
fn a_lock_in_an_ordinary_folder_leaves_the_files_there_usable() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("ordinary");
    fs::create_dir_all(folder.join("sub")).unwrap();
    let old = [folder.join("old"), folder.join("sub/old")];
    for file in &old {
        fs::write(file, "old").unwrap();
    }
    let is_private = |path: &Path| {
        let handle = mv_win::open_for_access_query(path).unwrap();
        mv_win::access_facts(handle.as_handle()).unwrap().private
    };
    assert!(!is_private(&folder), "the fixture has nothing to tighten");
    let held = acquire(&folder.join("lock"), "test", Duration::ZERO).unwrap();
    assert!(is_private(&folder));
    for file in &old {
        assert_eq!(fs::read(file).unwrap(), b"old");
        fs::write(file, "changed").unwrap();
    }
    fs::write(folder.join("new"), "new").unwrap();
    assert_eq!(fs::read(folder.join("new")).unwrap(), b"new");
    drop(held);
}

/// Fails if existing Everyone write access survives or tightening changes identity/bytes.
#[test]
fn existing_loose_lock_is_tightened_without_replacing_or_truncating_it() {
    let dir = private_root();
    let path = path(&dir);
    let mut existing = mv_win::create_private_file(&path).unwrap();
    existing.write_all(b"keep diagnostics").unwrap();
    let before = mv_win::file_identity(existing.as_handle()).unwrap();
    let status = std::process::Command::new("icacls")
        .arg(&path)
        .args(["/grant", "*S-1-1-0:(W)"])
        .status()
        .unwrap();
    assert!(status.success(), "could not construct a loose lock fixture");
    assert!(!mv_win::access_facts(existing.as_handle()).unwrap().private);
    let held = acquire(&path, "test", Duration::ZERO).unwrap();
    let file = held.file().unwrap();
    assert!(
        mv_win::access_facts(file.as_handle()).unwrap().private,
        "existing Everyone write access survived the open"
    );
    assert_eq!(mv_win::file_identity(file.as_handle()).unwrap(), before);
    assert_eq!(fs::read(&path).unwrap(), b"keep diagnostics");
}

/// Fails for per-process reentry, an early timeout, or a held key left after timeout.
#[test]
fn another_thread_times_out_then_acquires_after_release_without_a_stale_key() {
    let dir = private_root();
    let path = path(&dir);
    let held = acquire(&path, "test", Duration::ZERO).unwrap();
    let (tx, rx) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let other = thread::spawn(move || {
        let started = Instant::now();
        let timeout = Duration::from_millis(150);
        match acquire(&path, "other", timeout) {
            Err(LockError::Timeout(error)) => {
                assert_eq!(error.timeout, timeout);
                assert_eq!(error.lock_name, "other");
                assert_eq!(error.path, path);
            }
            _ => panic!("a held lock did not time out in another thread"),
        }
        assert!(started.elapsed() >= timeout, "busy was treated as final");
        tx.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        let next = acquire(&path, "other", Duration::from_secs(5)).unwrap();
        assert!(next.file().is_some(), "timeout left the thread marked held");
    });
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    drop(held);
    release.send(()).unwrap();
    other.join().unwrap();
}

/// Fails if unwind leaks either the OS hold or its thread-local key.
#[test]
fn panic_releases_the_lock_and_clears_thread_reentry() {
    let dir = private_root();
    let path = path(&dir);
    let for_thread = path.clone();
    thread::spawn(move || {
        let unwind = std::panic::catch_unwind(|| {
            let _held = acquire(&for_thread, "test", Duration::ZERO).unwrap();
            panic!("test unwind");
        });
        assert!(unwind.is_err());
        assert!(
            acquire(&for_thread, "test", Duration::from_secs(5))
                .unwrap()
                .file()
                .is_some(),
            "panic left a stale key"
        );
    })
    .join()
    .unwrap();
    assert!(acquire(&path, "test", Duration::from_secs(5)).is_ok());
}

/// Fails if a replacement inherits the old path-based reentry hold.
#[test]
fn replacement_is_a_new_identity_even_while_the_old_guard_is_held() {
    let dir = private_root();
    let path = path(&dir);
    let old = acquire(&path, "test", Duration::ZERO).unwrap();
    fs::rename(&path, path.with_extension("old")).unwrap();
    let new = acquire(&path, "test", Duration::ZERO).unwrap();
    assert!(
        new.file().is_some(),
        "a replacement reentered the old object"
    );
    assert_ne!(
        mv_win::file_identity(old.file().unwrap().as_handle()).unwrap(),
        mv_win::file_identity(new.file().unwrap().as_handle()).unwrap()
    );
}

/// Fails if a waiter grants the old object after its name is replaced or removed.
#[test]
fn replaced_or_removed_names_are_refused_after_waiting_on_the_old_file() {
    for replacement in [false, true] {
        let dir = private_root();
        let path = path(&dir);
        let held = open_lock_file(&path).unwrap();
        assert!(platform::try_lock_exclusive(&held).unwrap());
        let opened = open_lock_file(&path).unwrap();
        let waiting_path = path.clone();
        let (tx, rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            // This is the state immediately before the shared poll loop.
            tx.send(()).unwrap();
            flock_file(opened, &waiting_path, "test", Duration::from_secs(5), None)
        });
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        fs::rename(&path, path.with_extension("old")).unwrap();
        let _new = replacement.then(|| mv_win::create_private_file(&path).unwrap());
        platform::unlock(&held).unwrap();
        assert!(
            matches!(waiter.join().unwrap(), Err(LockError::Io(_))),
            "granted a hold on an object no longer named by the path"
        );
    }
}

fn ahead(path: &Path, idle: Duration, held: bool) -> (File, PathBuf) {
    let queue = path.with_extension("lock.queue");
    platform::create_private_dir(&queue).unwrap();
    let path = queue.join("1");
    let file = platform::create_ticket(&path).unwrap();
    file.set_modified(SystemTime::now() - idle).unwrap();
    if held {
        assert!(platform::try_lock_exclusive(&file).unwrap());
    }
    (file, path)
}

/// Fails for a cached busy result, delayed deletion or removal of a replacement ticket.
#[test]
fn busy_ticket_is_polled_again_and_a_dead_open_ticket_can_be_replaced_immediately() {
    let dir = private_root();
    let path = path(&dir);
    let (file, before) = ahead(&path, Duration::from_secs(2), true);
    let ticket = Ticket::take(&path).unwrap();
    assert!(!ticket.is_first(), "one busy probe was taken as dead");
    thread::sleep(POLL_INTERVAL);
    assert!(
        !ticket.is_first(),
        "a live ticket was removed on a later poll"
    );
    assert!(before.exists());
    platform::unlock(&file).unwrap();
    assert!(ticket.is_first(), "busy was cached instead of reprobed");
    assert!(!before.exists(), "dead open ticket still occupies the name");
    let new = platform::create_ticket(&before).unwrap();
    assert_ne!(
        mv_win::file_identity(file.as_handle()).unwrap(),
        mv_win::file_identity(new.as_handle()).unwrap()
    );
    assert!(
        platform::remove_ticket(&before, &file).is_err(),
        "cleanup of an old ticket removed its replacement"
    );
    platform::remove_ticket(&before, &new).unwrap();
    drop(ticket);
}

/// Fails if an old held ticket blocks forever or is deleted as dead.
#[test]
fn stopped_waiter_is_passed_but_keeps_its_ticket() {
    let dir = private_root();
    let path = path(&dir);
    let (_held, before) = ahead(&path, Duration::from_secs(3600), true);
    let ticket = Ticket::take(&path).unwrap();
    assert!(ticket.is_first(), "stopped waiter prevented progress");
    assert!(before.exists(), "stopped live ticket was deleted");
}

/// Fails if the deadline bypasses queue order or leaves a timed-out ticket behind.
#[test]
fn deadline_never_overtakes_a_live_ticket_and_timeout_cleans_its_own_ticket() {
    let dir = private_root();
    let path = path(&dir);
    let (file, before) = ahead(&path, Duration::ZERO, true);
    for timeout in [Duration::ZERO, Duration::from_millis(120)] {
        assert!(
            matches!(
                acquire_fair(&path, "test", timeout),
                Err(LockError::Timeout(_))
            ),
            "a late waiter took the free lock from the live ticket ahead"
        );
        assert!(before.exists());
        assert_eq!(
            tickets(before.parent().unwrap()).count(),
            1,
            "timeout left its own ticket behind"
        );
    }
    platform::remove_ticket(&before, &file).unwrap();
    assert!(acquire_fair(&path, "test", Duration::ZERO).is_ok());
}

/// Fails if positive ticket observations do not determine FIFO order or cleanup leaks.
#[test]
fn fair_waiters_acquire_in_order_and_remove_the_queue() {
    let dir = private_root();
    let path = path(&dir);
    let held = acquire(&path, "test", Duration::ZERO).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut waiters = Vec::new();
    for number in 0..4 {
        let (path, tx) = (path.clone(), tx.clone());
        let queue = path.with_extension("lock.queue");
        waiters.push(thread::spawn(move || {
            let _held = acquire_fair(&path, "test", Duration::from_secs(15)).unwrap();
            tx.send(number).unwrap();
        }));
        let deadline = Instant::now() + Duration::from_secs(10);
        while tickets(&queue).count() < number + 1 {
            assert!(
                Instant::now() < deadline,
                "a waiter never created its ticket"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    drop(held);
    for number in 0..4 {
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(15)).unwrap(),
            number,
            "a waiter overtook an earlier ticket"
        );
    }
    for waiter in waiters {
        waiter.join().unwrap();
    }
    assert!(
        !path.with_extension("lock.queue").exists(),
        "queue was not cleaned"
    );
}

/// Fails if reentry owns a timer or prevents the outer hold from clearing its phases.
#[test]
fn only_the_outer_timed_guard_collects_phases() {
    let dir = private_root();
    let path = path(&dir);
    let outer = time_hold(
        acquire(&path, "test", Duration::ZERO).unwrap(),
        &path,
        "first",
    );
    let inner = time_hold(
        acquire(&path, "test", Duration::ZERO).unwrap(),
        &path,
        "inner",
    );
    enter_hold_phase(&path, "last");
    drop(inner);
    HOLD_TIMERS.with(|timers| {
        let timers = timers.borrow();
        let phases: Vec<_> = timers[&path].phases.iter().map(|(name, _)| *name).collect();
        assert_eq!(phases, ["first", "last"], "reentry started a second timer");
    });
    drop(outer);
    HOLD_TIMERS.with(|timers| assert!(!timers.borrow().contains_key(&path)));
}

/// Fails if timing an empty guard creates any filesystem state.
#[test]
fn timing_and_empty_guard_access_do_not_touch_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing/lock");
    let guard = LockGuard { held: None };
    assert!(guard.file().is_none());
    let timed = time_hold(guard, &path, "test");
    enter_hold_phase(&path, "next");
    drop(timed);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Fails if either a directory or a junction is accepted as a regular lock,
/// or refusal changes the contents at the junction target.
#[test]
fn directory_and_junction_lock_paths_refuse_without_touching_the_target() {
    let dir = private_root();
    let state = dir.path().join("state");
    let target = state.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("marker"), b"keep").unwrap();
    let status = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J", "junction", "target"])
        .current_dir(&state)
        .status()
        .unwrap();
    assert!(status.success(), "could not construct junction fixture");
    for path in [target.clone(), state.join("junction")] {
        assert!(
            matches!(
                acquire(&path, "test", Duration::ZERO),
                Err(LockError::Io(_))
            ),
            "a nonregular lock was accepted"
        );
    }
    assert_eq!(fs::read(target.join("marker")).unwrap(), b"keep");
}

/// Fails if the sidecar opener tightens an existing parent or inherits its
/// loose DACL onto the lock file. The fixture must first prove it is loose.
#[test]
fn sidecar_preserves_existing_parent_access_and_creates_private_missing_parents() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("existing");
    fs::create_dir(&parent).unwrap();
    let query = mv_win::open_for_access_query(&parent).unwrap();
    let before = mv_win::access_facts(query.as_handle()).unwrap();
    assert!(
        !before.private,
        "fixture parent unexpectedly has a protected private DACL"
    );
    let held = acquire_sidecar_preserving_parent(&parent.join("sidecar.lock"), "test").unwrap();
    assert_eq!(mv_win::access_facts(query.as_handle()).unwrap(), before);
    assert!(
        mv_win::access_facts(held.file().unwrap().as_handle())
            .unwrap()
            .private
    );
    let missing = dir.path().join("missing/child/sidecar.lock");
    let _held = acquire_sidecar_preserving_parent(&missing, "test").unwrap();
    let missing_parent = dir.path().join("missing");
    for parent in [missing.parent().unwrap(), missing_parent.as_path()] {
        let query = mv_win::open_for_access_query(parent).unwrap();
        assert!(mv_win::access_facts(query.as_handle()).unwrap().private);
    }
}
