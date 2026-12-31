//! `multiverse timer install|uninstall|refresh|status`: the opt-in host clock for
//! the Nexus quota park (card `20261130-b-f39dae`, slice 5 — backlog
//! `20261203-b-57df22`).
//!
//! A quota park closes a project's Nexus, and a fully parked fleet has no
//! Nexus left to run `sweep --tick` — the tick that resumes it. This
//! installs a host timer, outside any Nexus, that runs
//! `<binary> sweep --tick` every `--interval-minutes` (default 60):
//!
//! - macOS: a user LaunchAgent, `~/Library/LaunchAgents/multiverse.sweep-tick.plist`
//!   (label prefixed with the plugin id), loaded with `launchctl bootstrap
//!   gui/<uid>`.
//! - Linux: a `systemd --user` timer and oneshot service,
//!   `multiverse-sweep-tick.{service,timer}` under
//!   `$XDG_CONFIG_HOME/systemd/user` (default `~/.config/systemd/user`),
//!   enabled with `systemctl --user`. Without a reachable `systemd --user`
//!   it writes nothing and prints a crontab line instead.
//!
//! The job carries the fleet environment `scripts/plugin-action.sh` sets for
//! every managed action — absolute `MULTIVERSE_CONFIG` and
//! `MULTIVERSE_STATE_DIR`, resolved here exactly the way every other
//! command resolves them — plus `HERDR_BIN_PATH` (when set) and a minimal
//! `PATH` ([`minimal_path`]): the program's directory, `herdr`'s, then the
//! system directories, because neither launchd nor systemd gives a job the
//! login shell's `PATH` and `sweep --tick` must still find `herdr`. Never
//! `MULTIVERSE_READ_ONLY`: a read-only tick parks and resumes nothing.
//!
//! The program is resolved exactly as the Claude Code status line's is
//! ([`SelfInvocation`]): the plugin wrapper's `MULTIVERSE_INVOCATION` when
//! set, else this binary's path as the OS reports it — never
//! canonicalized. Installed through a `PATH` symlink (`~/.local/bin/multiverse`
//! → a versioned plugin checkout), the job runs the symlink, so relinking
//! it to a new release moves the job along with it; a resolved path would
//! keep running the old checkout's binary, or a deleted one, after every
//! upgrade. (Linux's `current_exe` is already resolved by the kernel, so
//! there, install through `MULTIVERSE_INVOCATION` or rerun `install` after
//! an upgrade.) Output appends to `<state dir>/sweep-tick.log`, whose mtime
//! `status` reports as the last run.
//!
//! `status` ends with a `backup tick: needed|not needed` verdict
//! ([`backup_verdict`]); the home Nexus seed runs its backup
//! `sweep --tick` only on `needed`, so a healthy timer is never doubled.
//! On macOS, `status` also reads `launchctl print` and, when properties
//! contain `needs LWCR update` or the last exit reason is
//! `OS_REASON_CODESIGNING`, adds a line telling the operator to run
//! `multiverse timer refresh` (existing lines stay byte-identical when
//! that condition is absent).
//!
//! `refresh` re-bootstraps every installed job after an upgrade or relink
//! — the same bootout plus bootstrap as `install`, without rewriting a
//! plist whose bytes already match — then `launchctl kickstart` without
//! `-k`. launchd pins a launch-constraint (LWCR) code requirement to the
//! old binary's signature; a kickstart alone does not refresh it. After
//! bootout it polls `launchctl print` until the label is gone (or a short
//! bound), then retries bootstrap a few times: `bootout` can return before
//! launchd has finished removing the service. A bootstrap that still fails
//! names the label as UNLOADED and how to recover, and remaining jobs
//! still run (exit 1 at the end). Success stdout stays
//! `timer: refreshed <label>`. It refuses while a `multiverse sweep --tick`
//! process is running (exit 1), because bootout of a running tick would
//! kill it; a non-blocking `sweep.lock` hold covers the window between
//! that check and bootout. On Linux it runs
//! `systemctl --user daemon-reload` plus `systemctl --user start <unit>.timer`;
//! a crontab fallback is a no-op. No timer installed: print that, exit 0.
//!
//! `install` reuses those same wait-and-retry helpers after `bootout`. A
//! bootstrap that still fails rolls the new plist back (and any job this
//! run already loaded), names the label, says whether the plist was
//! rolled back, and tells the operator to run `multiverse timer install`
//! again. Rolling back a reinstall puts the files it replaced back and
//! loads them again, on macOS and Linux alike, so a failed interval change
//! keeps the working timer. Success stdout is unchanged.
//!
//! `install --status-interval-seconds N` (status feed slice 4,
//! `docs/proposals/status-feed.md` §6) adds a second unit beside it that
//! runs `<binary> status --write --trigger timer --interval-seconds N` every
//! `N` seconds (the snapshot's `producer.interval_s`):
//! `multiverse.status-write.plist`, or `multiverse-status-write.{service,timer}`.
//! It carries the same environment (never `MULTIVERSE_READ_ONLY`; its
//! systemd service also unsets one inherited from the user manager), logs to
//! `<state dir>/status-write.log`, and shares every guarantee below.
//! Without the flag `install` writes and loads exactly what it did before
//! and leaves an installed status job alone; `uninstall` removes both
//! units, and `status` reports both, the status job before the final
//! verdict line.
//!
//! Windows: one scheduled task per job, `\Multiverse\sweep-tick-<SID>` and
//! `\Multiverse\status-write-<SID>`, registered with `schtasks.exe` from an XML
//! definition. A task has no variables and no log file of its own, so it runs
//! the hidden `timer run-job`, which takes both from a private file. The
//! guarantees, and what Task Scheduler does not give, are in
//! `timer/task_scheduler.rs`.
//!
//! Opt-in only: nothing installs this automatically, `--dry-run` prints the
//! files and commands and writes nothing, and `uninstall` removes exactly
//! the files `install` wrote (each carries [`MARKER`]; a same-named file
//! without it is refused, never deleted). Every `launchctl`/`systemctl`/`id`/`pgrep`
//! call goes through [`Runner`], so tests never load a real agent. So does every
//! `schtasks.exe`/`whoami.exe` call; one Windows test uses the real ones, and
//! only when `MULTIVERSE_TEST_TASK_SCHEDULER=1` asks for it.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, SystemTime},
};

use clap::ArgMatches;

use super::accounts::SelfInvocation;
use super::doctor::{resolve_config_path, state_dir_from_config};
use crate::exit::Failure;

mod names;
mod task_scheduler;

/// The launchd label: the plugin id (`herdr-plugin.toml`'s `id`), then the
/// job.
pub(crate) const LAUNCHD_LABEL: &str = "multiverse.sweep-tick";

/// The systemd unit stem for both the `.service` and the `.timer`.
pub(crate) const SYSTEMD_UNIT: &str = "multiverse-sweep-tick";

/// The log file, directly under the fleet state directory (launchd and
/// systemd both create the file, neither creates a missing directory).
pub(crate) const LOG_NAME: &str = "sweep-tick.log";

/// The opt-in status job's launchd label.
pub(crate) const STATUS_LAUNCHD_LABEL: &str = "multiverse.status-write";

/// The opt-in status job's systemd unit stem.
pub(crate) const STATUS_SYSTEMD_UNIT: &str = "multiverse-status-write";

/// The opt-in status job's log, beside [`LOG_NAME`].
pub(crate) const STATUS_LOG_NAME: &str = "status-write.log";

/// Written into every file `install` writes; `uninstall` removes only a
/// file that carries it.
pub(crate) const MARKER: &str =
    "Written by `multiverse timer install`; remove with `multiverse timer uninstall`.";

/// The job's `PATH` after the program's and `herdr`'s directories, on macOS.
const MACOS_SYSTEM_PATH: [&str; 6] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// The same on Linux: systemd's own default `PATH`, sbin-first.
const LINUX_SYSTEM_PATH: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// Slack past the interval before an installed, loaded timer that has not
/// logged a run counts as stalled, so a tick that is merely a few minutes
/// late (launchd coalescing, a slow previous tick) does not double up.
pub(crate) const BACKUP_MARGIN_MINUTES: u64 = 15;

/// After `bootout`, poll `launchctl print` this many times (100 ms apart,
/// 5 s in production) before bootstrapping anyway. Tests use a zero sleep
/// so a lingering label is still observed across several polls without a
/// wall-clock wait.
const LABEL_GONE_POLLS: u32 = if cfg!(test) { 8 } else { 50 };
const LABEL_GONE_SLEEP: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(100)
};

/// Bounded retries after the label-gone wait: the first bootstrap can
/// still lose the launchctl race (`Bootstrap failed: 5: Input/output error`).
const BOOTSTRAP_ATTEMPTS: u32 = 3;
const BOOTSTRAP_RETRY_DELAY: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(200)
};

/// Which host scheduler to drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    MacOs,
    Linux,
    Windows,
}

/// Which job a unit runs: the sweep tick `install` always writes, or the
/// status snapshot writer `--status-interval-seconds` adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Job {
    SweepTick,
    StatusWrite,
}

impl Job {
    /// Both jobs, in the order `install`, `uninstall`, `refresh` and `status` visit them.
    const ALL: [Self; 2] = [Self::SweepTick, Self::StatusWrite];

    fn launchd_label(self) -> &'static str {
        match self {
            Self::SweepTick => LAUNCHD_LABEL,
            Self::StatusWrite => STATUS_LAUNCHD_LABEL,
        }
    }

    fn systemd_unit(self) -> &'static str {
        match self {
            Self::SweepTick => SYSTEMD_UNIT,
            Self::StatusWrite => STATUS_SYSTEMD_UNIT,
        }
    }

    fn log_name(self) -> &'static str {
        match self {
            Self::SweepTick => LOG_NAME,
            Self::StatusWrite => STATUS_LOG_NAME,
        }
    }

    /// The words after the program.
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::SweepTick => &["sweep", "--tick"],
            Self::StatusWrite => &["status", "--write", "--trigger", "timer"],
        }
    }

    /// The words the installed job runs: [`Self::args`], plus the status
    /// job's own `--interval-seconds`, so its snapshot records
    /// `producer.interval_s`.
    fn command_args(self, interval_seconds: u64) -> Vec<String> {
        let mut words: Vec<String> = self.args().iter().map(|w| (*w).to_owned()).collect();
        if self == Self::StatusWrite {
            words.push("--interval-seconds".to_owned());
            words.push(interval_seconds.to_string());
        }
        words
    }
}

/// Everything this command reads from the process, gathered once by
/// [`Host::from_process`] so the rest is testable against a temp `HOME`.
#[derive(Clone, Debug)]
pub(crate) struct Host {
    pub platform: Platform,
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, only when absolute (the XDG spec ignores a
    /// relative one).
    pub xdg_config_home: Option<PathBuf>,
    /// The command the job runs before `sweep --tick` ([`job_program`]):
    /// its first word is absolute.
    pub program: Vec<String>,
    /// Absolute `MULTIVERSE_CONFIG` for the job.
    pub config: PathBuf,
    /// Absolute `MULTIVERSE_STATE_DIR` for the job.
    pub state_dir: PathBuf,
    /// The job's minimal `PATH` ([`minimal_path`]).
    pub path: String,
    /// `HERDR_BIN_PATH`, when set to an absolute path.
    pub herdr_bin: Option<String>,
    /// `MULTIVERSE_READ_ONLY=1`: `install`/`uninstall` refuse to write.
    pub read_only: bool,
    /// Where the two files of each scheduled task are ([`task_dir`]). Only
    /// Windows uses it.
    pub task_dir: PathBuf,
}

/// The folder for the files of the scheduled tasks. It does not depend on the
/// config or the state directory, so `uninstall` finds what an `install` with
/// others made.
pub(crate) fn task_dir(home: &Path) -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join("AppData").join("Local"))
        .join("multiverse-timer")
}

impl Host {
    fn from_process(config: &Path) -> Result<Self, Failure> {
        let platform = if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(windows) {
            Platform::Windows
        } else {
            return Err(Failure::Operation(
                "timer: only macOS (launchd) and Linux (systemd --user or cron) are supported"
                    .into(),
            ));
        };
        let home = mv_config::load::resolve_home_dir()
            .ok_or_else(|| Failure::Operation("timer: cannot resolve the home directory".into()))?;
        let program = job_program(SelfInvocation::from_process())?;
        let config = super::canonical(config)
            .map_err(|e| Failure::Config(format!("cannot resolve {}: {e}", config.display())))?;
        let state_dir = state_dir_from_config(&config);
        if !state_dir.is_absolute() {
            return Err(Failure::Config(format!(
                "the fleet state directory {} is not absolute",
                state_dir.display()
            )));
        }
        let non_empty = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let herdr_bin = non_empty("HERDR_BIN_PATH").filter(|p| Path::new(p).is_absolute());
        let herdr = herdr_bin.as_ref().map(PathBuf::from).or_else(|| {
            let name = if cfg!(windows) { "herdr.exe" } else { "herdr" };
            find_on_path(name, std::env::var_os("PATH"))
        });
        let path = if platform == Platform::Windows {
            let git = find_on_path("git.exe", std::env::var_os("PATH"));
            let windows = std::env::var_os("SystemRoot").map(PathBuf::from);
            task_scheduler::minimal_path(
                Path::new(&program[0]),
                [herdr.as_deref(), git.as_deref()],
                windows.as_deref(),
            )
        } else {
            minimal_path(platform, Path::new(&program[0]), herdr.as_deref())
        };
        Ok(Self {
            platform,
            task_dir: task_dir(&home),
            home,
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
            program,
            config,
            state_dir,
            path,
            herdr_bin,
            read_only: std::env::var("MULTIVERSE_READ_ONLY").is_ok_and(|v| v == "1"),
        })
    }

    fn log_path(&self) -> PathBuf {
        self.job_log_path(Job::SweepTick)
    }

    fn job_log_path(&self, job: Job) -> PathBuf {
        self.state_dir.join(job.log_name())
    }

    fn plist_path(&self) -> PathBuf {
        self.job_plist_path(Job::SweepTick)
    }

    fn job_plist_path(&self, job: Job) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", job.launchd_label()))
    }

    fn unit_dir(&self) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config"))
            .join("systemd")
            .join("user")
    }

    fn service_path(&self) -> PathBuf {
        self.job_service_path(Job::SweepTick)
    }

    fn timer_path(&self) -> PathBuf {
        self.job_timer_path(Job::SweepTick)
    }

    fn job_service_path(&self, job: Job) -> PathBuf {
        self.unit_dir()
            .join(format!("{}.service", job.systemd_unit()))
    }

    fn job_timer_path(&self, job: Job) -> PathBuf {
        self.unit_dir()
            .join(format!("{}.timer", job.systemd_unit()))
    }

    /// The job's environment, in a fixed order; the same for both jobs, and
    /// never `MULTIVERSE_READ_ONLY`.
    fn job_env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("MULTIVERSE_CONFIG", self.config.display().to_string()),
            ("MULTIVERSE_STATE_DIR", self.state_dir.display().to_string()),
        ];
        if let Some(herdr) = &self.herdr_bin {
            env.push(("HERDR_BIN_PATH", herdr.clone()));
        }
        env.push(("PATH", self.path.clone()));
        env
    }

    /// The program and the job's words ([`Job::command_args`]), as argv.
    fn job_argv(&self, job: Job, interval_seconds: u64) -> Vec<String> {
        let mut words = self.program.clone();
        words.extend(job.command_args(interval_seconds));
        words
    }
}

/// The words the job runs before `sweep --tick`, resolved by
/// [`SelfInvocation`] exactly as the status line's command is, and never
/// canonicalized (see the module doc). launchd and systemd run argv, not a
/// shell, so a shell `MULTIVERSE_INVOCATION` must split into plain words
/// ([`command_words`]), and the first must be an absolute path.
pub(crate) fn job_program(invocation: Option<SelfInvocation>) -> Result<Vec<String>, Failure> {
    let words = match invocation {
        Some(SelfInvocation::Exe(exe)) => vec![exe.to_string_lossy().into_owned()],
        Some(SelfInvocation::Shell(command)) => command_words(&command).ok_or_else(|| {
            Failure::Operation(format!(
                "timer: MULTIVERSE_INVOCATION ({command}) is not a plain command a host timer \
                 can run without a shell"
            ))
        })?,
        None => {
            return Err(Failure::Operation(
                "timer: cannot resolve this binary".into(),
            ))
        }
    };
    if !Path::new(&words[0]).is_absolute() {
        return Err(Failure::Operation(format!(
            "timer: the job's program {} is not an absolute path; run `install` through an \
             absolute path or set MULTIVERSE_INVOCATION to one",
            words[0]
        )));
    }
    Ok(words)
}

/// A POSIX shell command split into words, honoring `'…'`, `"…"` and
/// backslash escapes. `None` for no words, an unterminated quote, or an
/// unquoted character a shell would expand or treat as syntax — the job
/// runs argv, not a shell, so those would not mean what they say.
pub(crate) fn command_words(command: &str) -> Option<Vec<String>> {
    const SYNTAX: &str = "$`;&|<>(){}[]*?~#!";
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => words.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('\\' | '"' | '$' | '`') => word.push(c),
                            '\n' => {}
                            c => {
                                word.push('\\');
                                word.push(c);
                            }
                        },
                        '$' | '`' => return None,
                        c => word.push(c),
                    }
                }
            }
            '\\' => match chars.next()? {
                '\n' => {}
                c => word.get_or_insert_with(String::new).push(c),
            },
            c if SYNTAX.contains(c) => return None,
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    (!words.is_empty()).then_some(words)
}

/// The first `name` file in an absolute directory of `path`, unresolved.
fn find_on_path(name: &str, path: Option<OsString>) -> Option<PathBuf> {
    std::env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// The job's `PATH`: `program`'s directory, `herdr`'s, then the platform's
/// system directories — each once, in that order. Not the installing
/// shell's `PATH`, which would bake every interactive entry (and its
/// duplicates) into a job that needs only these. A relative or
/// `:`-carrying directory is dropped: it would resolve against the job's
/// cwd, or split into two entries.
pub(crate) fn minimal_path(platform: Platform, program: &Path, herdr: Option<&Path>) -> String {
    let system: &[&str] = match platform {
        Platform::MacOs => &MACOS_SYSTEM_PATH,
        Platform::Linux => &LINUX_SYSTEM_PATH,
        // Another separator and other folders: `task_scheduler::minimal_path`.
        Platform::Windows => &[],
    };
    let mut dirs: Vec<String> = Vec::new();
    let found = [program.parent(), herdr.and_then(Path::parent)]
        .into_iter()
        .flatten()
        .map(|dir| dir.to_string_lossy().into_owned());
    for dir in found.chain(system.iter().map(|dir| (*dir).to_owned())) {
        if dir.starts_with('/') && !dir.contains(':') && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.join(":")
}

/// One finished subprocess.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunOutput {
    pub success: bool,
    /// The exit code, if there was one.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The seam every `launchctl`/`systemctl`/`id` call goes through. `Err`
/// means the program could not be started at all (not installed).
pub(crate) trait Runner {
    fn run(&mut self, argv: &[String]) -> io::Result<RunOutput>;
}

struct ProcessRunner;

impl Runner for ProcessRunner {
    fn run(&mut self, argv: &[String]) -> io::Result<RunOutput> {
        let output = run_to_end(argv)?;
        Ok(RunOutput {
            success: output.status.success(),
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(not(windows))]
fn run_to_end(argv: &[String]) -> io::Result<Output> {
    Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .output()
}

/// Run one of Windows' own programs, given by its name alone, with no input and
/// at most a minute of time: `schtasks.exe` can ask a question.
///
/// `run_bounded` looks for a bare name in this program's own folder, then in the
/// system folder that Windows names (`GetSystemDirectoryW`), and only then in
/// `PATH`. A file beside this program is refused here, so the system folder comes
/// first.
#[cfg(windows)]
fn run_to_end(argv: &[String]) -> io::Result<Output> {
    let beside = std::env::current_exe()?.with_file_name(&argv[0]);
    if fs::symlink_metadata(&beside).is_ok() {
        return Err(io::Error::other(format!(
            "{} would run instead of the program of Windows; remove it",
            beside.display()
        )));
    }
    mv_core::proc::run_bounded(
        Command::new(&argv[0]).args(&argv[1..]),
        None,
        mv_core::proc::Limits::within(Duration::from_secs(60)),
    )?
    .finished()
    .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "no answer within a minute"))
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// `launchctl bootout gui/<uid>/<label>` — `install` (when replacing),
/// `uninstall`, `refresh`, and install rollback all use this.
fn launchd_bootout_argv(domain: &str, job: Job) -> Vec<String> {
    argv(&[
        "launchctl",
        "bootout",
        &format!("{domain}/{}", job.launchd_label()),
    ])
}

/// `launchctl bootstrap gui/<uid> <plist>` — `install` and `refresh`.
fn launchd_bootstrap_argv(domain: &str, plist: &Path) -> Vec<String> {
    vec![
        "launchctl".to_owned(),
        "bootstrap".to_owned(),
        domain.to_owned(),
        plist.display().to_string(),
    ]
}

/// `launchctl kickstart gui/<uid>/<label>` without `-k` — `refresh` only.
/// `-k` would kill a running tick; we refuse instead of racing it.
fn launchd_kickstart_argv(domain: &str, job: Job) -> Vec<String> {
    argv(&[
        "launchctl",
        "kickstart",
        &format!("{domain}/{}", job.launchd_label()),
    ])
}

/// `launchctl print gui/<uid>/<label>` — `status` (loaded? and LWCR) and
/// `refresh` (wait until bootout has actually dropped the label).
fn launchd_print_argv(domain: &str, job: Job) -> Vec<String> {
    argv(&[
        "launchctl",
        "print",
        &format!("{domain}/{}", job.launchd_label()),
    ])
}

fn shown(argv: &[String]) -> String {
    argv.iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// POSIX single-quoting, only when the word needs it.
pub(super) fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A systemd unit-file value: `%` is a specifier and `$` an expansion in
/// `ExecStart=`, so both are doubled; the whole value is double-quoted.
fn systemd_quote(text: &str) -> String {
    let escaped = text
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

/// The LaunchAgent plist `install` writes on macOS for `job`, run every
/// `interval_seconds`.
pub(crate) fn render_job_plist(host: &Host, job: Job, interval_seconds: u64) -> String {
    let mut text = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
    );
    text.push_str(&format!("<!-- {} -->\n", xml_escape(MARKER)));
    text.push_str("<plist version=\"1.0\">\n<dict>\n");
    text.push_str(&format!(
        "\t<key>Label</key>\n\t<string>{}</string>\n",
        job.launchd_label()
    ));
    text.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for word in host.job_argv(job, interval_seconds) {
        text.push_str(&format!("\t\t<string>{}</string>\n", xml_escape(&word)));
    }
    text.push_str("\t</array>\n\t<key>EnvironmentVariables</key>\n\t<dict>\n");
    for (key, value) in host.job_env() {
        text.push_str(&format!(
            "\t\t<key>{key}</key>\n\t\t<string>{}</string>\n",
            xml_escape(&value)
        ));
    }
    text.push_str("\t</dict>\n");
    text.push_str(&format!(
        "\t<key>StartInterval</key>\n\t<integer>{interval_seconds}</integer>\n"
    ));
    text.push_str("\t<key>RunAtLoad</key>\n\t<false/>\n");
    let log = xml_escape(&host.job_log_path(job).display().to_string());
    text.push_str(&format!(
        "\t<key>StandardOutPath</key>\n\t<string>{log}</string>\n\
         \t<key>StandardErrorPath</key>\n\t<string>{log}</string>\n"
    ));
    text.push_str("</dict>\n</plist>\n");
    text
}

/// The oneshot service `install` writes on Linux for `job`, run every
/// `interval_seconds`. The status job's also drops a
/// `MULTIVERSE_READ_ONLY` the user manager's environment would hand it: a
/// read-only `status --write` would be a status job that never writes.
pub(crate) fn render_job_service(host: &Host, job: Job, interval_seconds: u64) -> String {
    let description = match job {
        Job::SweepTick => "Multiverse sweep --tick (quota park clock)",
        Job::StatusWrite => "Multiverse status --write (status feed snapshot)",
    };
    let mut text =
        format!("# {MARKER}\n[Unit]\nDescription={description}\n\n[Service]\nType=oneshot\n");
    if job == Job::StatusWrite {
        text.push_str("UnsetEnvironment=MULTIVERSE_READ_ONLY\n");
    }
    for (key, value) in host.job_env() {
        text.push_str(&format!(
            "Environment={}\n",
            systemd_quote(&format!("{key}={value}"))
        ));
    }
    let exec: Vec<String> = host.program.iter().map(|w| systemd_quote(w)).collect();
    text.push_str(&format!(
        "ExecStart={} {}\n",
        exec.join(" "),
        job.command_args(interval_seconds).join(" ")
    ));
    let log = host
        .job_log_path(job)
        .display()
        .to_string()
        .replace('%', "%%");
    text.push_str(&format!(
        "StandardOutput=append:{log}\nStandardError=append:{log}\n"
    ));
    text
}

/// The timer `install` writes on Linux: first tick one interval after the
/// timer starts (at install, and at each login), then every interval.
pub(crate) fn render_timer(interval_minutes: u32) -> String {
    format!(
        "# {MARKER}\n[Unit]\nDescription=Run multiverse sweep --tick every {interval_minutes} minutes\n\n\
         [Timer]\nOnActiveSec={interval_minutes}min\nOnUnitActiveSec={interval_minutes}min\n\
         Unit={SYSTEMD_UNIT}.service\n\n[Install]\nWantedBy=timers.target\n"
    )
}

/// The status job's timer, in seconds. `AccuracySec=1s`, because systemd's
/// default one-minute accuracy would coalesce a sub-minute interval.
pub(crate) fn render_status_timer(interval_seconds: u32) -> String {
    format!(
        "# {MARKER}\n[Unit]\nDescription=Run multiverse status --write every {interval_seconds} seconds\n\n\
         [Timer]\nOnActiveSec={interval_seconds}s\nOnUnitActiveSec={interval_seconds}s\n\
         AccuracySec=1s\nUnit={STATUS_SYSTEMD_UNIT}.service\n\n[Install]\nWantedBy=timers.target\n"
    )
}

/// A job's timer unit: minutes for the sweep tick, seconds for the status
/// job.
fn render_job_timer(job: Job, interval: u32) -> String {
    match job {
        Job::SweepTick => render_timer(interval),
        Job::StatusWrite => render_status_timer(interval),
    }
}

/// The crontab line printed when `systemd --user` is unavailable. Cron can
/// only express an interval that divides an hour, or whole hours that
/// divide a day.
pub(crate) fn crontab_line(host: &Host, interval_minutes: u32) -> Result<String, Failure> {
    job_crontab_line(host, Job::SweepTick, interval_minutes)
}

/// The status job's crontab line: cron's resolution is a minute, so only a
/// whole number of minutes that cron can schedule.
pub(crate) fn status_crontab_line(host: &Host, interval_seconds: u32) -> Result<String, Failure> {
    if !interval_seconds.is_multiple_of(60) {
        return Err(Failure::Operation(format!(
            "timer: cron cannot run the status job every {interval_seconds} seconds; choose a \
             multiple of 60, or install where systemd --user is available"
        )));
    }
    job_crontab_line(host, Job::StatusWrite, interval_seconds / 60)
}

fn job_crontab_line(host: &Host, job: Job, interval_minutes: u32) -> Result<String, Failure> {
    let schedule = if interval_minutes < 60 && 60u32.is_multiple_of(interval_minutes) {
        if interval_minutes == 1 {
            "* * * * *".to_owned()
        } else {
            format!("*/{interval_minutes} * * * *")
        }
    } else if interval_minutes.is_multiple_of(60) && 24u32.is_multiple_of(interval_minutes / 60) {
        match interval_minutes / 60 {
            1 => "0 * * * *".to_owned(),
            hours => format!("0 */{hours} * * *"),
        }
    } else {
        return Err(Failure::Operation(format!(
            "timer: cron cannot run every {interval_minutes} minutes; choose a divisor of 60 \
             or a whole number of hours that divides 24"
        )));
    };
    // Cron turns an unescaped `%` into a newline.
    let cron = |word: &str| shell_quote(word).replace('%', r"\%");
    let mut line = schedule;
    for (key, value) in host.job_env() {
        line.push_str(&format!(" {key}={}", cron(&value)));
    }
    for word in &host.program {
        line.push_str(&format!(" {}", cron(word)));
    }
    line.push_str(&format!(
        " {} >> {} 2>&1",
        job.command_args(u64::from(interval_minutes) * 60).join(" "),
        cron(&host.job_log_path(job).display().to_string())
    ));
    Ok(line)
}

/// Whether a `multiverse sweep --tick` process is alive. Booting out a
/// LaunchAgent would kill it, so `refresh` refuses until it exits. The
/// command-line match is a heuristic; [`refresh_guard_sweep`] also takes
/// `sweep.lock` so a tick whose argv does not contain this literal cannot
/// start between the check and bootout.
fn sweep_tick_running(runner: &mut impl Runner) -> Result<bool, Failure> {
    match runner.run(&argv(&["pgrep", "-f", "multiverse sweep --tick"])) {
        Ok(out) => Ok(out.success),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Failure::Operation(format!(
            "timer: cannot run `pgrep -f`: {e}"
        ))),
    }
}

/// `launchctl print` stdout after an upgrade that left the agent's launch
/// constraint pinned to the previous binary.
fn launchd_needs_refresh(print_stdout: &str) -> bool {
    print_stdout.contains("needs LWCR update") || print_stdout.contains("OS_REASON_CODESIGNING")
}

fn emit_lwcr_hint(out: &mut String, print: &io::Result<RunOutput>) {
    if print
        .as_ref()
        .is_ok_and(|o| o.success && launchd_needs_refresh(&o.stdout))
    {
        out.push_str(
            "timer: needs refresh after an upgrade (launchd LWCR stale); run multiverse timer refresh\n",
        );
    }
}

/// `gui/<uid>`, the launchd domain of the invoking user.
fn launchd_domain(runner: &mut impl Runner) -> Result<String, Failure> {
    let out = runner
        .run(&argv(&["id", "-u"]))
        .map_err(|e| Failure::Operation(format!("timer: cannot run `id -u`: {e}")))?;
    let uid = out.stdout.trim();
    if !out.success || uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        return Err(Failure::Operation(format!(
            "timer: `id -u` did not return a uid: {}",
            out.stderr.trim()
        )));
    }
    Ok(format!("gui/{uid}"))
}

/// Whether a `systemd --user` manager answers.
fn systemd_user_available(runner: &mut impl Runner) -> bool {
    runner
        .run(&argv(&["systemctl", "--user", "show-environment"]))
        .is_ok_and(|out| out.success)
}

fn carries_marker(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|text| text.contains(MARKER))
}

fn refuse_foreign(paths: &[PathBuf]) -> Result<(), Failure> {
    for path in paths {
        if path.exists() && !carries_marker(path) {
            return Err(Failure::Operation(format!(
                "timer: {} exists but was not written by `multiverse timer install`; \
                 refusing to touch it",
                path.display()
            )));
        }
    }
    Ok(())
}

fn refuse_read_only(host: &Host, action: &str) -> Result<(), Failure> {
    if host.read_only {
        return Err(Failure::Operation(format!(
            "timer {action} writes a host timer; refused under MULTIVERSE_READ_ONLY=1 \
             (use --dry-run to preview)"
        )));
    }
    Ok(())
}

fn write_file(path: &Path, contents: &str) -> Result<(), Failure> {
    let parent = path.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(parent)
        .and_then(|()| mv_core::atomic::write_atomic(path, contents.as_bytes()))
        .map_err(|e| Failure::Operation(format!("timer: cannot write {}: {e}", path.display())))
}

fn remove_file(path: &Path) -> Result<(), Failure> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Failure::Operation(format!(
            "timer: cannot remove {}: {e}",
            path.display()
        ))),
    }
}

/// Run `command`, failing with its stderr when it cannot start or exits
/// nonzero.
fn must_run(runner: &mut impl Runner, command: &[String]) -> Result<(), Failure> {
    match runner.run(command) {
        Ok(out) if out.success => Ok(()),
        Ok(out) => Err(Failure::Operation(format!(
            "timer: `{}` failed: {}",
            shown(command),
            out.stderr.trim()
        ))),
        Err(e) => Err(Failure::Operation(format!(
            "timer: cannot run `{}`: {e}",
            shown(command)
        ))),
    }
}

/// The log's mtime: the job's last run.
fn last_run_time(host: &Host) -> Option<SystemTime> {
    fs::metadata(host.log_path())
        .and_then(|m| m.modified())
        .ok()
}

fn last_run(host: &Host, last: Option<SystemTime>) -> String {
    let log = host.log_path();
    match last {
        Some(modified) => format!(
            "{} (log {})",
            mv_core::time::format_seconds_utc(modified.into()),
            log.display()
        ),
        None => format!("never (no {})", log.display()),
    }
}

/// What `status` found, for [`backup_verdict`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TimerState {
    /// Every file `install` writes is present.
    pub installed: bool,
    /// The installed interval, read back from the files.
    pub interval_minutes: Option<u64>,
    /// `None` when no scheduler answers (Linux without `systemd --user`).
    pub loaded: Option<bool>,
}

/// The `backup tick:` verdict `status` ends with, and the only line the
/// home Nexus seed keys its backup `sweep --tick` on. `not needed` only
/// when the timer is installed, loaded, and has logged a run within its
/// interval plus [`BACKUP_MARGIN_MINUTES`]; anything this cannot confirm —
/// a crontab entry included — is `needed`, because a missed tick strands a
/// parked fleet while a doubled one only spends a turn.
pub(crate) fn backup_verdict(
    state: TimerState,
    last_run: Option<SystemTime>,
    now: SystemTime,
) -> String {
    if !state.installed {
        return "needed (timer not installed)".into();
    }
    match state.loaded {
        Some(true) => {}
        Some(false) => return "needed (timer not loaded)".into(),
        None => return "needed (cannot tell whether the timer is loaded)".into(),
    }
    let Some(interval) = state.interval_minutes else {
        return "needed (cannot read the timer's interval)".into();
    };
    let Some(last) = last_run else {
        return "needed (the timer has not run yet)".into();
    };
    let age = now.duration_since(last).unwrap_or_default().as_secs() / 60;
    if age > interval + BACKUP_MARGIN_MINUTES {
        format!(
            "needed (last timer run {age}m ago, over its {interval}m interval + \
             {BACKUP_MARGIN_MINUTES}m)"
        )
    } else {
        format!("not needed (timer ran {age}m ago, every {interval}m)")
    }
}

/// Entry point for `multiverse timer`.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    // Before the config: the job's own file names everything it needs.
    #[cfg(windows)]
    if let Some((names::RUN_JOB, job)) = args.subcommand() {
        return task_scheduler::run_job(job);
    }
    let (config, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config.is_file() {
        return Err(Failure::Config(format!(
            "no config at {}; the timer bakes its absolute path into the job, so configure it \
             first (see docs/install.md)",
            config.display()
        )));
    }
    let host = Host::from_process(&config)?;
    let mut out = String::new();
    let result = run_with(args, &host, &mut ProcessRunner, &mut out);
    print!("{out}");
    result
}

pub(crate) fn run_with(
    args: &ArgMatches,
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
) -> Result<(), Failure> {
    let (name, sub) = args.subcommand().expect("clap requires a timer subcommand");
    let dry_run = sub.try_get_one::<bool>("dry-run").ok().flatten() == Some(&true);
    match name {
        "install" => {
            let interval = *sub
                .get_one::<u32>("interval-minutes")
                .expect("clap supplies a default interval");
            let status_seconds = sub.get_one::<u32>("status-interval-seconds").copied();
            if !dry_run {
                refuse_read_only(host, "install")?;
            }
            let jobs = install_jobs(interval, status_seconds);
            match host.platform {
                Platform::MacOs => install_launchd(host, runner, out, &jobs, dry_run),
                Platform::Linux => install_systemd(host, runner, out, &jobs, dry_run),
                Platform::Windows => {
                    let now = SystemTime::now();
                    task_scheduler::install(host, runner, out, &jobs, now, dry_run)
                }
            }
        }
        "uninstall" => {
            if !dry_run {
                refuse_read_only(host, "uninstall")?;
            }
            match host.platform {
                Platform::MacOs => uninstall_launchd(host, runner, out, dry_run),
                Platform::Linux => uninstall_systemd(host, runner, out, dry_run),
                Platform::Windows => task_scheduler::uninstall(host, runner, out, dry_run),
            }
        }
        "refresh" => match host.platform {
            Platform::MacOs => refresh_launchd(host, runner, out, dry_run),
            Platform::Linux => refresh_systemd(host, runner, out, dry_run),
            Platform::Windows => task_scheduler::refresh(host, runner, out, dry_run),
        },
        "status" => {
            let state = match host.platform {
                Platform::MacOs => status_launchd(host, runner, out)?,
                Platform::Linux => status_systemd(host, runner, out),
                Platform::Windows => task_scheduler::status(host, runner, out, Job::SweepTick)?,
            };
            let last = last_run_time(host);
            out.push_str(&format!("last run: {}\n", last_run(host, last)));
            // The status job reports before the verdict, which stays last:
            // the home Nexus seed keys on that one line.
            match host.platform {
                Platform::MacOs => status_job_launchd(host, runner, out)?,
                Platform::Linux => status_job_systemd(host, runner, out),
                Platform::Windows => {
                    task_scheduler::status(host, runner, out, Job::StatusWrite)?;
                }
            }
            out.push_str(&format!("status snapshot: {}\n", snapshot_written(host)));
            out.push_str(&format!(
                "backup tick: {}\n",
                backup_verdict(state, last, SystemTime::now())
            ));
            Ok(())
        }
        other => Err(Failure::Operation(format!(
            "timer: unknown subcommand {other}"
        ))),
    }
}

fn print_plan(out: &mut String, files: &[(PathBuf, String)], commands: &[Vec<String>]) {
    out.push_str("timer: dry run; nothing written, nothing loaded\n");
    for (path, contents) in files {
        out.push_str(&format!("would write {}:\n{contents}", path.display()));
    }
    for command in commands {
        out.push_str(&format!("would run: {}\n", shown(command)));
    }
}

/// The jobs `install` writes, each with its interval in the unit its
/// scheduler file takes: minutes for the sweep tick, seconds for the status
/// job. The sweep tick always; the status job only when asked.
fn install_jobs(interval_minutes: u32, status_seconds: Option<u32>) -> Vec<(Job, u32)> {
    let mut jobs = vec![(Job::SweepTick, interval_minutes)];
    jobs.extend(status_seconds.map(|seconds| (Job::StatusWrite, seconds)));
    jobs
}

/// `every 30m` for the sweep tick, `every 45s` for the status job.
fn every(job: Job, interval: u32) -> String {
    match job {
        Job::SweepTick => format!("every {interval}m"),
        Job::StatusWrite => format!("every {interval}s"),
    }
}

fn plist_seconds(job: Job, interval: u32) -> u64 {
    match job {
        Job::SweepTick => u64::from(interval) * 60,
        Job::StatusWrite => u64::from(interval),
    }
}

fn install_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    jobs: &[(Job, u32)],
    dry_run: bool,
) -> Result<(), Failure> {
    let paths: Vec<PathBuf> = jobs
        .iter()
        .map(|(job, _)| host.job_plist_path(*job))
        .collect();
    refuse_foreign(&paths)?;
    let previous = previous_contents(&paths)?;
    let domain = launchd_domain(runner)?;
    let mut files = Vec::new();
    let mut steps = Vec::new();
    for (((job, interval), path), previous) in jobs.iter().zip(&paths).zip(&previous) {
        let bootout = launchd_bootout_argv(&domain, *job);
        let bootstrap = launchd_bootstrap_argv(&domain, path);
        files.push((
            path.clone(),
            render_job_plist(host, *job, plist_seconds(*job, *interval)),
        ));
        steps.push((previous.is_some().then_some(bootout), bootstrap));
    }
    if dry_run {
        let commands: Vec<Vec<String>> = steps
            .into_iter()
            .flat_map(|(bootout, bootstrap)| bootout.into_iter().chain([bootstrap]))
            .collect();
        print_plan(out, &files, &commands);
        return Ok(());
    }
    // Reported only once every job is loaded, so a failure part-way prints
    // the rollback rather than an install it undid.
    let mut installed = Vec::new();
    let mut lines = String::new();
    for ((((job, interval), (path, contents)), (bootout, _)), previous) in
        jobs.iter().zip(&files).zip(&steps).zip(previous)
    {
        if let Some(bootout) = bootout {
            // An already-loaded agent must be booted out before it can be
            // bootstrapped again; a not-loaded one just fails here, harmlessly.
            // Then wait and retry the same way refresh does: bootout can
            // return before launchd has finished removing the service.
            let _ = runner.run(bootout);
            wait_until_launchd_label_gone(runner, &domain, *job);
        }
        let written = write_file(path, contents);
        let wrote = written.is_ok();
        if let Err(error) = written.and_then(|()| bootstrap_launchd(runner, &domain, path)) {
            // A plist left in LaunchAgents would load at the next login, so
            // this job's new file goes, and so does every job this run
            // loaded. Whatever each one replaced comes back, loaded.
            let restored = restore_launchd(runner, &domain, path, previous.as_deref());
            let mut message = if wrote {
                failed_install_bootstrap_message(job.launchd_label(), path, &restored, &error)
            } else {
                error.to_string()
            };
            if let Err(cause) = &restored {
                message.push('\n');
                message.push_str(&failed_restore_message(*job, previous.is_some(), cause));
            }
            if let Err(cleanup) = rollback_launchd(runner, out, &domain, &installed) {
                message.push_str(&format!("\n{cleanup}"));
            }
            return Err(Failure::Operation(message));
        }
        installed.push((*job, path.clone(), previous));
        lines.push_str(&format!(
            "timer: installed {} at {}\n\
             runs {} {} {}; log {}\n",
            job.launchd_label(),
            path.display(),
            shown(&host.program),
            job.args().join(" "),
            every(*job, *interval),
            host.job_log_path(*job).display()
        ));
    }
    out.push_str(&lines);
    Ok(())
}

/// Each of `paths`' contents before `install` overwrites it; `None` for one
/// that does not exist.
fn previous_contents(paths: &[PathBuf]) -> Result<Vec<Option<String>>, Failure> {
    paths
        .iter()
        .map(|path| match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Failure::Operation(format!(
                "timer: cannot read {}: {e}",
                path.display()
            ))),
        })
        .collect()
}

/// What [`restore_launchd`] did with a plist a failed `install` wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restored {
    /// The plist it replaced is back and loaded.
    Reloaded,
    /// It replaced nothing, so it is gone.
    Removed,
    /// It no longer carries the marker, so it is someone else's.
    Kept,
}

/// Undo one job's plist, its new agent already booted out or never loaded:
/// write `previous` back and load it, or remove the file when there was none.
fn restore_launchd(
    runner: &mut impl Runner,
    domain: &str,
    path: &Path,
    previous: Option<&str>,
) -> Result<Restored, Failure> {
    if path.exists() && !carries_marker(path) {
        return Ok(Restored::Kept);
    }
    let Some(previous) = previous else {
        remove_file(path)?;
        return Ok(Restored::Removed);
    };
    // A failed write left the previous plist in place; do not need a second
    // write to succeed before loading it.
    if !fs::read_to_string(path).is_ok_and(|text| text == previous) {
        write_file(path, previous)?;
    }
    bootstrap_launchd(runner, domain, path)?;
    Ok(Restored::Reloaded)
}

fn failed_restore_message(job: Job, replaced: bool, cause: &Failure) -> String {
    if replaced {
        unloaded_refresh_message(job.launchd_label(), cause)
    } else {
        cause.to_string()
    }
}

/// Undo the jobs an `install` loaded before a later one failed: boot each
/// out and [`restore_launchd`] its plist. A job whose bootout fails is still
/// loaded, so its plist is kept for a later `timer uninstall`, the rest are
/// still rolled back, and the error names every job left behind.
fn rollback_launchd(
    runner: &mut impl Runner,
    out: &mut String,
    domain: &str,
    installed: &[(Job, PathBuf, Option<String>)],
) -> Result<(), Failure> {
    let mut left = Vec::new();
    let mut errors = Vec::new();
    for (job, path, previous) in installed {
        let bootout = launchd_bootout_argv(domain, *job);
        if let Err(error) = must_run(runner, &bootout) {
            left.push(format!(
                "{} is still loaded; kept {} ({error})",
                job.launchd_label(),
                path.display()
            ));
            continue;
        }
        if previous.is_some() {
            wait_until_launchd_label_gone(runner, domain, *job);
        }
        if let Err(cause) = restore_launchd(runner, domain, path, previous.as_deref()) {
            errors.push(failed_restore_message(*job, previous.is_some(), &cause));
            continue;
        }
        out.push_str(&format!(
            "timer: rolled back {} ({})\n",
            job.launchd_label(),
            path.display()
        ));
    }
    if !left.is_empty() {
        errors.push(format!(
            "timer: rollback incomplete: {}; run `multiverse timer uninstall` to finish",
            left.join("; ")
        ));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::Operation(errors.join("\n")))
    }
}

fn install_systemd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    jobs: &[(Job, u32)],
    dry_run: bool,
) -> Result<(), Failure> {
    if !systemd_user_available(runner) {
        // Every line is built before any is printed, so a status interval
        // cron cannot express prints nothing half-done.
        let mut lines = Vec::new();
        for (job, interval) in jobs {
            let line = match job {
                Job::SweepTick => crontab_line(host, *interval)?,
                Job::StatusWrite => status_crontab_line(host, *interval)?,
            };
            lines.push(format!(
                "Add this line with `crontab -e` to run {} {}:\n{line}\n",
                job.args().join(" "),
                every(*job, *interval)
            ));
        }
        out.push_str("timer: systemd --user is not available; nothing was written.\n");
        for line in lines {
            out.push_str(&line);
        }
        return Ok(());
    }
    let mut files = Vec::new();
    for (job, interval) in jobs {
        files.push((
            host.job_service_path(*job),
            render_job_service(host, *job, plist_seconds(*job, *interval)),
        ));
        files.push((host.job_timer_path(*job), render_job_timer(*job, *interval)));
    }
    let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    refuse_foreign(&paths)?;
    let previous = previous_contents(&paths)?;
    let timer_units: Vec<String> = jobs
        .iter()
        .map(|(job, _)| format!("{}.timer", job.systemd_unit()))
        .collect();
    let mut commands = vec![argv(&["systemctl", "--user", "daemon-reload"])];
    for timer_unit in &timer_units {
        commands.push(argv(&["systemctl", "--user", "enable", timer_unit]));
        // Starts a new timer, and picks up a changed interval on a reinstall.
        commands.push(argv(&["systemctl", "--user", "restart", timer_unit]));
    }
    if dry_run {
        print_plan(out, &files, &commands);
        return Ok(());
    }
    for (path, contents) in &files {
        if let Err(error) = write_file(path, contents) {
            // systemd has not re-read anything yet: the files are all there
            // is to undo.
            return Err(with_cleanup(error, restore_files(&paths, &previous)));
        }
    }
    for command in &commands {
        if let Err(error) = must_run(runner, command) {
            let cleanup = restore_systemd(runner, &timer_units, &paths, &previous);
            return Err(with_cleanup(error, cleanup));
        }
    }
    for ((job, interval), timer_unit) in jobs.iter().zip(&timer_units) {
        out.push_str(&format!(
            "timer: installed {timer_unit} and {}.service in {}\n\
             runs {} {} {}; log {}\n",
            job.systemd_unit(),
            host.unit_dir().display(),
            shown(&host.program),
            job.args().join(" "),
            every(*job, *interval),
            host.job_log_path(*job).display()
        ));
    }
    Ok(())
}

/// `error`, followed by what its cleanup could not undo.
fn with_cleanup(error: Failure, cleanup: Result<(), Failure>) -> Failure {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => Failure::Operation(format!("{error}\n{cleanup}")),
    }
}

/// Write each path's previous contents back, or remove it when it had none.
/// Every path is tried; the error names each one that failed.
fn restore_files(paths: &[PathBuf], previous: &[Option<String>]) -> Result<(), Failure> {
    let errors: Vec<String> = paths
        .iter()
        .zip(previous)
        .filter_map(|(path, previous)| {
            match previous {
                Some(text) => write_file(path, text),
                None => remove_file(path),
            }
            .err()
        })
        .map(|error| error.to_string())
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::Operation(errors.join("\n")))
    }
}

/// Undo a systemd `install` whose `systemctl` calls failed part-way: a timer
/// it added is disabled and removed; one it replaced gets its previous units
/// back and is started from them again. `paths` and `previous` hold each
/// unit's service, then its timer.
fn restore_systemd(
    runner: &mut impl Runner,
    timer_units: &[String],
    paths: &[PathBuf],
    previous: &[Option<String>],
) -> Result<(), Failure> {
    let (replaced, added): (Vec<_>, Vec<_>) = timer_units
        .iter()
        .zip(previous.chunks(2))
        .partition(|(_, files)| files.iter().all(Option::is_some));
    for (timer_unit, _) in added {
        let _ = runner.run(&argv(&[
            "systemctl",
            "--user",
            "disable",
            "--now",
            timer_unit,
        ]));
    }
    let mut errors = Vec::new();
    if let Err(error) = restore_files(paths, previous) {
        errors.push(error.to_string());
    }
    let reload = must_run(runner, &argv(&["systemctl", "--user", "daemon-reload"]));
    if let (Err(error), false) = (reload, replaced.is_empty()) {
        errors.push(error.to_string());
    }
    for (timer_unit, _) in replaced {
        for verb in ["enable", "restart"] {
            if let Err(error) = must_run(runner, &argv(&["systemctl", "--user", verb, timer_unit]))
            {
                errors.push(format!(
                    "timer: could not load the previous {timer_unit} again; run \
                     `multiverse timer install` again ({error})"
                ));
                break;
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::Operation(errors.join("\n")))
    }
}

fn uninstall_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let present: Vec<(Job, PathBuf)> = Job::ALL
        .into_iter()
        .map(|job| (job, host.job_plist_path(job)))
        .filter(|(_, path)| path.exists())
        .collect();
    if present.is_empty() {
        out.push_str(&format!(
            "timer: not installed ({} absent); nothing to remove\n",
            host.plist_path().display()
        ));
        return Ok(());
    }
    // Every file is checked before any is touched, so a foreign one leaves
    // the other job installed rather than half-removed.
    let paths: Vec<PathBuf> = present.iter().map(|(_, path)| path.clone()).collect();
    refuse_foreign(&paths)?;
    let domain = launchd_domain(runner)?;
    let bootouts: Vec<Vec<String>> = present
        .iter()
        .map(|(job, _)| launchd_bootout_argv(&domain, *job))
        .collect();
    if dry_run {
        print_plan(out, &[], &bootouts);
        for path in &paths {
            out.push_str(&format!("would remove {}\n", path.display()));
        }
        return Ok(());
    }
    for ((job, path), bootout) in present.iter().zip(&bootouts) {
        // Not loaded (already booted out, or a failed login load) is fine:
        // the file is what keeps it coming back.
        let _ = runner.run(bootout);
        remove_file(path)?;
        out.push_str(&format!(
            "timer: removed {} ({}); kept {}\n",
            job.launchd_label(),
            path.display(),
            host.job_log_path(*job).display()
        ));
    }
    Ok(())
}

fn uninstall_systemd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let present: Vec<PathBuf> = Job::ALL
        .into_iter()
        .flat_map(|job| [host.job_service_path(job), host.job_timer_path(job)])
        .filter(|p| p.exists())
        .collect();
    if present.is_empty() {
        out.push_str(&format!(
            "timer: not installed (no {SYSTEMD_UNIT} units in {}); nothing to remove\n",
            host.unit_dir().display()
        ));
        if !systemd_user_available(runner) {
            out.push_str(
                "systemd --user is not available: remove the `sweep --tick` and \
                 `status --write` lines yourself with `crontab -e` if you added them\n",
            );
        }
        return Ok(());
    }
    refuse_foreign(&present)?;
    let disables: Vec<Vec<String>> = Job::ALL
        .into_iter()
        .filter(|job| {
            present.contains(&host.job_service_path(*job))
                || present.contains(&host.job_timer_path(*job))
        })
        .map(|job| {
            argv(&[
                "systemctl",
                "--user",
                "disable",
                "--now",
                &format!("{}.timer", job.systemd_unit()),
            ])
        })
        .collect();
    let reload = argv(&["systemctl", "--user", "daemon-reload"]);
    if dry_run {
        out.push_str("timer: dry run; nothing removed, nothing unloaded\n");
        for disable in &disables {
            out.push_str(&format!("would run: {}\n", shown(disable)));
        }
        for path in &present {
            out.push_str(&format!("would remove {}\n", path.display()));
        }
        out.push_str(&format!("would run: {}\n", shown(&reload)));
        return Ok(());
    }
    for disable in &disables {
        let _ = runner.run(disable);
    }
    for path in &present {
        remove_file(path)?;
    }
    let _ = runner.run(&reload);
    for path in &present {
        out.push_str(&format!("timer: removed {}\n", path.display()));
    }
    out.push_str(&format!("kept {}\n", host.log_path().display()));
    Ok(())
}

/// Installed launchd jobs: every present plist, refused if any is foreign.
fn installed_launchd_jobs(host: &Host) -> Result<Vec<(Job, PathBuf)>, Failure> {
    let present: Vec<(Job, PathBuf)> = Job::ALL
        .into_iter()
        .map(|job| (job, host.job_plist_path(job)))
        .filter(|(_, path)| path.exists())
        .collect();
    let paths: Vec<PathBuf> = present.iter().map(|(_, path)| path.clone()).collect();
    refuse_foreign(&paths)?;
    Ok(present)
}

/// Installed systemd jobs: both unit files present, refused if any present
/// file is foreign. A half-written job (only the service or only the timer)
/// is not refreshed.
fn installed_systemd_jobs(host: &Host) -> Result<Vec<Job>, Failure> {
    let mut jobs = Vec::new();
    let mut paths = Vec::new();
    for job in Job::ALL {
        let service = host.job_service_path(job);
        let timer = host.job_timer_path(job);
        let service_exists = service.exists();
        let timer_exists = timer.exists();
        if service_exists {
            paths.push(service);
        }
        if timer_exists {
            paths.push(timer);
        }
        if service_exists && timer_exists {
            jobs.push(job);
        }
    }
    refuse_foreign(&paths)?;
    Ok(jobs)
}

fn tick_running_error() -> Failure {
    Failure::Operation(
        "timer: a `multiverse sweep --tick` process is running; retry \
         `multiverse timer refresh` when it exits"
            .into(),
    )
}

fn refresh_refuse_if_tick_running(runner: &mut impl Runner) -> Result<(), Failure> {
    if sweep_tick_running(runner)? {
        return Err(tick_running_error());
    }
    Ok(())
}

/// Non-blocking try-lock on `<state>/sweep.lock`, then the pgrep check.
/// `hold` keeps the guard so a tick cannot start until the caller drops it
/// (launchd bootout/bootstrap). Dry-run never takes the lock. An I/O
/// failure opening the lock falls back to pgrep, the same fail-open
/// posture `sweep` takes.
fn refresh_guard_sweep(
    host: &Host,
    runner: &mut impl Runner,
    dry_run: bool,
    hold: bool,
) -> Result<Option<mv_state::tasks::SweepLockGuard>, Failure> {
    if dry_run {
        refresh_refuse_if_tick_running(runner)?;
        return Ok(None);
    }
    match mv_state::tasks::try_acquire_sweep_lock(&host.state_dir) {
        Ok(mv_state::tasks::SweepLock::Held { .. }) => Err(tick_running_error()),
        Ok(mv_state::tasks::SweepLock::Acquired(guard)) => {
            refresh_refuse_if_tick_running(runner)?;
            if hold {
                Ok(Some(guard))
            } else {
                Ok(None)
            }
        }
        Err(_) => {
            refresh_refuse_if_tick_running(runner)?;
            Ok(None)
        }
    }
}

fn launchd_label_loaded(runner: &mut impl Runner, domain: &str, job: Job) -> bool {
    runner
        .run(&launchd_print_argv(domain, job))
        .is_ok_and(|out| out.success)
}

fn wait_until_launchd_label_gone(runner: &mut impl Runner, domain: &str, job: Job) {
    for attempt in 0..LABEL_GONE_POLLS {
        if !launchd_label_loaded(runner, domain, job) {
            return;
        }
        if attempt + 1 < LABEL_GONE_POLLS {
            thread::sleep(LABEL_GONE_SLEEP);
        }
    }
}

fn bootstrap_launchd(runner: &mut impl Runner, domain: &str, path: &Path) -> Result<(), Failure> {
    let command = launchd_bootstrap_argv(domain, path);
    let mut attempt = 0;
    loop {
        match must_run(runner, &command) {
            Ok(()) => return Ok(()),
            Err(error) => {
                attempt += 1;
                if attempt >= BOOTSTRAP_ATTEMPTS {
                    return Err(error);
                }
                thread::sleep(BOOTSTRAP_RETRY_DELAY);
            }
        }
    }
}

fn unloaded_refresh_message(label: &str, cause: &Failure) -> String {
    format!(
        "timer: {label} is now UNLOADED; run `multiverse timer refresh` \
         (or `multiverse timer install`) again ({cause})"
    )
}

fn failed_install_bootstrap_message(
    label: &str,
    path: &Path,
    restored: &Result<Restored, Failure>,
    cause: &Failure,
) -> String {
    let plist = match restored {
        Ok(Restored::Reloaded) => format!(
            "rolled back {} to the previous timer, which is loaded again",
            path.display()
        ),
        Ok(Restored::Removed) => format!("rolled back {}", path.display()),
        Ok(Restored::Kept) | Err(_) => format!("kept {}", path.display()),
    };
    format!(
        "timer: failed to load {label}; {plist}; run `multiverse timer install` again ({cause})"
    )
}

fn refresh_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let present = installed_launchd_jobs(host)?;
    if present.is_empty() {
        out.push_str(&format!(
            "timer: not installed ({} absent); nothing to refresh\n",
            host.plist_path().display()
        ));
        return Ok(());
    }
    let mut sweep_lock = refresh_guard_sweep(host, runner, dry_run, true)?;
    if !dry_run {
        refuse_read_only(host, "refresh")?;
    }
    let domain = launchd_domain(runner)?;
    if dry_run {
        let mut commands = Vec::new();
        for (job, path) in &present {
            commands.push(launchd_bootout_argv(&domain, *job));
            commands.push(launchd_bootstrap_argv(&domain, path));
            commands.push(launchd_kickstart_argv(&domain, *job));
        }
        print_plan(out, &[], &commands);
        return Ok(());
    }
    let mut errors = Vec::new();
    for (job, path) in &present {
        // Same as install: a not-loaded agent just fails bootout, harmlessly.
        let _ = runner.run(&launchd_bootout_argv(&domain, *job));
        wait_until_launchd_label_gone(runner, &domain, *job);
        if let Err(error) = bootstrap_launchd(runner, &domain, path) {
            errors.push(unloaded_refresh_message(job.launchd_label(), &error));
            continue;
        }
        // Drop before kickstart so the sweep tick can take `sweep.lock`.
        if *job == Job::SweepTick {
            drop(sweep_lock.take());
        }
        if let Err(error) = must_run(runner, &launchd_kickstart_argv(&domain, *job)) {
            errors.push(error.to_string());
            continue;
        }
        out.push_str(&format!("timer: refreshed {}\n", job.launchd_label()));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::Operation(errors.join("\n")))
    }
}

fn refresh_systemd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let jobs = installed_systemd_jobs(host)?;
    if jobs.is_empty() {
        out.push_str(&format!(
            "timer: not installed (no {SYSTEMD_UNIT} units in {}); nothing to refresh\n",
            host.unit_dir().display()
        ));
        return Ok(());
    }
    // Do not hold the lock across `systemctl start`: the timer may fire
    // the tick, which needs `sweep.lock`. Held still refuses, like pgrep.
    refresh_guard_sweep(host, runner, dry_run, false)?;
    if !dry_run {
        refuse_read_only(host, "refresh")?;
    }
    if !systemd_user_available(runner) {
        out.push_str("timer: systemd --user is not available; a crontab entry needs no refresh\n");
        return Ok(());
    }
    let mut commands = vec![argv(&["systemctl", "--user", "daemon-reload"])];
    for job in &jobs {
        commands.push(argv(&[
            "systemctl",
            "--user",
            "start",
            &format!("{}.timer", job.systemd_unit()),
        ]));
    }
    if dry_run {
        print_plan(out, &[], &commands);
        return Ok(());
    }
    for command in &commands {
        must_run(runner, command)?;
    }
    for job in &jobs {
        out.push_str(&format!("timer: refreshed {}.timer\n", job.systemd_unit()));
    }
    Ok(())
}

/// `StartInterval` back out of an installed plist, in minutes.
fn plist_interval_minutes(text: &str) -> Option<u64> {
    plist_interval_seconds(text).map(|seconds| seconds / 60)
}

/// `StartInterval` back out of an installed plist, in seconds.
fn plist_interval_seconds(text: &str) -> Option<u64> {
    let after = text.split_once("<key>StartInterval</key>")?.1;
    let value = after.split_once("<integer>")?.1.split_once("</integer>")?.0;
    value.trim().parse::<u64>().ok()
}

/// `OnUnitActiveSec=<n>min` back out of an installed timer unit.
fn timer_interval_minutes(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("OnUnitActiveSec="))?
        .strip_suffix("min")?
        .trim()
        .parse()
        .ok()
}

fn status_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
) -> Result<TimerState, Failure> {
    let path = host.plist_path();
    let mut state = TimerState {
        installed: false,
        interval_minutes: None,
        loaded: None,
    };
    match fs::read_to_string(&path) {
        Ok(text) => {
            state.installed = true;
            state.interval_minutes = plist_interval_minutes(&text);
            let every = state
                .interval_minutes
                .map(|m| format!(", every {m}m"))
                .unwrap_or_default();
            out.push_str(&format!("timer: installed at {}{every}\n", path.display()));
        }
        Err(_) => out.push_str(&format!(
            "timer: not installed ({} absent)\n",
            path.display()
        )),
    }
    let domain = launchd_domain(runner)?;
    let target = format!("{domain}/{LAUNCHD_LABEL}");
    let print = runner.run(&launchd_print_argv(&domain, Job::SweepTick));
    let loaded = print.as_ref().is_ok_and(|o| o.success);
    out.push_str(&format!(
        "loaded: {} ({target})\n",
        if loaded { "yes" } else { "no" }
    ));
    emit_lwcr_hint(out, &print);
    state.loaded = Some(loaded);
    Ok(state)
}

fn status_systemd(host: &Host, runner: &mut impl Runner, out: &mut String) -> TimerState {
    let service = host.service_path();
    let timer = host.timer_path();
    let mut state = TimerState {
        installed: service.exists() && timer.exists(),
        interval_minutes: fs::read_to_string(&timer)
            .ok()
            .and_then(|text| timer_interval_minutes(&text)),
        loaded: None,
    };
    if state.installed {
        out.push_str(&format!(
            "timer: installed in {}\n",
            host.unit_dir().display()
        ));
    } else {
        out.push_str(&format!(
            "timer: not installed (no {SYSTEMD_UNIT} units in {})\n",
            host.unit_dir().display()
        ));
    }
    if !systemd_user_available(runner) {
        out.push_str(
            "loaded: unknown (systemd --user is not available; a crontab entry is not \
             tracked here, check `crontab -l`)\n",
        );
        return state;
    }
    let timer_unit = format!("{SYSTEMD_UNIT}.timer");
    let active = runner
        .run(&argv(&["systemctl", "--user", "is-active", &timer_unit]))
        .is_ok_and(|o| o.success);
    out.push_str(&format!(
        "loaded: {} ({timer_unit})\n",
        if active { "yes" } else { "no" }
    ));
    state.loaded = Some(active);
    state
}

/// `OnUnitActiveSec=<n>s` back out of the status job's timer unit.
fn timer_interval_seconds(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("OnUnitActiveSec="))?
        .strip_suffix('s')?
        .trim()
        .parse()
        .ok()
}

/// The status snapshot's mtime. Not the status job's own last run: event
/// hooks and `sweep --tick` write the same file, and a standalone
/// `status --write` prints nothing to the job's log.
fn snapshot_written(host: &Host) -> String {
    let path = host.state_dir.join("status").join("status.json");
    match fs::metadata(&path).and_then(|m| m.modified()) {
        Ok(modified) => format!(
            "{} ({})",
            mv_core::time::format_seconds_utc(modified.into()),
            path.display()
        ),
        Err(_) => format!("never written (no {})", path.display()),
    }
}

fn status_job_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
) -> Result<(), Failure> {
    let path = host.job_plist_path(Job::StatusWrite);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let every = plist_interval_seconds(&text)
                .map(|s| format!(", every {s}s"))
                .unwrap_or_default();
            out.push_str(&format!(
                "status job: installed at {}{every}\n",
                path.display()
            ));
        }
        Err(_) => out.push_str(&format!(
            "status job: not installed ({} absent)\n",
            path.display()
        )),
    }
    let domain = launchd_domain(runner)?;
    let target = format!("{domain}/{STATUS_LAUNCHD_LABEL}");
    let print = runner.run(&launchd_print_argv(&domain, Job::StatusWrite));
    let loaded = print.as_ref().is_ok_and(|o| o.success);
    out.push_str(&format!(
        "status job loaded: {} ({target})\n",
        if loaded { "yes" } else { "no" }
    ));
    emit_lwcr_hint(out, &print);
    Ok(())
}

fn status_job_systemd(host: &Host, runner: &mut impl Runner, out: &mut String) {
    let service = host.job_service_path(Job::StatusWrite);
    let timer = host.job_timer_path(Job::StatusWrite);
    if service.exists() && timer.exists() {
        let every = fs::read_to_string(&timer)
            .ok()
            .and_then(|text| timer_interval_seconds(&text))
            .map(|s| format!(", every {s}s"))
            .unwrap_or_default();
        out.push_str(&format!(
            "status job: installed in {}{every}\n",
            host.unit_dir().display()
        ));
    } else {
        out.push_str(&format!(
            "status job: not installed (no {STATUS_SYSTEMD_UNIT} units in {})\n",
            host.unit_dir().display()
        ));
    }
    if !systemd_user_available(runner) {
        out.push_str("status job loaded: unknown (systemd --user is not available)\n");
        return;
    }
    let timer_unit = format!("{STATUS_SYSTEMD_UNIT}.timer");
    let active = runner
        .run(&argv(&["systemctl", "--user", "is-active", &timer_unit]))
        .is_ok_and(|o| o.success);
    out.push_str(&format!(
        "status job loaded: {} ({timer_unit})\n",
        if active { "yes" } else { "no" }
    ));
}

// Unix only: the files of launchd, systemd and cron, and the Unix paths in
// them. `task_scheduler` has the tests for Windows, and runs them everywhere.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Records every call; answers from per-program scripts, defaulting to
    /// success. Never spawns anything.
    #[derive(Default)]
    struct FakeRunner {
        calls: Vec<Vec<String>>,
        /// `(argv prefix, result)`; the first matching entry answers.
        answers: Vec<(Vec<String>, VecDeque<io::Result<RunOutput>>)>,
    }

    impl FakeRunner {
        fn answer(mut self, prefix: &[&str], result: io::Result<RunOutput>) -> Self {
            self.answers.push((argv(prefix), VecDeque::from([result])));
            self
        }

        fn without_systemd(self) -> Self {
            self.answer(
                &["systemctl", "--user", "show-environment"],
                Err(io::Error::new(io::ErrorKind::NotFound, "no systemctl")),
            )
        }

        fn failing(self, prefix: &[&str]) -> Self {
            self.failing_n(prefix, 1)
        }

        fn failing_n(mut self, prefix: &[&str], n: usize) -> Self {
            let fail = RunOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "boom".into(),
            };
            self.answers
                .push((argv(prefix), (0..n).map(|_| Ok(fail.clone())).collect()));
            self
        }

        fn ran(&self, words: &[&str]) -> bool {
            self.calls.iter().any(|call| call == &argv(words))
        }

        /// Calls other than the read-only probes.
        fn mutating_calls(&self) -> Vec<&Vec<String>> {
            self.calls
                .iter()
                .filter(|call| {
                    !(call[0] == "id"
                        || call[0] == "pgrep"
                        || call.get(1).is_some_and(|w| w == "print")
                        || call
                            .get(2)
                            .is_some_and(|w| w == "show-environment" || w == "is-active"))
                })
                .collect()
        }
    }

    impl Runner for FakeRunner {
        fn run(&mut self, argv: &[String]) -> io::Result<RunOutput> {
            self.calls.push(argv.to_vec());
            for (prefix, results) in &mut self.answers {
                if argv.starts_with(prefix) {
                    if let Some(result) = results.pop_front() {
                        return result;
                    }
                }
            }
            if argv[0] == "id" {
                return Ok(RunOutput {
                    success: true,
                    code: Some(0),
                    stdout: "501\n".into(),
                    stderr: String::new(),
                });
            }
            if argv[0] == "pgrep" {
                // No matching process: pgrep exits 1. Tests that need a live
                // tick override this with `answer`.
                return Ok(RunOutput {
                    success: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            Ok(RunOutput {
                success: true,
                code: Some(0),
                ..RunOutput::default()
            })
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        host: Host,
    }

    fn fixture(platform: Platform) -> Fixture {
        let dir = mv_core::test_support::private_tempdir();
        let home = dir.path().join("home dir");
        let state = dir.path().join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        let config = dir.path().join("config").join("config.toml");
        let host = Host {
            platform,
            home,
            xdg_config_home: None,
            program: vec![dir
                .path()
                .join("plugin")
                .join("bin")
                .join("multiverse")
                .display()
                .to_string()],
            config,
            state_dir: state,
            path: "/usr/local/bin:/usr/bin:/bin".into(),
            herdr_bin: Some("/opt/herdr/bin/herdr".into()),
            read_only: false,
            task_dir: dir.path().join("tasks"),
        };
        Fixture { _dir: dir, host }
    }

    fn timer_args(words: &[&str]) -> ArgMatches {
        let matches = crate::args::command()
            .try_get_matches_from(
                ["multiverse", "timer"]
                    .into_iter()
                    .chain(words.iter().copied()),
            )
            .unwrap();
        matches.subcommand_matches("timer").unwrap().clone()
    }

    fn exec(host: &Host, runner: &mut FakeRunner, words: &[&str]) -> (Result<(), Failure>, String) {
        let mut out = String::new();
        let result = run_with(&timer_args(words), host, runner, &mut out);
        (result, out)
    }

    /// Every file under `root`, so a test can assert nothing appeared.
    fn files_under(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    found.push(path);
                }
            }
        }
        found
    }

    #[test]
    fn macos_install_writes_the_launch_agent_with_program_env_interval_and_log() {
        let f = fixture(Platform::MacOs);
        let mut runner = FakeRunner::default();
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &["install", "--interval-minutes", "30"],
        );
        result.unwrap();

        let plist = f
            .host
            .home
            .join("Library/LaunchAgents/multiverse.sweep-tick.plist");
        let text = fs::read_to_string(&plist).unwrap();
        assert!(text.contains(MARKER), "{text}");
        assert!(text.contains("<key>Label</key>\n\t<string>multiverse.sweep-tick</string>"));
        let program = format!(
            "<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\
             \t\t<string>sweep</string>\n\t\t<string>--tick</string>\n\t</array>",
            f.host.program[0]
        );
        assert!(text.contains(&program), "{text}");
        for (key, value) in [
            ("MULTIVERSE_CONFIG", f.host.config.display().to_string()),
            (
                "MULTIVERSE_STATE_DIR",
                f.host.state_dir.display().to_string(),
            ),
            ("HERDR_BIN_PATH", "/opt/herdr/bin/herdr".to_owned()),
            ("PATH", "/usr/local/bin:/usr/bin:/bin".to_owned()),
        ] {
            assert!(
                text.contains(&format!("<key>{key}</key>\n\t\t<string>{value}</string>")),
                "{key}: {text}"
            );
        }
        assert!(!text.contains("MULTIVERSE_READ_ONLY"));
        assert!(text.contains("<key>StartInterval</key>\n\t<integer>1800</integer>"));
        let log = f
            .host
            .state_dir
            .join("sweep-tick.log")
            .display()
            .to_string();
        assert!(text.contains(&format!(
            "<key>StandardOutPath</key>\n\t<string>{log}</string>"
        )));
        assert!(text.contains(&format!(
            "<key>StandardErrorPath</key>\n\t<string>{log}</string>"
        )));

        assert!(runner.ran(&[
            "launchctl",
            "bootstrap",
            "gui/501",
            &plist.display().to_string()
        ]));
        // Fresh install: nothing to boot out first.
        assert!(!runner
            .calls
            .iter()
            .any(|c| c.get(1).is_some_and(|w| w == "bootout")));
        assert!(out.contains("every 30m"), "{out}");
    }

    #[test]
    fn the_default_interval_is_sixty_minutes() {
        let f = fixture(Platform::MacOs);
        let (result, _) = exec(&f.host, &mut FakeRunner::default(), &["install"]);
        result.unwrap();
        let text = fs::read_to_string(f.host.plist_path()).unwrap();
        assert!(text.contains("<integer>3600</integer>"), "{text}");
    }

    #[test]
    fn dry_run_prints_the_files_and_commands_and_writes_nothing() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let f = fixture(platform);
            let mut runner = FakeRunner::default();
            let (result, out) = exec(&f.host, &mut runner, &["install", "--dry-run"]);
            result.unwrap();
            assert!(files_under(&f.host.home).is_empty(), "{platform:?}");
            assert!(files_under(&f.host.state_dir).is_empty(), "{platform:?}");
            assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
            assert!(out.contains("nothing written"), "{out}");
            match platform {
                Platform::MacOs => {
                    assert!(out.contains(&format!("would write {}", f.host.plist_path().display())));
                    assert!(out.contains("<string>--tick</string>"), "{out}");
                    assert!(
                        out.contains("would run: launchctl bootstrap gui/501"),
                        "{out}"
                    );
                }
                Platform::Linux => {
                    assert!(out.contains(&format!("would write {}", f.host.timer_path().display())));
                    assert!(out.contains("OnUnitActiveSec=60min"), "{out}");
                    assert!(out.contains(
                        "would run: systemctl --user enable multiverse-sweep-tick.timer"
                    ));
                }
                Platform::Windows => unreachable!("its tests are in task_scheduler/tests.rs"),
            }
        }
    }

    #[test]
    fn uninstall_removes_exactly_what_install_wrote() {
        let f = fixture(Platform::MacOs);
        let before = files_under(&f.host.home);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        // A log the job produced, and a neighbour agent that is not ours.
        fs::write(f.host.log_path(), "tick\n").unwrap();
        let neighbour = f.host.home.join("Library/LaunchAgents/other.plist");
        fs::write(&neighbour, "x").unwrap();

        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["uninstall"]);
        result.unwrap();
        assert!(!f.host.plist_path().exists());
        assert!(neighbour.exists());
        assert!(
            f.host.log_path().exists(),
            "the log is the job's, not install's"
        );
        assert!(runner.ran(&["launchctl", "bootout", "gui/501/multiverse.sweep-tick"]));
        assert!(out.contains("removed multiverse.sweep-tick"), "{out}");
        fs::remove_file(&neighbour).unwrap();
        assert_eq!(files_under(&f.host.home), before);
    }

    #[test]
    fn uninstall_dry_run_removes_nothing() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["uninstall", "--dry-run"]);
        result.unwrap();
        assert!(f.host.plist_path().exists());
        assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
        assert!(out.contains("would run: launchctl bootout gui/501/multiverse.sweep-tick"));
    }

    #[test]
    fn a_same_named_file_without_the_marker_is_never_touched() {
        let f = fixture(Platform::MacOs);
        let path = f.host.plist_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "hand-written").unwrap();
        for words in [&["install"][..], &["uninstall"]] {
            let mut runner = FakeRunner::default();
            let err = exec(&f.host, &mut runner, words).0.unwrap_err();
            assert_eq!(err.code(), 1);
            assert!(err.to_string().contains("not written by"), "{err}");
            assert!(runner.mutating_calls().is_empty());
            assert_eq!(fs::read_to_string(&path).unwrap(), "hand-written");
        }
    }

    #[test]
    fn a_failed_bootstrap_leaves_no_plist_behind() {
        let f = fixture(Platform::MacOs);
        // One failure is no longer enough: install retries bootstrap.
        let mut runner = FakeRunner::default().failing_n(&["launchctl", "bootstrap"], 3);
        let err = exec(&f.host, &mut runner, &["install"]).0.unwrap_err();
        assert_eq!(err.code(), 1);
        assert!(err.to_string().contains("boom"), "{err}");
        assert!(!f.host.plist_path().exists());
    }

    #[test]
    fn a_failed_rollback_bootout_keeps_the_sweep_tick_plist_and_says_so() {
        let f = fixture(Platform::MacOs);
        let status = f.host.job_plist_path(Job::StatusWrite);
        let mut runner = FakeRunner::default()
            .failing_n(
                &[
                    "launchctl",
                    "bootstrap",
                    "gui/501",
                    &status.display().to_string(),
                ],
                3,
            )
            .failing(&["launchctl", "bootout", "gui/501/multiverse.sweep-tick"]);
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &["install", "--status-interval-seconds", "45"],
        );
        let err = result.unwrap_err().to_string();
        // Still loaded, so its plist stays for a later `timer uninstall`.
        assert!(carries_marker(&f.host.plist_path()));
        assert!(!status.exists());
        assert!(
            err.contains(&format!(
                "multiverse.sweep-tick is still loaded; kept {}",
                f.host.plist_path().display()
            )),
            "{err}"
        );
        assert!(!out.contains("rolled back"), "{out}");
        assert!(!out.contains("installed"), "{out}");
    }

    #[test]
    fn a_failed_status_job_bootstrap_rolls_back_the_sweep_tick_too() {
        let f = fixture(Platform::MacOs);
        let status = f.host.job_plist_path(Job::StatusWrite);
        let mut runner = FakeRunner::default().failing_n(
            &[
                "launchctl",
                "bootstrap",
                "gui/501",
                &status.display().to_string(),
            ],
            3,
        );
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &["install", "--status-interval-seconds", "45"],
        );
        let err = result.unwrap_err();
        assert_eq!(err.code(), 1);
        assert!(err.to_string().contains("boom"), "{err}");
        assert!(!f.host.plist_path().exists());
        assert!(!status.exists());
        let verbs: Vec<String> = runner
            .mutating_calls()
            .iter()
            .map(|c| c[1..].join(" "))
            .collect();
        let status_bootstrap = format!("bootstrap gui/501 {}", status.display());
        assert_eq!(
            verbs,
            [
                format!("bootstrap gui/501 {}", f.host.plist_path().display()),
                status_bootstrap.clone(),
                status_bootstrap.clone(),
                status_bootstrap,
                "bootout gui/501/multiverse.sweep-tick".to_owned(),
            ]
        );
        assert!(!out.contains("installed"), "{out}");
        assert!(
            out.contains(&format!(
                "timer: rolled back multiverse.sweep-tick ({})",
                f.host.plist_path().display()
            )),
            "{out}"
        );
    }

    #[test]
    fn macos_install_retries_a_failed_bootstrap_and_keeps_success_stdout() {
        let f = fixture(Platform::MacOs);
        let mut clean = FakeRunner::default();
        let (result, expected) = exec(&f.host, &mut clean, &["install"]);
        result.unwrap();
        fs::remove_file(f.host.plist_path()).unwrap();
        let mut runner = FakeRunner::default().failing(&["launchctl", "bootstrap"]);
        let (result, out) = exec(&f.host, &mut runner, &["install"]);
        result.unwrap();
        assert_eq!(out, expected);
        assert!(carries_marker(&f.host.plist_path()));
        let bootstraps = runner
            .calls
            .iter()
            .filter(|c| c.get(1).is_some_and(|w| w == "bootstrap"))
            .count();
        assert_eq!(bootstraps, 2, "{:?}", runner.calls);
        assert!(!runner
            .calls
            .iter()
            .any(|c| c.get(1).is_some_and(|w| w == "bootout")));
    }

    #[test]
    fn macos_install_waits_for_print_to_drop_the_label_before_bootstrap() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let target = ["launchctl", "print", "gui/501/multiverse.sweep-tick"];
        let mut runner = FakeRunner::default()
            .answer(&target, launchctl_print_loaded())
            .answer(&target, launchctl_print_loaded())
            .answer(&target, launchctl_print_loaded())
            .answer(&target, launchctl_print_gone());
        let (result, out) = exec(&f.host, &mut runner, &["install"]);
        result.unwrap();
        assert!(
            out.contains("timer: installed multiverse.sweep-tick"),
            "{out}"
        );
        assert!(carries_marker(&f.host.plist_path()));
        let bootstrap_at = runner
            .calls
            .iter()
            .position(|c| c.get(1).is_some_and(|w| w == "bootstrap"))
            .expect("bootstrap ran");
        let prints_before = runner.calls[..bootstrap_at]
            .iter()
            .filter(|c| c.get(1).is_some_and(|w| w == "print"))
            .count();
        assert_eq!(prints_before, 4, "{:?}", runner.calls);
        assert!(runner.ran(&["launchctl", "bootout", "gui/501/multiverse.sweep-tick"]));
    }

    #[test]
    fn macos_install_names_the_label_and_recovery_when_bootstrap_keeps_failing() {
        let f = fixture(Platform::MacOs);
        let mut runner = FakeRunner::default().failing_n(&["launchctl", "bootstrap"], 3);
        let (result, out) = exec(&f.host, &mut runner, &["install"]);
        let err = result.unwrap_err();
        assert_eq!(err.code(), 1);
        let message = err.to_string();
        assert!(message.contains("multiverse.sweep-tick"), "{message}");
        assert!(
            message.contains(&format!("rolled back {}", f.host.plist_path().display())),
            "{message}"
        );
        assert!(message.contains("multiverse timer install"), "{message}");
        assert!(message.contains("boom"), "{message}");
        assert!(!f.host.plist_path().exists());
        assert!(out.is_empty(), "{out}");
        let bootstraps = runner
            .calls
            .iter()
            .filter(|c| c.get(1).is_some_and(|w| w == "bootstrap"))
            .count();
        assert_eq!(bootstraps, 3, "{:?}", runner.calls);
    }

    #[test]
    fn reinstalling_boots_out_the_loaded_agent_first() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let mut runner = FakeRunner::default();
        exec(
            &f.host,
            &mut runner,
            &["install", "--interval-minutes", "15"],
        )
        .0
        .unwrap();
        let verbs: Vec<&str> = runner
            .mutating_calls()
            .iter()
            .map(|c| c[1].as_str())
            .collect();
        assert_eq!(verbs, ["bootout", "bootstrap"]);
        let text = fs::read_to_string(f.host.plist_path()).unwrap();
        assert!(text.contains("<integer>900</integer>"), "{text}");
    }

    /// Revert: delete the plist when a reinstall's bootstrap fails, and the
    /// working hourly timer is gone after a failed interval change.
    #[test]
    fn a_failed_macos_reinstall_restores_and_reloads_the_previous_plist() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let plist = f.host.plist_path();
        let before = fs::read_to_string(&plist).unwrap();
        let mut runner = FakeRunner::default().failing_n(&["launchctl", "bootstrap"], 3);
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &["install", "--interval-minutes", "15"],
        );
        let err = result.unwrap_err();
        assert_eq!(err.code(), 1);
        let message = err.to_string();
        assert!(message.contains("boom"), "{message}");
        assert!(
            message.contains(&format!("rolled back {}", plist.display())),
            "{message}"
        );
        assert!(!message.contains("UNLOADED"), "{message}");
        assert_eq!(fs::read_to_string(&plist).unwrap(), before);
        let verbs: Vec<&str> = runner
            .mutating_calls()
            .iter()
            .map(|c| c[1].as_str())
            .collect();
        assert_eq!(
            verbs,
            [
                "bootout",
                "bootstrap",
                "bootstrap",
                "bootstrap",
                "bootstrap"
            ]
        );
        assert!(out.is_empty(), "{out}");
    }

    /// Revert: ignore a failed reload of the restored plist, and the error
    /// claims a loaded timer that is not there.
    #[test]
    fn a_macos_reinstall_that_cannot_reload_the_previous_plist_says_so() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let before = fs::read_to_string(f.host.plist_path()).unwrap();
        let mut runner = FakeRunner::default().failing_n(&["launchctl", "bootstrap"], 6);
        let message = exec(
            &f.host,
            &mut runner,
            &["install", "--interval-minutes", "15"],
        )
        .0
        .unwrap_err()
        .to_string();
        assert!(
            message.contains("multiverse.sweep-tick is now UNLOADED"),
            "{message}"
        );
        assert!(!message.contains("loaded again"), "{message}");
        assert_eq!(fs::read_to_string(f.host.plist_path()).unwrap(), before);
    }

    /// Revert: have `rollback_launchd` remove a replaced plist, and a failed
    /// status job takes the already-reinstalled sweep tick with it.
    #[test]
    fn a_failed_status_job_restores_the_sweep_tick_it_reinstalled() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let plist = f.host.plist_path();
        let before = fs::read_to_string(&plist).unwrap();
        let status = f.host.job_plist_path(Job::StatusWrite);
        let mut runner = FakeRunner::default().failing_n(
            &[
                "launchctl",
                "bootstrap",
                "gui/501",
                &status.display().to_string(),
            ],
            3,
        );
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &[
                "install",
                "--interval-minutes",
                "15",
                "--status-interval-seconds",
                "45",
            ],
        );
        result.unwrap_err();
        assert!(!status.exists());
        assert_eq!(fs::read_to_string(&plist).unwrap(), before);
        assert_eq!(
            runner.mutating_calls().last().unwrap().as_slice(),
            argv(&[
                "launchctl",
                "bootstrap",
                "gui/501",
                &plist.display().to_string()
            ])
        );
        assert!(
            out.contains("timer: rolled back multiverse.sweep-tick"),
            "{out}"
        );
    }

    /// Revert: remove every unit when `systemctl` fails, and a failed
    /// interval change leaves no sweep timer.
    #[test]
    fn a_failed_linux_reinstall_restores_and_restarts_the_previous_units() {
        let timer_unit = "multiverse-sweep-tick.timer";
        for failing in [
            ["systemctl", "--user", "daemon-reload"],
            ["systemctl", "--user", "enable"],
            ["systemctl", "--user", "restart"],
        ] {
            let f = fixture(Platform::Linux);
            exec(&f.host, &mut FakeRunner::default(), &["install"])
                .0
                .unwrap();
            let units = [f.host.service_path(), f.host.timer_path()];
            let before = units.clone().map(|unit| fs::read_to_string(unit).unwrap());
            let mut runner = FakeRunner::default().failing(&failing);
            let (result, out) = exec(
                &f.host,
                &mut runner,
                &["install", "--interval-minutes", "15"],
            );
            let message = result.unwrap_err().to_string();
            assert!(message.contains("boom"), "{message}");
            assert!(!message.contains("could not load"), "{message}");
            let after = units.map(|unit| fs::read_to_string(unit).unwrap());
            assert_eq!(after, before, "{failing:?}");
            assert!(
                !runner.ran(&["systemctl", "--user", "disable", "--now", timer_unit]),
                "{:?}",
                runner.calls
            );
            let calls = runner.mutating_calls();
            let reloaded: Vec<&[String]> = calls[calls.len() - 3..]
                .iter()
                .map(|call| call.as_slice())
                .collect();
            assert_eq!(
                reloaded,
                [
                    argv(&["systemctl", "--user", "daemon-reload"]),
                    argv(&["systemctl", "--user", "enable", timer_unit]),
                    argv(&["systemctl", "--user", "restart", timer_unit]),
                ],
                "{failing:?}"
            );
            assert!(out.is_empty(), "{out}");
        }
    }

    /// A first install that fails still leaves nothing behind, and a status
    /// job added beside a working sweep tick takes only itself away.
    #[test]
    fn a_failed_linux_install_removes_only_the_units_it_added() {
        let f = fixture(Platform::Linux);
        let mut runner = FakeRunner::default().failing(&["systemctl", "--user", "restart"]);
        exec(&f.host, &mut runner, &["install"]).0.unwrap_err();
        assert!(files_under(&f.host.home).is_empty());

        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let before = fs::read_to_string(f.host.timer_path()).unwrap();
        let status_timer = "multiverse-status-write.timer";
        let mut runner =
            FakeRunner::default().failing(&["systemctl", "--user", "restart", status_timer]);
        exec(
            &f.host,
            &mut runner,
            &[
                "install",
                "--interval-minutes",
                "15",
                "--status-interval-seconds",
                "45",
            ],
        )
        .0
        .unwrap_err();
        assert_eq!(fs::read_to_string(f.host.timer_path()).unwrap(), before);
        assert!(f.host.service_path().exists());
        assert!(!f.host.job_timer_path(Job::StatusWrite).exists());
        assert!(!f.host.job_service_path(Job::StatusWrite).exists());
        assert!(runner.ran(&["systemctl", "--user", "disable", "--now", status_timer]));
    }

    #[test]
    fn install_and_uninstall_refuse_under_the_read_only_marker() {
        let mut f = fixture(Platform::MacOs);
        f.host.read_only = true;
        for words in [&["install"][..], &["uninstall"]] {
            let err = exec(&f.host, &mut FakeRunner::default(), words)
                .0
                .unwrap_err();
            assert!(err.to_string().contains("MULTIVERSE_READ_ONLY"), "{err}");
        }
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--dry-run"],
        )
        .0
        .unwrap();
        assert!(files_under(&f.host.home).is_empty());
    }

    #[test]
    fn macos_status_reports_installed_loaded_and_last_run() {
        let f = fixture(Platform::MacOs);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--interval-minutes", "45"],
        )
        .0
        .unwrap();
        fs::write(f.host.log_path(), "tick\n").unwrap();
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["status"]);
        result.unwrap();
        assert!(out.contains("timer: installed at"), "{out}");
        assert!(out.contains("every 45m"), "{out}");
        assert!(
            out.contains("loaded: yes (gui/501/multiverse.sweep-tick)"),
            "{out}"
        );
        assert!(runner.ran(&["launchctl", "print", "gui/501/multiverse.sweep-tick"]));
        let stamp = mv_core::time::format_seconds_utc(
            fs::metadata(f.host.log_path())
                .unwrap()
                .modified()
                .unwrap()
                .into(),
        );
        assert!(out.contains(&format!("last run: {stamp}")), "{out}");
        assert!(
            out.ends_with("backup tick: not needed (timer ran 0m ago, every 45m)\n"),
            "{out}"
        );
        assert!(!out.contains("needs refresh"), "{out}");
        assert!(runner.mutating_calls().is_empty());
    }

    #[test]
    fn macos_status_when_not_installed() {
        let f = fixture(Platform::MacOs);
        let mut runner = FakeRunner::default().failing(&["launchctl", "print"]);
        let (result, out) = exec(&f.host, &mut runner, &["status"]);
        result.unwrap();
        assert!(out.contains("timer: not installed"), "{out}");
        assert!(out.contains("loaded: no"), "{out}");
        assert!(out.contains("last run: never"), "{out}");
        assert!(
            out.ends_with("backup tick: needed (timer not installed)\n"),
            "{out}"
        );
        assert!(files_under(&f.host.home).is_empty());
    }

    #[test]
    fn linux_install_writes_the_service_and_timer_and_enables_it() {
        let f = fixture(Platform::Linux);
        let mut runner = FakeRunner::default();
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &["install", "--interval-minutes", "20"],
        );
        result.unwrap();
        let unit_dir = f.host.home.join(".config/systemd/user");
        let service = fs::read_to_string(unit_dir.join("multiverse-sweep-tick.service")).unwrap();
        let timer = fs::read_to_string(unit_dir.join("multiverse-sweep-tick.timer")).unwrap();
        assert!(service.contains(MARKER) && timer.contains(MARKER));
        assert!(service.contains("Type=oneshot"));
        assert!(service.contains(&format!("ExecStart=\"{}\" sweep --tick", f.host.program[0])));
        assert!(service.contains(&format!(
            "Environment=\"MULTIVERSE_CONFIG={}\"",
            f.host.config.display()
        )));
        assert!(service.contains(&format!(
            "Environment=\"MULTIVERSE_STATE_DIR={}\"",
            f.host.state_dir.display()
        )));
        assert!(service.contains("Environment=\"HERDR_BIN_PATH=/opt/herdr/bin/herdr\""));
        let log = f.host.log_path().display().to_string();
        assert!(service.contains(&format!("StandardOutput=append:{log}")));
        assert!(timer.contains("OnActiveSec=20min\nOnUnitActiveSec=20min"));
        assert!(timer.contains("Unit=multiverse-sweep-tick.service"));
        assert!(timer.contains("WantedBy=timers.target"));
        assert!(runner.ran(&["systemctl", "--user", "daemon-reload"]));
        assert!(runner.ran(&[
            "systemctl",
            "--user",
            "enable",
            "multiverse-sweep-tick.timer"
        ]));
        assert!(out.contains("every 20m"), "{out}");

        let (result, out) = exec(&f.host, &mut FakeRunner::default(), &["status"]);
        result.unwrap();
        assert!(out.contains("timer: installed in"), "{out}");
        assert!(
            out.contains("loaded: yes (multiverse-sweep-tick.timer)"),
            "{out}"
        );

        let mut runner = FakeRunner::default();
        exec(&f.host, &mut runner, &["uninstall"]).0.unwrap();
        assert!(files_under(&f.host.home).is_empty());
        assert!(runner.ran(&[
            "systemctl",
            "--user",
            "disable",
            "--now",
            "multiverse-sweep-tick.timer"
        ]));
    }

    #[test]
    fn linux_honors_an_absolute_xdg_config_home() {
        let mut f = fixture(Platform::Linux);
        f.host.xdg_config_home = Some(f.host.home.join("xdg"));
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        assert!(f
            .host
            .home
            .join("xdg/systemd/user/multiverse-sweep-tick.timer")
            .is_file());
    }

    #[test]
    fn linux_without_systemd_prints_a_crontab_line_and_writes_nothing() {
        let f = fixture(Platform::Linux);
        let mut runner = FakeRunner::default().without_systemd();
        let (result, out) = exec(&f.host, &mut runner, &["install"]);
        result.unwrap();
        assert!(files_under(&f.host.home).is_empty());
        let expected = format!(
            "0 * * * * MULTIVERSE_CONFIG={} MULTIVERSE_STATE_DIR={} \
             HERDR_BIN_PATH=/opt/herdr/bin/herdr PATH=/usr/local/bin:/usr/bin:/bin {} \
             sweep --tick >> {} 2>&1",
            shell_quote(&f.host.config.display().to_string()),
            shell_quote(&f.host.state_dir.display().to_string()),
            shell_quote(&f.host.program[0]),
            shell_quote(&f.host.log_path().display().to_string()),
        );
        assert!(out.contains(&expected), "{out}\n{expected}");

        let (_, out) = exec(
            &f.host,
            &mut FakeRunner::default().without_systemd(),
            &["status"],
        );
        assert!(out.contains("timer: not installed"), "{out}");
        assert!(out.contains("crontab -l"), "{out}");
    }

    #[test]
    fn crontab_schedules_cover_divisors_and_refuse_the_rest() {
        let f = fixture(Platform::Linux);
        let schedule =
            |n| crontab_line(&f.host, n).map(|l| l.split(" MULTIVERSE").next().unwrap().to_owned());
        assert_eq!(schedule(1).unwrap(), "* * * * *");
        assert_eq!(schedule(15).unwrap(), "*/15 * * * *");
        assert_eq!(schedule(60).unwrap(), "0 * * * *");
        assert_eq!(schedule(120).unwrap(), "0 */2 * * *");
        assert!(schedule(45).is_err());
        assert!(schedule(300).is_err());
    }

    #[test]
    fn hostile_paths_are_escaped_for_each_format() {
        let mut f = fixture(Platform::MacOs);
        f.host.program = vec!["/a&b/<bin>/multi'verse%".into()];
        let plist = render_job_plist(&f.host, Job::SweepTick, 3600);
        assert!(plist.contains("<string>/a&amp;b/&lt;bin&gt;/multi'verse%</string>"));
        let service = render_job_service(&f.host, Job::SweepTick, 3600);
        assert!(service.contains("ExecStart=\"/a&b/<bin>/multi'verse%%\" sweep --tick"));
        let line = crontab_line(&f.host, 60).unwrap();
        assert!(
            line.contains(r"'/a&b/<bin>/multi'\''verse\%' sweep --tick"),
            "{line}"
        );
    }

    /// Backlog `20261203-b-57df22` fix round: a `PATH` symlink into a
    /// versioned plugin checkout is the job's program, never the checkout
    /// it points at, in every format.
    #[test]
    fn a_symlinked_invocation_is_written_as_is_for_launchd_and_systemd() {
        let dir = mv_core::test_support::private_tempdir();
        let target = dir
            .path()
            .join("installs/multiverse-7/checkout/bin/multiverse");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "#!/bin/sh\n").unwrap();
        let link = dir.path().join("local/bin/multiverse");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let program = job_program(SelfInvocation::resolve(None, Some(link.clone()))).unwrap();
        let link = link.display().to_string();
        assert_eq!(program, std::slice::from_ref(&link));

        let mut f = fixture(Platform::MacOs);
        f.host.program = program;
        let target = target.display().to_string();
        let plist = render_job_plist(&f.host, Job::SweepTick, 3600);
        assert!(
            plist.contains(&format!("<string>{link}</string>")),
            "{plist}"
        );
        assert!(!plist.contains(&target), "{plist}");
        let service = render_job_service(&f.host, Job::SweepTick, 3600);
        assert!(
            service.contains(&format!("ExecStart=\"{link}\" sweep --tick")),
            "{service}"
        );
        assert!(!service.contains(&target), "{service}");
    }

    #[test]
    fn multiverse_invocation_wins_over_this_binary_when_set() {
        let exe = Some(PathBuf::from("/elsewhere/multiverse"));
        let program = job_program(SelfInvocation::resolve(
            Some("  '/plug in/bin/multi'\\''verse'  "),
            exe.clone(),
        ))
        .unwrap();
        assert_eq!(program, ["/plug in/bin/multi'verse"]);

        let mut f = fixture(Platform::Linux);
        f.host.program = program;
        let service = render_job_service(&f.host, Job::SweepTick, 3600);
        assert!(
            service.contains("ExecStart=\"/plug in/bin/multi'verse\" sweep --tick"),
            "{service}"
        );
        let plist = render_job_plist(&f.host, Job::SweepTick, 3600);
        assert!(
            plist.contains("<string>/plug in/bin/multi'verse</string>\n\t\t<string>sweep</string>")
        );

        // A blank invocation is unset: this binary, as reported.
        assert_eq!(
            job_program(SelfInvocation::resolve(Some("  "), exe)).unwrap(),
            ["/elsewhere/multiverse"]
        );
    }

    #[test]
    fn an_invocation_the_job_cannot_run_without_a_shell_is_refused() {
        for bad in [
            "multiverse",
            "$HOME/bin/multiverse",
            "/bin/multiverse; rm -rf /",
            "'/bin/multiverse",
            "\"/bin/$X\"",
            "/bin/a | b",
        ] {
            let err = job_program(SelfInvocation::resolve(Some(bad), None)).unwrap_err();
            assert_eq!(err.code(), 1, "{bad}");
        }
        assert!(job_program(None).is_err());
    }

    #[test]
    fn command_words_follow_posix_quoting() {
        assert_eq!(
            command_words(r#"/a\ b/m "x \"y\" \\z" 'q''r' p"#).unwrap(),
            ["/a b/m", r#"x "y" \z"#, "qr", "p"]
        );
        assert_eq!(command_words("''").unwrap(), [""]);
        assert!(command_words("   ").is_none());
        assert!(command_words("\"open").is_none());
        assert!(command_words("/a/m *").is_none());
    }

    #[test]
    fn the_job_path_is_minimal_ordered_and_without_duplicates() {
        let path = minimal_path(
            Platform::MacOs,
            Path::new("/usr/local/bin/multiverse"),
            Some(Path::new("/opt/homebrew/bin/herdr")),
        );
        assert_eq!(
            path,
            "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        let path = minimal_path(
            Platform::MacOs,
            Path::new("/srv/tools/bin/multiverse"),
            Some(Path::new("/srv/tools/bin/herdr")),
        );
        assert_eq!(
            path,
            "/srv/tools/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        let path = minimal_path(Platform::Linux, Path::new("/opt/mv/bin/multiverse"), None);
        assert_eq!(
            path,
            "/opt/mv/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        );
        // A `:` would split the entry.
        let path = minimal_path(Platform::Linux, Path::new("/a:b/multiverse"), None);
        assert!(path.starts_with("/usr/local/sbin:"), "{path}");
        for platform in [Platform::MacOs, Platform::Linux] {
            let path = minimal_path(
                platform,
                Path::new("/usr/bin/multiverse"),
                Some(Path::new("/bin/herdr")),
            );
            let dirs: Vec<&str> = path.split(':').collect();
            let mut unique = dirs.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(dirs.len(), unique.len(), "{path}");
            assert_eq!(&dirs[..2], ["/usr/bin", "/bin"], "{path}");
        }
    }

    #[test]
    fn find_on_path_returns_the_first_unresolved_match() {
        let dir = mv_core::test_support::private_tempdir();
        let (first, second) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(second.join("herdr"), "").unwrap();
        let path =
            std::env::join_paths(["relative".as_ref(), first.as_path(), second.as_path()]).unwrap();
        assert_eq!(
            find_on_path("herdr", Some(path)),
            Some(second.join("herdr"))
        );
        assert_eq!(find_on_path("herdr", None), None);
    }

    #[test]
    fn the_backup_tick_is_needed_unless_a_loaded_timer_ran_recently() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let ago = |minutes: u64| Some(now - std::time::Duration::from_secs(minutes * 60));
        let healthy = TimerState {
            installed: true,
            interval_minutes: Some(60),
            loaded: Some(true),
        };
        let verdict = |state, last| backup_verdict(state, last, now);
        assert_eq!(
            verdict(healthy, ago(10)),
            "not needed (timer ran 10m ago, every 60m)"
        );
        assert!(verdict(healthy, ago(75)).starts_with("not needed"));
        assert_eq!(
            verdict(healthy, ago(76)),
            "needed (last timer run 76m ago, over its 60m interval + 15m)"
        );
        assert_eq!(verdict(healthy, None), "needed (the timer has not run yet)");
        for (state, why) in [
            (
                TimerState {
                    installed: false,
                    ..healthy
                },
                "needed (timer not installed)",
            ),
            (
                TimerState {
                    loaded: Some(false),
                    ..healthy
                },
                "needed (timer not loaded)",
            ),
            (
                TimerState {
                    loaded: None,
                    ..healthy
                },
                "needed (cannot tell whether the timer is loaded)",
            ),
            (
                TimerState {
                    interval_minutes: None,
                    ..healthy
                },
                "needed (cannot read the timer's interval)",
            ),
        ] {
            assert_eq!(verdict(state, ago(1)), why);
        }
    }

    #[test]
    fn linux_status_ends_with_the_backup_tick_verdict() {
        let f = fixture(Platform::Linux);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--interval-minutes", "20"],
        )
        .0
        .unwrap();
        let (_, out) = exec(&f.host, &mut FakeRunner::default(), &["status"]);
        assert!(
            out.ends_with("backup tick: needed (the timer has not run yet)\n"),
            "{out}"
        );
        fs::write(f.host.log_path(), "tick\n").unwrap();
        let (_, out) = exec(&f.host, &mut FakeRunner::default(), &["status"]);
        assert!(
            out.ends_with("backup tick: not needed (timer ran 0m ago, every 20m)\n"),
            "{out}"
        );
        let stale = SystemTime::now() - std::time::Duration::from_secs(40 * 60);
        fs::File::options()
            .write(true)
            .open(f.host.log_path())
            .unwrap()
            .set_modified(stale)
            .unwrap();
        let (_, out) = exec(&f.host, &mut FakeRunner::default(), &["status"]);
        assert!(
            out.contains("backup tick: needed (last timer run 40m ago"),
            "{out}"
        );
        let (_, out) = exec(
            &f.host,
            &mut FakeRunner::default().failing(&["systemctl", "--user", "is-active"]),
            &["status"],
        );
        assert!(
            out.contains("backup tick: needed (timer not loaded)"),
            "{out}"
        );
    }

    /// Status feed slice 4: the status job's plist, or its service and timer.
    fn status_paths(host: &Host) -> Vec<PathBuf> {
        match host.platform {
            Platform::MacOs => vec![host.job_plist_path(Job::StatusWrite)],
            Platform::Linux => vec![
                host.job_service_path(Job::StatusWrite),
                host.job_timer_path(Job::StatusWrite),
            ],
            Platform::Windows => unreachable!("its tests are in task_scheduler/tests.rs"),
        }
    }

    #[test]
    fn dry_run_with_the_status_flag_prints_both_units_and_writes_nothing() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let f = fixture(platform);
            let mut runner = FakeRunner::default();
            let (result, out) = exec(
                &f.host,
                &mut runner,
                &["install", "--status-interval-seconds", "30", "--dry-run"],
            );
            result.unwrap();
            assert!(files_under(&f.host.home).is_empty(), "{platform:?}");
            assert!(files_under(&f.host.state_dir).is_empty(), "{platform:?}");
            assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
            assert_eq!(out.matches("nothing written").count(), 1, "{out}");
            let status_log = f.host.state_dir.join("status-write.log");
            match platform {
                Platform::MacOs => {
                    for path in [f.host.plist_path(), f.host.job_plist_path(Job::StatusWrite)] {
                        assert!(out.contains(&format!("would write {}", path.display())));
                    }
                    assert!(out.contains("<integer>3600</integer>"), "{out}");
                    assert!(out.contains(
                        "\t\t<string>status</string>\n\t\t<string>--write</string>\n\
                         \t\t<string>--trigger</string>\n\t\t<string>timer</string>\n"
                    ));
                    assert!(out.contains("<integer>30</integer>"), "{out}");
                    assert!(out.contains(&format!("<string>{}</string>", status_log.display())));
                    for label in ["multiverse.sweep-tick", "multiverse.status-write"] {
                        assert!(
                            out.contains(&format!(
                                "would run: launchctl bootstrap gui/501 {}",
                                shell_quote(
                                    &f.host
                                        .home
                                        .join(format!("Library/LaunchAgents/{label}.plist"))
                                        .display()
                                        .to_string()
                                )
                            )),
                            "{label}: {out}"
                        );
                    }
                }
                Platform::Linux => {
                    for path in [
                        f.host.service_path(),
                        f.host.timer_path(),
                        f.host.job_service_path(Job::StatusWrite),
                        f.host.job_timer_path(Job::StatusWrite),
                    ] {
                        assert!(out.contains(&format!("would write {}", path.display())));
                    }
                    assert!(out.contains("OnUnitActiveSec=60min"), "{out}");
                    assert!(
                        out.contains("OnActiveSec=30s\nOnUnitActiveSec=30s\nAccuracySec=1s\n"),
                        "{out}"
                    );
                    assert!(
                        out.contains(&format!(
                            "ExecStart=\"{}\" status --write --trigger timer --interval-seconds 30\n",
                            f.host.program[0]
                        )),
                        "{out}"
                    );
                    for unit in [
                        "multiverse-sweep-tick.timer",
                        "multiverse-status-write.timer",
                    ] {
                        for verb in ["enable", "restart"] {
                            assert!(
                                out.contains(&format!("would run: systemctl --user {verb} {unit}")),
                                "{unit}: {out}"
                            );
                        }
                    }
                }
                Platform::Windows => unreachable!("its tests are in task_scheduler/tests.rs"),
            }
        }
    }

    #[test]
    fn without_the_status_flag_install_writes_and_loads_only_the_sweep_tick() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let f = fixture(platform);
            let (_, dry) = exec(
                &f.host,
                &mut FakeRunner::default(),
                &["install", "--dry-run"],
            );
            assert!(!dry.contains("status"), "{dry}");
            let mut runner = FakeRunner::default();
            let (result, out) = exec(&f.host, &mut runner, &["install"]);
            result.unwrap();
            assert!(!out.contains("status"), "{out}");
            for path in status_paths(&f.host) {
                assert!(!path.exists(), "{}", path.display());
            }
            assert!(
                !runner
                    .calls
                    .iter()
                    .flatten()
                    .any(|word| word.contains("status-write")),
                "{:?}",
                runner.calls
            );
        }
    }

    #[test]
    fn install_with_the_status_flag_writes_and_loads_both_units() {
        let f = fixture(Platform::MacOs);
        let mut runner = FakeRunner::default();
        let (result, out) = exec(
            &f.host,
            &mut runner,
            &["install", "--status-interval-seconds", "45"],
        );
        result.unwrap();
        let path = f.host.job_plist_path(Job::StatusWrite);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(MARKER), "{text}");
        assert!(text.contains("<key>Label</key>\n\t<string>multiverse.status-write</string>"));
        assert!(text.contains("<key>StartInterval</key>\n\t<integer>45</integer>"));
        assert!(text.contains(&format!(
            "<key>MULTIVERSE_STATE_DIR</key>\n\t\t<string>{}</string>",
            f.host.state_dir.display()
        )));
        for target in [f.host.plist_path(), path] {
            assert!(runner.ran(&[
                "launchctl",
                "bootstrap",
                "gui/501",
                &target.display().to_string()
            ]));
        }
        assert!(
            out.contains("status --write --trigger timer every 45s"),
            "{out}"
        );
        assert!(out.contains("sweep --tick every 60m"), "{out}");
    }

    #[test]
    fn uninstall_removes_exactly_what_install_wrote_for_both_jobs() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let f = fixture(platform);
            let before = files_under(&f.host.home);
            exec(
                &f.host,
                &mut FakeRunner::default(),
                &["install", "--status-interval-seconds", "60"],
            )
            .0
            .unwrap();
            let written = files_under(&f.host.home);
            assert_eq!(
                written.len(),
                before.len() + status_paths(&f.host).len() * 2
            );
            // Logs the jobs produced, and a neighbour unit that is not ours.
            fs::write(f.host.log_path(), "tick\n").unwrap();
            fs::write(f.host.job_log_path(Job::StatusWrite), "").unwrap();
            let neighbour = status_paths(&f.host)[0].with_file_name("multiverse-other.plist");
            fs::write(&neighbour, "x").unwrap();

            let mut runner = FakeRunner::default();
            let (result, out) = exec(&f.host, &mut runner, &["uninstall"]);
            result.unwrap();
            for path in written.iter().filter(|p| !before.contains(p)) {
                assert!(
                    !path.exists(),
                    "{platform:?}: {} left behind",
                    path.display()
                );
            }
            assert!(neighbour.exists());
            assert!(f.host.log_path().exists());
            assert!(f.host.job_log_path(Job::StatusWrite).exists());
            match platform {
                Platform::MacOs => {
                    for label in ["multiverse.sweep-tick", "multiverse.status-write"] {
                        assert!(runner.ran(&["launchctl", "bootout", &format!("gui/501/{label}")]));
                        assert!(out.contains(&format!("removed {label}")), "{out}");
                    }
                }
                Platform::Linux => {
                    for unit in [
                        "multiverse-sweep-tick.timer",
                        "multiverse-status-write.timer",
                    ] {
                        assert!(runner.ran(&["systemctl", "--user", "disable", "--now", unit]));
                    }
                }
                Platform::Windows => unreachable!("its tests are in task_scheduler/tests.rs"),
            }
            fs::remove_file(&neighbour).unwrap();
            assert_eq!(files_under(&f.host.home), before, "{platform:?}");
        }
    }

    #[test]
    fn uninstall_removes_a_status_job_installed_without_the_sweep_files() {
        let f = fixture(Platform::MacOs);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--status-interval-seconds", "60"],
        )
        .0
        .unwrap();
        fs::remove_file(f.host.plist_path()).unwrap();
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["uninstall", "--dry-run"]);
        result.unwrap();
        assert!(out.contains("would run: launchctl bootout gui/501/multiverse.status-write"));
        assert!(!out.contains("multiverse.sweep-tick"), "{out}");
        assert!(runner.mutating_calls().is_empty());
        exec(&f.host, &mut FakeRunner::default(), &["uninstall"])
            .0
            .unwrap();
        assert!(files_under(&f.host.home).is_empty());
    }

    #[test]
    fn a_same_named_status_job_file_without_the_marker_is_never_touched() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let f = fixture(platform);
            // The sweep tick is ours; the status job's file is hand-written.
            exec(&f.host, &mut FakeRunner::default(), &["install"])
                .0
                .unwrap();
            let foreign = status_paths(&f.host)[0].clone();
            fs::write(&foreign, "hand-written").unwrap();
            let ours = files_under(&f.host.home);
            for words in [
                &["install", "--status-interval-seconds", "30"][..],
                &["uninstall"],
            ] {
                let mut runner = FakeRunner::default();
                let err = exec(&f.host, &mut runner, words).0.unwrap_err();
                assert_eq!(err.code(), 1);
                assert!(err.to_string().contains("not written by"), "{err}");
                assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
                assert_eq!(fs::read_to_string(&foreign).unwrap(), "hand-written");
                // Refused before anything moved: the sweep tick is intact too.
                assert_eq!(files_under(&f.host.home), ours, "{platform:?} {words:?}");
            }
        }
    }

    #[test]
    fn the_status_job_never_carries_multiverse_read_only() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let mut f = fixture(platform);
            // Previewed from a read-only shell: the plan still has none.
            f.host.read_only = true;
            let (result, out) = exec(
                &f.host,
                &mut FakeRunner::default(),
                &["install", "--status-interval-seconds", "60", "--dry-run"],
            );
            result.unwrap();
            assert!(!out.contains("<key>MULTIVERSE_READ_ONLY</key>"), "{out}");
            assert!(!out.contains("Environment=\"MULTIVERSE_READ_ONLY"), "{out}");
            f.host.read_only = false;
            exec(
                &f.host,
                &mut FakeRunner::default(),
                &["install", "--status-interval-seconds", "60"],
            )
            .0
            .unwrap();
            for path in status_paths(&f.host) {
                let text = fs::read_to_string(&path).unwrap();
                assert!(!text.contains("<key>MULTIVERSE_READ_ONLY</key>"), "{text}");
                assert!(
                    !text.contains("Environment=\"MULTIVERSE_READ_ONLY"),
                    "{text}"
                );
            }
        }
        let f = fixture(Platform::Linux);
        // systemd hands a service its user manager's environment; the status
        // job drops a read-only marker from it.
        let service = render_job_service(&f.host, Job::StatusWrite, 60);
        assert!(
            service.contains("UnsetEnvironment=MULTIVERSE_READ_ONLY\n"),
            "{service}"
        );
        assert!(!f
            .host
            .job_env()
            .iter()
            .any(|(key, _)| *key == "MULTIVERSE_READ_ONLY"));
        let line = status_crontab_line(&f.host, 60).unwrap();
        assert!(!line.contains("MULTIVERSE_READ_ONLY"), "{line}");
    }

    #[test]
    fn status_reports_both_units_before_the_verdict() {
        let f = fixture(Platform::MacOs);
        let (_, out) = exec(&f.host, &mut FakeRunner::default(), &["status"]);
        assert!(out.contains("status job: not installed ("), "{out}");
        assert!(out.contains("status snapshot: never written (no "), "{out}");
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--status-interval-seconds", "45"],
        )
        .0
        .unwrap();
        fs::write(f.host.log_path(), "tick\n").unwrap();
        fs::create_dir_all(f.host.state_dir.join("status")).unwrap();
        fs::write(f.host.state_dir.join("status/status.json"), "{}\n").unwrap();
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["status"]);
        result.unwrap();
        assert!(
            out.contains(&format!(
                "status job: installed at {}, every 45s\n",
                f.host.job_plist_path(Job::StatusWrite).display()
            )),
            "{out}"
        );
        assert!(
            out.contains("status job loaded: yes (gui/501/multiverse.status-write)"),
            "{out}"
        );
        assert!(out.contains("status snapshot: "), "{out}");
        assert!(!out.contains("never written"), "{out}");
        assert!(runner.ran(&["launchctl", "print", "gui/501/multiverse.status-write"]));
        assert!(runner.mutating_calls().is_empty());
        assert!(
            out.ends_with("backup tick: not needed (timer ran 0m ago, every 60m)\n"),
            "{out}"
        );

        let f = fixture(Platform::Linux);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--status-interval-seconds", "90"],
        )
        .0
        .unwrap();
        let (_, out) = exec(
            &f.host,
            &mut FakeRunner::default().failing(&[
                "systemctl",
                "--user",
                "is-active",
                "multiverse-status-write.timer",
            ]),
            &["status"],
        );
        assert!(out.contains("timer: installed in"), "{out}");
        assert!(
            out.contains("loaded: yes (multiverse-sweep-tick.timer)"),
            "{out}"
        );
        assert!(out.contains(", every 90s\n"), "{out}");
        assert!(
            out.contains("status job loaded: no (multiverse-status-write.timer)"),
            "{out}"
        );
        assert!(
            out.ends_with("backup tick: needed (the timer has not run yet)\n"),
            "{out}"
        );
    }

    #[test]
    fn linux_without_systemd_prints_both_crontab_lines_or_nothing() {
        let f = fixture(Platform::Linux);
        let (result, out) = exec(
            &f.host,
            &mut FakeRunner::default().without_systemd(),
            &["install", "--status-interval-seconds", "120"],
        );
        result.unwrap();
        assert!(files_under(&f.host.home).is_empty());
        assert!(out.contains("sweep --tick every 60m:\n0 * * * * "), "{out}");
        assert!(
            out.contains(
                "status --write --trigger timer every 120s:\n*/2 * * * * MULTIVERSE_CONFIG="
            ),
            "{out}"
        );
        assert!(out.contains(&format!(
            " status --write --trigger timer --interval-seconds 120 >> {} 2>&1\n",
            shell_quote(&f.host.job_log_path(Job::StatusWrite).display().to_string())
        )));
        // Cron's resolution is a minute: refused before anything is printed.
        let (result, out) = exec(
            &f.host,
            &mut FakeRunner::default().without_systemd(),
            &["install", "--status-interval-seconds", "30"],
        );
        assert!(result.unwrap_err().to_string().contains("multiple of 60"));
        assert!(out.is_empty(), "{out}");
    }

    fn launchctl_print_stdout(text: &str) -> io::Result<RunOutput> {
        Ok(RunOutput {
            success: true,
            code: Some(0),
            stdout: text.into(),
            stderr: String::new(),
        })
    }

    #[test]
    fn macos_refresh_dry_run_prints_bootout_bootstrap_and_kickstart_without_k() {
        let f = fixture(Platform::MacOs);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--status-interval-seconds", "45"],
        )
        .0
        .unwrap();
        let before = fs::read(f.host.plist_path()).unwrap();
        let status_plist = f.host.job_plist_path(Job::StatusWrite);
        let status_before = fs::read(&status_plist).unwrap();
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["refresh", "--dry-run"]);
        result.unwrap();
        assert_eq!(fs::read(f.host.plist_path()).unwrap(), before);
        assert_eq!(fs::read(&status_plist).unwrap(), status_before);
        assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
        assert!(out.contains("nothing written"), "{out}");
        for (job, path) in [
            (Job::SweepTick, f.host.plist_path()),
            (Job::StatusWrite, status_plist),
        ] {
            let label = job.launchd_label();
            assert!(
                out.contains(&format!("would run: launchctl bootout gui/501/{label}")),
                "{label}: {out}"
            );
            assert!(
                out.contains(&format!(
                    "would run: launchctl bootstrap gui/501 {}",
                    shell_quote(&path.display().to_string())
                )),
                "{label}: {out}"
            );
            assert!(
                out.contains(&format!("would run: launchctl kickstart gui/501/{label}")),
                "{label}: {out}"
            );
        }
        assert!(!out.contains("kickstart -k"), "{out}");
        assert!(!out.contains("would write"), "{out}");
    }

    #[test]
    fn macos_refresh_rebootstrap_then_kickstart_without_rewriting_the_plist() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let before = fs::read(f.host.plist_path()).unwrap();
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        result.unwrap();
        assert_eq!(fs::read(f.host.plist_path()).unwrap(), before);
        let verbs: Vec<&str> = runner
            .mutating_calls()
            .iter()
            .map(|c| c[1].as_str())
            .collect();
        assert_eq!(verbs, ["bootout", "bootstrap", "kickstart"]);
        assert!(runner.ran(&["launchctl", "kickstart", "gui/501/multiverse.sweep-tick"]));
        assert!(!runner.calls.iter().any(|c| c.iter().any(|w| w == "-k")));
        assert!(
            out.contains("timer: refreshed multiverse.sweep-tick"),
            "{out}"
        );
    }

    fn launchctl_print_loaded() -> io::Result<RunOutput> {
        Ok(RunOutput {
            success: true,
            code: Some(0),
            stdout: "state = running\n".into(),
            stderr: String::new(),
        })
    }

    fn launchctl_print_gone() -> io::Result<RunOutput> {
        Ok(RunOutput {
            success: false,
            code: Some(1),
            stdout: String::new(),
            stderr: "Could not find service".into(),
        })
    }

    #[test]
    fn macos_refresh_retries_a_failed_bootstrap_and_keeps_success_stdout() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let mut clean = FakeRunner::default();
        let (result, expected) = exec(&f.host, &mut clean, &["refresh"]);
        result.unwrap();
        let mut runner = FakeRunner::default().failing(&["launchctl", "bootstrap"]);
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        result.unwrap();
        assert_eq!(out, expected);
        let bootstraps = runner
            .calls
            .iter()
            .filter(|c| c.get(1).is_some_and(|w| w == "bootstrap"))
            .count();
        assert_eq!(bootstraps, 2, "{:?}", runner.calls);
        assert_eq!(out, "timer: refreshed multiverse.sweep-tick\n");
    }

    #[test]
    fn macos_refresh_names_an_unloaded_label_and_continues_with_the_next_job() {
        let f = fixture(Platform::MacOs);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--status-interval-seconds", "45"],
        )
        .0
        .unwrap();
        let mut runner = FakeRunner::default().failing_n(&["launchctl", "bootstrap"], 3);
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        let err = result.unwrap_err();
        assert_eq!(err.code(), 1);
        let message = err.to_string();
        assert!(message.contains("multiverse.sweep-tick"), "{message}");
        assert!(message.contains("UNLOADED"), "{message}");
        assert!(message.contains("multiverse timer refresh"), "{message}");
        assert!(message.contains("multiverse timer install"), "{message}");
        assert!(
            !message.contains("multiverse.status-write is now UNLOADED"),
            "{message}"
        );
        assert!(runner.ran(&["launchctl", "bootout", "gui/501/multiverse.sweep-tick"]));
        assert!(runner.ran(&["launchctl", "bootout", "gui/501/multiverse.status-write"]));
        let bootstraps = runner
            .calls
            .iter()
            .filter(|c| c.get(1).is_some_and(|w| w == "bootstrap"))
            .count();
        assert_eq!(bootstraps, 4, "{:?}", runner.calls);
        assert!(runner.ran(&["launchctl", "kickstart", "gui/501/multiverse.status-write"]));
        assert!(!runner.ran(&["launchctl", "kickstart", "gui/501/multiverse.sweep-tick"]));
        assert_eq!(out, "timer: refreshed multiverse.status-write\n");
    }

    #[test]
    fn macos_refresh_waits_for_print_to_drop_the_label_before_bootstrap() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let target = ["launchctl", "print", "gui/501/multiverse.sweep-tick"];
        let mut runner = FakeRunner::default()
            .answer(&target, launchctl_print_loaded())
            .answer(&target, launchctl_print_loaded())
            .answer(&target, launchctl_print_loaded())
            .answer(&target, launchctl_print_gone());
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        result.unwrap();
        assert_eq!(out, "timer: refreshed multiverse.sweep-tick\n");
        let bootstrap_at = runner
            .calls
            .iter()
            .position(|c| c.get(1).is_some_and(|w| w == "bootstrap"))
            .expect("bootstrap ran");
        let prints_before = runner.calls[..bootstrap_at]
            .iter()
            .filter(|c| c.get(1).is_some_and(|w| w == "print"))
            .count();
        assert_eq!(prints_before, 4, "{:?}", runner.calls);
    }

    #[test]
    fn refresh_refuses_while_sweep_lock_is_held() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let _held = match mv_state::tasks::try_acquire_sweep_lock(&f.host.state_dir).unwrap() {
            mv_state::tasks::SweepLock::Acquired(guard) => guard,
            mv_state::tasks::SweepLock::Held { pid, since } => {
                panic!("fixture lock already held (pid {pid}, since {since})")
            }
        };
        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        let err = result.unwrap_err();
        assert_eq!(err.code(), 1);
        assert!(err.to_string().contains("retry"), "{err}");
        assert!(err.to_string().contains("multiverse sweep --tick"), "{err}");
        assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
        assert!(!runner
            .calls
            .iter()
            .any(|c| c.get(1).is_some_and(|w| w == "bootout")));
        assert!(out.is_empty(), "{out}");
        assert!(f.host.plist_path().exists());
    }

    #[test]
    fn refresh_refuses_while_a_tick_is_running() {
        let f = fixture(Platform::MacOs);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let mut runner = FakeRunner::default().answer(
            &["pgrep", "-f", "multiverse sweep --tick"],
            Ok(RunOutput {
                success: true,
                code: Some(0),
                stdout: "4242\n".into(),
                stderr: String::new(),
            }),
        );
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        let err = result.unwrap_err();
        assert_eq!(err.code(), 1);
        assert!(err.to_string().contains("retry"), "{err}");
        assert!(err.to_string().contains("multiverse sweep --tick"), "{err}");
        assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
        assert!(!runner
            .calls
            .iter()
            .any(|c| c.get(1).is_some_and(|w| w == "bootout")));
        assert!(out.is_empty(), "{out}");
        assert!(f.host.plist_path().exists());
    }

    #[test]
    fn refresh_with_no_timer_installed_exits_0_and_issues_nothing() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let f = fixture(platform);
            let mut runner = FakeRunner::default();
            let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
            result.unwrap();
            assert!(out.contains("not installed"), "{out}");
            assert!(out.contains("nothing to refresh"), "{out}");
            assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
            assert!(
                !runner.calls.iter().any(|c| c[0] == "pgrep"),
                "{platform:?}: {:?}",
                runner.calls
            );
            assert!(files_under(&f.host.home).is_empty(), "{platform:?}");
        }
    }

    #[test]
    fn linux_refresh_issues_daemon_reload_plus_start() {
        let f = fixture(Platform::Linux);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--status-interval-seconds", "60"],
        )
        .0
        .unwrap();
        let mut dry = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut dry, &["refresh", "--dry-run"]);
        result.unwrap();
        assert!(dry.mutating_calls().is_empty(), "{:?}", dry.calls);
        assert!(
            out.contains("would run: systemctl --user daemon-reload"),
            "{out}"
        );
        for unit in [
            "multiverse-sweep-tick.timer",
            "multiverse-status-write.timer",
        ] {
            assert!(
                out.contains(&format!("would run: systemctl --user start {unit}")),
                "{unit}: {out}"
            );
        }
        assert!(!out.contains("would write"), "{out}");

        let mut runner = FakeRunner::default();
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        result.unwrap();
        assert!(runner.ran(&["systemctl", "--user", "daemon-reload"]));
        assert!(runner.ran(&[
            "systemctl",
            "--user",
            "start",
            "multiverse-sweep-tick.timer"
        ]));
        assert!(runner.ran(&[
            "systemctl",
            "--user",
            "start",
            "multiverse-status-write.timer"
        ]));
        assert!(
            out.contains("timer: refreshed multiverse-sweep-tick.timer"),
            "{out}"
        );
        assert!(
            out.contains("timer: refreshed multiverse-status-write.timer"),
            "{out}"
        );
    }

    #[test]
    fn linux_refresh_without_systemd_is_a_noop_when_units_exist() {
        let f = fixture(Platform::Linux);
        exec(&f.host, &mut FakeRunner::default(), &["install"])
            .0
            .unwrap();
        let mut runner = FakeRunner::default().without_systemd();
        let (result, out) = exec(&f.host, &mut runner, &["refresh"]);
        result.unwrap();
        assert!(runner.mutating_calls().is_empty(), "{:?}", runner.calls);
        assert!(out.contains("needs no refresh"), "{out}");
        assert!(f.host.timer_path().exists());
    }

    #[test]
    fn macos_status_flags_a_stale_lwcr_and_is_byte_identical_without_it() {
        let f = fixture(Platform::MacOs);
        exec(
            &f.host,
            &mut FakeRunner::default(),
            &["install", "--interval-minutes", "45"],
        )
        .0
        .unwrap();
        fs::write(f.host.log_path(), "tick\n").unwrap();

        let mut clean = FakeRunner::default();
        let (result, without) = exec(&f.host, &mut clean, &["status"]);
        result.unwrap();
        assert!(!without.contains("needs refresh"), "{without}");

        let hint = "timer: needs refresh after an upgrade (launchd LWCR stale); run multiverse timer refresh\n";
        let loaded = "loaded: yes (gui/501/multiverse.sweep-tick)\n";
        for stdout in [
            "properties = inferred program | needs LWCR update | managed LWCR | has LWCR\n",
            "last exit reason = OS_REASON_CODESIGNING\n",
        ] {
            let mut stale = FakeRunner::default().answer(
                &["launchctl", "print", "gui/501/multiverse.sweep-tick"],
                launchctl_print_stdout(stdout),
            );
            let (result, with) = exec(&f.host, &mut stale, &["status"]);
            result.unwrap();
            assert!(with.contains(hint), "{stdout}: {with}");
            let expected = without.replacen(loaded, &format!("{loaded}{hint}"), 1);
            assert_eq!(with, expected, "{stdout}");
        }
    }

    #[test]
    fn the_status_interval_is_validated_by_clap() {
        for bad in ["0", "9", "3601", "soon"] {
            let err = crate::args::command()
                .try_get_matches_from([
                    "multiverse",
                    "timer",
                    "install",
                    "--status-interval-seconds",
                    bad,
                ])
                .unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad}");
        }
    }

    #[test]
    fn the_interval_is_validated_by_clap() {
        for bad in ["0", "1441", "-5", "soon"] {
            let err = crate::args::command()
                .try_get_matches_from(["multiverse", "timer", "install", "--interval-minutes", bad])
                .unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad}");
        }
    }
}
