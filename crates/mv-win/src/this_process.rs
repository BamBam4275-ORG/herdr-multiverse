//! What this process says about itself, and how it takes the events of its
//! console.

use std::io;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{FALSE, FILETIME, TRUE};
use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

/// When this process was created, in units of 100 nanoseconds since 1601 (UTC).
/// Together with the process number it names this process alone: Windows gives
/// the number to another process later, but not with the same time.
pub fn own_creation_time() -> io::Result<u64> {
    // SAFETY: GetCurrentProcess returns a constant that stands for this process,
    // is always valid and never has to be closed.
    creation_time(unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) })
}

/// Microsoft: [GetProcessTimes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes).
pub(crate) fn creation_time(process: BorrowedHandle<'_>) -> io::Result<u64> {
    let mut created = FILETIME::default();
    // Not optional, although nobody wants them here.
    let (mut ended, mut kernel, mut user) = (created, created, created);
    // SAFETY: the handle is borrowed and so open for the call, and the four
    // times are live, writable values of the type asked for.
    let ok = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &raw mut created,
            &raw mut ended,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// From now on Ctrl+C and Ctrl+Break do not end this process. Every other
/// process of the console still gets them, also one that this process starts
/// later: what is set here is a function, which no child inherits.
///
/// Closing the console, signing out and shutting down still end this process.
/// Windows then closes its handles, and so ends every job that only it holds.
///
/// A process can itself be started so that it ignores Ctrl+C, and its children
/// would inherit that. This call takes it back for this process, and so for the
/// children it starts from now on.
///
/// Microsoft: [SetConsoleCtrlHandler](https://learn.microsoft.com/en-us/windows/console/setconsolectrlhandler),
/// [HandlerRoutine](https://learn.microsoft.com/en-us/windows/console/handlerroutine).
pub fn stay_on_ctrl_c() -> io::Result<()> {
    // First the function, then the end of ignoring: the other way round, a
    // Ctrl+C between the two would end this process.
    //
    // SAFETY: `stay` has the documented signature, lives as long as the program
    // and may run on any thread, since it touches nothing.
    if unsafe { SetConsoleCtrlHandler(Some(stay), TRUE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: no function is passed. That is the documented way to change
    // whether this process ignores Ctrl+C.
    if unsafe { SetConsoleCtrlHandler(None, FALSE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Windows calls this on a thread of its own. `FALSE` passes the event on, in
/// the end to Windows' own function, which ends the process.
extern "system" fn stay(event: u32) -> BOOL {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        TRUE
    } else {
        FALSE
    }
}

/// A group made by [`spawn_console_group`], never the caller's group. Its
/// process handle keeps the group leader's number from being reused even
/// after the child exits. No constructor accepts a bare process number.
#[derive(Debug)]
pub struct ConsoleGroup {
    leader: std::os::windows::io::OwnedHandle,
    id: u32,
}

impl ConsoleGroup {
    /// Send Ctrl+Break to this group alone. The child must still be running
    /// and attached to our console. Ctrl+C cannot target a group on Windows.
    pub fn send_break(&self) -> io::Result<()> {
        use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        // SAFETY: the owned handle stays open, and zero asks without waiting.
        let state = unsafe { WaitForSingleObject(self.leader.as_raw_handle(), 0) };
        if state == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        if state != WAIT_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "console group leader has ended",
            ));
        }
        // SAFETY: `spawn_console_group` made this child the leader of its own
        // group. Its nonzero id is retained with an open process handle, so
        // cannot be reused or select the caller's group (zero broadcasts).
        let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.id) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Start a child in a group that can safely receive Ctrl+Break. The returned
/// token signals only that group, even if the Child is dropped or reaped.
///
/// Intended for test harnesses that need a graceful console event. If this
/// process has no console (as on some CI runners), allocate one once before
/// spawning. Never detach from an existing console. The command's creation
/// flags are replaced; its streams and environment are kept.
pub fn spawn_console_group(
    command: &mut std::process::Command,
) -> io::Result<(std::process::Child, ConsoleGroup)> {
    use std::os::windows::io::AsHandle;
    use std::os::windows::process::CommandExt;
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Console::{AllocConsole, GetConsoleCP};
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    static CONSOLE: OnceLock<Result<(), i32>> = OnceLock::new();
    let console = CONSOLE.get_or_init(|| {
        // SAFETY: neither call takes a pointer. Initialization is serialized;
        // an existing console is kept, and no signal is sent here.
        unsafe {
            if GetConsoleCP() != 0 || AllocConsole() != 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error().raw_os_error().unwrap_or(1))
            }
        }
    });
    if let Err(code) = console {
        return Err(io::Error::from_raw_os_error(*code));
    }
    let mut child = command.creation_flags(CREATE_NEW_PROCESS_GROUP).spawn()?;
    let leader = match child.as_handle().try_clone_to_owned() {
        Ok(handle) => handle,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let group = ConsoleGroup {
        leader,
        id: child.id(),
    };
    debug_assert_ne!(group.id, 0);
    Ok((child, group))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::env;
    use std::ffi::c_void;
    use std::fs;
    use std::io::{PipeWriter, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::ptr::{null, null_mut};
    use std::thread;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT;
    use windows_sys::Win32::System::Console::{
        ClosePseudoConsole, CreatePseudoConsole, COORD, HPCON,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
        UpdateProcThreadAttribute, CREATE_NEW_PROCESS_GROUP, EXTENDED_STARTUPINFO_PRESENT,
        PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES,
        STARTUPINFOEXW,
    };

    use crate::job::{Job, Process};
    use crate::process::{spawn_apart, spawn_with_own_streams};

    /// How long a `hold` child lives if nothing stops it. Longer than
    /// `PATIENCE`, so a child that was not ended fails its test.
    const HOLD: Duration = Duration::from_secs(120);
    const PATIENCE: Duration = Duration::from_secs(30);
    /// What the `lane` child ends with, once it saw its program end.
    const LANE_DONE: u32 = 7;

    /// This test binary, set to run only [`child`]. What it finds out goes into
    /// files in `dir`: in a terminal of its own, its output is of no use.
    fn fixture(mode: &str, dir: &Path) -> Command {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "this_process::tests::child", "--ignored"])
            .args(["--nocapture", "--", mode])
            .arg(dir);
        command
    }

    #[test]
    #[ignore = "child fixture, started only by the other tests"]
    fn child() {
        let mut words = env::args().skip_while(|word| word != "--").skip(1);
        let (Some(mode), Some(dir)) = (words.next(), words.next()) else {
            return;
        };
        let dir = PathBuf::from(dir);
        // The line end says that the text is whole.
        let note = |name: &str, text: String| {
            fs::write(dir.join(name), format!("{text}\n")).unwrap();
        };
        // What `lane-run` does, with `program` as the vendor's program.
        let lane = |program: &str| {
            stay_on_ctrl_c().unwrap();
            let job = Job::new().unwrap();
            let process = spawn_with_own_streams(&fixture(program, &dir), &job).unwrap();
            let code = process.wait(None).unwrap().unwrap();
            note("code", code.to_string());
            job.end_all().unwrap();
            std::process::exit(LANE_DONE as i32);
        };
        match mode.as_str() {
            "created" => note("created", own_creation_time().unwrap().to_string()),
            "lane" => lane("hold"),
            "lane-apart" => lane("apart"),
            "hold" => {
                note("held", std::process::id().to_string());
                thread::sleep(HOLD);
            }
            // The grandchild has no console, so no event of one reaches it.
            "apart" => {
                let _apart = spawn_apart(&fixture("hold", &dir)).unwrap();
                thread::sleep(HOLD);
            }
            other => panic!("no such mode: {other}"),
        }
    }

    /// Wait until a child has written this file, and return its line.
    fn noted(path: &Path) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let text = fs::read_to_string(path).unwrap_or_default();
            if let Some(line) = text.strip_suffix('\n') {
                return line.to_owned();
            }
            assert!(Instant::now() < deadline, "no {} in time", path.display());
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A terminal without a window, as Herdr gives one to each pane. Its
    /// programs do not share the console of the test run, so a Ctrl+C in it
    /// reaches nobody else. Dropping it closes the console.
    ///
    /// Microsoft: [Creating a pseudoconsole session](https://learn.microsoft.com/en-us/windows/console/creating-a-pseudoconsole-session).
    struct Terminal {
        console: HPCON,
        keyboard: PipeWriter,
    }

    impl Terminal {
        fn open() -> Self {
            let (input, keyboard) = io::pipe().unwrap();
            let (mut screen, output) = io::pipe().unwrap();
            let mut console: HPCON = 0;
            let size = COORD { X: 80, Y: 25 };
            // SAFETY: both pipe ends are open for the call, which makes handles
            // of its own to them, and `console` is live and writable.
            let result = unsafe {
                CreatePseudoConsole(
                    size,
                    input.as_raw_handle(),
                    output.as_raw_handle(),
                    0,
                    &raw mut console,
                )
            };
            assert!(result >= 0, "CreatePseudoConsole: {result:#x}");
            // Somebody has to read the screen, or the console stops when the
            // pipe is full, and closing it may wait for ever.
            thread::spawn(move || io::copy(&mut screen, &mut io::sink()));
            Self { console, keyboard }
        }

        /// Start [`child`] in this terminal, in a process group of its own.
        /// Windows lets such a process ignore Ctrl+C, and its children too,
        /// unless it takes that back.
        fn start(&self, mode: &str, dir: &Path) -> Process {
            let mut line: Vec<u16> = Vec::new();
            let command = fixture(mode, dir);
            for word in std::iter::once(command.get_program()).chain(command.get_args()) {
                let word: Vec<u16> = word.encode_wide().collect();
                // Enough for these words: none has a quote or ends in `\`.
                line.push(u16::from(b'"'));
                line.extend(word);
                line.extend([u16::from(b'"'), u16::from(b' ')]);
            }
            line.push(0);

            let mut size = 0usize;
            // SAFETY: a null list is the documented way to ask for the size,
            // which is written to the live `size`.
            unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &raw mut size) };
            let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
            let list: *mut c_void = buffer.as_mut_ptr().cast();
            // SAFETY: `list` is live, writable and at least `size` bytes long.
            let ok = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &raw mut size) };
            assert_ne!(ok, 0, "{}", io::Error::last_os_error());
            // SAFETY: the list was initialized for one attribute. The value of
            // this one is the console handle itself, not a pointer to it, and
            // the console is open as long as `self` is.
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    self.console as *const c_void,
                    size_of::<HPCON>(),
                    null_mut(),
                    null(),
                )
            };
            assert_ne!(ok, 0, "{}", io::Error::last_os_error());

            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            // With no handles named, so that the child does not take over the
            // redirected streams of the test run.
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.lpAttributeList = list;
            let mut started = PROCESS_INFORMATION::default();
            // SAFETY: `line` is live, writable and ends in a NUL. `startup` is a
            // STARTUPINFOEXW with its own size, as the flag says, and its list
            // is live and initialized. `started` is live and writable, and all
            // the other pointers are optional.
            let ok = unsafe {
                CreateProcessW(
                    null(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    FALSE,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_NEW_PROCESS_GROUP,
                    null(),
                    null(),
                    (&raw const startup).cast(),
                    &raw mut started,
                )
            };
            let error = io::Error::last_os_error();
            // SAFETY: the list was initialized above and is not used again.
            unsafe { DeleteProcThreadAttributeList(list) };
            assert_ne!(ok, 0, "{error}");
            // SAFETY: the call succeeded, so both are open handles that nothing
            // else owns.
            let (process, _thread) = unsafe {
                (
                    OwnedHandle::from_raw_handle(started.hProcess),
                    OwnedHandle::from_raw_handle(started.hThread),
                )
            };
            Process::new(process, started.dwProcessId)
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            // SAFETY: `open` made this console, and this is the one place that
            // closes it.
            unsafe { ClosePseudoConsole(self.console) };
        }
    }

    /// Fails if Ctrl+C ends the process that waits, which then never writes the
    /// code, or if it does not reach the program: the waiting process is started
    /// so that it ignores Ctrl+C, and the program would inherit that and hold.
    #[test]
    fn ctrl_c_ends_the_program_and_not_the_process_that_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut terminal = Terminal::open();
        let lane = terminal.start("lane", dir.path());
        noted(&dir.path().join("held"));
        terminal.keyboard.write_all(b"\x03").unwrap();
        assert_eq!(lane.wait(Some(PATIENCE)).unwrap(), Some(LANE_DONE));
        assert_eq!(
            noted(&dir.path().join("code")),
            (STATUS_CONTROL_C_EXIT as u32).to_string()
        );
    }

    /// Fails if the job outlives a closed console. The grandchild has no
    /// console, so only the job can end it.
    #[test]
    fn closing_the_console_ends_a_grandchild_that_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let terminal = Terminal::open();
        let lane = terminal.start("lane-apart", dir.path());
        let grandchild: u32 = noted(&dir.path().join("held")).parse().unwrap();
        // It holds for longer than this test waits, so the number is still its.
        let grandchild = Process::open(grandchild).unwrap();
        assert_eq!(grandchild.wait(Some(Duration::ZERO)).unwrap(), None);
        drop(terminal);
        assert!(lane.wait(Some(PATIENCE)).unwrap().is_some());
        assert!(grandchild.wait(Some(PATIENCE)).unwrap().is_some());
    }

    #[test]
    fn a_console_group_token_refuses_after_its_child_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = fixture("created", dir.path());
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let (mut child, group) = spawn_console_group(&mut command).unwrap();
        noted(&dir.path().join("created"));
        assert!(child.wait().unwrap().success());
        assert_eq!(
            group.send_break().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// Fails if a process names another time for itself than Windows names for
    /// it to the process that started it, or if the halves are mixed up: the
    /// child would then not be younger than this process.
    #[test]
    fn a_process_knows_when_it_was_created() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = fixture("created", dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let said: u64 = noted(&dir.path().join("created")).parse().unwrap();
        assert_eq!(said, creation_time(child.as_handle()).unwrap());
        assert!(child.wait().unwrap().success());
        let own = own_creation_time().unwrap();
        assert_eq!(own, own_creation_time().unwrap());
        assert!(own < said, "{own} {said}");
    }
}
