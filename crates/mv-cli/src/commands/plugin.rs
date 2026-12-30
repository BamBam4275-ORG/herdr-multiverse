//! `multiverse plugin`: hidden commands for the Herdr plugin manifest, each
//! the equal of one script under `scripts/`. The rules are in
//! [`mv_engine::plugin`]; this module parses, starts and prints.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use clap::ArgMatches;
use mv_engine::mv_herdr::argv::pane_list;
use mv_engine::mv_herdr::envelope::EXIT_OK;
use mv_engine::mv_herdr::run::{hand_over, run_with_caller_environment};
use mv_engine::plugin::{
    self, Event, EventStep, Launch, ManagedAction, Pane, PaneStep, PreviewStep, Refusal, StepResult,
};
use mv_state::event_debounce;

use crate::exit::{self, Failure};

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let (name, args) = args.subcommand().expect("required plugin verb");
    match name {
        "action" => action(action_words(args)),
        "inspect-task" => {
            refuse_config(name, args)?;
            inspect_task()
        }
        "reclaim-preview" => {
            refuse_config(name, args)?;
            reclaim_preview()
        }
        "event" => {
            refuse_config(name, args)?;
            event()
        }
        "open" => {
            refuse_config(name, args)?;
            open(pane_named(args))
        }
        "pane" => {
            refuse_config(name, args)?;
            pane(pane_named(args))
        }
        _ => unreachable!("clap validates plugin verbs"),
    }
}

/// The words of the inner command line. The parser takes a `--config` before
/// the first word for itself; it goes back in front, where the script passes
/// it on.
fn action_words(args: &ArgMatches) -> Vec<OsString> {
    let mut words = Vec::new();
    if let Some(config) = args.get_one::<String>("config") {
        words.extend([OsString::from("--config"), OsString::from(config)]);
    }
    words.extend(
        args.get_many::<OsString>("words")
            .into_iter()
            .flatten()
            .cloned(),
    );
    words
}

fn pane_named(args: &ArgMatches) -> Pane {
    let name = args.get_one::<String>("pane").expect("required pane");
    Pane::ALL
        .into_iter()
        .find(|pane| pane.entrypoint() == name)
        .expect("clap validates the pane")
}

/// Every verb but `action` works on Herdr's own fleet. Ignoring the global
/// `--config` would answer for another fleet than the one it names.
fn refuse_config(name: &str, args: &ArgMatches) -> Result<(), Failure> {
    if args.get_one::<String>("config").is_none() {
        return Ok(());
    }
    Err(Failure::Config(format!(
        "plugin {name} works on the configuration in {} and takes no --config",
        plugin::CONFIG_DIR_ENV
    )))
}

fn refused(refusal: Refusal) -> Failure {
    eprintln!("{refusal}");
    Failure::Reported(exit::NEEDS_CONFIG)
}

fn warn_about_version(root: &Path) {
    let checked = std::env::var_os(plugin::VERSION_CHECKED_ENV);
    let program_version = env!("CARGO_PKG_VERSION");
    if let Some(warning) = plugin::version_warning(root, program_version, checked.as_deref()) {
        eprintln!("{warning}");
    }
}

/// Runs `words` in this process under the managed environment, as a complete
/// command line: the Nexus guard and the `--yes` check see it as such.
fn action(words: Vec<OsString>) -> Result<(), Failure> {
    let managed = Launch::from_process()
        .action(words.first().map(OsString::as_os_str))
        .map_err(refused)?;
    warn_about_version(&managed.root);
    for (name, value) in &managed.vars {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    let argv = std::iter::once(managed.binary.into_os_string())
        .chain(words)
        .collect();
    match crate::run_and_print(argv) {
        exit::OK => Ok(()),
        code => Err(Failure::Reported(code)),
    }
}

fn inspect_task() -> Result<(), Failure> {
    let context = std::env::var_os(plugin::CONTEXT_ENV).unwrap_or_default();
    let selector = plugin::context_selector(&context.to_string_lossy()).map_err(refused)?;
    action(vec![
        "tasks".into(),
        "--read-only".into(),
        "--for-pane".into(),
        selector.into(),
    ])
}

fn reclaim_preview() -> Result<(), Failure> {
    let code = plugin::reclaim_preview(&mut io::stdout(), &mut io::stderr(), preview_step)
        .map_err(|error| Failure::Operation(format!("reclaim-preview: {error}")))?;
    match code {
        exit::OK => Ok(()),
        code => Err(Failure::Reported(code)),
    }
}

/// This program again for `words`, so that a crash ends that step alone. The
/// managed environment is on the child only.
fn child(managed: &ManagedAction, words: &[&str]) -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(words).stderr(Stdio::inherit());
    for (name, value) in &managed.vars {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    Ok(command)
}

fn preview_step(step: PreviewStep<'_>) -> io::Result<StepResult> {
    let words = step.words();
    let managed = match Launch::from_process().action(words.first().map(OsStr::new)) {
        Ok(managed) => managed,
        Err(refusal) => {
            return Ok(StepResult {
                code: refused(refusal).code(),
                stdout: String::new(),
            })
        }
    };
    let mut command = child(&managed, &words)?;
    match step {
        PreviewStep::ListProjects => {
            warn_about_version(&managed.root);
            command.stdin(Stdio::inherit()).stdout(Stdio::piped());
        }
        // The script's loop gives these its project list as stdin, never a
        // terminal.
        PreviewStep::Project(_) => {
            command
                .env(plugin::VERSION_CHECKED_ENV, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit());
        }
    }
    let output = command.output()?;
    Ok(StepResult {
        code: shell_code(output.status),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    })
}

/// Wakes reconcile early for the project of the event's pane. Runs at every
/// status change of every pane, so it ends without a word as soon as there is
/// nothing to record; a wake that is lost only waits for the next sweep.
fn event() -> Result<(), Failure> {
    let launch = Launch::from_process();
    let Some(state_dir) = launch.event_state_dir().map_err(refused)? else {
        return Ok(());
    };
    let Some(selector) = Event::from_process().selector() else {
        return Ok(());
    };
    let step = EventStep::Inspect(&selector);
    let managed = launch.event_step(step).map_err(refused)?;
    // Most panes belong to no task, which this step reports as an error.
    let report = child(&managed, &step.words()).and_then(|mut command| {
        command
            .stdin(Stdio::inherit())
            .stderr(Stdio::null())
            .output()
    });
    let Some(report) = report.ok().filter(|report| report.status.success()) else {
        return Ok(());
    };
    let Some(found) = plugin::unrecorded_task(&String::from_utf8_lossy(&report.stdout)) else {
        return Ok(());
    };
    let task = if found.task.is_empty() {
        &selector
    } else {
        &found.task
    };
    let window = plugin::debounce_seconds(std::env::var_os(plugin::DEBOUNCE_ENV).as_deref());
    let claimed = event_debounce::claim(&state_dir, task, window)
        .map_err(|error| Failure::Operation(format!("reconcile-event: {error}")))?;
    if !claimed {
        return Ok(());
    }
    match plugin::refresh(&found.project, |step| event_step(&launch, step)) {
        exit::OK => Ok(()),
        code => Err(Failure::Reported(code)),
    }
}

/// Runs a step that writes, with its output on the caller's own.
fn event_step(launch: &Launch, step: EventStep<'_>) -> u8 {
    let managed = match launch.event_step(step) {
        Ok(managed) => managed,
        Err(refusal) => return refused(refusal).code(),
    };
    match child(&managed, &step.words()).and_then(|mut command| command.status()) {
        Ok(status) => shell_code(status),
        Err(error) => {
            eprintln!("reconcile-event: {error}");
            exit::ERROR
        }
    }
}

/// Focuses the open pane, or opens one. Needs neither a configuration nor a
/// project. Herdr answers for itself: its output and exit code are this
/// command's.
fn open(pane: Pane) -> Result<(), Failure> {
    let failed = |error: String| Failure::Operation(format!("{}: {error}", pane.opener()));
    let root = Launch::from_process().checkout().map_err(refused)?;
    // The script's `cd`, for the same relative HERDR_BIN_PATH and the same
    // directory in Herdr.
    std::env::set_current_dir(&root).map_err(|error| failed(error.to_string()))?;
    std::env::set_var("PWD", &root);
    plugin::check_opener_herdr(pane).map_err(refused)?;
    warn_about_version(&root);

    let listing = match run_with_caller_environment(&pane_list(None), None) {
        Ok(reply) => {
            eprint!("{}", reply.stderr);
            (reply.returncode == EXIT_OK).then_some(reply.stdout)
        }
        Err(error) => {
            eprintln!("{error}");
            None
        }
    };
    let listing = listing.ok_or_else(|| failed("herdr pane list failed".to_owned()))?;
    let workspace = std::env::var_os("HERDR_WORKSPACE_ID");
    let opening = plugin::opening(pane, &listing, workspace.as_deref());
    let mut out = io::stdout();
    // Before Herdr writes to the same stdout.
    writeln!(out, "{}", opening.note)
        .and_then(|()| out.flush())
        .map_err(|error| failed(error.to_string()))?;
    let status = hand_over(&opening.command).map_err(|error| failed(error.to_string()))?;
    match shell_code(status) {
        exit::OK => Ok(()),
        code => Err(Failure::Reported(code)),
    }
}

/// Prints the pane's report, then leaves a shell in it, whatever became of
/// the report.
fn pane(pane: Pane) -> Result<(), Failure> {
    // The report alone would close with the pane before anyone could read it.
    if cfg!(windows) {
        return Err(leave_shell());
    }
    let stdin = io::stdin();
    let mut typed = stdin.is_terminal().then(|| stdin.lock());
    plugin::show_pane(
        pane,
        typed.as_mut().map(|typed| typed as &mut dyn BufRead),
        &mut io::stdout(),
        &mut io::stderr(),
        pane_step,
    );
    Err(leave_shell())
}

fn pane_step(step: PaneStep<'_>) -> Vec<u8> {
    let words = step.words();
    let managed = match Launch::from_process().action(words.first().map(OsStr::new)) {
        Ok(managed) => managed,
        Err(refusal) => {
            eprintln!("{refusal}");
            return Vec::new();
        }
    };
    let stdout = if step.is_captured() {
        Stdio::piped()
    } else {
        Stdio::inherit()
    };
    let output = child(&managed, &words).and_then(|mut command| {
        // `plugin open` has already warned about a version mismatch.
        command
            .env(plugin::VERSION_CHECKED_ENV, "1")
            .stdin(Stdio::inherit())
            .stdout(stdout)
            .output()
    });
    match output {
        Ok(output) => output.stdout,
        Err(error) => {
            eprintln!("plugin pane: {error}");
            Vec::new()
        }
    }
}

/// Becomes the pane's shell, with the environment this process was given;
/// returns only if that fails, with the code a shell gives a failed `exec`.
// Unix only: `exec` gives the shell this process's place, so that nothing
// stands between it and the terminal, its signals and its exit code. It also
// sets SIGPIPE back to its default, which the Rust runtime ignores.
#[cfg(unix)]
fn leave_shell() -> Failure {
    use std::os::unix::process::CommandExt;

    let shell = plugin::pane_shell(std::env::var_os("SHELL").as_deref(), |path| {
        rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    });
    let mut command = Command::new(&shell);
    command.arg("-i");
    // The scripts are shells, which export it.
    if let Some(cwd) = Launch::from_process().shell_cwd() {
        command.env("PWD", cwd);
    }
    let _ = io::stdout().flush();
    let error = command.exec();
    eprintln!("plugin pane: {}: {error}", shell.display());
    Failure::Reported(if error.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}

/// Card 20261229-b-ca0f0b: Windows has no `exec`, so this program has to wait
/// for the shell, and without a Ctrl+C handler in `mv-win` the first Ctrl+C
/// there would end it. The choice of the shell belongs to that card too.
#[cfg(windows)]
fn leave_shell() -> Failure {
    Failure::Operation(
        "plugin pane: leaving a shell in the pane is not supported on Windows yet".to_owned(),
    )
}

/// The exit code as a shell's `$?` has it.
fn shell_code(status: ExitStatus) -> u8 {
    // Unix only: a child killed by a signal has no exit code there, and `$?`
    // is 128 plus the signal. Elsewhere every child has a code.
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    status
        .code()
        .or(signal.map(|signal| 128 + signal))
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(exit::ERROR)
}
