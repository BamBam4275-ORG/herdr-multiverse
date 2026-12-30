//! The program of one lane, in the pane of the process that runs it.
//!
//! The promise: the program and what it starts do not outlive this process,
//! however it ends. They run in a job whose only handle is here, and Windows
//! ends the members of a job when its last handle closes. No child gets that
//! handle: it is not inheritable.
//!
//! Outside the promise is what is outside the job: a process that a service
//! starts on request, for example through WMI, a scheduled task or `runas`.

use std::io;
use std::process::Command;

use mv_win::Job;

/// What names this process and no other one, not even a later one with the same
/// number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnProcess {
    /// The process number.
    pub id: u32,
    /// When Windows created it, in units of 100 nanoseconds since 1601 (UTC).
    pub created: u64,
}

/// Ask Windows about this process.
pub fn own_process() -> io::Result<OwnProcess> {
    Ok(OwnProcess {
        id: std::process::id(),
        created: mv_win::own_creation_time()?,
    })
}

/// A job that is ready for the program of a lane and still empty.
#[derive(Debug)]
pub struct Lane(Job);

impl Lane {
    /// From this call on, Ctrl+C no longer ends this process; the program gets
    /// it. That stays so for the rest of the process. Closing the console still
    /// ends this process, and with it the job.
    pub fn new() -> io::Result<Self> {
        mv_win::stay_on_ctrl_c()?;
        Job::new().map(Self)
    }

    /// Start `command` in the job, with this process's own console and standard
    /// streams, and wait for its end. Then end what it left running, wait until
    /// that is gone, and return the program's exit code. There is no limit to
    /// either wait.
    ///
    /// `command` is read as by [`super::GroupChild::spawn`], with the same
    /// refusals. After an error nothing of it goes on running, but it may take
    /// a moment to be gone.
    pub fn run(self, command: &Command) -> io::Result<u32> {
        let program = mv_win::spawn_with_own_streams(command, &self.0)?;
        let code = program
            .wait(None)?
            .ok_or_else(|| io::Error::other("the wait for the program ended before it did"))?;
        self.0.end_all()?;
        Ok(code)
    }
}
