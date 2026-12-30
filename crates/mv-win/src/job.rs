//! Job objects and the processes in them, and how a handle is given to one
//! other process.
//!
//! A job made here never lets a member start a process outside of it, and
//! Windows kills all members when the last handle to the job closes. That kill
//! is only a request, so closing a job proves nothing about when its members
//! are gone. [`Job::end_all`] does.

use std::io;
use std::mem::offset_of;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER,
    ERROR_MORE_DATA, FALSE, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessId, GetProcessTimes, OpenProcess,
    TerminateProcess, WaitForSingleObject, INFINITE, PROCESS_ACCESS_RIGHTS,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use crate::table::CreationTime;

/// The exit code of a process that was killed here, the same one
/// `std::process::Child::kill` gives.
const KILLED: u32 = 1;

/// How long [`Job::end_all`] waits before it looks again for members it could
/// not wait for by handle.
const LOOK_AGAIN: Duration = Duration::from_millis(1);

/// An open process. While this value exists, its number belongs to no other
/// process.
#[derive(Debug)]
pub struct Process {
    handle: OwnedHandle,
    id: u32,
}

impl AsHandle for Process {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }
}

/// For a process from [`take_given`]. A handle to anything else is an error.
impl TryFrom<OwnedHandle> for Process {
    type Error = io::Error;

    fn try_from(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: the handle is open for the call, which fails if it is not to
        // a process.
        let id = unsafe { GetProcessId(handle.as_raw_handle()) };
        if id == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, id })
    }
}

impl Process {
    /// This process itself, so that another one can be given a handle to wait
    /// for its end.
    pub fn current() -> io::Result<Self> {
        Self::open(std::process::id())
    }

    pub(crate) fn new(handle: OwnedHandle, id: u32) -> Self {
        Self { handle, id }
    }

    /// Open the process that has this number now, only to wait for it. The
    /// caller must know that the number still belongs to the process it means:
    /// Windows gives the number of an ended process to another one.
    pub fn open(id: u32) -> io::Result<Self> {
        Self::open_with(id, 0)
    }

    /// [`Self::open`] with `rights` added to those that every method but
    /// [`Self::kill`] and [`Self::give`] needs.
    ///
    /// Microsoft: [OpenProcess](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-openprocess).
    pub(crate) fn open_with(id: u32, rights: PROCESS_ACCESS_RIGHTS) -> io::Result<Self> {
        // SAFETY: no pointers are passed. A number that names no process is an
        // error.
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | rights,
                FALSE,
                id,
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so this is an open handle that nothing
        // else owns.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok(Self { handle, id })
    }

    /// The process number, for messages only.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// When the process was created. Together with its number this names one
    /// process, also after it has ended.
    ///
    /// Microsoft: [GetProcessTimes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes).
    pub fn created(&self) -> io::Result<CreationTime> {
        let mut created = FILETIME::default();
        // None of these is read. For a running process the first means nothing.
        let mut ended = FILETIME::default();
        let mut in_kernel = FILETIME::default();
        let mut in_program = FILETIME::default();
        // SAFETY: `self.handle` is open for the call, and all four outputs are
        // live, writable values of the type this function fills.
        let ok = unsafe {
            GetProcessTimes(
                self.handle.as_raw_handle(),
                &raw mut created,
                &raw mut ended,
                &raw mut in_kernel,
                &raw mut in_program,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(CreationTime::from_ticks(
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        ))
    }

    /// Wait until the process has ended, for at most `timeout`, and return its
    /// exit code, or `None` if it is still running. No `timeout` waits as long
    /// as it takes.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<Option<u32>> {
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        loop {
            let millis = deadline.map_or(INFINITE, |deadline| {
                let left = deadline.saturating_duration_since(Instant::now());
                // Rounded up, or the last part of a millisecond would spin.
                let millis = left.as_nanos().div_ceil(1_000_000);
                millis.min(u128::from(INFINITE - 1)) as u32
            });
            // SAFETY: `self.handle` is open for the whole call.
            match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), millis) } {
                WAIT_OBJECT_0 => break,
                WAIT_TIMEOUT => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Ok(None);
                    }
                }
                _ => return Err(io::Error::last_os_error()),
            }
        }
        // Asked only once the process has ended: the code of a running one is
        // 259, which is also a code a program may choose.
        let mut code = 0u32;
        // SAFETY: `self.handle` is open, and `code` is a live, writable u32.
        let ok = unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &raw mut code) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(code))
    }

    /// Kill this one process, not what it started. It returns before the
    /// process is gone. Needs a process that this one started: a value from
    /// [`Self::open`] has no right to kill, which is an error.
    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: `self.handle` is open for the call.
        if unsafe { TerminateProcess(self.handle.as_raw_handle(), KILLED) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Open in this process, which this one must have started, another handle
    /// to the same object, and return its number there. No other process can
    /// get it: it is not inheritable, neither here nor there. It stays open
    /// until that process ends or closes it.
    ///
    /// The number means nothing in this process. Tell it to the other one,
    /// which passes it to [`take_given`].
    ///
    /// Microsoft: [DuplicateHandle](https://learn.microsoft.com/en-us/windows/win32/api/handleapi/nf-handleapi-duplicatehandle).
    pub fn give(&self, handle: BorrowedHandle<'_>) -> io::Result<usize> {
        let mut given: HANDLE = null_mut();
        // SAFETY: GetCurrentProcess returns a constant that is always valid.
        // Both other handles are open for the call, and `given` is a live,
        // writable handle.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                handle.as_raw_handle(),
                self.handle.as_raw_handle(),
                &raw mut given,
                0,
                FALSE,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(given as usize)
    }
}

/// Get a handle that the process which started this one opened here with
/// [`Process::give`]. The result is a second handle to the same object, so a
/// wrong number is an error or the wrong object, but never closes something
/// that another part of this program owns. The first handle, under the number
/// itself, stays open until this process ends.
pub fn take_given(number: usize) -> io::Result<OwnedHandle> {
    let mut taken: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess returns a constant that is always valid.
    // Windows looks `number` up in this process's own table and fails if it is
    // not there; nothing is read through it. `taken` is live and writable.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            number as HANDLE,
            GetCurrentProcess(),
            &raw mut taken,
            0,
            FALSE,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so this is a new handle nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(taken) })
}

/// A job object. Its members die when the last handle to it closes.
#[derive(Debug)]
pub struct Job(OwnedHandle);

impl AsHandle for Job {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.0.as_handle()
    }
}

/// For a job from [`take_given`]. If the handle is not to a job, every method
/// is an error.
impl From<OwnedHandle> for Job {
    fn from(handle: OwnedHandle) -> Self {
        Self(handle)
    }
}

impl Job {
    /// A new job without a name, whose members die when its last handle
    /// closes. The handle is not inheritable, so no child can keep it open.
    pub fn new() -> io::Result<Self> {
        // SAFETY: both arguments are optional and null means "default".
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so `job` is an open handle nothing else
        // owns.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(job) });
        job.limit_members(None)?;
        Ok(job)
    }

    /// Kill every member. None of them can delay or handle it. This returns
    /// before they are gone; [`Self::end_all`] waits for that.
    pub fn kill_all(&self) -> io::Result<()> {
        // SAFETY: the handle is open for the call.
        let ok = unsafe { TerminateJobObject(self.0.as_raw_handle(), KILLED) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Kill every member and return only once they are gone, however long that
    /// takes: a process that waits for a device ends only after that. The job
    /// takes no new members afterwards, except one at a time.
    ///
    /// Gone means that the job counts no active process, and that each process
    /// found in the job has ended by its own handle too. Both are asked because
    /// Microsoft does not say which of the two comes first. What stays unseen is
    /// a member that ends by itself just before the list is read and is already
    /// off it: its last thread is over, but its handle may not say so yet.
    ///
    /// It may be called in several processes at once, and again.
    pub fn end_all(&self) -> io::Result<()> {
        // Now members cannot start others, so the list below only gets shorter.
        self.limit_members(Some(1))?;
        loop {
            let members = self.members()?;
            self.kill_all()?;
            for member in &members {
                member.wait(None)?;
            }
            // Closed before counting. Windows keeps counting a process that the
            // limit refused for as long as someone has a handle to it.
            drop(members);
            if self.active()? == 0 {
                return Ok(());
            }
            thread::sleep(LOOK_AGAIN);
        }
    }

    /// Set the limits of the job: always kill on close, and at most `members`
    /// active processes if given. Without a BREAKAWAY limit, no member can
    /// start a process outside.
    ///
    /// Microsoft: [JOBOBJECT_BASIC_LIMIT_INFORMATION](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_limit_information).
    /// The page does not say what a limit below the present number does. The
    /// tests need it to be accepted and to leave the present members alone.
    fn limit_members(&self, members: Option<u32>) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(members) = members {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            limits.BasicLimitInformation.ActiveProcessLimit = members;
        }
        // SAFETY: the handle is open. `limits` is a live value of the type this
        // information class reads, and the size passed is its own.
        let ok = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// How many processes of the job and of jobs nested in it are active.
    pub fn active(&self) -> io::Result<u32> {
        let mut facts = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the handle is open. `facts` is a live, writable value of the
        // type this information class fills, and the size passed is its own.
        // The returned length is optional.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut facts).cast(),
                size_of_val(&facts) as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(facts.ActiveProcesses)
    }

    /// The present members, opened. One that is already gone is left out, and
    /// so is one that this user may not open; [`Self::active`] still counts it.
    fn members(&self) -> io::Result<Vec<Process>> {
        let mut members = Vec::new();
        for id in self.member_ids()? {
            let process = match Process::open(id) {
                Ok(process) => process,
                Err(error) => match error.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_INVALID_PARAMETER | ERROR_ACCESS_DENIED) => continue,
                    _ => return Err(error),
                },
            };
            // The number may have gone to a stranger since the list was read.
            // It cannot any more, now that the process is open.
            if self.contains(&process)? {
                members.push(process);
            }
        }
        Ok(members)
    }

    fn contains(&self, process: &Process) -> io::Result<bool> {
        let mut result = FALSE;
        // SAFETY: both handles are open for the call, and `result` is a live,
        // writable BOOL.
        let ok = unsafe {
            IsProcessInJob(
                process.handle.as_raw_handle(),
                self.0.as_raw_handle(),
                &raw mut result,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(result != FALSE)
    }

    fn member_ids(&self) -> io::Result<Vec<u32>> {
        // A header and then one usize for each member.
        let first = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
        let mut buffer = vec![0usize; first + 64];
        loop {
            // SAFETY: the handle is open. `buffer` is live, writable and
            // aligned for the list, and the size passed is its own. The
            // returned length is optional.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(buffer.as_slice()) as u32,
                    null_mut(),
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                    return Err(error);
                }
            } else {
                // SAFETY: `buffer` is larger than the list type and aligned for
                // it, and any bytes are valid integers.
                let list = unsafe {
                    buffer
                        .as_ptr()
                        .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                        .read()
                };
                if list.NumberOfProcessIdsInList >= list.NumberOfAssignedProcesses {
                    return Ok(buffer[first..]
                        .iter()
                        .take(list.NumberOfProcessIdsInList as usize)
                        .map(|&id| id as u32)
                        .collect());
                }
            }
            let size = buffer.len() * 2;
            buffer.resize(size, 0);
        }
    }
}
