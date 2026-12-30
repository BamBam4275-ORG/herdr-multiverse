//! Cross-process Windows locking. All children are this test binary, with
//! bounded waits and kill/reap on failure. No fleet executable is invoked.
#![cfg(windows)]

use mv_core::lock::{acquire, open_lock_file, LockError};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CHILD_MODE: &str = "MV_WINDOWS_LOCK_TEST_MODE";
const CHILD_ROOT: &str = "MV_WINDOWS_LOCK_TEST_ROOT";
const BOUND: Duration = Duration::from_secs(15);
const TIMEOUT: Duration = Duration::from_secs(5);

struct Helper(Child);

impl Helper {
    fn start(root: &Path, mode: &str) -> Self {
        Self(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lock_process_helper", "--nocapture"])
                .env(CHILD_MODE, mode)
                .env(CHILD_ROOT, root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn ready(&mut self, path: &Path) {
        let deadline = Instant::now() + BOUND;
        while !path.exists() {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "helper exited before ready"
            );
            assert!(Instant::now() < deadline, "helper never reported ready");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(&mut self) {
        let deadline = Instant::now() + BOUND;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "helper failed: {status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "helper failed to exit within bound"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill(&mut self) {
        self.0.kill().unwrap();
        assert!(!self.0.wait().unwrap().success(), "holder was not killed");
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + BOUND;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "helper's start/release signal never arrived"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// A subprocess entry point. The parent tests fail if its acquire times out,
/// a counter read is damaged, or a signal fails to arrive within BOUND.
#[test]
fn lock_process_helper() {
    let Some(mode) = std::env::var_os(CHILD_MODE) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(CHILD_ROOT).unwrap());
    let path = root.join("fleet.lock");
    match mode.to_str().unwrap() {
        "counter-a" | "counter-b" => {
            fs::write(root.join(&mode).with_extension("ready"), b"ready").unwrap();
            wait_for(&root.join("go"));
            for _ in 0..40 {
                let _held = acquire(&path, "counter", TIMEOUT).unwrap();
                let counter = root.join("counter");
                let value: u64 = fs::read_to_string(&counter).unwrap().parse().unwrap();
                // Stretch the critical section so a broken lock loses updates.
                thread::sleep(Duration::from_millis(2));
                fs::write(counter, (value + 1).to_string()).unwrap();
            }
        }
        "hold" => {
            let held = acquire(&path, "holder", TIMEOUT).unwrap();
            let mut file = held.file().unwrap();
            file.set_len(0).unwrap();
            file.write_all(b"separate process holder").unwrap();
            fs::write(root.join("hold.ready"), b"ready").unwrap();
            wait_for(&root.join("release"));
        }
        "shared" => {
            let file = open_lock_file(&path).unwrap();
            assert!(mv_win::try_lock_shared(&file).unwrap());
            fs::write(root.join("shared.ready"), b"ready").unwrap();
            wait_for(&root.join("release"));
            mv_win::unlock(&file).unwrap();
        }
        "take" => {
            let _held = acquire(&path, "taker", TIMEOUT).unwrap();
            fs::write(root.join("taken"), b"taken").unwrap();
        }
        other => panic!("unknown helper mode: {other}"),
    }
}

/// Fails if two processes enter the critical section together: their final
/// counter would be below the exact sum, or a read would see torn bytes.
#[test]
fn two_processes_increment_without_lost_updates() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("counter"), b"0").unwrap();
    let mut first = Helper::start(dir.path(), "counter-a");
    let mut second = Helper::start(dir.path(), "counter-b");
    first.ready(&dir.path().join("counter-a.ready"));
    second.ready(&dir.path().join("counter-b.ready"));
    fs::write(dir.path().join("go"), b"go").unwrap();
    first.finish();
    second.finish();
    assert_eq!(
        fs::read_to_string(dir.path().join("counter")).unwrap(),
        "80"
    );
}

/// Fails if a live separate holder is not exclusive, diagnostics are locked
/// away, busy is final without polling, or death leaves the lock held beyond
/// the taker's five-second acquisition deadline.
#[test]
fn a_killed_holder_releases_to_a_new_process_within_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.lock");
    let mut holder = Helper::start(dir.path(), "hold");
    holder.ready(&dir.path().join("hold.ready"));
    assert_eq!(fs::read(&path).unwrap(), b"separate process holder");
    let mut observer = fs::OpenOptions::new().write(true).open(&path).unwrap();
    observer.set_len(0).unwrap();
    observer.write_all(b"updated by observer").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"updated by observer");
    drop(observer);
    let timeout = Duration::from_millis(200);
    let started = Instant::now();
    assert!(
        matches!(acquire(&path, "other", timeout), Err(LockError::Timeout(_))),
        "a live process did not exclude another process"
    );
    assert!(
        started.elapsed() >= timeout,
        "busy was treated as a final answer"
    );
    holder.kill();
    let mut taker = Helper::start(dir.path(), "take");
    taker.finish();
    assert!(
        dir.path().join("taken").exists(),
        "taker did not acquire after death"
    );
}

/// Fails if shared holders exclude one another, exclusive ignores a separate
/// shared holder, or an explicit child unlock leaves the range locked.
#[test]
fn shared_process_holder_allows_shared_but_excludes_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.lock");
    let mut holder = Helper::start(dir.path(), "shared");
    holder.ready(&dir.path().join("shared.ready"));
    let file = open_lock_file(&path).unwrap();
    assert!(mv_win::try_lock_shared(&file).unwrap());
    assert!(!mv_win::try_lock_exclusive(&open_lock_file(&path).unwrap()).unwrap());
    mv_win::unlock(&file).unwrap();
    fs::write(dir.path().join("release"), b"release").unwrap();
    holder.finish();
    assert!(acquire(&path, "other", TIMEOUT).is_ok());
}
