//! `multiverse timer install|uninstall|status`: the opt-in host clock for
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
//!
//! Opt-in only: nothing installs this automatically, `--dry-run` prints the
//! files and commands and writes nothing, and `uninstall` removes exactly
//! the files `install` wrote (each carries [`MARKER`]; a same-named file
//! without it is refused, never deleted). Every `launchctl`/`systemctl`/`id`
//! call goes through [`Runner`], so tests never load a real agent.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

use clap::ArgMatches;

use super::accounts::SelfInvocation;
use super::doctor::{resolve_config_path, state_dir_from_config};
use crate::exit::Failure;

/// The launchd label: the plugin id (`herdr-plugin.toml`'s `id`), then the
/// job.
pub(crate) const LAUNCHD_LABEL: &str = "multiverse.sweep-tick";

/// The systemd unit stem for both the `.service` and the `.timer`.
pub(crate) const SYSTEMD_UNIT: &str = "multiverse-sweep-tick";

/// The log file, directly under the fleet state directory (launchd and
/// systemd both create the file, neither creates a missing directory).
pub(crate) const LOG_NAME: &str = "sweep-tick.log";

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

/// Which host scheduler to drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    MacOs,
    Linux,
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
}

impl Host {
    fn from_process(config: &Path) -> Result<Self, Failure> {
        let platform = if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            return Err(Failure::Operation(
                "timer: only macOS (launchd) and Linux (systemd --user or cron) are supported"
                    .into(),
            ));
        };
        let home = mv_config::load::resolve_home_dir()
            .ok_or_else(|| Failure::Operation("timer: cannot resolve the home directory".into()))?;
        let program = job_program(SelfInvocation::from_process())?;
        let config = fs::canonicalize(config)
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
        let herdr = herdr_bin
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| find_on_path("herdr", std::env::var_os("PATH")));
        let path = minimal_path(platform, Path::new(&program[0]), herdr.as_deref());
        Ok(Self {
            platform,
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
        self.state_dir.join(LOG_NAME)
    }

    fn plist_path(&self) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"))
    }

    fn unit_dir(&self) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config"))
            .join("systemd")
            .join("user")
    }

    fn service_path(&self) -> PathBuf {
        self.unit_dir().join(format!("{SYSTEMD_UNIT}.service"))
    }

    fn timer_path(&self) -> PathBuf {
        self.unit_dir().join(format!("{SYSTEMD_UNIT}.timer"))
    }

    /// The job's environment, in a fixed order.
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

    /// The program and `sweep --tick`, as argv.
    fn job_argv(&self) -> Vec<String> {
        let mut words = self.program.clone();
        words.extend(["sweep".to_owned(), "--tick".to_owned()]);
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
    let system = match platform {
        Platform::MacOs => MACOS_SYSTEM_PATH,
        Platform::Linux => LINUX_SYSTEM_PATH,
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
        let output = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .output()?;
        Ok(RunOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn shown(argv: &[String]) -> String {
    argv.iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// POSIX single-quoting, only when the word needs it.
fn shell_quote(word: &str) -> String {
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

/// The LaunchAgent plist `install` writes on macOS.
pub(crate) fn render_plist(host: &Host, interval_minutes: u32) -> String {
    let mut text = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
    );
    text.push_str(&format!("<!-- {} -->\n", xml_escape(MARKER)));
    text.push_str("<plist version=\"1.0\">\n<dict>\n");
    text.push_str(&format!(
        "\t<key>Label</key>\n\t<string>{LAUNCHD_LABEL}</string>\n"
    ));
    text.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for word in host.job_argv() {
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
        "\t<key>StartInterval</key>\n\t<integer>{}</integer>\n",
        u64::from(interval_minutes) * 60
    ));
    text.push_str("\t<key>RunAtLoad</key>\n\t<false/>\n");
    let log = xml_escape(&host.log_path().display().to_string());
    text.push_str(&format!(
        "\t<key>StandardOutPath</key>\n\t<string>{log}</string>\n\
         \t<key>StandardErrorPath</key>\n\t<string>{log}</string>\n"
    ));
    text.push_str("</dict>\n</plist>\n");
    text
}

/// The oneshot service `install` writes on Linux.
pub(crate) fn render_service(host: &Host) -> String {
    let mut text = format!(
        "# {MARKER}\n[Unit]\nDescription=Multiverse sweep --tick (quota park clock)\n\n\
         [Service]\nType=oneshot\n"
    );
    for (key, value) in host.job_env() {
        text.push_str(&format!(
            "Environment={}\n",
            systemd_quote(&format!("{key}={value}"))
        ));
    }
    let exec: Vec<String> = host.program.iter().map(|w| systemd_quote(w)).collect();
    text.push_str(&format!("ExecStart={} sweep --tick\n", exec.join(" ")));
    let log = host.log_path().display().to_string().replace('%', "%%");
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

/// The crontab line printed when `systemd --user` is unavailable. Cron can
/// only express an interval that divides an hour, or whole hours that
/// divide a day.
pub(crate) fn crontab_line(host: &Host, interval_minutes: u32) -> Result<String, Failure> {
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
        " sweep --tick >> {} 2>&1",
        cron(&host.log_path().display().to_string())
    ));
    Ok(line)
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
            if !dry_run {
                refuse_read_only(host, "install")?;
            }
            match host.platform {
                Platform::MacOs => install_launchd(host, runner, out, interval, dry_run),
                Platform::Linux => install_systemd(host, runner, out, interval, dry_run),
            }
        }
        "uninstall" => {
            if !dry_run {
                refuse_read_only(host, "uninstall")?;
            }
            match host.platform {
                Platform::MacOs => uninstall_launchd(host, runner, out, dry_run),
                Platform::Linux => uninstall_systemd(host, runner, out, dry_run),
            }
        }
        "status" => {
            let state = match host.platform {
                Platform::MacOs => status_launchd(host, runner, out)?,
                Platform::Linux => status_systemd(host, runner, out),
            };
            let last = last_run_time(host);
            out.push_str(&format!("last run: {}\n", last_run(host, last)));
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

fn install_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    interval: u32,
    dry_run: bool,
) -> Result<(), Failure> {
    let path = host.plist_path();
    refuse_foreign(std::slice::from_ref(&path))?;
    let domain = launchd_domain(runner)?;
    let replacing = path.exists();
    let bootout = argv(&["launchctl", "bootout", &format!("{domain}/{LAUNCHD_LABEL}")]);
    let bootstrap = vec![
        "launchctl".to_owned(),
        "bootstrap".to_owned(),
        domain,
        path.display().to_string(),
    ];
    let files = [(path.clone(), render_plist(host, interval))];
    if dry_run {
        let mut commands = Vec::new();
        if replacing {
            commands.push(bootout);
        }
        commands.push(bootstrap);
        print_plan(out, &files, &commands);
        return Ok(());
    }
    if replacing {
        // An already-loaded agent must be booted out before it can be
        // bootstrapped again; a not-loaded one just fails here, harmlessly.
        let _ = runner.run(&bootout);
    }
    write_file(&path, &files[0].1)?;
    if let Err(error) = must_run(runner, &bootstrap) {
        // A plist left in LaunchAgents would load at the next login.
        remove_file(&path)?;
        return Err(error);
    }
    out.push_str(&format!(
        "timer: installed {LAUNCHD_LABEL} at {}\n\
         runs {} sweep --tick every {interval}m; log {}\n",
        path.display(),
        shown(&host.program),
        host.log_path().display()
    ));
    Ok(())
}

fn install_systemd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    interval: u32,
    dry_run: bool,
) -> Result<(), Failure> {
    if !systemd_user_available(runner) {
        let line = crontab_line(host, interval)?;
        out.push_str(&format!(
            "timer: systemd --user is not available; nothing was written.\n\
             Add this line with `crontab -e` to run sweep --tick every {interval}m:\n{line}\n"
        ));
        return Ok(());
    }
    let service = host.service_path();
    let timer = host.timer_path();
    refuse_foreign(&[service.clone(), timer.clone()])?;
    let timer_unit = format!("{SYSTEMD_UNIT}.timer");
    let commands = [
        argv(&["systemctl", "--user", "daemon-reload"]),
        argv(&["systemctl", "--user", "enable", &timer_unit]),
        // Starts a new timer, and picks up a changed interval on a reinstall.
        argv(&["systemctl", "--user", "restart", &timer_unit]),
    ];
    let files = [
        (service.clone(), render_service(host)),
        (timer.clone(), render_timer(interval)),
    ];
    if dry_run {
        print_plan(out, &files, &commands);
        return Ok(());
    }
    for (path, contents) in &files {
        write_file(path, contents)?;
    }
    for command in &commands {
        if let Err(error) = must_run(runner, command) {
            let _ = runner.run(&argv(&[
                "systemctl",
                "--user",
                "disable",
                "--now",
                &timer_unit,
            ]));
            remove_file(&service)?;
            remove_file(&timer)?;
            let _ = runner.run(&argv(&["systemctl", "--user", "daemon-reload"]));
            return Err(error);
        }
    }
    out.push_str(&format!(
        "timer: installed {timer_unit} and {SYSTEMD_UNIT}.service in {}\n\
         runs {} sweep --tick every {interval}m; log {}\n",
        host.unit_dir().display(),
        shown(&host.program),
        host.log_path().display()
    ));
    Ok(())
}

fn uninstall_launchd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let path = host.plist_path();
    if !path.exists() {
        out.push_str(&format!(
            "timer: not installed ({} absent); nothing to remove\n",
            path.display()
        ));
        return Ok(());
    }
    refuse_foreign(std::slice::from_ref(&path))?;
    let domain = launchd_domain(runner)?;
    let bootout = argv(&["launchctl", "bootout", &format!("{domain}/{LAUNCHD_LABEL}")]);
    if dry_run {
        print_plan(out, &[], std::slice::from_ref(&bootout));
        out.push_str(&format!("would remove {}\n", path.display()));
        return Ok(());
    }
    // Not loaded (already booted out, or a failed login load) is fine:
    // the file is what keeps it coming back.
    let _ = runner.run(&bootout);
    remove_file(&path)?;
    out.push_str(&format!(
        "timer: removed {LAUNCHD_LABEL} ({}); kept {}\n",
        path.display(),
        host.log_path().display()
    ));
    Ok(())
}

fn uninstall_systemd(
    host: &Host,
    runner: &mut impl Runner,
    out: &mut String,
    dry_run: bool,
) -> Result<(), Failure> {
    let present: Vec<PathBuf> = [host.service_path(), host.timer_path()]
        .into_iter()
        .filter(|p| p.exists())
        .collect();
    if present.is_empty() {
        out.push_str(&format!(
            "timer: not installed (no {SYSTEMD_UNIT} units in {}); nothing to remove\n",
            host.unit_dir().display()
        ));
        if !systemd_user_available(runner) {
            out.push_str(
                "systemd --user is not available: remove the `sweep --tick` line yourself \
                 with `crontab -e` if you added one\n",
            );
        }
        return Ok(());
    }
    refuse_foreign(&present)?;
    let timer_unit = format!("{SYSTEMD_UNIT}.timer");
    let disable = argv(&["systemctl", "--user", "disable", "--now", &timer_unit]);
    let reload = argv(&["systemctl", "--user", "daemon-reload"]);
    if dry_run {
        out.push_str("timer: dry run; nothing removed, nothing unloaded\n");
        out.push_str(&format!("would run: {}\n", shown(&disable)));
        for path in &present {
            out.push_str(&format!("would remove {}\n", path.display()));
        }
        out.push_str(&format!("would run: {}\n", shown(&reload)));
        return Ok(());
    }
    let _ = runner.run(&disable);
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

/// `StartInterval` back out of an installed plist, in minutes.
fn plist_interval_minutes(text: &str) -> Option<u64> {
    let after = text.split_once("<key>StartInterval</key>")?.1;
    let value = after.split_once("<integer>")?.1.split_once("</integer>")?.0;
    value.trim().parse::<u64>().ok().map(|seconds| seconds / 60)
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
    let target = format!("{}/{LAUNCHD_LABEL}", launchd_domain(runner)?);
    let loaded = runner
        .run(&argv(&["launchctl", "print", &target]))
        .is_ok_and(|o| o.success);
    out.push_str(&format!(
        "loaded: {} ({target})\n",
        if loaded { "yes" } else { "no" }
    ));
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

#[cfg(test)]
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
            self.answer(
                prefix,
                Ok(RunOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "boom".into(),
                }),
            )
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
                    stdout: "501\n".into(),
                    stderr: String::new(),
                });
            }
            Ok(RunOutput {
                success: true,
                ..RunOutput::default()
            })
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        host: Host,
    }

    fn fixture(platform: Platform) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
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
        let mut runner = FakeRunner::default().failing(&["launchctl", "bootstrap"]);
        let err = exec(&f.host, &mut runner, &["install"]).0.unwrap_err();
        assert_eq!(err.code(), 1);
        assert!(err.to_string().contains("boom"), "{err}");
        assert!(!f.host.plist_path().exists());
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
        let plist = render_plist(&f.host, 60);
        assert!(plist.contains("<string>/a&amp;b/&lt;bin&gt;/multi'verse%</string>"));
        let service = render_service(&f.host);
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
        let dir = tempfile::tempdir().unwrap();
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
        let plist = render_plist(&f.host, 60);
        assert!(
            plist.contains(&format!("<string>{link}</string>")),
            "{plist}"
        );
        assert!(!plist.contains(&target), "{plist}");
        let service = render_service(&f.host);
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
        let service = render_service(&f.host);
        assert!(
            service.contains("ExecStart=\"/plug in/bin/multi'verse\" sweep --tick"),
            "{service}"
        );
        let plist = render_plist(&f.host, 60);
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
        let dir = tempfile::tempdir().unwrap();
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
