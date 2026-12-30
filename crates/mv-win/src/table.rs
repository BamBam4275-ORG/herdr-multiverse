//! Which processes run, which of them started which, and ending exactly one.
//!
//! Windows gives the number of an ended process to another one, and a process
//! keeps the number of its parent after that parent is gone. So a number alone
//! names nobody. Together with the time at which the process was created it does,
//! and a parent is one only if it was created before its child.
//!
//! These times are read from the system's clock. If somebody sets that clock
//! back, a parent can look younger than a child that it starts afterwards, and
//! then counts as gone.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::PROCESS_TERMINATE;

use crate::job::Process;

/// When a process was created, in units of 100 nanoseconds since the start of
/// the year 1601 (UTC).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CreationTime(u64);

impl CreationTime {
    /// The time that [`Self::ticks`] gave, for example to another process.
    pub fn from_ticks(ticks: u64) -> Self {
        Self(ticks)
    }

    pub fn ticks(self) -> u64 {
        self.0
    }
}

/// One running process of a [`ProcessTable`].
#[derive(Clone, Debug)]
pub struct ProcessEntry {
    id: u32,
    /// Windows never changes this, so it may be a stranger's number by now.
    parent: u32,
    name: OsString,
    created: Option<CreationTime>,
}

impl ProcessEntry {
    /// The process number.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The name of the executable file, without its folder and without the
    /// arguments. The documented calls give no more.
    pub fn name(&self) -> &OsStr {
        &self.name
    }

    /// When the process was created, or `None` if this user may not ask.
    pub fn created(&self) -> Option<CreationTime> {
        self.created
    }
}

/// What a [`ProcessTable`] knows about the parent of a process.
#[derive(Clone, Copy, Debug)]
pub enum Parent<'a> {
    /// This one started it, and still runs.
    Running(&'a ProcessEntry),
    /// It has ended. Its number is free, or belongs to a younger process.
    Gone,
    /// A process has the parent's number, given here, but whether it is the
    /// parent cannot be told: this user may not ask when one of the two was
    /// created, or both were at the same time as far as the clock tells.
    Unknown(u32),
}

/// The processes that ran the whole time while the table was read.
#[derive(Clone, Debug)]
pub struct ProcessTable(BTreeMap<u32, ProcessEntry>);

impl ProcessTable {
    /// Read the table. One that Windows does not give to its end is an error,
    /// never a shorter table. A process that may not be opened is in it, without
    /// its creation time. One that started meanwhile is not.
    pub fn read() -> io::Result<Self> {
        // The list has no creation times, and by the time a process is opened its
        // number may be a stranger's. So the list is read again while all of them
        // are held open: an open process keeps its number, so what the second list
        // says about that number is about the process that is open.
        let mut held = BTreeMap::new();
        for process in list()? {
            held.insert(process.id, Process::open(process.id));
        }
        let mut entries = BTreeMap::new();
        for mut process in list()? {
            process.created = match held.get(&process.id) {
                Some(Ok(open)) => match open.wait(Some(Duration::ZERO)) {
                    // Ended, and only kept in the list by somebody's handle.
                    Ok(Some(_)) => continue,
                    Ok(None) => open.created().ok(),
                    Err(_) => None,
                },
                // The first process with this number was gone, so this is one
                // that started meanwhile. Number 0 is the idle time, and no
                // process.
                Some(Err(error)) if names_no_process(error) => continue,
                Some(Err(_)) => None,
                None => continue,
            };
            entries.insert(process.id, process);
        }
        Ok(Self(entries))
    }

    /// The process with this number, or `None` if none ran the whole time.
    pub fn get(&self, id: u32) -> Option<&ProcessEntry> {
        self.0.get(&id)
    }

    /// Who started `process`, an entry of this table.
    pub fn parent(&self, process: &ProcessEntry) -> Parent<'_> {
        let Some(parent) = self.0.get(&process.parent) else {
            return Parent::Gone;
        };
        // One that is older than the child and runs now also ran when the child
        // was created. So it had the number then, and nobody else did.
        match (parent.created, process.created) {
            (Some(parent_time), Some(time)) if parent_time < time => Parent::Running(parent),
            (Some(parent_time), Some(time)) if parent_time > time => Parent::Gone,
            _ => Parent::Unknown(parent.id),
        }
    }
}

/// What became of a request to end a process.
#[derive(Debug)]
pub enum EndOutcome {
    /// Windows was told to end it. It is gone once [`Process::wait`] says so.
    Asked(Process),
    /// It had ended before. Nothing was ended.
    Gone,
    /// The number belongs to a process that was created at another time. Nothing
    /// was ended.
    NotThatProcess,
}

/// End the process that has the number `id` and was created at `created`, but
/// not what it started. It cannot delay or handle this. The time is compared
/// through the same handle that ends the process, so a number that is given to
/// another process meanwhile leads to nothing.
///
/// An error means that nothing is known to have been ended. "Access denied" can
/// mean that this user may not end it, that the number is now that of a process
/// which this user may not end, or that it is ending just now: ask again.
///
/// Microsoft: [TerminateProcess](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-terminateprocess).
pub fn end_process(id: u32, created: CreationTime) -> io::Result<EndOutcome> {
    let process = match Process::open_with(id, PROCESS_TERMINATE) {
        Ok(process) => process,
        Err(error) if names_no_process(&error) => return Ok(EndOutcome::Gone),
        Err(error) => return Err(error),
    };
    if process.created()? != created {
        return Ok(EndOutcome::NotThatProcess);
    }
    if has_ended(&process)? {
        return Ok(EndOutcome::Gone);
    }
    match process.kill() {
        Ok(()) => Ok(EndOutcome::Asked(process)),
        // It ended by itself since the question.
        Err(_) if has_ended(&process)? => Ok(EndOutcome::Gone),
        Err(error) => Err(error),
    }
}

fn has_ended(process: &Process) -> io::Result<bool> {
    Ok(process.wait(Some(Duration::ZERO))?.is_some())
}

/// What `OpenProcess` answers to a number that no process has.
fn names_no_process(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
}

/// Every process that Windows lists, still without its creation time.
///
/// Microsoft: [CreateToolhelp32Snapshot](https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/nf-tlhelp32-createtoolhelp32snapshot),
/// [Process32FirstW](https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/nf-tlhelp32-process32firstw),
/// [Process32NextW](https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/nf-tlhelp32-process32nextw),
/// [PROCESSENTRY32W](https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/ns-tlhelp32-processentry32w).
fn list() -> io::Result<Vec<ProcessEntry>> {
    // SAFETY: no pointers are passed. The number is not used for this list.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so this is an open handle that nothing else
    // owns, and it is closed with CloseHandle, as `OwnedHandle` does.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };
    let mut processes = Vec::new();
    // SAFETY: `snapshot` is open. `entry` is live and writable, and says its own
    // size, so Windows cannot write past it.
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &raw mut entry) };
    while found != 0 {
        let name = &entry.szExeFile;
        let end = name.iter().position(|&unit| unit == 0);
        processes.push(ProcessEntry {
            id: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: OsString::from_wide(&name[..end.unwrap_or(name.len())]),
            created: None,
        });
        // SAFETY: as above. Windows does not change the size.
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &raw mut entry) };
    }
    let error = io::Error::last_os_error();
    // This process runs, so an empty list is not one.
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) || processes.is_empty() {
        return Err(error);
    }
    Ok(processes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JobChild, Pipes};
    use std::env;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};
    use std::thread;

    /// What the test binary does when it is started as a child.
    const MODE: &str = "MV_WIN_TABLE_TEST_CHILD";
    /// How long a `hold` child lives if nothing stops it. It also ends every
    /// blocking read from it.
    const HOLD: Duration = Duration::from_secs(120);
    const PATIENCE: Duration = Duration::from_secs(30);
    /// Longer than the coarsest step of the system's clock, so that a process and
    /// one that it starts afterwards are not created at the same time.
    const CLOCK_STEP: Duration = Duration::from_millis(50);

    const PIPES: Pipes = Pipes {
        stdin: true,
        stdout: true,
        stderr: false,
    };

    /// This test binary, set to run only [`child`] in `mode`.
    fn fixture(mode: &str) -> Command {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "table::tests::child", "--ignored"])
            .arg("--nocapture")
            .env(MODE, mode);
        command
    }

    #[test]
    #[ignore = "child fixture, started only by the other tests"]
    fn child() {
        let Ok(mode) = env::var(MODE) else { return };
        match mode.as_str() {
            "hold" => thread::sleep(HOLD),
            // Both end by themselves once the test closes their input.
            "wait" => say(std::process::id()),
            "parent" => {
                thread::sleep(CLOCK_STEP);
                // It is to outlive this process; the job of the test ends it.
                #[allow(clippy::zombie_processes)]
                let grandchild = fixture("hold")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                say(grandchild.id());
            }
            other => panic!("{other}"),
        }
        io::stdin().read_to_end(&mut Vec::new()).unwrap();
        std::process::exit(7);
    }

    fn say(id: u32) {
        let line = format!("\n@{id}\n");
        io::stdout().lock().write_all(line.as_bytes()).unwrap();
    }

    /// Start a child, and return it with the number that it says.
    fn start(mode: &str) -> (JobChild, u32) {
        thread::sleep(CLOCK_STEP);
        let mut child = JobChild::spawn(&fixture(mode), PIPES).unwrap();
        let id = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|line| line.unwrap().strip_prefix('@').map(str::to_owned))
            .expect("the child ended without a word");
        (child, id.parse().unwrap())
    }

    /// Close the child's input and wait for its own exit code.
    fn let_go(child: &mut JobChild) {
        drop(child.stdin.take());
        assert_eq!(child.wait(Some(PATIENCE)).unwrap(), Some(7));
    }

    fn running(parent: Parent<'_>) -> Option<u32> {
        match parent {
            Parent::Running(parent) => Some(parent.id()),
            Parent::Gone | Parent::Unknown(_) => None,
        }
    }

    /// Fails if a parent is not found while it runs, or if it still counts once
    /// it has ended. This test holds a handle to it, so that its number still
    /// leads to it: only asking whether it has ended helps then.
    #[test]
    fn a_parent_is_found_until_it_ends() {
        let (mut parent, grandchild) = start("parent");
        let table = ProcessTable::read().unwrap();
        let entry = table.get(grandchild).unwrap();
        assert_eq!(running(table.parent(entry)), Some(parent.id()));
        let entry = table.get(parent.id()).unwrap();
        assert_eq!(running(table.parent(entry)), Some(std::process::id()));
        let own_name = env::current_exe().unwrap();
        assert_eq!(Some(entry.name()), own_name.file_name());

        let_go(&mut parent);
        let table = ProcessTable::read().unwrap();
        assert!(table.get(parent.id()).is_none());
        let entry = table.get(grandchild).expect("the grandchild ended");
        let answer = table.parent(entry);
        assert!(matches!(answer, Parent::Gone), "{answer:?}");
    }

    /// Fails if a process that took over the parent's number counts as the
    /// parent, or if what cannot be told is called gone. The table is made up:
    /// nobody can make Windows give a number again.
    #[test]
    fn a_parent_must_be_older_than_its_child() {
        let entry = |id, parent, created: Option<u64>| ProcessEntry {
            id,
            parent,
            name: OsString::new(),
            created: created.map(CreationTime::from_ticks),
        };
        let answer = |parent: Option<u64>, child: Option<u64>| {
            let table = ProcessTable(BTreeMap::from([
                (4, entry(4, 0, parent)),
                (8, entry(8, 4, child)),
            ]));
            match table.parent(table.get(8).unwrap()) {
                Parent::Running(parent) => format!("running {}", parent.id()),
                Parent::Gone => "gone".to_owned(),
                Parent::Unknown(id) => format!("unknown {id}"),
            }
        };
        assert_eq!(answer(Some(10), Some(11)), "running 4");
        assert_eq!(answer(Some(12), Some(11)), "gone");
        assert_eq!(answer(Some(11), Some(11)), "unknown 4");
        assert_eq!(answer(None, Some(11)), "unknown 4");
        assert_eq!(answer(Some(10), None), "unknown 4");
        let table = ProcessTable(BTreeMap::from([(8, entry(8, 4, None))]));
        let missing = table.parent(table.get(8).unwrap());
        assert!(matches!(missing, Parent::Gone), "{missing:?}");
    }

    /// Fails if the table and an open handle disagree about a creation time.
    #[test]
    fn the_table_has_the_creation_time_of_the_open_process() {
        let own = Process::current().unwrap().created().unwrap();
        let table = ProcessTable::read().unwrap();
        let entry = table.get(std::process::id()).unwrap();
        assert_eq!(entry.created(), Some(own));
        assert_eq!(CreationTime::from_ticks(own.ticks()), own);
    }

    /// Fails if a process is ended although it was created at another time. That
    /// it still runs a moment later would prove little, since ending takes time.
    /// So the child must still end by itself, with its own code.
    #[test]
    fn a_wrong_creation_time_ends_nothing() {
        let (mut child, id) = start("wait");
        assert_eq!(id, child.id());
        let created = Process::open(id).unwrap().created().unwrap();
        for ticks in [0, created.ticks() - 1, created.ticks() + 1] {
            let outcome = end_process(id, CreationTime::from_ticks(ticks)).unwrap();
            assert!(matches!(outcome, EndOutcome::NotThatProcess), "{outcome:?}");
        }
        let_go(&mut child);
    }

    /// Fails if the right process is not ended, or if one that has ended counts
    /// as ended by this. Its number still leads to it here, because the test
    /// holds a handle.
    #[test]
    fn the_right_creation_time_ends_the_process_once() {
        let (child, id) = start("wait");
        let created = Process::open(id).unwrap().created().unwrap();
        match end_process(id, created).unwrap() {
            // The code of a killed process, not the child's own.
            EndOutcome::Asked(process) => {
                assert_eq!(process.wait(Some(PATIENCE)).unwrap(), Some(1));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(child.wait(Some(Duration::ZERO)).unwrap(), Some(1));
        let again = end_process(id, created).unwrap();
        assert!(matches!(again, EndOutcome::Gone), "{again:?}");
        // No process has the number 0.
        let nobody = end_process(0, created).unwrap();
        assert!(matches!(nobody, EndOutcome::Gone), "{nobody:?}");
    }
}
