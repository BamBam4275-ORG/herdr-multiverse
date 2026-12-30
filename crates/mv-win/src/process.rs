//! Start a program inside its own job object, so that it and everything it
//! starts can be stopped together.
//!
//! The program is a member of the job from its first instruction, and it
//! inherits exactly its three standard handles. Nothing is ever looked up by
//! process number: a number can be given to a stranger once its process has
//! ended, a handle that is still open cannot. [`spawn_apart`] is the one that
//! starts a program outside such a job, on purpose.
//!
//! Processes that another service starts on request, for example through WMI,
//! are not children of the program and so are outside the job.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, PipeReader, PipeWriter};
use std::marker::PhantomData;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    SetHandleInformation, FALSE, HANDLE, HANDLE_FLAG_INHERIT, MAX_PATH, TRUE,
};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
    UpdateProcThreadAttribute, CREATE_UNICODE_ENVIRONMENT, DETACHED_PROCESS,
    EXTENDED_STARTUPINFO_PRESENT, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};

use crate::job::{Job, Process};

/// Which standard streams of a [`JobChild`] are pipes to this process. The
/// others are the null device: input reads as empty, and output is taken and
/// forgotten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pipes {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// A running program, and the job that holds it and everything it starts.
///
/// Dropping this value kills every process still in the job.
#[derive(Debug)]
pub struct JobChild {
    process: Process,
    /// The program's standard input, if a pipe was asked for.
    pub stdin: Option<PipeWriter>,
    /// The program's standard output, if a pipe was asked for.
    pub stdout: Option<PipeReader>,
    /// The program's standard error, if a pipe was asked for.
    pub stderr: Option<PipeReader>,
    /// The only handle to the job. Windows kills every member when it closes.
    job: Job,
}

impl JobChild {
    /// Start `command` in a new job, with the streams `pipes` asks for.
    ///
    /// The program, arguments, folder and environment changes are read from
    /// `command` and passed on as `Command::spawn` would, with two
    /// differences. A `.bat` or `.cmd` file is refused as invalid input,
    /// because `cmd.exe` would read its arguments a second time by other
    /// rules. And a program given by name alone is never taken from the
    /// current folder, not even when `PATH` lists a relative folder.
    ///
    /// `Command` does not let anyone read back its stdio, `env_clear`,
    /// `raw_arg` or `creation_flags`. The first is replaced here. The caller
    /// must not use the others: the child would get the full environment, the
    /// raw text as one quoted argument, and no flags.
    ///
    /// The child inherits no other handle of this process. The reverse is not
    /// promised: a child that `Command` starts at the same moment inherits
    /// everything inheritable, so it may keep this child's pipes open.
    pub fn spawn(command: &Command, pipes: Pipes) -> io::Result<Self> {
        let launch = Launch::read(command)?;
        let (child_stdin, stdin) = if pipes.stdin {
            let (read, write) = io::pipe()?;
            (OwnedHandle::from(read), Some(write))
        } else {
            (null_device()?, None)
        };
        let (child_stdout, stdout) = output(pipes.stdout)?;
        let (child_stderr, stderr) = output(pipes.stderr)?;
        let standard = [Some(child_stdin), Some(child_stdout), Some(child_stderr)];

        let job = Job::new()?;
        let process = launch.start(&standard, Some(&job), 0)?;
        Ok(Self {
            process,
            stdin,
            stdout,
            stderr,
            job,
        })
    }

    /// The program's process number, for messages only.
    pub fn id(&self) -> u32 {
        self.process.id()
    }

    /// Wait until the program itself has ended, for at most `timeout`, and
    /// return its exit code, or `None` if it is still running. No `timeout`
    /// waits as long as it takes.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<Option<u32>> {
        self.process.wait(timeout)
    }

    /// Kill every process in the job. None of them can delay or handle it.
    ///
    /// This returns before they are gone: wait for the program with
    /// [`Self::wait`], and for the others by reading a pipe they hold to its
    /// end.
    pub fn kill_all(&self) -> io::Result<()> {
        self.job.kill_all()
    }
}

/// Start `command` as a member of `job` with this process's own standard
/// streams. A stream that this process does not have, the child does not have
/// either. It inherits no other handle, and shares this process's console.
///
/// `command` is read as by [`JobChild::spawn`], with the same refusals. A
/// child that `Command` starts at the same moment may inherit the streams, but
/// nothing of the job.
pub fn spawn_with_own_streams(command: &Command, job: &Job) -> io::Result<Process> {
    let launch = Launch::read(command)?;
    let standard = [
        own_stream(io::stdin().as_handle())?,
        own_stream(io::stdout().as_handle())?,
        own_stream(io::stderr().as_handle())?,
    ];
    launch.start(&standard, Some(job), 0)
}

/// Start `command` outside any job made here, without a console, so that
/// Ctrl+C or closing the window does not reach it. Its outputs are the null
/// device. Its input is the returned pipe, whose other end only this process
/// has: the child reads its end exactly when this process closes it or is gone.
///
/// `command` is read as by [`JobChild::spawn`], with the same refusals. If this
/// process is itself in a job, the child is in that one too.
pub fn spawn_apart(command: &Command) -> io::Result<(Process, PipeWriter)> {
    let launch = Launch::read(command)?;
    let (read, write) = io::pipe()?;
    let standard = [
        Some(read.into()),
        Some(null_device()?),
        Some(null_device()?),
    ];
    let process = launch.start(&standard, None, DETACHED_PROCESS)?;
    Ok((process, write))
}

/// A handle of its own to one of this process's streams, or `None` if there is
/// no such stream.
fn own_stream(stream: BorrowedHandle<'_>) -> io::Result<Option<OwnedHandle>> {
    if stream.as_raw_handle().is_null() {
        return Ok(None);
    }
    stream.try_clone_to_owned().map(Some)
}

/// One output stream: the child's end, and ours if it is a pipe.
fn output(pipe: bool) -> io::Result<(OwnedHandle, Option<PipeReader>)> {
    if !pipe {
        return Ok((null_device()?, None));
    }
    let (read, write) = io::pipe()?;
    Ok((write.into(), Some(read)))
}

/// The null device, opened anew each time and in both directions, as
/// `Stdio::null` does. A closed handle would not do: writing to one is an
/// error, and its number can be given to the next file the child opens.
fn null_device() -> io::Result<OwnedHandle> {
    let device = OpenOptions::new().read(true).write(true).open(r"\\.\NUL")?;
    Ok(device.into())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Mark `handle` as one that a child may inherit.
fn allow_inheriting(handle: &OwnedHandle) -> io::Result<()> {
    // SAFETY: `OwnedHandle` keeps the handle open for the call, which only
    // changes this flag.
    let ok = unsafe {
        SetHandleInformation(
            handle.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// What a `Command` says about the program to start, in the form Windows wants.
struct Launch {
    // Each ends in a NUL, `environment` in two.
    program: Vec<u16>,
    command_line: Vec<u16>,
    environment: Option<Vec<u16>>,
    folder: Option<Vec<u16>>,
}

impl Launch {
    fn read(command: &Command) -> io::Result<Self> {
        let program = resolve_program(command.get_program(), changed_path(command))?;
        if is_batch_file(&program)? {
            return Err(invalid("a .bat or .cmd file cannot be started directly"));
        }
        Ok(Self {
            program: nul_terminated(plain_path(&program).as_os_str())?,
            command_line: command_line(command)?,
            environment: environment_block(command)?,
            folder: command
                .get_current_dir()
                .map(|folder| nul_terminated(plain_path(folder).as_os_str()))
                .transpose()?,
        })
    }

    /// Start the program with `standard` as its input, output and error and as
    /// the only handles it inherits, as a member of `job` from its first
    /// instruction. The handles must differ, since Windows refuses a list that
    /// names one twice. `flags` are added to those needed here.
    fn start(
        mut self,
        standard: &[Option<OwnedHandle>; 3],
        job: Option<&Job>,
        flags: PROCESS_CREATION_FLAGS,
    ) -> io::Result<Process> {
        for text in [
            Some(&self.program),
            Some(&self.command_line),
            self.environment.as_ref(),
            self.folder.as_ref(),
        ] {
            assert!(text.is_none_or(|text| text.last() == Some(&0)));
        }
        let inherited: Vec<HANDLE> = standard
            .iter()
            .flatten()
            .map(|handle| handle.as_raw_handle())
            .collect();
        let jobs: Vec<HANDLE> = job
            .iter()
            .map(|job| job.as_handle().as_raw_handle())
            .collect();
        let mut attributes = Attributes::new(2)?;
        // Windows refuses an empty list.
        if !inherited.is_empty() {
            attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited)?;
        }
        if !jobs.is_empty() {
            attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
        }

        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = standard.each_ref().map(|handle| {
            handle
                .as_ref()
                .map_or(null_mut(), |handle| handle.as_raw_handle())
        });
        startup.lpAttributeList = attributes.list.as_mut_ptr().cast();
        let mut started = PROCESS_INFORMATION::default();

        // As late as possible: until these handles close, a child that
        // `Command` starts on another thread inherits them too.
        for handle in standard.iter().flatten() {
            allow_inheriting(handle)?;
        }
        // Without a list, "inherit" would mean every inheritable handle.
        let inherit = if inherited.is_empty() { FALSE } else { TRUE };
        // SAFETY: `program`, `command_line` and `folder` are live and end in a
        // NUL, checked above, and `command_line` is writable as documented.
        // `environment_block` ends `environment` with an empty entry, in UTF-16
        // as the flag says. `startup` is a STARTUPINFOEXW with its own size, as
        // the other flag says, and its attribute list was initialized and is
        // deleted only after the call, as are the handle arrays it points to.
        // The handles are borrowed and so open. `started` is live and writable.
        let ok = unsafe {
            CreateProcessW(
                self.program.as_ptr(),
                self.command_line.as_mut_ptr(),
                null(),
                null(),
                inherit,
                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT | flags,
                self.environment
                    .as_ref()
                    .map_or(null(), |block| block.as_ptr().cast()),
                self.folder
                    .as_ref()
                    .map_or(null(), |folder| folder.as_ptr()),
                (&raw const startup).cast(),
                &raw mut started,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so both are open handles nothing else
        // owns. The thread handle is of no use here and closes at once.
        let (process, _thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(started.hProcess),
                OwnedHandle::from_raw_handle(started.hThread),
            )
        };
        Ok(Process::new(process, started.dwProcessId))
    }
}

/// A list of process attributes. The list stores pointers to the values it is
/// given, so it borrows them for as long as it lives.
struct Attributes<'a> {
    /// Opaque to us. `usize` only for its alignment.
    list: Vec<usize>,
    values: PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: a null list is the documented way to ask for the size, which
        // is written to the live `size`.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &raw mut size) };
        // That call reports failure even when it answers, so look at the size.
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: `list` is live, writable and at least `size` bytes long.
        let ok = unsafe {
            InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), count, 0, &raw mut size)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            list,
            values: PhantomData,
        })
    }

    /// Set an attribute whose value is a list of handles.
    fn set(&mut self, attribute: u32, handles: &'a [HANDLE]) -> io::Result<()> {
        // SAFETY: `new` initialized the list. `handles` is as long as the size
        // passed, and `'a` keeps it alive and unchanged until the list is
        // gone. The two outputs are optional.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.list.as_mut_ptr().cast(),
                0,
                attribute as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: a value exists only if `new` initialized the list, and this
        // is the one place that deletes it.
        unsafe { DeleteProcThreadAttributeList(self.list.as_mut_ptr().cast()) };
    }
}

/// `text` in UTF-16 with a NUL at its end. A NUL inside it is refused, since
/// Windows would silently stop reading there.
fn nul_terminated(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide = without_nul(text)?;
    wide.push(0);
    Ok(wide)
}

fn without_nul(text: &OsStr) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(invalid("a program, argument, folder or variable has a NUL"));
    }
    Ok(wide)
}

/// `path` without a `\\?\` prefix, if it means the same without one. Windows
/// does not accept the prefix on a current folder, and `fs::canonicalize`
/// always adds it. A path too long for Windows without the prefix keeps it.
fn plain_path(path: &Path) -> PathBuf {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.len() >= MAX_PATH as usize {
        return path.to_owned();
    }
    let strip = |prefix: &str| {
        let prefix: Vec<u16> = prefix.encode_utf16().collect();
        wide.strip_prefix(&prefix[..]).map(OsString::from_wide)
    };
    let plain = if let Some(share) = strip(r"\\?\UNC\") {
        let mut plain = OsString::from(r"\\");
        plain.push(share);
        plain
    } else if let Some(plain) = strip(r"\\?\") {
        plain
    } else {
        return path.to_owned();
    };
    // Windows reads a plain path by more rules (`..`, trailing dots, device
    // names). Only one that those rules leave alone is the same path.
    match std::path::absolute(&plain) {
        Ok(full) if full.as_os_str() == plain => full,
        _ => path.to_owned(),
    }
}

/// The value `command` itself sets for `PATH`, if it does.
fn changed_path(command: &Command) -> Option<&OsStr> {
    command
        .get_envs()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .and_then(|(_, value)| value)
}

/// Find the file to run for `program`, the way `Command` does.
///
/// A path is used as it is, or with `.exe` added if that file exists. A bare
/// name gets `.exe` if it has no dot, and is looked for in the `PATH` set for
/// the child, this program's own folder, the two system folders, and this
/// process's `PATH`.
///
/// Unlike `Command`, relative folders in a `PATH` are skipped, and a bare name
/// with a colon is refused: both would search a current folder, where a
/// repository can put its own `git.exe`.
fn resolve_program(program: &OsStr, child_path: Option<&OsStr>) -> io::Result<PathBuf> {
    let bytes = program.as_encoded_bytes();
    if matches!(bytes, [] | [.., b'\\' | b'/']) {
        return Err(invalid("program path has no file name"));
    }
    if bytes.contains(&0) {
        return Err(invalid("program path has a NUL"));
    }
    let with_exe = || {
        let mut name = program.to_owned();
        name.push(".exe");
        PathBuf::from(name)
    };
    // Does not follow a link, so an app alias counts as a file.
    let exists = |path: &PathBuf| fs::symlink_metadata(path).is_ok();
    if bytes.iter().any(|byte| matches!(byte, b'\\' | b'/')) {
        let is_exe = bytes
            .last_chunk::<4>()
            .is_some_and(|end| end.eq_ignore_ascii_case(b".exe"));
        let with_exe = with_exe();
        return Ok(if !is_exe && exists(&with_exe) {
            with_exe
        } else {
            PathBuf::from(program)
        });
    }
    if bytes.contains(&b':') {
        return Err(invalid("program name has a colon"));
    }
    let name = if bytes.contains(&b'.') {
        PathBuf::from(program)
    } else {
        with_exe()
    };
    let parent_path = env::var_os("PATH");
    let absolute = |list: Option<&OsStr>| -> Vec<PathBuf> {
        env::split_paths(list.unwrap_or_default())
            .filter(|folder| folder.is_absolute())
            .collect()
    };
    let own_folder = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_owned));
    absolute(child_path)
        .into_iter()
        .chain(own_folder)
        .chain(system_folders())
        .chain(absolute(parent_path.as_deref()))
        .map(|folder| folder.join(&name))
        .find(exists)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "program not found"))
}

/// The folders Windows itself searches for a program: `System32`, and the
/// Windows folder.
fn system_folders() -> impl Iterator<Item = PathBuf> {
    let mut buffer = [0u16; MAX_PATH as usize + 1];
    let size = buffer.len() as u32;
    // Zero is an error, and more than the buffer holds is the size needed.
    let folder = |buffer: &[u16], length: u32| {
        let name = buffer.get(..length as usize)?;
        (!name.is_empty()).then(|| PathBuf::from(OsString::from_wide(name)))
    };
    // SAFETY: `buffer` is live and writable, and `size` is its length.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), size) };
    let system = folder(&buffer, length);
    // SAFETY: as above.
    let length = unsafe { GetWindowsDirectoryW(buffer.as_mut_ptr(), size) };
    let windows = folder(&buffer, length);
    system.into_iter().chain(windows)
}

/// Whether Windows would hand `program` to `cmd.exe`. Asked of the full path,
/// because Windows drops dots and spaces at the end of a name.
fn is_batch_file(program: &Path) -> io::Result<bool> {
    let full = std::path::absolute(program)?;
    // Lossy text is enough: the ending looked for is ASCII.
    let name = full.to_string_lossy().to_ascii_lowercase();
    let name = name.trim_end_matches(['.', ' ']);
    Ok(name.ends_with(".bat") || name.ends_with(".cmd"))
}

/// The whole command line: the program as the caller named it, which is what
/// the child sees as its own name, and every argument.
fn command_line(command: &Command) -> io::Result<Vec<u16>> {
    let quote = u16::from(b'"');
    let mut line = vec![quote];
    // Always quoted. A file name cannot contain a quote, and which file runs
    // is passed separately, so this text cannot change it.
    line.extend(without_nul(command.get_program())?);
    line.push(quote);
    for argument in command.get_args() {
        line.push(u16::from(b' '));
        append_argument(&mut line, argument)?;
    }
    line.push(0);
    // CreateProcessW counts UTF-16 code units, including the terminating NUL.
    // Check the encoded line, including quotes and doubled backslashes, before
    // creating any process. Microsoft: CreateProcessW, lpCommandLine.
    if line.len() > 32_767 {
        return Err(invalid("Windows command line exceeds the 32,767 UTF-16 code unit limit (including the terminating NUL)"));
    }
    Ok(line)
}

/// Append `argument` so that the usual Windows rules (`CommandLineToArgvW`
/// and the C runtime) read back exactly it. The rules are `Command`'s own:
/// quote it if it is empty or has a space or tab, put a backslash before every
/// quote inside, and double the backslashes in front of any quote.
fn append_argument(line: &mut Vec<u16>, argument: &OsStr) -> io::Result<()> {
    let (quote, backslash) = (u16::from(b'"'), u16::from(b'\\'));
    let argument = without_nul(argument)?;
    let quoted = argument.is_empty()
        || argument
            .iter()
            .any(|&unit| unit == u16::from(b' ') || unit == u16::from(b'\t'));
    if quoted {
        line.push(quote);
    }
    // Backslashes directly before the current unit.
    let mut backslashes = 0;
    for unit in argument {
        if unit == quote {
            line.extend(std::iter::repeat_n(backslash, backslashes + 1));
        }
        backslashes = if unit == backslash {
            backslashes + 1
        } else {
            0
        };
        line.push(unit);
    }
    if quoted {
        line.extend(std::iter::repeat_n(backslash, backslashes));
        line.push(quote);
    }
    Ok(())
}

/// The name of an environment variable. Windows ignores its case, by a table
/// of its own, so Windows is asked to compare.
struct EnvName(Vec<u16>);

impl Ord for EnvName {
    fn cmp(&self, other: &Self) -> Ordering {
        // SAFETY: both pointers are to live text of the length passed.
        let result = unsafe {
            CompareStringOrdinal(
                self.0.as_ptr(),
                self.0.len() as i32,
                other.0.as_ptr(),
                other.0.len() as i32,
                TRUE,
            )
        };
        // The answers are 1, 2 and 3 for less, equal and greater.
        result.cmp(&CSTR_EQUAL)
    }
}

impl PartialOrd for EnvName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for EnvName {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for EnvName {}

/// Compare environment names with Windows' case-insensitive ordinal table.
/// Values and command-line arguments must not use this comparison.
pub fn environment_name_eq(left: &str, right: &str) -> bool {
    EnvName(left.encode_utf16().collect()) == EnvName(right.encode_utf16().collect())
}

/// Compare a name's prefix with the same Windows table used for whole names.
pub fn environment_name_has_prefix(name: &str, prefix: &str) -> bool {
    let prefix = EnvName(prefix.encode_utf16().collect());
    let name = EnvName(name.encode_utf16().take(prefix.0.len()).collect());
    name == prefix
}

/// This process's environment with `command`'s changes, as `NAME=value`
/// entries in the order Windows wants, each ended by a NUL and the whole by
/// one more. `None` if there are no changes, which lets the child inherit.
fn environment_block(command: &Command) -> io::Result<Option<Vec<u16>>> {
    if command.get_envs().next().is_none() {
        return Ok(None);
    }
    let mut variables = BTreeMap::new();
    for (name, value) in env::vars_os() {
        variables.insert(EnvName(without_nul(&name)?), without_nul(&value)?);
    }
    for (name, value) in command.get_envs() {
        let name = EnvName(without_nul(name)?);
        match value {
            Some(value) => variables.insert(name, without_nul(value)?),
            None => variables.remove(&name),
        };
    }
    let mut block = Vec::new();
    for (name, value) in variables {
        block.extend(name.0);
        block.push(u16::from(b'='));
        block.extend(value);
        block.push(0);
    }
    // An empty block still needs both NULs.
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(Some(block))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::job::take_given;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::windows::io::RawHandle;
    use std::sync::{mpsc, Barrier};
    use std::thread;

    /// Counts the NUL too: one more plain unit must fail before CreateProcessW.
    #[test]
    fn the_command_line_limit_counts_quotes_and_the_terminating_nul() {
        let mut command = Command::new("test.exe");
        command.arg("a".repeat(32_767 - 12));
        assert_eq!(command_line(&command).unwrap().len(), 32_767);
        let mut command = Command::new("test.exe");
        command.arg("a".repeat(32_767 - 11));
        let error = command_line(&command).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("32,767"));
        // This raw argument is under the limit; escaping its quotes is not.
        let mut command = Command::new("test.exe");
        command.arg("\"".repeat(17_000));
        assert!(command_line(&command).is_err());
    }

    /// What the test binary does when it is started as a child.
    const MODE: &str = "MV_WIN_TEST_CHILD";
    const HANDLE_NUMBER: &str = "MV_WIN_TEST_HANDLE";
    const VALUE: &str = "MV_WIN_TEST_VALUE";
    /// How long a `hold` child lives if nothing stops it. Longer than
    /// `PATIENCE`, so a child that was not killed fails its test.
    const HOLD: Duration = Duration::from_secs(120);
    const PATIENCE: Duration = Duration::from_secs(30);

    /// This test binary, set to run only [`child`] in `mode`.
    fn fixture(mode: &str) -> Command {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "process::tests::child", "--ignored"])
            .arg("--nocapture")
            .env(MODE, mode);
        command
    }

    /// Both outputs piped, and an empty input.
    const OUTPUTS: Pipes = Pipes {
        stdin: false,
        stdout: true,
        stderr: true,
    };

    fn hex(text: &OsStr) -> String {
        text.encode_wide()
            .map(|unit| format!("{unit:04x}"))
            .collect()
    }

    #[test]
    #[ignore = "child fixture, started only by the other tests"]
    fn child() {
        let Ok(mode) = env::var(MODE) else { return };
        match mode.as_str() {
            "hold" => {
                println!("\n@ready");
                thread::sleep(HOLD);
            }
            // The grandchild shares this child's output pipes and is the one
            // that says it is ready.
            "parent" => {
                let mut grandchild = fixture("hold").spawn().unwrap();
                grandchild.wait().unwrap();
            }
            // Starts more all the time, but not without end.
            "breeder" => {
                let mut born = Vec::new();
                for _ in 0..50 {
                    born.push(fixture("hold").spawn().unwrap());
                }
                thread::sleep(HOLD);
            }
            "report" => {
                println!();
                for argument in env::args_os().skip_while(|arg| arg != "--").skip(1) {
                    println!("@argument {}", hex(&argument));
                }
                println!("@folder {}", hex(env::current_dir().unwrap().as_os_str()));
                for name in ["OS", "PATHEXT", VALUE] {
                    let value = env::var_os(name).map(|value| hex(&value));
                    println!("@variable {name} {value:?}");
                }
            }
            // Through a file of its own: `print!` calls a missing or closed
            // stream a success, and so would hide exactly what is asked here.
            "write-both" => {
                for stream in [
                    io::stdout().as_handle().try_clone_to_owned().unwrap(),
                    io::stderr().as_handle().try_clone_to_owned().unwrap(),
                ] {
                    File::from(stream).write_all(b"@written\n").unwrap();
                }
                assert_eq!(io::stdin().read(&mut [0u8; 1]).unwrap(), 0);
                std::process::exit(9);
            }
            "use-handle" => {
                let number: usize = env::var(HANDLE_NUMBER).unwrap().parse().unwrap();
                // SAFETY: the test marked this handle as inheritable, so an
                // ordinary child has it under the same number, and nothing
                // else in this process knows about it.
                let mut file = unsafe { File::from_raw_handle(number as RawHandle) };
                file.write_all(b"!").unwrap();
            }
            code => std::process::exit(code.parse().unwrap()),
        }
    }

    /// Read `pipe` on a thread, so that a test can give up on it. The channel
    /// closes when the pipe ends, which is when its last writer is gone.
    fn lines(pipe: PipeReader) -> mpsc::Receiver<String> {
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).split(b'\n') {
                // An error is passed on as text, or it would look like the end.
                let line = line.unwrap_or_else(|error| format!("read error {error}").into());
                if send
                    .send(String::from_utf8_lossy(&line).trim_end().to_owned())
                    .is_err()
                {
                    break;
                }
            }
        });
        receive
    }

    fn wait_until_ready(output: &mpsc::Receiver<String>) {
        while output.recv_timeout(PATIENCE).expect("child is not ready") != "@ready" {}
    }

    /// Wait for the end of the pipe and return what was still in it. Fails if
    /// some process keeps the pipe open.
    fn rest_until_closed(output: &mpsc::Receiver<String>) -> Vec<String> {
        let mut rest = Vec::new();
        loop {
            match output.recv_timeout(PATIENCE) {
                Ok(line) => rest.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => return rest,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("a process still holds the pipe"),
            }
        }
    }

    /// Fails if only the direct child is killed, or if a grandchild starts
    /// outside the job: it would hold the pipe for `HOLD`. Fails too if a wait
    /// past its deadline reports an exit.
    #[test]
    fn killing_the_job_ends_a_grandchild() {
        let mut child = JobChild::spawn(&fixture("parent"), OUTPUTS).unwrap();
        let output = lines(child.stdout.take().unwrap());
        wait_until_ready(&output);
        assert_eq!(child.wait(Some(Duration::from_millis(20))).unwrap(), None);
        child.kill_all().unwrap();
        // Not which code: if the grandchild goes first, the child may still end
        // by itself.
        assert!(child.wait(Some(PATIENCE)).unwrap().is_some());
        rest_until_closed(&output);
    }

    /// Fails if the job outlives its handle: without the kill-on-close limit
    /// both processes would hold the pipe for `HOLD`.
    #[test]
    fn dropping_the_child_ends_a_grandchild() {
        let mut child = JobChild::spawn(&fixture("parent"), OUTPUTS).unwrap();
        let output = lines(child.stdout.take().unwrap());
        wait_until_ready(&output);
        drop(child);
        rest_until_closed(&output);
    }

    /// Fails if `end_all` returns while a member lives, or if a process born
    /// while the others are killed gets away: it would hold the pipe for
    /// `HOLD`. Also fails if Windows refuses a limit below the number of
    /// members, which its documentation leaves open.
    #[test]
    fn ending_a_job_leaves_nothing_behind_even_if_it_keeps_growing() {
        for mode in ["parent", "breeder"] {
            let mut child = JobChild::spawn(&fixture(mode), OUTPUTS).unwrap();
            let output = lines(child.stdout.take().unwrap());
            wait_until_ready(&output);
            assert!(child.job.active().unwrap() >= 2, "{mode}");
            child.job.end_all().unwrap();
            assert_eq!(child.job.active().unwrap(), 0, "{mode}");
            assert!(child.wait(Some(Duration::ZERO)).unwrap().is_some());
            rest_until_closed(&output);
            // Again, on an empty job.
            child.job.end_all().unwrap();
        }
    }

    /// Fails if a wrong number gives a handle, or if taking one closes the
    /// handle it was made from or leads to another file.
    #[test]
    fn a_given_handle_is_taken_as_a_second_one() {
        assert!(take_given(0).is_err());
        assert!(take_given(0x00ff_fff0).is_err());
        let (mut read, write) = io::pipe().unwrap();
        let write = OwnedHandle::from(write);
        let taken = take_given(write.as_raw_handle() as usize).unwrap();
        File::from(taken).write_all(b"1").unwrap();
        File::from(write).write_all(b"2").unwrap();
        let mut text = String::new();
        read.read_to_string(&mut text).unwrap();
        assert_eq!(text, "12");
    }

    /// Fails if this process counts as ended, or if a handle to something else
    /// is taken for a process.
    #[test]
    fn only_a_handle_to_a_process_becomes_one() {
        let own = Process::current().unwrap();
        let again = take_given(own.as_handle().as_raw_handle() as usize).unwrap();
        let again = Process::try_from(again).unwrap();
        assert_eq!(again.id(), std::process::id());
        assert_eq!(again.wait(Some(Duration::ZERO)).unwrap(), None);
        assert!(Process::try_from(null_device().unwrap()).is_err());
    }

    /// Fails if a child inherits a handle that is not on its list: the marked
    /// pipe, or the other child's output, would then stay open while that
    /// child runs. The ordinary child shows that the mark works.
    #[test]
    fn two_children_started_together_inherit_nothing_but_their_own_handles() {
        let (read, write) = io::pipe().unwrap();
        let write = OwnedHandle::from(write);
        allow_inheriting(&write).unwrap();
        let number = write.as_raw_handle() as usize;
        let ordinary = fixture("use-handle")
            .env(HANDLE_NUMBER, number.to_string())
            .output()
            .unwrap();
        assert!(ordinary.status.success(), "{ordinary:?}");

        let together = Barrier::new(2);
        let start = || {
            together.wait();
            JobChild::spawn(&fixture("hold"), OUTPUTS).unwrap()
        };
        let (mut first, mut second) = thread::scope(|scope| {
            let first = scope.spawn(start);
            let second = scope.spawn(start);
            (first.join().unwrap(), second.join().unwrap())
        });
        let first_output = lines(first.stdout.take().unwrap());
        let second_output = lines(second.stdout.take().unwrap());
        wait_until_ready(&first_output);
        wait_until_ready(&second_output);

        drop(write);
        assert_eq!(rest_until_closed(&lines(read)), ["!"]);
        assert_eq!(first.wait(Some(Duration::ZERO)).unwrap(), None);
        drop(first);
        rest_until_closed(&first_output);
        assert_eq!(second.wait(Some(Duration::ZERO)).unwrap(), None);
    }

    /// Fails if an argument is split, joined, dropped or changed, if the
    /// folder or a variable differs from what was asked, or if anything
    /// differs from what the same child gets from `Command` itself. Names are
    /// given in the wrong case, so comparing them exactly fails too.
    #[test]
    fn a_child_gets_what_an_ordinary_command_would_give_it() {
        let arguments = [
            "plain",
            "two words",
            "",
            "tab\there",
            "line\nbreak",
            "quote\"inside",
            "\"all quoted\"",
            "\"",
            r"trailing\",
            r"space and trailing\",
            r"space and two\\",
            r#"backslashes\\"before a quote"#,
            r#"no-space\\\"quote"#,
            r"C:\a folder\file",
            "%PATH% ^&|<>",
            "*",
            "h\u{e9}llo \u{4e16}\u{754c} \u{1f980}",
            "",
        ];
        // Both must exist, or removing and replacing them would prove nothing.
        assert!(env::var_os("OS").is_some() && env::var_os("PATHEXT").is_some());
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("a f\u{f6}lder");
        fs::create_dir(&folder).unwrap();
        // This form starts with `\\?\`, which has to be taken off.
        let folder = fs::canonicalize(folder).unwrap();
        let mut command = fixture("report");
        command
            .arg("--")
            .args(arguments)
            .current_dir(&folder)
            .env("os", "changed")
            .env_remove("pathext")
            .env(VALUE, "a=b \u{fc} ");

        let mut child = JobChild::spawn(&command, OUTPUTS).unwrap();
        let output = rest_until_closed(&lines(child.stdout.take().unwrap()));
        assert_eq!(child.wait(Some(PATIENCE)).unwrap(), Some(0), "{output:?}");
        let reported = |lines: Vec<String>| -> Vec<String> {
            lines
                .into_iter()
                .filter(|line| line.starts_with('@'))
                .collect()
        };
        let reported_here = reported(output);

        let mut expected: Vec<String> = arguments
            .iter()
            .map(|argument| format!("@argument {}", hex(argument.as_ref())))
            // An empty argument leaves a space that reading the line trims.
            .map(|line| line.trim_end().to_owned())
            .collect();
        expected.push(format!("@folder {}", hex(plain_path(&folder).as_os_str())));
        let variable = |name: &str, value: Option<&str>| {
            let value = value.map(|value| hex(value.as_ref()));
            format!("@variable {name} {value:?}")
        };
        expected.push(variable("OS", Some("changed")));
        expected.push(variable("PATHEXT", None));
        expected.push(variable(VALUE, Some("a=b \u{fc} ")));
        assert_eq!(reported_here, expected);

        let ordinary = command.output().unwrap();
        assert!(ordinary.status.success(), "{ordinary:?}");
        let ordinary = String::from_utf8(ordinary.stdout).unwrap();
        let ordinary = ordinary.lines().map(|line| line.trim_end().to_owned());
        assert_eq!(reported_here, reported(ordinary.collect()));
    }

    /// Fails if the code is lost or cut, or if 259 is taken for "still
    /// running", which is what Windows itself calls that code.
    #[test]
    fn the_exit_code_arrives() {
        for code in [0, 7, 259, -1_073_741_819] {
            let child = JobChild::spawn(&fixture(&code.to_string()), OUTPUTS).unwrap();
            assert_eq!(child.wait(Some(PATIENCE)).unwrap(), Some(code as u32));
        }
    }

    /// Fails if a stream that is not piped is a missing or closed handle, which
    /// makes the child's write an error, if it is mixed up with another one, or
    /// if a pipe is made that nobody asked for.
    #[test]
    fn each_output_is_a_pipe_or_the_null_device() {
        for (stdout, stderr) in [(false, false), (true, false), (false, true)] {
            let pipes = Pipes {
                stdin: false,
                stdout,
                stderr,
            };
            let mut child = JobChild::spawn(&fixture("write-both"), pipes).unwrap();
            let outputs = [child.stdout.take(), child.stderr.take()];
            assert_eq!(child.wait(Some(PATIENCE)).unwrap(), Some(9), "{pipes:?}");
            for (output, piped) in outputs.into_iter().zip([stdout, stderr]) {
                assert_eq!(output.is_some(), piped, "{pipes:?}");
                if let Some(output) = output {
                    let written = rest_until_closed(&lines(output));
                    assert!(written.iter().any(|line| line.ends_with("@written")));
                }
            }
        }
    }

    /// Fails if a batch file is started under any spelling of its name, which
    /// would leave the marker. `Command` runs the same file at the end, so the
    /// file does work.
    #[test]
    fn a_batch_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        for name in ["run.cmd", "run.bat"] {
            fs::write(dir.path().join(name), "@echo ran> marker\r\n").unwrap();
        }
        for name in [
            "run.cmd",
            "RUN.CMD",
            "run.bat",
            "run.Bat",
            "run.cmd.",
            "run.bat .",
        ] {
            let mut command = Command::new(dir.path().join(name));
            command.arg("argument").current_dir(dir.path());
            let error = JobChild::spawn(&command, OUTPUTS).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name}: {error}");
        }
        // Found by name in a `PATH`, it is still refused.
        let mut command = Command::new("run.cmd");
        command.env("PATH", dir.path());
        let error = JobChild::spawn(&command, OUTPUTS).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert!(!marker.exists());

        let status = Command::new(dir.path().join("run.cmd"))
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success() && marker.exists());
    }

    /// Fails if a bare name is found in the current folder, through `PATH` or
    /// through a drive letter. The same file is found through its full folder,
    /// so it is there to be found.
    #[test]
    fn a_bare_name_is_not_looked_for_in_the_current_folder() {
        // Cargo runs tests in the crate's folder.
        let name = OsStr::new("Cargo.toml");
        let here = env::current_dir().unwrap();
        assert_eq!(
            resolve_program(name, Some(here.as_os_str())).unwrap(),
            here.join(name)
        );
        for relative in [None, Some("."), Some(r".\"), Some(r"src\..;.")] {
            let error = resolve_program(name, relative.map(OsStr::new)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{relative:?}");
        }
        let mut with_drive = OsString::from(&here.to_str().unwrap()[..2]);
        with_drive.push(name);
        assert!(fs::exists(&with_drive).unwrap(), "{with_drive:?}");
        let error = resolve_program(&with_drive, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// Fails if a system program is not found by name, if `.exe` is not added
    /// to a name or a path, or if a missing program is not an error.
    #[test]
    fn a_program_is_found_with_and_without_its_extension() {
        let found = resolve_program(OsStr::new("cmd"), None).unwrap();
        assert!(found.is_absolute(), "{found:?}");
        assert!(found.ends_with("cmd.exe"), "{found:?}");
        let without = found.with_extension("");
        assert_eq!(resolve_program(without.as_os_str(), None).unwrap(), found);
        let missing = Command::new("mv-win-no-such-program");
        let error = JobChild::spawn(&missing, OUTPUTS).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    /// Fails if text is cut at a NUL instead of refused.
    #[test]
    fn a_nul_is_refused_everywhere() {
        let mut argument = fixture("0");
        argument.arg("a\0b");
        let mut value = fixture("0");
        value.env(VALUE, "a\0b");
        let mut folder = fixture("0");
        folder.current_dir("C:\\\0b");
        for command in [argument, value, folder, Command::new("cmd\0.exe")] {
            let error = JobChild::spawn(&command, OUTPUTS).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{command:?}");
        }
    }
}
