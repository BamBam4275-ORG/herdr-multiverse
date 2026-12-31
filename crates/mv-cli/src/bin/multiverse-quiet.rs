//! `multiverse-quiet.exe <job>`: runs one job of the host timer on Windows
//! without a window.
//!
//! Windows opens a window for every console program that Task Scheduler starts,
//! so for `multiverse.exe` too. This program belongs to the Windows subsystem and
//! gets none. It starts the `multiverse.exe` in its own folder as
//! `timer run-job <job>` with a console that has no window, waits for it, and
//! ends with its exit code.
//!
//! It takes the name of a job and nothing else. It never looks into `PATH`, and it
//! refuses if `multiverse.exe` beside it is not a regular file. It ends with 2 for
//! wrong words and with 1 if it could not start the job.
//!
//! Only the Windows package has it: it is built with the feature `quiet-timer`.
//! It compiles on every system, so that the checks of the workspace see it.
//!
//! Microsoft: [/SUBSYSTEM](https://learn.microsoft.com/en-us/cpp/build/reference/subsystem-specify-subsystem),
//! [Process Creation Flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags).

// The tests need a console for their report.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};

#[path = "../commands/timer/names.rs"]
mod names;

const JOBS: [&str; 2] = [names::SWEEP_TICK, names::STATUS_WRITE];

/// The job that `words`, everything after the program's own name, ask for.
fn job(mut words: impl Iterator<Item = OsString>) -> Option<&'static str> {
    let word = words.next()?;
    if words.next().is_some() {
        return None;
    }
    JOBS.into_iter().find(|job| word.to_str() == Some(*job))
}

/// The `multiverse.exe` in the folder of `own`, the path of this program.
fn program_beside(own: &Path) -> Result<PathBuf, String> {
    let program = own.with_file_name(names::PROGRAM);
    match program.symlink_metadata() {
        Ok(found) if found.is_file() => Ok(program),
        Ok(_) => Err(format!("{} is not a regular file", program.display())),
        Err(error) => Err(format!("{}: {error}", program.display())),
    }
}

/// `program timer run-job <job>` without streams, which this program does not
/// have either. `program` is a full path, so nothing is searched.
fn command(program: &Path, job: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(["timer", names::RUN_JOB, job])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// The exit code of the job, or why it was not started.
fn run(own: &Path, job: &str) -> Result<i32, String> {
    let program = program_beside(own)?;
    let status = command(&program, job)
        .status()
        .map_err(|error| format!("cannot start {}: {error}", program.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn main() {
    let result = match job(std::env::args_os().skip(1)) {
        None => Err((2, format!("give one job: {}", JOBS.join(" or ")))),
        Some(job) => std::env::current_exe()
            .map_err(|error| error.to_string())
            .and_then(|own| run(&own, job))
            .map_err(|message| (1, message)),
    };
    let code = result.unwrap_or_else(|(code, message)| {
        // Under Task Scheduler there is nobody to read it.
        let _ = writeln!(io::stderr(), "multiverse-quiet: {message}");
        code
    });
    process::exit(code);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const STAND_IN: &str = "MULTIVERSE_TEST_QUIET_STAND_IN";

    /// A folder with a copy of this test program as `multiverse.exe`, and the path
    /// that the helper would have in it.
    fn folder() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("multiverse-quiet.exe");
        fs::copy(
            std::env::current_exe().unwrap(),
            dir.path().join(names::PROGRAM),
        )
        .unwrap();
        (dir, own)
    }

    /// Fails if a word that is no job gets through, or a second word.
    #[test]
    fn only_the_name_of_one_job_is_taken() {
        let ask = |words: &[&str]| job(words.iter().map(OsString::from));
        assert_eq!(ask(&["sweep-tick"]), Some("sweep-tick"));
        assert_eq!(ask(&["status-write"]), Some("status-write"));
        for words in [
            &[][..],
            &[""],
            &["SWEEP-TICK"],
            &["sweep-tick "],
            &["run-job"],
            &["cmd.exe"],
            &["--help"],
            &["sweep-tick", "status-write"],
            &["sweep-tick", ""],
        ] {
            assert_eq!(ask(words), None, "{words:?}");
        }
    }

    /// Fails if something other than a regular `multiverse.exe` in the same folder
    /// would be started.
    #[test]
    fn a_missing_program_or_a_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("multiverse-quiet.exe");
        let program = dir.path().join(names::PROGRAM);
        run(&own, "sweep-tick").unwrap_err();
        fs::create_dir(&program).unwrap();
        let error = run(&own, "sweep-tick").unwrap_err();
        assert!(error.ends_with("is not a regular file"), "{error}");
        fs::remove_dir(&program).unwrap();
        fs::write(&program, "").unwrap();
        assert_eq!(program_beside(&own), Ok(program));
    }

    /// Fails if a link is followed.
    #[cfg(unix)]
    #[test]
    fn a_link_is_refused() {
        let (dir, own) = folder();
        let program = dir.path().join(names::PROGRAM);
        let real = dir.path().join("real.exe");
        fs::rename(&program, &real).unwrap();
        std::os::unix::fs::symlink(&real, &program).unwrap();
        let error = program_beside(&own).unwrap_err();
        assert!(error.ends_with("is not a regular file"), "{error}");
    }

    /// Fails if the program gets other words, or if its exit code is lost.
    ///
    /// The copy of this test program takes those words for names of tests and runs
    /// `stands_in_for_the_timer_command`, the only one with `timer` in its name.
    #[test]
    fn the_program_gets_the_job_and_its_exit_code_comes_back() {
        let (_dir, own) = folder();
        let program = program_beside(&own).unwrap();
        let status = command(&program, "status-write")
            .env(STAND_IN, "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(37));
    }

    #[test]
    fn stands_in_for_the_timer_command() {
        if std::env::var_os(STAND_IN).is_none() {
            return;
        }
        let words: Vec<String> = std::env::args().skip(1).collect();
        assert_eq!(words, ["timer", "run-job", "status-write"]);
        process::exit(37);
    }
}
