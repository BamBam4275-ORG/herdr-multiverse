//! `lane-run` as a pane runs it: the constant line in a real shell, and what is
//! left when the program or `lane-run` itself ends. The vendor's program is this
//! test binary. No Herdr and no config is involved.

// Windows only, like the command.
#![cfg(windows)]

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use mv_core::test_support::private_tempdir;
use mv_engine::runner::{
    cmd_lane_line, powershell_lane_line, LaneLaunch, LaneProcess, LANE_FILE_ENV, LANE_PROGRAM_ENV,
    LANE_RUN,
};
use serde_json::{json, Value};

/// What [`program`] does, and the folder for its files.
const MODE: &str = "LANE_RUN_TEST_MODE";
const DIR: &str = "LANE_RUN_TEST_DIR";
/// Set in the pane, and taken away by the launch under another spelling.
const REMOVED: &str = "LANE_RUN_TEST_REMOVED";
/// How long a `hold` program lives if nothing stops it. Longer than `PATIENCE`,
/// so one that was not ended fails its test.
const HOLD: Duration = Duration::from_secs(300);
/// A first start of PowerShell can take a while.
const PATIENCE: Duration = Duration::from_secs(120);
const REPORT_CODE: i32 = 37;
/// Does not fit into the 8 bits that the exit boundary carries.
const ORPHAN_CODE: i32 = -1_073_741_819;

/// Text that at least one of the shells reads in its own way.
const HOSTILE: [&str; 16] = [
    "two words",
    "\"all quoted\"",
    "quote\"inside",
    "%PATH%",
    "$env:PATH",
    "$(exit 1)",
    "a & b",
    "'single'",
    "\u{2018}curly\u{2019} \u{201c}double\u{201d}",
    r"trailing\",
    r"space and trailing \",
    r#"backslashes\\"before a quote"#,
    "`tick` ; | > < ^",
    "--%",
    "h\u{e9}llo \u{4e16}\u{754c} \u{1f980}",
    "",
];
/// The same for a folder, without what a Windows file name cannot have.
const HOSTILE_FOLDER: &str =
    "a %PATH% & $env\u{2018}X 'b' \u{2019}c\u{201c} \u{e9} \u{4e16}\u{1f980}";

#[test]
#[ignore = "the vendor's program, started only by the other tests"]
fn program() {
    let Ok(mode) = env::var(MODE) else { return };
    let dir = PathBuf::from(env::var_os(DIR).unwrap());
    match mode.as_str() {
        "report" => {
            let text = |value: std::ffi::OsString| value.into_string().unwrap();
            let arguments: Vec<_> = env::args_os()
                .skip_while(|word| word != "--")
                .skip(1)
                .map(text)
                .collect();
            let variables: Vec<_> = (0..HOSTILE.len())
                .map(|index| env::var(variable(index)).ok())
                .collect();
            let still_there: Vec<_> = [LANE_FILE_ENV, LANE_PROGRAM_ENV, REMOVED]
                .into_iter()
                .filter(|name| env::var_os(name).is_some())
                .collect();
            let path = env::var_os("PATH").unwrap();
            let report = json!({
                "arguments": arguments,
                "folder": text(env::current_dir().unwrap().into()),
                "variables": variables,
                "first in PATH": env::split_paths(&path).next(),
                "still there": still_there,
                "record": dir.join("record.json").exists(),
            });
            fs::write(dir.join("report.json"), report.to_string()).unwrap();
            std::process::exit(REPORT_CODE);
        }
        "hold" => {
            fs::write(dir.join("held"), "").unwrap();
            println!("\n@ready");
            thread::sleep(HOLD);
        }
        // The other process has this one's output, and says that it is ready.
        "parent" => {
            other_program().wait().unwrap();
        }
        "orphan" => {
            let _left_over = other_program();
            wait_until("the left-over process", || dir.join("held").exists());
            std::process::exit(ORPHAN_CODE);
        }
        other => panic!("no such mode: {other}"),
    }
}

/// A `hold` program, started by this one the ordinary way.
fn other_program() -> Child {
    Command::new(env::current_exe().unwrap())
        .args(program_arguments())
        .env(MODE, "hold")
        .spawn()
        .unwrap()
}

fn program_arguments() -> Vec<String> {
    ["--exact", "program", "--ignored", "--nocapture", "--"]
        .map(String::from)
        .to_vec()
}

fn variable(index: usize) -> String {
    format!("LANE_RUN_TEST_VALUE_{index}")
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}: not in time");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The end of `child`, which is killed if it does not come in time.
fn end_of(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the process did not end in time");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A launch of [`program`] in `mode`, with everything below `dir`.
fn launch(dir: &Path, mode: &str) -> LaneLaunch {
    let guard = dir.join("guard");
    fs::create_dir_all(&guard).unwrap();
    LaneLaunch {
        program: env::current_exe().unwrap(),
        args: program_arguments(),
        cwd: dir.to_owned(),
        set: vec![
            (MODE.into(), mode.into()),
            (DIR.into(), dir.to_str().unwrap().into()),
        ],
        remove: vec![REMOVED.to_lowercase()],
        guard,
        record: dir.join("record.json"),
    }
}

/// What the pane has in its environment. Nothing here reads a config or calls
/// Herdr; the last three make sure that it could reach neither.
fn in_pane(command: &mut Command, dir: &Path, file: &Path, program: &Path) {
    command
        .env(LANE_FILE_ENV, file)
        .env(LANE_PROGRAM_ENV, program)
        .env(REMOVED, "1")
        .env("HERDR_BIN_PATH", dir.join("no-herdr.exe"))
        .env("HERDR_PLUGIN_CONFIG_DIR", dir.join("no-config"))
        .env("HERDR_PLUGIN_STATE_DIR", dir.join("no-state"))
        .stdin(Stdio::null());
}

/// `lane-run` without a shell around it.
fn lane_run(dir: &Path, file: &Path) -> Command {
    let program = Path::new(env!("CARGO_BIN_EXE_multiverse"));
    let mut command = Command::new(program);
    command.arg(LANE_RUN);
    in_pane(&mut command, dir, file, program);
    command
}

/// Read the output on a thread, so that a test can give up on it. The channel
/// closes when the last process that has the pipe is gone.
fn lines(output: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            // An error is passed on as text, or it would look like the end.
            let line = line.unwrap_or_else(|error| format!("read error {error}"));
            if send.send(line).is_err() {
                break;
            }
        }
    });
    receive
}

fn wait_for_end_of_pipe(output: &mpsc::Receiver<String>) {
    loop {
        match output.recv_timeout(PATIENCE) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("a process still has the pipe"),
        }
    }
}

/// Each shell with the line that Herdr types into it.
fn shells() -> [(&'static str, Command); 3] {
    let powershell = |program: &'static str| {
        let mut command = Command::new(program);
        // The line has no quote, so it arrives as it is.
        command
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("{}; exit $LASTEXITCODE", powershell_lane_line()));
        (program, command)
    };
    let mut cmd = Command::new("cmd.exe");
    // With /S, cmd takes off the outer quotes and reads the rest as if typed.
    cmd.raw_arg(format!("/D /S /C \"{}\"", cmd_lane_line()));
    [
        powershell("powershell.exe"),
        powershell("pwsh.exe"),
        ("cmd.exe", cmd),
    ]
}

/// Fails if a shell changes, splits or drops anything of the launch, wherever it
/// stands: in an argument, a variable, the working folder, or the paths of our
/// program and the launch file. Fails too if the exit code is lost, if the guard
/// is not first in `PATH`, if a variable stays that should go, or if the program
/// starts before the record is there.
#[test]
fn hostile_text_arrives_unchanged_from_every_shell() {
    for (name, mut shell) in shells() {
        let temp = private_tempdir();
        let dir = temp.path().join(HOSTILE_FOLDER);
        fs::create_dir(&dir).unwrap();
        let program = dir.join("multiverse.exe");
        fs::copy(env!("CARGO_BIN_EXE_multiverse"), &program).unwrap();
        let mut launch = launch(&dir, "report");
        launch.args.extend(HOSTILE.map(String::from));
        for (index, text) in HOSTILE.iter().enumerate() {
            launch.set.push((variable(index), (*text).to_owned()));
        }
        let file = dir.join("launch.json");
        launch.write(&file).unwrap();

        in_pane(&mut shell, &dir, &file, &program);
        let output = temp.path().join("output");
        let log = File::create(&output).unwrap();
        let started = shell.stdout(log.try_clone().unwrap()).stderr(log).spawn();
        let mut child = match started {
            Err(error) if name == "pwsh.exe" && error.kind() == ErrorKind::NotFound => {
                println!("skipped: pwsh.exe is not installed");
                continue;
            }
            started => started.unwrap(),
        };
        let status = end_of(&mut child);
        let output = String::from_utf8_lossy(&fs::read(&output).unwrap()).into_owned();
        assert_eq!(status.code(), Some(REPORT_CODE), "{name}: {output}");

        let report = fs::read_to_string(dir.join("report.json")).unwrap();
        let report: Value = serde_json::from_str(&report).unwrap();
        let expected = json!({
            "arguments": HOSTILE,
            "folder": dir,
            "variables": HOSTILE,
            "first in PATH": dir.join("guard"),
            "still there": [],
            "record": true,
        });
        assert_eq!(report, expected, "{name}");
    }
}

/// Fails if anything of the job outlives a `lane-run` that could do nothing
/// about its end: the grandchild has the output pipe and would hold it. Fails
/// too if the record names another process or another time.
#[test]
fn ending_lane_run_hard_ends_a_grandchild() {
    let dir = private_tempdir();
    let file = dir.path().join("launch.json");
    let launch = launch(dir.path(), "parent");
    launch.write(&file).unwrap();
    let before = windows_time();
    let mut child = lane_run(dir.path(), &file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = lines(child.stdout.take().unwrap());
    while output.recv_timeout(PATIENCE).expect("no grandchild") != "@ready" {}

    let record = LaneProcess::read(&launch.record).unwrap();
    assert_eq!(record.pid, child.id());
    // The two clocks may differ by one tick of the coarser one.
    let second = 10_000_000;
    let span = before - second..=windows_time() + second;
    assert!(span.contains(&record.created), "{record:?} {span:?}");

    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for_end_of_pipe(&output);
}

/// Now, in units of 100 nanoseconds since 1601.
fn windows_time() -> u64 {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    (now.as_nanos() / 100) as u64 + 116_444_736_000_000_000
}

/// Fails if a process that the program left running outlives `lane-run`, or if
/// the program's exit code is cut or replaced.
#[test]
fn a_normal_end_ends_a_left_over_grandchild_and_keeps_the_exit_code() {
    let dir = private_tempdir();
    let file = dir.path().join("launch.json");
    launch(dir.path(), "orphan").write(&file).unwrap();
    let mut child = lane_run(dir.path(), &file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = lines(child.stdout.take().unwrap());
    let status = end_of(&mut child);
    assert_eq!(status.code(), Some(ORPHAN_CODE));
    assert!(dir.path().join("held").exists(), "there was no grandchild");
    wait_for_end_of_pipe(&output);
}

/// Fails if the program starts although the launch is refused or the record
/// cannot be written, or if a message repeats the value of a variable.
#[test]
fn nothing_is_started_after_a_refusal() {
    const SECRET: &str = "s3cret-value";
    let dir = private_tempdir();
    let mut launch = launch(dir.path(), "report");
    launch.set.push(("TOKEN".into(), SECRET.into()));
    let good = dir.path().join("good.json");
    launch.write(&good).unwrap();

    // An ordinary folder gives its files its own access list.
    let loose_dir = tempfile::tempdir().unwrap();
    let loose = loose_dir.path().join("loose.json");
    fs::write(&loose, fs::read(&good).unwrap()).unwrap();
    let no_record = dir.path().join("no-record.json");
    launch.record = dir.path().join("missing").join("record.json");
    launch.write(&no_record).unwrap();
    let no_guard = dir.path().join("no-guard.json");
    launch.guard = dir.path().join("missing");
    launch.write(&no_guard).unwrap();

    for (file, message) in [
        (&loose, "is not a private file"),
        (&no_record, "cannot write"),
        (&no_guard, "the guard folder"),
        (&dir.path().join("none.json"), "cannot read"),
    ] {
        let output = lane_run(dir.path(), file).output().unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{message}: {text}");
        assert!(text.contains(message), "{message}: {text}");
        assert!(!text.contains(SECRET), "{text}");
    }
    let output = lane_run(dir.path(), &good)
        .env_remove(LANE_FILE_ENV)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains(LANE_FILE_ENV), "{text}");
    let output = lane_run(dir.path(), &good).arg("word").output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(!dir.path().join("report.json").exists());

    // The same launch without a fault does start.
    let output = lane_run(dir.path(), &good).output().unwrap();
    assert_eq!(output.status.code(), Some(REPORT_CODE), "{output:?}");
    assert!(dir.path().join("report.json").exists());
}
