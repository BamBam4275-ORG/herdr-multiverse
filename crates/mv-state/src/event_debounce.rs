//! Which events of the Herdr plugin may start a reconcile: one per task and
//! time window, however many arrive at once.
//!
//! `scripts/reconcile-event.sh` keeps the same stamps, at the same path and in
//! the same format, so either side sees what the other did. The locks differ:
//! the script has a pid file per task, this module one kernel lock for the
//! folder, which ends with its process. The script would take any file named
//! `task-*` for its own, so the lock has another name. Between the two sides
//! only the stamp counts, so a script and a command that start in the same
//! instant can both go ahead. Reconcile then still records an outcome once.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mv_core::atomic::write_atomic;
use mv_core::lock::{acquire, LockError};

const FOLDER: &str = "reconcile-event";
const LOCK: &str = "debounce.lock";

/// The lock is held for the few file operations of [`claim`] only. A holder
/// that takes longer than this is stopped, not busy.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// How long files stay after their last change. A stamp is useless once its
/// window has passed.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether the caller may reconcile for `task` now. After `true` the next
/// `window` seconds belong to it, and every other call for the task gets
/// `false`. A window of 0 is always `true` and leaves nothing behind.
///
/// Also `false` when the lock stays taken: a wake that is lost costs less than
/// a second reconcile.
pub fn claim(state_dir: &Path, task: &str, window: u64) -> io::Result<bool> {
    claim_within(state_dir, task, window, LOCK_WAIT)
}

fn claim_within(state_dir: &Path, task: &str, window: u64, wait: Duration) -> io::Result<bool> {
    if window == 0 {
        return Ok(true);
    }
    let folder = state_dir.join(FOLDER);
    let _lock = match acquire(&folder.join(LOCK), "event debounce", wait) {
        Ok(lock) => lock,
        Err(LockError::Timeout(_)) => return Ok(false),
        Err(LockError::Io(error)) => return Err(error),
    };
    let stamp = folder.join(stamp_name(task));
    let now = SystemTime::now();
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    // A stamp from the future says nothing: the clock was set back.
    let age = seconds.checked_sub(last_claim(&stamp));
    if age.is_some_and(|age| age < window) {
        return Ok(false);
    }
    write_atomic(&stamp, format!("{seconds}\n").as_bytes())?;
    remove_old(&folder, now);
    Ok(true)
}

/// The digits of `text` as a number; `None` for anything else, a sign and a
/// number that is too large included.
pub fn whole_number(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn stamp_name(task: &str) -> String {
    let key: String = task
        .bytes()
        .map(|byte| match byte {
            b'_' | b'.' | b'-' => char::from(byte),
            _ if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '_',
        })
        .collect();
    format!("task-{key}.stamp")
}

/// The time in the first line of `stamp`, in seconds since 1970; 0 when it is
/// missing or holds anything else.
fn last_claim(stamp: &Path) -> u64 {
    let text = fs::read(stamp).unwrap_or_default();
    let first = text.split(|byte| *byte == b'\n').next();
    first
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(whole_number)
        .unwrap_or(0)
}

/// Removes the stamps of finished tasks, and what a killed event left: the
/// files of the script begin with `task-` too, and those of [`write_atomic`]
/// with `.tmp`. Best effort, as nothing depends on it.
fn remove_old(folder: &Path, now: SystemTime) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("task-") && !name.starts_with(".tmp") {
            continue;
        }
        let is_old = entry.metadata().is_ok_and(|meta| {
            let changed = meta.modified().unwrap_or(now);
            let age = now.duration_since(changed).unwrap_or_default();
            meta.is_file() && age >= KEEP
        });
        if is_old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{assert_mode, set_modified};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Barrier;
    use std::thread;
    use std::time::Instant;

    const TASK: &str = "20261204-critic-aaaaaa";

    fn seconds() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// A state directory whose stamp for [`TASK`] holds `text`.
    fn stamped(text: &str) -> (tempfile::TempDir, PathBuf) {
        let state = tempfile::tempdir().unwrap();
        let folder = state.path().join("reconcile-event");
        fs::create_dir(&folder).unwrap();
        let stamp = folder.join("task-20261204-critic-aaaaaa.stamp");
        fs::write(&stamp, text).unwrap();
        (state, stamp)
    }

    /// Fails if the window is not per task, if 0 does not switch it off, or if
    /// the script could not read the stamp or would take the lock for its own.
    #[test]
    fn one_claim_per_task_and_window_leaves_the_stamp_of_the_script() {
        let state = tempfile::tempdir().unwrap();
        assert!(claim(state.path(), TASK, 0).unwrap());
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);

        let before = seconds();
        assert!(claim(state.path(), TASK, 60).unwrap());
        assert!(!claim(state.path(), TASK, 60).unwrap());
        assert!(claim(state.path(), "w1:p7/é", 60).unwrap());
        assert!(claim(state.path(), TASK, 0).unwrap());

        let folder = state.path().join("reconcile-event");
        let stamp = folder.join("task-20261204-critic-aaaaaa.stamp");
        let text = fs::read_to_string(&stamp).unwrap();
        let time: u64 = text.strip_suffix('\n').unwrap().parse().unwrap();
        assert!((before..=seconds()).contains(&time), "{text}");
        assert_mode(&stamp, 0o600);
        let mut names: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "debounce.lock",
                "task-20261204-critic-aaaaaa.stamp",
                // One `_` for each byte, as `tr` in the C locale writes it.
                "task-w1_p7___.stamp",
            ]
        );
    }

    /// Fails if junk, an old stamp or one from the future blocks a task, or if
    /// a stamp that the script wrote a moment ago does not count.
    #[test]
    fn only_a_recent_time_in_the_first_line_blocks() {
        // A test host may set its clock back a little while this runs.
        const STEP: u64 = 60;
        let now = seconds();
        let recent = now - STEP;
        for (text, claimed) in [
            (String::new(), true),
            ("junk\n".to_owned(), true),
            (format!("-{now}\n"), true),
            (format!("{now}x\n"), true),
            (format!("\n{now}\n"), true),
            ("99999999999999999999999\n".to_owned(), true),
            (format!("{}\n", now + 3600), true),
            (format!("{}\n", now - 601 - STEP), true),
            (format!("{recent}\n"), false),
            (format!("{recent}"), false),
            (format!("{recent}\njunk\n"), false),
        ] {
            let (state, stamp) = stamped(&text);
            assert_eq!(claim(state.path(), TASK, 600).unwrap(), claimed, "{text:?}");
            let after = fs::read_to_string(&stamp).unwrap();
            if claimed {
                let time = whole_number(after.trim_end()).unwrap();
                assert!(
                    (recent..=seconds() + STEP).contains(&time),
                    "{text:?}: {after:?}"
                );
            } else {
                assert_eq!(after, text);
            }
        }
        let (state, stamp) = stamped("");
        fs::write(&stamp, b"\xff\xfe\n").unwrap();
        assert!(claim(state.path(), TASK, 600).unwrap());
    }

    /// Fails if two events can both read the old stamp, or if waiting for the
    /// lock loses the wake of another task.
    #[test]
    fn six_events_at_once_give_one_claim_per_task() {
        let (state, _) = stamped("1\n");
        let start = Barrier::new(12);
        let claims: Vec<(usize, bool)> = thread::scope(|scope| {
            let threads: Vec<_> = (0..12)
                .map(|number| {
                    let (start, state) = (&start, state.path());
                    scope.spawn(move || {
                        let task = [TASK, "other"][number % 2];
                        start.wait();
                        let wait = Duration::from_secs(60);
                        (number % 2, claim_within(state, task, 600, wait).unwrap())
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });
        for task in 0..2 {
            let claimed = claims.iter().filter(|claim| **claim == (task, true));
            assert_eq!(claimed.count(), 1, "{claims:?}");
        }
    }

    /// Fails if the clean-up leaves what a killed event left, or removes the
    /// lock, a recent stamp or anything that is not a file of an event.
    #[test]
    fn a_claim_removes_day_old_files_of_events_only() {
        let (state, stamp) = stamped("1\n");
        let folder = stamp.parent().unwrap();
        let old = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
        let recent = SystemTime::now() - Duration::from_secs(23 * 60 * 60);
        let gone = [
            "task-a.stamp",
            "task-a.stamp.lock",
            "task-a.stamp.lock.takeover",
            "task-a.stamp.tmp.123",
            ".tmpAbCdEf",
        ];
        let kept = ["debounce.lock", "other"];
        for name in gone.iter().chain(&kept) {
            fs::write(folder.join(name), "1\n").unwrap();
            set_modified(&folder.join(name), old);
        }
        let fresh = folder.join("task-b.stamp");
        fs::write(&fresh, "1\n").unwrap();
        set_modified(&fresh, recent);
        fs::create_dir(folder.join("task-folder")).unwrap();

        assert!(claim(state.path(), TASK, 600).unwrap());
        for name in gone {
            assert!(!folder.join(name).exists(), "{name}");
        }
        for name in kept.iter().chain(&["task-b.stamp", "task-folder"]) {
            assert!(folder.join(name).exists(), "{name}");
        }
        assert!(stamp.exists());
    }

    /// Set for the child process of the test below: the state directory whose
    /// lock it takes and never gives back.
    const HOLDER_ENV: &str = "MV_STATE_EVENT_DEBOUNCE_TEST_HOLDER";

    /// Fails if a live holder is ignored, or if one that was killed blocks the
    /// next event.
    #[test]
    fn a_killed_holder_blocks_nobody_and_a_live_one_does() {
        if let Some(state) = std::env::var_os(HOLDER_ENV) {
            let folder = Path::new(&state).join(FOLDER);
            let _lock = acquire(&folder.join(LOCK), "test", Duration::from_secs(30)).unwrap();
            fs::write(folder.join("ready"), "").unwrap();
            // The parent kills this process; the time only ends an orphan.
            thread::sleep(Duration::from_secs(120));
            std::process::exit(3);
        }

        let (state, stamp) = stamped("1\n");
        let mut holder = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "event_debounce::tests::a_killed_holder_blocks_nobody_and_a_live_one_does",
            ])
            .env(HOLDER_ENV, state.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ready = stamp.with_file_name("ready");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let was_ready = ready.exists();
        let wait = Duration::from_millis(200);
        let while_held = claim_within(state.path(), TASK, 600, wait);
        // Before any assertion, so that a failure leaves no process behind.
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(was_ready, "the holder never got the lock");
        assert!(!while_held.unwrap());
        assert_eq!(fs::read_to_string(&stamp).unwrap(), "1\n");

        assert!(claim(state.path(), TASK, 600).unwrap());
    }

    /// Fails if a state directory that cannot be used passes for a claim, or
    /// for an event that is already covered.
    #[test]
    fn a_folder_that_cannot_be_made_is_an_error() {
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join("reconcile-event"), "a file").unwrap();
        claim(state.path(), TASK, 60).unwrap_err();
    }
}
