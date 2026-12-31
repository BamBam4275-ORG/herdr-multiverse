//! The host timer on Windows: one task of the current user in Task Scheduler for
//! each job.
//!
//! `schtasks.exe` registers a task from an XML file. The COM interface could do
//! the same and also delete an empty task folder, but only through a lot of
//! `unsafe` code. What the program tells us is read from its exit code and from
//! the XML it prints, never from its words, which Windows translates.
//!
//! What holds:
//!
//! - **Names.** The task is `\Multiverse\<job>-<SID>`. All users of a computer
//!   share one tree of tasks, so the name has the user in it. A task or a file of
//!   that name without [`MARKER`] is refused, and so is one that cannot be read.
//! - **Rights.** The task runs as the current user with least privileges, only
//!   while that user is signed in, and no password is asked for or stored.
//! - **Runs.** No second run starts while one is going. The task runs on battery,
//!   has no time limit, and starts late if a start was missed.
//! - **Secrecy.** The XML names our program, its folder and the user, and no
//!   value of the job. Those are in a private file, `<job>.json`, beside a copy of
//!   the XML in [`Host::task_dir`].
//! - **Failure.** An `install` that fails puts back the files and the tasks it
//!   replaced and removes the ones it added, and says what it could not.
//!
//! What does not:
//!
//! - **A console window**, without the helper. Windows gives every console program
//!   a console, and with it a window, unless the one who starts it says otherwise,
//!   and a task has no such setting: `Hidden` only hides the task in the list of
//!   tasks. So the task starts [`QUIET`], which is no console program, when that is
//!   beside our program. Without it, a window is open while a job runs. The job
//!   itself has none: see `run_job`.
//! - **Less than a minute.** Task Scheduler repeats a task every minute at most.
//! - **The task folder.** `schtasks.exe` cannot delete `\Multiverse`, so it stays,
//!   empty, after `uninstall`.
//!
//! Microsoft: [schtasks](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/schtasks-create),
//! [settings of a task](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-settingstype-complextype),
//! [who may read and change a task](https://learn.microsoft.com/en-us/windows/win32/taskschd/security-contexts-for-running-tasks),
//! [creation of a console](https://learn.microsoft.com/en-us/windows/console/creation-of-a-console).

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use super::{
    argv, every, must_run,
    names::{PROGRAM, RUN_JOB, STATUS_WRITE, SWEEP_TICK},
    plist_seconds, print_plan, refuse_read_only, remove_file, shown, tick_running_error,
    xml_escape, Host, Job, Runner, TimerState, MARKER,
};
use crate::exit::Failure;

/// The helper of the Windows package, `src/bin/multiverse-quiet.rs`: it takes the
/// name of a job and starts the [`PROGRAM`] beside it without a window.
const QUIET: &str = "multiverse-quiet.exe";

/// The shortest interval that a task can have.
/// Microsoft: [Interval](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-interval-repetitiontype-element).
const SHORTEST_SECONDS: u32 = 60;

/// `ERROR_FILE_NOT_FOUND` and `ERROR_PATH_NOT_FOUND` as an HRESULT: there is no
/// such task, or not even its folder. Every other code means "cannot tell".
const NO_SUCH_TASK: [u32; 2] = [0x8007_0002, 0x8007_0003];

/// Raise it with every change that an older `run-job` would get wrong.
const SCHEMA: u64 = 1;

fn job_name(job: Job) -> &'static str {
    match job {
        Job::SweepTick => SWEEP_TICK,
        Job::StatusWrite => STATUS_WRITE,
    }
}

fn task_name(job: Job, sid: &str) -> String {
    format!(r"\Multiverse\{}-{sid}", job_name(job))
}

fn failed(message: String) -> Failure {
    Failure::Operation(message)
}

/// What a job needs and a task cannot hold.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobFile {
    schema: u64,
    /// [`MARKER`].
    note: String,
    /// The words after the program.
    args: Vec<String>,
    /// Variables to set, over those of the user.
    env: Vec<(String, String)>,
    /// The folder the job starts in.
    cwd: PathBuf,
    /// Output is added at the end of this file.
    log: PathBuf,
}

impl JobFile {
    fn new(host: &Host, job: Job, interval_seconds: u64) -> Self {
        Self {
            schema: SCHEMA,
            note: MARKER.to_owned(),
            args: job.command_args(interval_seconds),
            env: host
                .job_env()
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
            cwd: host.home.clone(),
            log: host.job_log_path(job),
        }
    }

    fn text(&self) -> Result<String, Failure> {
        serde_json::to_string_pretty(self)
            .map(|text| text + "\n")
            .map_err(|e| failed(format!("timer: cannot write down the job: {e}")))
    }
}

/// The two files of a task.
struct Files {
    /// The [`JobFile`].
    job: PathBuf,
    /// The XML the task was registered from.
    definition: PathBuf,
}

impl Files {
    fn of(host: &Host, job: Job) -> Self {
        let file = |extension| host.task_dir.join(format!("{}.{extension}", job_name(job)));
        Self {
            job: file("json"),
            definition: file("xml"),
        }
    }

    fn both(&self) -> [&Path; 2] {
        [&self.job, &self.definition]
    }

    fn missing(&self) -> Option<&Path> {
        self.both().into_iter().find(|path| !path.exists())
    }

    /// The program that the task starts. It is read from our file and not from the
    /// scheduler, whose answer went through the code page of a console.
    fn starts(&self) -> Option<PathBuf> {
        starts(&read_text(&self.definition).ok()?)
    }

    fn refuse_foreign(&self) -> Result<(), Failure> {
        for path in self.both() {
            let ours = match read_text(path) {
                Ok(text) => text.contains(MARKER),
                Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                Err(_) => false,
            };
            if !ours {
                return Err(failed(format!(
                    "timer: {} exists but was not written by `multiverse timer install`; \
                     refusing to touch it",
                    path.display()
                )));
            }
        }
        Ok(())
    }
}

/// `text` in UTF-16 with a byte order mark, as its XML declaration says and as
/// Task Scheduler itself exports a task.
fn utf16(text: &str) -> Vec<u8> {
    std::iter::once(0xfeff)
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Read one of our files: UTF-16 with a byte order mark, or UTF-8.
fn read_text(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    let text = match bytes.strip_prefix(&[0xff, 0xfe]) {
        Some(wide) => {
            let units: Vec<u16> = wide
                .as_chunks()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            String::from_utf16(&units).ok()
        }
        None => String::from_utf8(bytes).ok(),
    };
    text.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "it is not text"))
}

fn write_private(path: &Path, contents: &[u8]) -> Result<(), Failure> {
    mv_core::atomic::write_atomic(path, contents)
        .map_err(|e| failed(format!("timer: cannot write {}: {e}", path.display())))
}

/// The helper beside `program`, if it can start that one: it only starts a regular
/// file with the name [`PROGRAM`].
fn quiet_beside(program: &Path) -> Option<PathBuf> {
    let is_file = |path: &Path| path.symlink_metadata().is_ok_and(|found| found.is_file());
    let is_ours = program
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(PROGRAM));
    let quiet = program.with_file_name(QUIET);
    (is_ours && is_file(program) && is_file(&quiet)).then_some(quiet)
}

/// The program that a task starts, and whether a window opens.
fn described(starts: &Path) -> String {
    let window = if is_quiet(starts) {
        "without a window".to_owned()
    } else {
        format!("a window will open during every run, because {QUIET} is not used")
    };
    format!("{} ({window})", starts.display())
}

fn is_quiet(starts: &Path) -> bool {
    starts.file_name().is_some_and(|name| name == QUIET)
}

/// Why a task that starts `starts` cannot run its job any more. Only the helper is
/// looked at: `install` chose it because it was there.
fn broken(starts: &Path) -> Option<String> {
    (is_quiet(starts) && quiet_beside(&starts.with_file_name(PROGRAM)).is_none()).then(|| {
        format!(
            "{} is missing, or {PROGRAM} beside it; run `multiverse timer install` again",
            starts.display()
        )
    })
}

/// The definition of the task. It names no value of the job, because others may
/// be able to read a task.
///
/// Neither the program nor the folder needs quoting: each has an element of its
/// own. The arguments are constant words, and the folder tells [`RUN_JOB`] where
/// the file of the job is.
fn definition(
    host: &Host,
    job: Job,
    interval_seconds: u64,
    sid: &str,
    first: SystemTime,
) -> String {
    let what = match job {
        Job::SweepTick => "Runs multiverse sweep --tick (quota park clock).",
        Job::StatusWrite => "Runs multiverse status --write (status feed snapshot).",
    };
    let interval = match job {
        Job::SweepTick => format!("PT{}M", interval_seconds / 60),
        Job::StatusWrite => format!("PT{interval_seconds}S"),
    };
    let program = Path::new(&host.program[0]);
    let (starts, arguments) = match quiet_beside(program) {
        Some(quiet) => (quiet, job_name(job).to_owned()),
        None => (
            program.to_owned(),
            format!("timer {RUN_JOB} {}", job_name(job)),
        ),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{what} {marker}</Description>
  </RegistrationInfo>
  <Triggers>
    <TimeTrigger>
      <Enabled>true</Enabled>
      <StartBoundary>{first}</StartBoundary>
      <Repetition>
        <Interval>{interval}</Interval>
      </Repetition>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{sid}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <Enabled>true</Enabled>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{starts}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{folder}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        marker = xml_escape(MARKER),
        first = mv_core::time::format_seconds_utc(first.into()),
        sid = xml_escape(sid),
        starts = xml_escape(&starts.display().to_string()),
        folder = xml_escape(&host.task_dir.display().to_string()),
    )
}

/// The text of the first `<tag>` in `xml`.
fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let after = xml.split_once(&format!("<{tag}>"))?.1;
    Some(after.split_once(&format!("</{tag}>"))?.0.trim())
}

/// The program that a definition of ours starts.
fn starts(definition: &str) -> Option<PathBuf> {
    let text = element(definition, "Command")?
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&");
    Some(PathBuf::from(text))
}

/// The interval of a task in seconds. Task Scheduler may write another form of
/// the same time than it was given, as `PT1H` for `PT60M`.
fn interval_seconds(xml: &str) -> Option<u64> {
    let text = element(xml, "Interval")?.strip_prefix('P')?;
    let (days, time) = text.split_once('T').unwrap_or((text, ""));
    let mut total = 0u64;
    for (part, units) in [
        (days, &[('D', 86_400)][..]),
        (time, &[('H', 3600), ('M', 60), ('S', 1)][..]),
    ] {
        let mut digits = String::new();
        for c in part.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
                continue;
            }
            let (_, seconds) = units.iter().find(|(unit, _)| *unit == c)?;
            let count: u64 = std::mem::take(&mut digits).parse().ok()?;
            total = total.checked_add(count.checked_mul(*seconds)?)?;
        }
        if !digits.is_empty() {
            return None;
        }
    }
    (total > 0).then_some(total)
}

/// The security identifier of the current user, which names it in every language
/// and is only letters, digits and `-`.
fn current_sid(runner: &mut impl Runner) -> Result<String, Failure> {
    let command = argv(&["whoami.exe", "/USER", "/FO", "CSV", "/NH"]);
    let out = runner
        .run(&command)
        .map_err(|e| failed(format!("timer: cannot run `{}`: {e}", shown(&command))))?;
    out.stdout
        .split('"')
        .rfind(|field| {
            field.starts_with("S-1-") && field[4..].chars().all(|c| c.is_ascii_digit() || c == '-')
        })
        .filter(|_| out.success)
        .map(str::to_owned)
        .ok_or_else(|| {
            failed(format!(
                "timer: `{}` did not name the current user: {}",
                shown(&command),
                out.stderr.trim()
            ))
        })
}

/// What Task Scheduler has under a name.
#[derive(Debug, PartialEq, Eq)]
enum Registered {
    Absent,
    /// With our marker, and the definition as it is now. Only the ASCII part of
    /// it is sure to be right: the rest went through the code page of a console.
    Ours(String),
    Foreign,
    /// Why nobody can tell.
    Unknown(String),
}

fn query(runner: &mut impl Runner, name: &str) -> Registered {
    let command = argv(&["schtasks.exe", "/Query", "/TN", name, "/XML", "/HRESULT"]);
    match runner.run(&command) {
        Ok(out) if out.success => {
            // In case it does answer in UTF-16.
            let xml = out.stdout.replace('\0', "");
            if xml.contains(MARKER) {
                Registered::Ours(xml)
            } else {
                Registered::Foreign
            }
        }
        Ok(out) => match out.code.map(|code| code as u32) {
            Some(code) if NO_SUCH_TASK.contains(&code) => Registered::Absent,
            Some(code) => {
                Registered::Unknown(format!("schtasks.exe: {code:#x} {}", out.stderr.trim()))
            }
            None => Registered::Unknown("schtasks.exe was ended".into()),
        },
        Err(e) => Registered::Unknown(format!("cannot run schtasks.exe: {e}")),
    }
}

/// Whether our task is registered. Refuses a task that is not ours, and one that
/// may not be.
fn ours_is_registered(runner: &mut impl Runner, name: &str) -> Result<bool, Failure> {
    match query(runner, name) {
        Registered::Absent => Ok(false),
        Registered::Ours(_) => Ok(true),
        Registered::Foreign => Err(failed(format!(
            "timer: the task {name} exists but was not made by `multiverse timer install`; \
             refusing to touch it"
        ))),
        Registered::Unknown(why) => Err(failed(format!(
            "timer: cannot tell whether the task {name} exists ({why}); nothing was changed"
        ))),
    }
}

/// `replace` only for a task that was seen to be ours. Without it, `schtasks.exe`
/// asks before it replaces a task, and here nobody answers.
fn create_argv(name: &str, definition: &Path, replace: bool) -> Vec<String> {
    let definition = definition.display().to_string();
    let mut command = argv(&["schtasks.exe", "/Create", "/TN", name, "/XML", &definition]);
    if replace {
        command.push("/F".to_owned());
    }
    command
}

fn delete_argv(name: &str) -> Vec<String> {
    argv(&["schtasks.exe", "/Delete", "/TN", name, "/F"])
}

fn run_argv(name: &str) -> Vec<String> {
    argv(&["schtasks.exe", "/Run", "/TN", name])
}

/// Refuse what a task could not run as it is written. Task Scheduler replaces
/// `$(Arg0)` in a folder, and is known to expand `%NAME%`.
/// Microsoft: [Task Actions](https://learn.microsoft.com/en-us/windows/win32/taskschd/task-actions).
fn check_paths(host: &Host) -> Result<(), Failure> {
    let [program] = host.program.as_slice() else {
        return Err(failed(format!(
            "timer: a task runs one program without words of its own, not `{}`; set \
             MULTIVERSE_INVOCATION to the path of multiverse.exe",
            shown(&host.program)
        )));
    };
    let is_exe = Path::new(program)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(failed(format!(
            "timer: the task's program {program} is not an .exe file"
        )));
    }
    let folder = host.task_dir.display().to_string();
    for path in [program, &folder] {
        if path.contains('%') || path.contains("$(") {
            return Err(failed(format!(
                "timer: {path} has a '%' or a '$(', which Task Scheduler would replace"
            )));
        }
    }
    Ok(())
}

/// One job on its way into Task Scheduler, and what was there before.
struct Change {
    job: Job,
    interval: u32,
    name: String,
    files: Files,
    /// The new contents, in the order of [`Files::both`].
    new: [String; 2],
    was_registered: bool,
    old: [Option<Vec<u8>>; 2],
}

impl Change {
    fn plan(
        host: &Host,
        runner: &mut impl Runner,
        (job, interval): (Job, u32),
        sid: &str,
        now: SystemTime,
    ) -> Result<Self, Failure> {
        let name = task_name(job, sid);
        let files = Files::of(host, job);
        files.refuse_foreign()?;
        let was_registered = ours_is_registered(runner, &name)?;
        let old = |path: &Path| match fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(format!(
                "timer: cannot read {}: {e}",
                path.display()
            ))),
        };
        let old = [old(&files.job)?, old(&files.definition)?];
        let seconds = plist_seconds(job, interval);
        // The first run is one interval from now, as on the other systems.
        let first = now + Duration::from_secs(seconds);
        let new = [
            JobFile::new(host, job, seconds).text()?,
            definition(host, job, seconds, sid, first),
        ];
        Ok(Self {
            job,
            interval,
            name,
            files,
            new,
            was_registered,
            old,
        })
    }

    fn create(&self) -> Vec<String> {
        create_argv(&self.name, &self.files.definition, self.was_registered)
    }

    fn apply(&self, runner: &mut impl Runner) -> Result<(), Failure> {
        write_private(&self.files.job, self.new[0].as_bytes())?;
        write_private(&self.files.definition, &utf16(&self.new[1]))?;
        must_run(runner, &self.create())
    }

    /// Put back what was there before, whether [`Self::apply`] got to its end or
    /// not. Says what it did, or what is left.
    fn undo(&self, runner: &mut impl Runner) -> Result<String, Failure> {
        let name = &self.name;
        if !self.was_registered {
            // First the task: it must not stay without its files.
            let gone = match query(runner, name) {
                Registered::Ours(_) => must_run(runner, &delete_argv(name)),
                Registered::Absent | Registered::Foreign => Ok(()),
                Registered::Unknown(why) => Err(failed(why)),
            };
            if let Err(cause) = gone {
                return Err(failed(format!(
                    "timer: rollback incomplete: the task {name} may still be registered, so \
                     its files stay; run `multiverse timer uninstall` to finish ({cause})"
                )));
            }
        }
        for (path, old) in self.files.both().into_iter().zip(&self.old) {
            match old {
                // Usually it was not replaced yet.
                Some(old) if fs::read(path).is_ok_and(|now| now == *old) => {}
                Some(old) => write_private(path, old)?,
                None => remove_file(path)?,
            }
        }
        if !self.was_registered {
            return Ok(format!("timer: rolled back {name}"));
        }
        if self.old[1].is_none() {
            return Err(failed(format!(
                "timer: the task {name} may have its new settings, since the file with the old \
                 ones was missing"
            )));
        }
        // Nothing says that a failed replacement left the old task as it was.
        must_run(runner, &create_argv(name, &self.files.definition, true))
            .map(|()| format!("timer: rolled back {name} to the previous timer"))
            .map_err(|cause| {
                failed(format!(
                    "timer: the previous task {name} may be gone or changed ({cause})"
                ))
            })
    }
}

/// Our folder goes when it is empty, and only then.
fn remove_empty_folder(host: &Host) {
    let _ = fs::remove_dir(&host.task_dir);
}

/// Everything is checked for every job before anything is changed.
pub(super) fn install(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    jobs: &[(Job, u32)],
    now: SystemTime,
    dry_run: bool,
) -> Result<(), Failure> {
    check_paths(host)?;
    if let Some((_, seconds)) = jobs
        .iter()
        .find(|(job, interval)| *job == Job::StatusWrite && *interval < SHORTEST_SECONDS)
    {
        return Err(failed(format!(
            "timer: Task Scheduler cannot run the status job every {seconds} seconds; choose \
             {SHORTEST_SECONDS} or more"
        )));
    }
    let sid = current_sid(runner)?;
    let changes = jobs
        .iter()
        .map(|job| Change::plan(host, runner, *job, &sid, now))
        .collect::<Result<Vec<_>, _>>()?;
    if dry_run {
        let files: Vec<(PathBuf, String)> = changes
            .iter()
            .flat_map(|change| change.files.both().into_iter().zip(&change.new))
            .map(|(path, text)| (path.to_owned(), text.clone()))
            .collect();
        let commands: Vec<Vec<String>> = changes.iter().map(Change::create).collect();
        print_plan(out, &files, &commands);
        out.push_str(&each_run(&changes));
        return Ok(());
    }
    mv_core::private::ensure_dir(&host.task_dir).map_err(|e| {
        failed(format!(
            "timer: cannot make the private folder {}: {e}",
            host.task_dir.display()
        ))
    })?;
    for (index, change) in changes.iter().enumerate() {
        if let Err(error) = change.apply(runner) {
            let mut lines = vec![error.to_string()];
            for change in changes[..=index].iter().rev() {
                lines.push(match change.undo(runner) {
                    Ok(done) => done,
                    Err(left) => left.to_string(),
                });
            }
            remove_empty_folder(host);
            lines.push("timer: run `multiverse timer install` again".to_owned());
            return Err(failed(lines.join("\n")));
        }
    }
    for change in &changes {
        out.push_str(&format!(
            "timer: installed {} from {}\n\
             runs {} {} {}; log {}\n",
            change.name,
            change.files.definition.display(),
            shown(&host.program),
            change.job.args().join(" "),
            every(change.job, change.interval),
            host.job_log_path(change.job).display()
        ));
    }
    out.push_str(&each_run(&changes));
    Ok(())
}

/// The line of `install` that says what the tasks start. It is the same program
/// for every job.
fn each_run(changes: &[Change]) -> String {
    changes
        .first()
        .and_then(|change| starts(&change.new[1]))
        .map(|starts| format!("timer: each run starts {}\n", described(&starts)))
        .unwrap_or_default()
}

/// Removes the tasks and files of both jobs, and keeps the logs. A run that is
/// going on goes on: `schtasks /Delete` does not interrupt it.
pub(super) fn uninstall(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let sid = current_sid(runner)?;
    let mut present = Vec::new();
    for job in Job::ALL {
        let (name, files) = (task_name(job, &sid), Files::of(host, job));
        files.refuse_foreign()?;
        let registered = ours_is_registered(runner, &name)?;
        if registered || files.both().iter().any(|path| path.exists()) {
            present.push((job, name, files, registered));
        }
    }
    if present.is_empty() {
        out.push_str(&format!(
            "timer: not installed (no task {}); nothing to remove\n",
            task_name(Job::SweepTick, &sid)
        ));
        return Ok(());
    }
    if dry_run {
        let deletes: Vec<Vec<String>> = present
            .iter()
            .filter(|(_, _, _, registered)| *registered)
            .map(|(_, name, _, _)| delete_argv(name))
            .collect();
        print_plan(out, &[], &deletes);
        for (_, _, files, _) in &present {
            for path in files.both().iter().filter(|path| path.exists()) {
                out.push_str(&format!("would remove {}\n", path.display()));
            }
        }
        return Ok(());
    }
    for (job, name, files, registered) in &present {
        // Unlike a plist, the files do not bring a task back, but a task without
        // them fails at every start. So they go only after it.
        if *registered {
            must_run(runner, &delete_argv(name))?;
        }
        for path in files.both() {
            remove_file(path)?;
        }
        out.push_str(&format!(
            "timer: removed {name}; kept {}\n",
            host.job_log_path(*job).display()
        ));
    }
    remove_empty_folder(host);
    Ok(())
}

/// Hold `sweep.lock`, or refuse because a tick has it. The process table cannot
/// tell a tick: it has the name of a program and not its arguments, and every
/// `multiverse` command has the same name. A dry run only looks.
fn refuse_while_a_tick_runs(
    host: &Host,
    dry_run: bool,
) -> Result<Option<mv_state::tasks::SweepLockGuard>, Failure> {
    use mv_state::tasks::{try_acquire_sweep_lock, SweepLock};
    let path = host.state_dir.join("sweep.lock");
    let cannot_tell = |e: io::Error| {
        failed(format!(
            "timer: cannot tell whether a `multiverse sweep --tick` is running ({}: {e}); \
             nothing was changed",
            path.display()
        ))
    };
    if !dry_run {
        return match try_acquire_sweep_lock(&host.state_dir) {
            Ok(SweepLock::Acquired(guard)) => Ok(Some(guard)),
            Ok(SweepLock::Held { .. }) => Err(tick_running_error()),
            Err(e) => Err(cannot_tell(e)),
        };
    }
    let locked = match fs::File::open(&path) {
        Ok(file) => mv_core::lock::is_file_locked(&file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    if locked.map_err(cannot_tell)? {
        return Err(tick_running_error());
    }
    Ok(None)
}

/// Register every installed task again from its file and start it once. That
/// brings back a task that somebody deleted, disabled or changed. A program that
/// was moved needs `install`, and so does a helper that is gone or came later.
pub(super) fn refresh(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let sid = current_sid(runner)?;
    let mut present = Vec::new();
    for job in Job::ALL {
        let (name, files) = (task_name(job, &sid), Files::of(host, job));
        files.refuse_foreign()?;
        let registered = ours_is_registered(runner, &name)?;
        match files.missing() {
            None => {
                if let Some(why) = files.starts().and_then(|starts| broken(&starts)) {
                    return Err(failed(format!(
                        "timer: the task {name} cannot start: {why}"
                    )));
                }
                present.push((job, name, files, registered));
            }
            Some(missing) if registered => {
                return Err(failed(format!(
                    "timer: the task {name} is registered, but {} is missing; run \
                     `multiverse timer install` again",
                    missing.display()
                )))
            }
            Some(_) => {}
        }
    }
    if present.is_empty() {
        out.push_str(&format!(
            "timer: not installed (no task {}); nothing to refresh\n",
            task_name(Job::SweepTick, &sid)
        ));
        return Ok(());
    }
    if !dry_run {
        refuse_read_only(host, "refresh")?;
    }
    let mut tick = refuse_while_a_tick_runs(host, dry_run)?;
    let create = |name: &str, files: &Files, registered: bool| {
        create_argv(name, &files.definition, registered)
    };
    if dry_run {
        let commands: Vec<Vec<String>> = present
            .iter()
            .flat_map(|(_, name, files, registered)| {
                [create(name, files, *registered), run_argv(name)]
            })
            .collect();
        print_plan(out, &[], &commands);
        return Ok(());
    }
    let mut errors = Vec::new();
    for (job, name, files, registered) in &present {
        if let Err(cause) = must_run(runner, &create(name, files, *registered)) {
            errors.push(format!(
                "timer: could not register {name} again; run `multiverse timer install` ({cause})"
            ));
            continue;
        }
        // The new run needs the lock.
        if *job == Job::SweepTick {
            drop(tick.take());
        }
        if let Err(cause) = must_run(runner, &run_argv(name)) {
            errors.push(cause.to_string());
            continue;
        }
        out.push_str(&format!("timer: refreshed {name}\n"));
        if let Some(starts) = files.starts() {
            out.push_str(&format!("  each run starts {}\n", described(&starts)));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(failed(errors.join("\n")))
    }
}

/// Report one job. As on macOS, "installed" is about the files and "loaded"
/// about the scheduler: a task that is there, ours, not disabled, and whose helper
/// is still there.
pub(super) fn status(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    job: Job,
) -> Result<TimerState, Failure> {
    let (label, loaded_label, starts_label) = match job {
        Job::SweepTick => ("timer", "loaded", "each run starts"),
        Job::StatusWrite => (
            "status job",
            "status job loaded",
            "each run of the status job starts",
        ),
    };
    let name = task_name(job, &current_sid(runner)?);
    let files = Files::of(host, job);
    let registered = query(runner, &name);
    // What the scheduler has counts, the file is what it was given.
    let seconds = match &registered {
        Registered::Ours(xml) => interval_seconds(xml),
        _ => None,
    }
    .or_else(|| interval_seconds(&read_text(&files.definition).ok()?));
    let missing = files.missing();
    match missing {
        None => {
            let every = match (job, seconds) {
                (_, None) => String::new(),
                (Job::SweepTick, Some(seconds)) => format!(", every {}m", seconds / 60),
                (Job::StatusWrite, Some(seconds)) => format!(", every {seconds}s"),
            };
            out.push_str(&format!(
                "{label}: installed from {}{every}\n",
                files.definition.display()
            ));
        }
        Some(path) => out.push_str(&format!(
            "{label}: not installed ({} absent)\n",
            path.display()
        )),
    }
    let starts = files.starts().filter(|_| missing.is_none());
    let broken = starts.as_deref().and_then(broken);
    let (loaded, why) = match registered {
        Registered::Ours(xml) if xml.contains("<Enabled>false</Enabled>") => {
            (Some(false), "is disabled".to_owned())
        }
        Registered::Ours(_) if broken.is_some() => (Some(false), "cannot start".to_owned()),
        Registered::Ours(_) => (Some(true), String::new()),
        Registered::Absent => (Some(false), String::new()),
        Registered::Foreign => (
            Some(false),
            "was not made by `multiverse timer install`".to_owned(),
        ),
        Registered::Unknown(why) => (None, format!("cannot be read: {why}")),
    };
    let answer = match loaded {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    };
    let space = if why.is_empty() { "" } else { " " };
    out.push_str(&format!("{loaded_label}: {answer} ({name}{space}{why})\n"));
    if let Some(starts) = starts {
        let what = broken.map_or_else(|| described(&starts), |why| format!("nothing; {why}"));
        out.push_str(&format!("{starts_label}: {what}\n"));
    }
    Ok(TimerState {
        installed: missing.is_none(),
        interval_minutes: seconds.map(|seconds| seconds / 60),
        loaded,
    })
}

/// The `PATH` of a job: the folders of our program and of `tools`, then the two
/// system folders, each once. Git has no place in a system folder of Windows, so
/// the caller names it. A folder that is relative, or that `PATH` would split, is
/// left out.
pub(super) fn minimal_path(
    program: &Path,
    tools: [Option<&Path>; 2],
    windows: Option<&Path>,
) -> String {
    let mut folders: Vec<String> = Vec::new();
    let found = std::iter::once(Some(program))
        .chain(tools)
        .flatten()
        .filter_map(Path::parent)
        .map(Path::to_owned);
    let system = windows
        .into_iter()
        .flat_map(|windows| [windows.join("System32"), windows.to_owned()]);
    for folder in found.chain(system) {
        let text = folder.display().to_string();
        let known = folders
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&text));
        if folder.is_absolute() && !text.contains([';', '"']) && !known {
            folders.push(text);
        }
    }
    folders.join(";")
}

/// Read the file of a job. It must be private: whoever can change it chooses
/// what runs. No message repeats a value.
#[cfg(any(windows, test))]
fn read_job(path: &Path) -> Result<JobFile, Failure> {
    use std::io::Read;
    let refused = |why: String| failed(format!("timer: {}: {why}", path.display()));
    let mut text = String::new();
    mv_core::secure_open::open_private_regular(path)
        .and_then(|mut file| file.read_to_string(&mut text))
        .map_err(|e| refused(e.to_string()))?;
    let file: JobFile = serde_json::from_str(&text)
        .map_err(|e| refused(format!("damaged at line {}", e.line())))?;
    if file.schema != SCHEMA {
        return Err(refused(format!(
            "it has version {}, and this multiverse reads only version {SCHEMA}; run \
             `multiverse timer install` again",
            file.schema
        )));
    }
    Ok(file)
}

/// The command of a job, without its streams. It never gets
/// `MULTIVERSE_READ_ONLY`, which the user may have set for every program: a
/// read-only tick parks and resumes nothing.
#[cfg(any(windows, test))]
fn job_command(file: &JobFile, program: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command
        .args(&file.args)
        .current_dir(&file.cwd)
        .env_remove("MULTIVERSE_READ_ONLY")
        .envs(file.env.iter().map(|(name, value)| (name, value)));
    command
}

/// `timer run-job <job>`, which a task runs in our folder: start the job with its
/// variables, its output at the end of the log, and wait for it. Ends with the
/// exit code of the job, so Task Scheduler shows that one.
///
/// The job gets a console without a window (`CREATE_NO_WINDOW`), and what it
/// starts shares that one. If this process has a window, it is the one that Windows
/// opened for the task. Started by [`QUIET`], it has none.
///
/// Waiting is what lets Task Scheduler see that the job still runs. If somebody
/// closes the window of this process, the job goes on: it has another console.
///
/// Microsoft: [Process Creation Flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags).
#[cfg(windows)]
pub(super) fn run_job(args: &clap::ArgMatches) -> Result<(), Failure> {
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let name = args.get_one::<String>("job").expect("clap requires a job");
    let folder = std::env::current_dir()
        .map_err(|e| failed(format!("timer: cannot tell the current folder: {e}")))?;
    let file = read_job(&folder.join(format!("{name}.json")))?;
    let unusable = |e: io::Error| failed(format!("timer: {}: {e}", file.log.display()));
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file.log)
        .map_err(unusable)?;
    let (stdout, stderr) = (
        log.try_clone().map_err(unusable)?,
        log.try_clone().map_err(unusable)?,
    );
    let status = std::env::current_exe().and_then(|program| {
        job_command(&file, &program)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
    });
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => {
            let message = format!("timer: cannot start the job {name}: {e}");
            // Nobody sees the console of a task.
            let _ = writeln!(log, "{message}");
            Err(failed(message))
        }
    }
}

#[cfg(test)]
mod tests;
