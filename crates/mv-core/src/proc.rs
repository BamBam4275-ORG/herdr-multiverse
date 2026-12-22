//! Process identity and safe signaling of process groups we created.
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

use std::io;
use std::process::Child;

use rustix::process::{getpgid, kill_process_group, Pid, Signal};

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

#[cfg(test)]
#[path = "../../../tests/support/manifest_dir.rs"]
mod manifest_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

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
            if path.ends_with("proc.rs") {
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
