//! These run on every system, against a fake Task Scheduler. The last one is
//! for Windows and uses the real one, when it is asked to.

use std::collections::BTreeMap;

use clap::ArgMatches;

use super::super::{run_with, Platform, RunOutput};
use super::*;

const SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";
const ACCESS_DENIED: u32 = 0x8007_0005;

fn sweep_task() -> String {
    format!(r"\Multiverse\sweep-tick-{SID}")
}

fn status_task() -> String {
    format!(r"\Multiverse\status-write-{SID}")
}

/// Keeps tasks as `schtasks.exe` does, and never starts anything.
#[derive(Default)]
struct FakeScheduler {
    tasks: BTreeMap<String, String>,
    calls: Vec<Vec<String>>,
    /// Every query ends with this code.
    query_code: Option<u32>,
    /// The next calls with this verb and task name fail, that many times. A
    /// failed `/Create /F` also loses the old task, the worst it could do.
    failures: Vec<(&'static str, String, usize)>,
}

impl FakeScheduler {
    fn with(name: String, xml: &str) -> Self {
        Self {
            tasks: BTreeMap::from([(name, xml.to_owned())]),
            ..Self::default()
        }
    }

    fn fail(&mut self, verb: &'static str, name: String, times: usize) {
        self.failures.push((verb, name, times));
    }

    /// The calls that change something, without the program.
    fn changes(&self) -> Vec<String> {
        self.calls
            .iter()
            .filter(|call| call[0] == "schtasks.exe" && call[1] != "/Query")
            .map(|call| call[1..].join(" "))
            .collect()
    }
}

fn answer(code: u32, stdout: &str) -> io::Result<RunOutput> {
    Ok(RunOutput {
        success: code == 0,
        code: Some(code as i32),
        stdout: stdout.to_owned(),
        stderr: if code == 0 { "" } else { "FEHLER: nein" }.to_owned(),
    })
}

impl Runner for FakeScheduler {
    fn run(&mut self, argv: &[String]) -> io::Result<RunOutput> {
        self.calls.push(argv.to_vec());
        if argv[0] == "whoami.exe" {
            return answer(0, &format!("\"pc\\some one\",\"{SID}\"\r\n"));
        }
        assert_eq!(argv[0], "schtasks.exe");
        assert_eq!(argv[2], "/TN");
        let (verb, name) = (argv[1].as_str(), &argv[3]);
        for (failing, task, times) in &mut self.failures {
            if *failing == verb && task == name && *times > 0 {
                *times -= 1;
                if argv.last().unwrap() == "/F" && verb == "/Create" {
                    self.tasks.remove(name);
                }
                return answer(1, "");
            }
        }
        match verb {
            "/Query" => match (self.query_code, self.tasks.get(name)) {
                (Some(code), _) => answer(code, ""),
                (None, Some(xml)) => answer(0, xml),
                (None, None) => answer(NO_SUCH_TASK[0], ""),
            },
            "/Create" => {
                assert_eq!(argv[4], "/XML");
                let replace = argv.get(6).is_some_and(|word| word == "/F");
                if self.tasks.contains_key(name) && !replace {
                    return answer(1, "");
                }
                let xml = read_text(Path::new(&argv[5])).unwrap();
                self.tasks.insert(name.clone(), xml);
                answer(0, "")
            }
            "/Delete" => {
                assert_eq!(argv[4], "/F");
                let there = self.tasks.remove(name).is_some();
                answer(u32::from(!there), "")
            }
            "/Run" => answer(u32::from(!self.tasks.contains_key(name)), ""),
            other => panic!("unexpected {other}"),
        }
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: Host,
}

fn fixture() -> Fixture {
    let dir = mv_core::test_support::private_tempdir();
    let home = dir.path().join("home dir");
    let state = dir.path().join("state");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&state).unwrap();
    let program = dir.path().join("plugin & co").join("multiverse.exe");
    let host = Host {
        platform: Platform::Windows,
        home,
        xdg_config_home: None,
        program: vec![program.display().to_string()],
        config: dir.path().join("secret-config").join("config.toml"),
        state_dir: state,
        path: "only-these-folders".into(),
        herdr_bin: Some("the-herdr-program".into()),
        read_only: false,
        task_dir: dir.path().join("local").join("tasks"),
    };
    Fixture { dir, host }
}

/// Put a file with the name of the program beside the host's own one, and the
/// helper too. Returns the path of the helper.
fn with_quiet(f: &Fixture) -> PathBuf {
    let program = Path::new(&f.host.program[0]);
    let quiet = program.with_file_name(QUIET);
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(program, "").unwrap();
    fs::write(&quiet, "").unwrap();
    quiet
}

fn timer_args(words: &[&str]) -> ArgMatches {
    let matches = crate::args::command()
        .try_get_matches_from(["multiverse", "timer"].iter().chain(words))
        .unwrap();
    matches.subcommand_matches("timer").unwrap().clone()
}

fn exec(host: &Host, tasks: &mut FakeScheduler, words: &[&str]) -> (Result<(), Failure>, String) {
    let mut out = String::new();
    let result = run_with(&timer_args(words), host, tasks, &mut out);
    (result, out)
}

fn refusal(host: &Host, tasks: &mut FakeScheduler, words: &[&str]) -> String {
    let (result, out) = exec(host, tasks, words);
    assert_eq!(out, "", "{words:?}");
    let failure = result.unwrap_err();
    assert_eq!(failure.code(), 1);
    failure.to_string()
}

const BOTH: [&str; 3] = ["install", "--status-interval-seconds", "90"];

/// Every file below the fixture with its contents.
fn files(fixture: &Fixture) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![fixture.dir.path().to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// Fails if a task could overlap itself, stop on battery or after a time, miss a
/// start for good, run with more rights or need a password, or if its program or
/// folder is not taken over as it is.
#[test]
fn install_registers_one_task_per_job_with_every_setting_we_promise() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let (result, out) = exec(&f.host, &mut tasks, &BOTH);
    result.unwrap();
    assert!(out.contains(&format!("timer: installed {}", sweep_task())));
    assert!(out.contains("sweep --tick every 60m; log "), "{out}");
    assert!(out.contains("--trigger timer every 90s; log "), "{out}");
    assert!(tasks.tasks.keys().eq([&status_task(), &sweep_task()]));
    for (name, job, interval) in [
        (sweep_task(), "sweep-tick", "PT60M"),
        (status_task(), "status-write", "PT90S"),
    ] {
        let xml = &tasks.tasks[&name];
        for (tag, value) in [
            ("Interval", interval),
            ("UserId", SID),
            ("LogonType", "InteractiveToken"),
            ("RunLevel", "LeastPrivilege"),
            ("MultipleInstancesPolicy", "IgnoreNew"),
            ("DisallowStartIfOnBatteries", "false"),
            ("StopIfGoingOnBatteries", "false"),
            ("StartWhenAvailable", "true"),
            ("ExecutionTimeLimit", "PT0S"),
            ("Command", xml_escape(&f.host.program[0]).as_str()),
            ("Arguments", format!("timer run-job {job}").as_str()),
            (
                "WorkingDirectory",
                xml_escape(&f.host.task_dir.display().to_string()).as_str(),
            ),
        ] {
            assert_eq!(element(xml, tag), Some(value), "{tag}: {xml}");
        }
        assert!(xml.contains("plugin &amp; co"), "{xml}");
        assert!(element(xml, "Description").unwrap().contains(MARKER));
    }
}

/// Fails if the helper is not used although it is there, if it gets another word
/// than the job, or if one of the commands does not say which program is used.
#[test]
fn the_helper_is_used_when_it_is_beside_the_program() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let opens = format!("{} (a window will open during every run", f.host.program[0]);
    let says = |tasks: &mut FakeScheduler, words: &[&str], text: &str| {
        let (result, out) = exec(&f.host, tasks, words);
        result.unwrap();
        out.matches(text).count()
    };
    let mut preview = BOTH.to_vec();
    preview.push("--dry-run");
    assert_eq!(says(&mut tasks, &preview, &opens), 1);
    assert_eq!(says(&mut tasks, &BOTH, &opens), 1);

    let quiet = with_quiet(&f);
    let none = format!("{} (without a window)", quiet.display());
    // It came later: the tasks stay as they are until the next `install`.
    assert_eq!(says(&mut tasks, &["status"], &opens), 2);
    assert_eq!(says(&mut tasks, &["refresh"], &opens), 2);
    assert_eq!(says(&mut tasks, &preview, &none), 1);
    assert_eq!(says(&mut tasks, &BOTH, &none), 1);
    for (name, job) in [
        (sweep_task(), "sweep-tick"),
        (status_task(), "status-write"),
    ] {
        let xml = &tasks.tasks[&name];
        assert_eq!(starts(xml), Some(quiet.clone()));
        assert_eq!(element(xml, "Arguments"), Some(job));
    }
    assert_eq!(says(&mut tasks, &["status"], &none), 2);
    assert_eq!(says(&mut tasks, &["refresh"], &none), 2);
}

/// Fails if the helper is chosen where it would refuse to start the program: one
/// of the two is not a regular file, or the program has another name.
#[test]
fn a_helper_that_could_not_start_the_program_is_not_used() {
    let f = fixture();
    let program = PathBuf::from(&f.host.program[0]);
    let quiet = with_quiet(&f);
    assert_eq!(quiet_beside(&program), Some(quiet.clone()));
    let other = program.with_file_name("other.exe");
    fs::write(&other, "").unwrap();
    assert_eq!(quiet_beside(&other), None);
    for path in [&program, &quiet] {
        fs::remove_file(path).unwrap();
        assert_eq!(quiet_beside(&program), None);
        fs::create_dir(path).unwrap();
        assert_eq!(quiet_beside(&program), None);
        fs::remove_dir(path).unwrap();
        fs::write(path, "").unwrap();
    }
    assert_eq!(quiet_beside(&program), Some(quiet));
}

/// Fails if a timer whose helper is gone passes for a working one, or if `refresh`
/// touches it.
#[test]
fn a_helper_that_is_gone_is_told() {
    let f = fixture();
    let quiet = with_quiet(&f);
    let mut tasks = FakeScheduler::default();
    exec(&f.host, &mut tasks, &BOTH).0.unwrap();
    fs::write(f.host.log_path(), "a run\n").unwrap();
    fs::remove_file(&quiet).unwrap();
    let gone = format!("{} is missing", quiet.display());

    let (result, out) = exec(&f.host, &mut tasks, &["status"]);
    result.unwrap();
    assert_eq!(out.matches(&gone).count(), 2, "{out}");
    let line = format!("\nloaded: no ({} cannot start)\n", sweep_task());
    assert!(out.contains(&line), "{out}");
    assert!(
        out.ends_with("backup tick: needed (timer not loaded)\n"),
        "{out}"
    );

    let changes = tasks.changes().len();
    let error = refusal(&f.host, &mut tasks, &["refresh"]);
    assert!(error.contains(&gone), "{error}");
    assert_eq!(tasks.changes().len(), changes);

    // `install` goes back to the program itself.
    let (result, out) = exec(&f.host, &mut tasks, &BOTH);
    result.unwrap();
    assert!(out.contains("a window will open"), "{out}");
    let xml = &tasks.tasks[&sweep_task()];
    assert_eq!(starts(xml), Some(PathBuf::from(&f.host.program[0])));
}

/// Fails if the first run is not one interval after `install`.
#[test]
fn the_first_run_is_one_interval_later() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
    let jobs = [(Job::SweepTick, 30)];
    install(&f.host, &mut tasks, &mut String::new(), &jobs, now, false).unwrap();
    assert_eq!(
        element(&tasks.tasks[&sweep_task()], "StartBoundary"),
        Some("1970-01-02T00:30:00+00:00")
    );
}

/// Fails if others could learn a value of the job from the task, if the file with
/// the values is not private, or if the job could be read-only.
#[test]
fn the_values_of_a_job_are_only_in_its_private_file() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    exec(&f.host, &mut tasks, &BOTH).0.unwrap();
    for (job, args) in [
        (Job::SweepTick, "sweep --tick"),
        (
            Job::StatusWrite,
            "status --write --trigger timer --interval-seconds 90",
        ),
    ] {
        let xml = &tasks.tasks[&task_name(job, SID)];
        for value in ["secret-config", "only-these-folders", "the-herdr-program"] {
            assert!(!xml.contains(value), "{value}: {xml}");
        }
        let file = read_job(&Files::of(&f.host, job).job).unwrap();
        assert_eq!(file.args.join(" "), args);
        assert_eq!(file.log, f.host.job_log_path(job));
        let command = job_command(&file, Path::new("multiverse.exe"));
        let env: BTreeMap<_, _> = command.get_envs().collect();
        let value = |name: &str| env[std::ffi::OsStr::new(name)];
        assert_eq!(value("MULTIVERSE_CONFIG"), Some(f.host.config.as_os_str()));
        assert_eq!(
            value("MULTIVERSE_STATE_DIR"),
            Some(f.host.state_dir.as_os_str())
        );
        assert_eq!(value("PATH"), Some("only-these-folders".as_ref()));
        assert_eq!(value("HERDR_BIN_PATH"), Some("the-herdr-program".as_ref()));
        // Taken away, not only left out: the user can have it set.
        assert_eq!(value("MULTIVERSE_READ_ONLY"), None);
        assert_eq!(command.get_current_dir(), Some(f.host.home.as_path()));
    }
}

/// Fails if a job file is used that others could have written, or one of
/// another version.
#[test]
fn a_job_file_that_is_loose_or_of_another_version_is_refused() {
    let f = fixture();
    let mut job = JobFile::new(&f.host, Job::SweepTick, 60);
    let loose_dir = tempfile::tempdir().unwrap();
    let loose = loose_dir.path().join("sweep-tick.json");
    fs::write(&loose, job.text().unwrap()).unwrap();
    read_job(&loose).unwrap_err();
    let path = f.dir.path().join("job.json");
    write_private(&path, job.text().unwrap().as_bytes()).unwrap();
    assert_eq!(read_job(&path).unwrap(), job);
    job.schema = 2;
    write_private(&path, job.text().unwrap().as_bytes()).unwrap();
    let error = read_job(&path).unwrap_err().to_string();
    assert!(error.contains("version 2"), "{error}");
}

/// Fails if a dry run changes a file or a task, or hides a file or a command.
#[test]
fn a_dry_run_shows_files_and_commands_and_changes_nothing() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let before = files(&f);
    let mut words = BOTH.to_vec();
    words.push("--dry-run");
    let (result, out) = exec(&f.host, &mut tasks, &words);
    result.unwrap();
    assert!(out.starts_with("timer: dry run; nothing written"), "{out}");
    for job in Job::ALL {
        for path in Files::of(&f.host, job).both() {
            let line = format!("would write {}:\n", path.display());
            assert!(out.contains(&line), "{out}");
        }
    }
    assert!(out.contains("<Interval>PT60M</Interval>"), "{out}");
    assert!(out.contains("\"MULTIVERSE_STATE_DIR\""), "{out}");
    assert_eq!(
        out.matches("would run: schtasks.exe /Create /TN").count(),
        2
    );
    assert!(!out.contains(" /F\n"), "nothing to replace: {out}");
    assert_eq!(files(&f), before);

    exec(&f.host, &mut tasks, &BOTH).0.unwrap();
    let (before, registered) = (files(&f), tasks.tasks.clone());
    let changes = tasks.changes().len();
    for (words, runs) in [
        (&["uninstall", "--dry-run"], 2),
        (&["refresh", "--dry-run"], 4),
    ] {
        let (result, out) = exec(&f.host, &mut tasks, words);
        result.unwrap();
        assert_eq!(out.matches("would run: ").count(), runs, "{out}");
    }
    assert_eq!(files(&f), before);
    assert_eq!(tasks.tasks, registered);
    assert_eq!(tasks.changes().len(), changes);
}

/// Fails if a task or a file of somebody else is changed or deleted, or if one
/// that cannot be read counts as absent.
#[test]
fn what_is_not_ours_or_cannot_be_read_is_refused() {
    for words in [&BOTH[..], &["uninstall"], &["refresh"]] {
        let f = fixture();
        let before = files(&f);
        let mut tasks = FakeScheduler::with(status_task(), "<Task>somebody's</Task>");
        let error = refusal(&f.host, &mut tasks, words);
        assert!(error.contains("refusing to touch it"), "{error}");

        let mut unreadable = FakeScheduler {
            query_code: Some(ACCESS_DENIED),
            ..FakeScheduler::default()
        };
        let error = refusal(&f.host, &mut unreadable, words);
        assert!(error.contains("0x80070005"), "{error}");
        assert_eq!(files(&f), before);

        let mut none = FakeScheduler::default();
        fs::create_dir_all(&f.host.task_dir).unwrap();
        let foreign = Files::of(&f.host, Job::StatusWrite).definition;
        fs::write(&foreign, "somebody's").unwrap();
        let error = refusal(&f.host, &mut none, words);
        assert!(error.contains(&foreign.display().to_string()), "{error}");
        assert_eq!(fs::read(&foreign).unwrap(), b"somebody's");
        for tasks in [&tasks, &unreadable, &none] {
            assert_eq!(tasks.changes(), Vec::<String>::new());
        }
    }
}

/// Fails if `uninstall` leaves something that `install` made, or takes more: the
/// logs, another task, or another file in the folder.
#[test]
fn uninstall_removes_exactly_what_install_made() {
    let f = fixture();
    let other = r"\Multiverse\something else";
    let mut tasks = FakeScheduler::with(other.into(), "<Task/>");
    let log = f.host.job_log_path(Job::SweepTick);
    fs::write(&log, "a run\n").unwrap();
    let before = files(&f);
    exec(&f.host, &mut tasks, &BOTH).0.unwrap();
    let (result, out) = exec(&f.host, &mut tasks, &["uninstall"]);
    result.unwrap();
    assert!(out.contains(&format!("kept {}", log.display())), "{out}");
    assert!(tasks.tasks.keys().eq([other]));
    assert_eq!(files(&f), before);
    assert!(!f.host.task_dir.exists());

    exec(&f.host, &mut tasks, &["install"]).0.unwrap();
    let kept = f.host.task_dir.join("mine.txt");
    fs::write(&kept, "x").unwrap();
    exec(&f.host, &mut tasks, &["uninstall"]).0.unwrap();
    assert!(kept.exists());
    let (result, out) = exec(&f.host, &mut tasks, &["uninstall"]);
    result.unwrap();
    assert!(out.contains("nothing to remove"), "{out}");
}

/// Fails if the files go although the task stays: it would then fail each time.
#[test]
fn a_task_that_cannot_be_deleted_keeps_its_files() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    exec(&f.host, &mut tasks, &["install"]).0.unwrap();
    let before = files(&f);
    tasks.fail("/Delete", sweep_task(), 1);
    exec(&f.host, &mut tasks, &["uninstall"]).0.unwrap_err();
    assert_eq!(files(&f), before);
}

/// Fails if a failed change of the interval loses the working timer, even where
/// `schtasks.exe` had already dropped the old task.
#[test]
fn a_failed_reinstall_leaves_the_old_timer() {
    for failing in [sweep_task(), status_task()] {
        let f = fixture();
        let mut tasks = FakeScheduler::default();
        exec(&f.host, &mut tasks, &BOTH).0.unwrap();
        let (before, registered) = (files(&f), tasks.tasks.clone());
        tasks.fail("/Create", failing.clone(), 1);
        let words = [&BOTH[..], &["--interval-minutes", "5"]].concat();
        let error = refusal(&f.host, &mut tasks, &words);
        let line = format!("rolled back {failing} to the previous timer");
        assert!(error.contains(&line), "{error}");
        assert_eq!(files(&f), before);
        assert_eq!(tasks.tasks, registered);
    }
}

/// Fails if a failed first `install` leaves a task or a file.
#[test]
fn a_failed_first_install_leaves_nothing() {
    let f = fixture();
    let before = files(&f);
    let mut tasks = FakeScheduler::default();
    tasks.fail("/Create", status_task(), 1);
    let error = refusal(&f.host, &mut tasks, &BOTH);
    assert!(error.contains("FEHLER: nein"), "{error}");
    assert!(error.contains(&format!("rolled back {}", sweep_task())));
    assert_eq!(tasks.tasks, BTreeMap::new());
    assert_eq!(files(&f), before);
    assert!(!f.host.task_dir.exists());
}

/// Fails if a rollback that did not work is not told, or if it leaves a task
/// without its files.
#[test]
fn a_rollback_that_fails_says_what_is_left() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    tasks.fail("/Create", status_task(), 1);
    tasks.fail("/Delete", sweep_task(), 1);
    let error = refusal(&f.host, &mut tasks, &BOTH);
    assert!(error.contains("rollback incomplete"), "{error}");
    assert!(tasks.tasks.contains_key(&sweep_task()));
    assert_eq!(Files::of(&f.host, Job::SweepTick).missing(), None);

    exec(&f.host, &mut tasks, &["install"]).0.unwrap();
    tasks.fail("/Create", sweep_task(), 2);
    let error = refusal(&f.host, &mut tasks, &["install"]);
    assert!(error.contains("may be gone or changed"), "{error}");
}

/// Fails if `refresh` replaces a task under a running tick, in a dry run too, or
/// if it still has the lock when it starts the task.
#[test]
fn refresh_waits_for_no_tick_and_registers_and_starts_each_task() {
    use mv_state::tasks::{try_acquire_sweep_lock, SweepLock};
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let (result, out) = exec(&f.host, &mut tasks, &["refresh"]);
    result.unwrap();
    assert!(out.contains("nothing to refresh"), "{out}");
    exec(&f.host, &mut tasks, &BOTH).0.unwrap();
    let installed = tasks.tasks.clone();
    // Somebody deleted one and disabled the other.
    tasks.tasks.remove(&status_task());
    let xml = installed[&sweep_task()].replace("<Enabled>true", "<Enabled>false");
    tasks.tasks.insert(sweep_task(), xml);
    tasks.calls.clear();

    let Ok(SweepLock::Acquired(tick)) = try_acquire_sweep_lock(&f.host.state_dir) else {
        panic!("the lock must be free here");
    };
    for words in [&["refresh"][..], &["refresh", "--dry-run"]] {
        let error = refusal(&f.host, &mut tasks, words);
        assert!(error.contains("is running"), "{error}");
    }
    assert_eq!(tasks.changes(), Vec::<String>::new());
    drop(tick);

    let (result, out) = exec(&f.host, &mut tasks, &["refresh"]);
    result.unwrap();
    assert_eq!(out.matches("timer: refreshed ").count(), 2, "{out}");
    assert_eq!(tasks.tasks, installed);
    let verbs: Vec<String> = tasks
        .changes()
        .iter()
        .map(|call| call.split(' ').next().unwrap().to_owned())
        .collect();
    assert_eq!(verbs, ["/Create", "/Run", "/Create", "/Run"]);
    assert!(matches!(
        try_acquire_sweep_lock(&f.host.state_dir),
        Ok(SweepLock::Acquired(_))
    ));
}

/// Fails if `refresh` passes over a task that lost its files.
#[test]
fn refresh_refuses_a_task_without_its_files() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    exec(&f.host, &mut tasks, &["install"]).0.unwrap();
    let missing = Files::of(&f.host, Job::SweepTick).job;
    fs::remove_file(&missing).unwrap();
    let error = refusal(&f.host, &mut tasks, &["refresh"]);
    assert!(error.contains(&missing.display().to_string()), "{error}");
}

/// Fails if `MULTIVERSE_READ_ONLY=1` does not stop one of the three.
#[test]
fn nothing_is_changed_under_the_read_only_marker() {
    let mut f = fixture();
    let mut tasks = FakeScheduler::default();
    exec(&f.host, &mut tasks, &["install"]).0.unwrap();
    let changes = tasks.changes().len();
    f.host.read_only = true;
    for action in ["install", "uninstall", "refresh"] {
        let error = refusal(&f.host, &mut tasks, &[action]);
        assert!(error.contains("MULTIVERSE_READ_ONLY=1"), "{error}");
    }
    assert_eq!(tasks.changes().len(), changes);
}

/// Fails if the verdict is not the last line, if a disabled, missing or
/// unreadable task passes for a working one, or if the interval in the task does
/// not count.
#[test]
fn status_reports_both_jobs_and_ends_with_the_verdict() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let verdict = |tasks: &mut FakeScheduler, loaded: &str| {
        let (result, out) = exec(&f.host, tasks, &["status"]);
        result.unwrap();
        let line = format!("\nloaded: {loaded} ({}", sweep_task());
        assert!(out.contains(&line), "{out}");
        assert!(out.contains("\nstatus job loaded: "), "{out}");
        let last = out.lines().last().unwrap();
        (last.strip_prefix("backup tick: ").unwrap().to_owned(), out)
    };
    let (last, _) = verdict(&mut tasks, "no");
    assert_eq!(last, "needed (timer not installed)");

    exec(&f.host, &mut tasks, &BOTH).0.unwrap();
    fs::write(f.host.log_path(), "a run\n").unwrap();
    let (last, out) = verdict(&mut tasks, "yes");
    assert!(last.starts_with("not needed (timer ran 0m ago, every 60m"));
    assert!(out.contains("sweep-tick.xml, every 60m\n"), "{out}");
    assert!(out.contains("status-write.xml, every 90s\n"), "{out}");

    // Task Scheduler may write the time in another form, or a person changed it.
    let installed = tasks.tasks[&sweep_task()].clone();
    let changed = installed.replace("PT60M", "PT2H");
    tasks.tasks.insert(sweep_task(), changed);
    let (last, _) = verdict(&mut tasks, "yes");
    assert!(last.contains("every 120m"), "{last}");

    let disabled = installed.replace("<Enabled>true", "<Enabled>false");
    tasks.tasks.insert(sweep_task(), disabled);
    let (last, _) = verdict(&mut tasks, "no");
    assert_eq!(last, "needed (timer not loaded)");
    tasks.tasks.remove(&sweep_task());
    let (last, _) = verdict(&mut tasks, "no");
    assert_eq!(last, "needed (timer not loaded)");
    tasks.query_code = Some(ACCESS_DENIED);
    let (last, _) = verdict(&mut tasks, "unknown");
    assert_eq!(last, "needed (cannot tell whether the timer is loaded)");
}

/// Fails if a task is made that could not run as it is written.
#[test]
fn what_a_task_cannot_do_is_refused_before_anything_is_asked() {
    let f = fixture();
    let mut tasks = FakeScheduler::default();
    let words = ["install", "--status-interval-seconds", "59"];
    let error = refusal(&f.host, &mut tasks, &words);
    assert!(error.contains("choose 60 or more"), "{error}");
    let own = &f.host.program[0];
    for program in [
        vec![own.clone(), "word".into()],
        vec![own.replace(".exe", ".cmd")],
        vec![own.replace("plugin", "%TEMP%")],
        vec![own.replace("plugin", "$(Arg0)")],
    ] {
        let mut host = f.host.clone();
        host.program = program;
        refusal(&host, &mut tasks, &["install"]);
    }
    let mut host = f.host.clone();
    host.task_dir = f.dir.path().join("%x%");
    refusal(&host, &mut tasks, &["install"]);
    assert_eq!(tasks.calls, Vec::<Vec<String>>::new());
}

/// Fails if the file for `schtasks.exe` is not UTF-16 with a byte order mark, as
/// its first line says, or if a letter is lost.
#[test]
fn a_definition_is_utf_16_and_reads_back() {
    let f = fixture();
    let path = f.dir.path().join("task.xml");
    let text = "<a>J\u{fc}rgen \u{1f980}</a>";
    fs::write(&path, utf16(text)).unwrap();
    assert_eq!(&fs::read(&path).unwrap()[..4], [0xff, 0xfe, b'<', 0]);
    assert_eq!(read_text(&path).unwrap(), text);
}

#[test]
fn an_interval_is_read_in_every_form() {
    for (text, seconds) in [
        ("PT60M", Some(3600)),
        ("PT1H", Some(3600)),
        ("PT1M30S", Some(90)),
        ("P1D", Some(86_400)),
        ("P1DT1H", Some(90_000)),
        ("PT0S", None),
        ("P1M", None),
        ("PT5", None),
        ("PTM", None),
        ("60", None),
        ("", None),
    ] {
        let xml = format!("<Repetition><Interval>{text}</Interval></Repetition>");
        assert_eq!(interval_seconds(&xml), seconds, "{text}");
    }
    assert_eq!(interval_seconds("<Interval>PT1M"), None);
}

/// Fails if a user name that looks like an identifier is taken for one, or if an
/// answer without one names a task.
#[test]
fn the_user_is_the_last_field_of_whoami() {
    struct Whoami(&'static str, bool);
    impl Runner for Whoami {
        fn run(&mut self, _: &[String]) -> io::Result<RunOutput> {
            answer(u32::from(!self.1), self.0)
        }
    }
    let ask = |text, success| current_sid(&mut Whoami(text, success));
    let sid = ask("\"pc\\S-1-5\",\"S-1-5-21-7-1001\"\r\n", true).unwrap();
    assert_eq!(sid, "S-1-5-21-7-1001");
    for text in ["", "\"pc\\me\",\"\"", "\"pc\\me\",\"S-1-5&x\""] {
        ask(text, true).unwrap_err();
    }
    ask("\"pc\\me\",\"S-1-5-21-7-1001\"", false).unwrap_err();
}

/// Fails if a folder is there twice, relative, or would be read as two.
#[test]
fn the_path_of_a_job_has_each_folder_once() {
    let root = std::env::temp_dir();
    let folder = |name: &str| root.join(name).display().to_string();
    let program = root.join("bin").join("multiverse.exe");
    let herdr = root.join("BIN").join("herdr.exe");
    let git = root.join("git").join("git.exe");
    let windows = root.join("Windows");
    let system = windows.join("System32").display().to_string();
    assert_eq!(
        minimal_path(&program, [Some(&herdr), Some(&git)], Some(&windows)),
        [folder("bin"), folder("git"), system, folder("Windows")].join(";")
    );
    let split = root.join("a;b").join("git.exe");
    let relative = Path::new("here").join("herdr.exe");
    assert_eq!(
        minimal_path(&program, [Some(&relative), Some(&split)], None),
        folder("bin")
    );
}

/// A task of a random name, gone when the test is over, also when it failed.
#[cfg(windows)]
struct RealTask(String);

#[cfg(windows)]
impl Drop for RealTask {
    fn drop(&mut self) {
        let _ = super::super::ProcessRunner.run(&delete_argv(&self.0));
    }
}

/// Fails if Task Scheduler refuses the definition, or shows a task in another way
/// than is expected here: an absent one without its code, or ours without its
/// marker or interval. Also if a task is replaced without `/F`.
///
/// The first start would be in 30 days, so nothing is ever run.
#[cfg(windows)]
#[test]
fn the_real_task_scheduler_takes_shows_and_removes_a_task() {
    if std::env::var_os("MULTIVERSE_TEST_TASK_SCHEDULER").is_none_or(|value| value != "1") {
        eprintln!("skipped: MULTIVERSE_TEST_TASK_SCHEDULER=1 is not set");
        return;
    }
    let mut runner = super::super::ProcessRunner;
    let mut random = [0u8; 16];
    mv_core::host::random_bytes(&mut random).unwrap();
    let random: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let name = format!(r"\Multiverse\test-{random}");
    assert_eq!(query(&mut runner, &name), Registered::Absent);

    let mut f = fixture();
    f.host.program = vec![std::env::current_exe().unwrap().display().to_string()];
    let sid = current_sid(&mut runner).unwrap();
    let path = f.dir.path().join("task \u{fc}.xml");
    let first = SystemTime::now() + Duration::from_secs(30 * 86_400);
    let write = |minutes: u64| {
        let xml = definition(&f.host, Job::SweepTick, minutes * 60, &sid, first);
        write_private(&path, &utf16(&xml)).unwrap();
    };
    let shown = |runner: &mut super::super::ProcessRunner| match query(runner, &name) {
        Registered::Ours(xml) => interval_seconds(&xml),
        other => panic!("{other:?}"),
    };
    write(60);
    let _task = RealTask(name.clone());
    must_run(&mut runner, &create_argv(&name, &path, false)).unwrap();
    assert_eq!(shown(&mut runner), Some(3600));

    write(30);
    let _ = runner.run(&create_argv(&name, &path, false));
    assert_eq!(shown(&mut runner), Some(3600));
    must_run(&mut runner, &create_argv(&name, &path, true)).unwrap();
    assert_eq!(shown(&mut runner), Some(1800));

    must_run(&mut runner, &delete_argv(&name)).unwrap();
    assert_eq!(query(&mut runner, &name), Registered::Absent);
}
