//! The heavy slot on Windows, with real processes. The test binary starts itself
//! as the wrapper, the keeper, the suite, a grandchild and a neighbour.
//!
//! Whether a process lives is always asked of an open handle to it.
#![cfg(windows)]

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use mv_core::folder::Folder;
use mv_core::proc::suite::{self, keep, Slot, SlotState, TakeSlot};
use mv_win::Process;

const MODE: &str = "MV_CORE_SUITE_TEST_CHILD";
const SLOT: &str = "MV_CORE_SUITE_TEST_SLOT";
const SUITE: &str = "MV_CORE_SUITE_TEST_SUITE";
/// How long a process lives if nothing stops it. Longer than `PATIENCE`, so one
/// that was not killed fails its test.
const HOLD: Duration = Duration::from_secs(120);
const PATIENCE: Duration = Duration::from_secs(30);

/// This test binary, set to run only [`child`] in `mode`.
fn fixture(mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .env(MODE, mode);
    command
}

/// Print one fact on a line of its own, in one piece.
fn say(name: &str, value: u32) {
    let line = format!("\n@{name} {value}\n");
    io::stdout().lock().write_all(line.as_bytes()).unwrap();
}

#[test]
#[ignore = "child fixture, started only by the other tests"]
fn child() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    match mode.as_str() {
        "keeper" => keep().unwrap(),
        "wrapper" => {
            let suite = take_in_child()
                .start(&fixture("keeper"), &fixture(&std::env::var(SUITE).unwrap()))
                .unwrap();
            say("keeper", suite.keeper_id().unwrap());
            let status = suite.wait(None).unwrap().unwrap();
            suite.end().unwrap();
            std::process::exit(status.code().unwrap());
        }
        "wrapper-with-neighbours" => wrapper_with_neighbours(),
        "parent" => {
            say("suite", std::process::id());
            let mut grandchild = fixture("hold").spawn().unwrap();
            say("grandchild", grandchild.id());
            grandchild.wait().unwrap();
        }
        "hold" => thread::sleep(HOLD),
        // Reads its input to the end, so the test decides when it goes on, and
        // leaves a grandchild that holds its output.
        "ends" => {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text).unwrap();
            let mut grandchild = fixture("hold").spawn().unwrap();
            assert!(grandchild.try_wait().unwrap().is_none());
            print!("\n@{text}\n");
            io::stdout().flush().unwrap();
            eprintln!("@to-stderr 1");
            std::process::exit(7);
        }
        "touch" => fs::write(std::env::var_os(SLOT).unwrap(), "started").unwrap(),
        code => std::process::exit(code.parse().unwrap()),
    }
}

/// The folder of the slot file `path`, held open, and the slot's name in it.
fn held(path: &Path) -> (Folder, &str) {
    let folder = Folder::open(path.parent().unwrap()).unwrap();
    (folder, path.file_name().unwrap().to_str().unwrap())
}

fn try_take(path: &Path) -> TakeSlot {
    let (folder, name) = held(path);
    Slot::try_take(&folder, name).unwrap()
}

fn slot_state(path: &Path) -> SlotState {
    let (folder, name) = held(path);
    suite::slot_state(&folder, name).unwrap()
}

fn take_in_child() -> Slot {
    let path = PathBuf::from(std::env::var_os(SLOT).unwrap());
    match try_take(&path) {
        TakeSlot::Taken(slot) => slot,
        other => panic!("{other:?}"),
    }
}

/// Starts ordinary children all the time while the suite starts. When the suite
/// has ended and they still run, says so and waits for its input to end.
fn wrapper_with_neighbours() {
    let slot = take_in_child();
    let started = AtomicBool::new(false);
    let (suite, mut neighbours) = thread::scope(|scope| {
        let neighbours = scope.spawn(|| {
            let mut neighbours = Vec::new();
            while neighbours.is_empty()
                || (!started.load(Ordering::Relaxed) && neighbours.len() < 40)
            {
                let neighbour = fixture("hold")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                neighbours.push(neighbour);
            }
            neighbours
        });
        let suite = slot.start(&fixture("keeper"), &fixture("0"));
        started.store(true, Ordering::Relaxed);
        (suite, neighbours.join().unwrap())
    });
    let suite = suite.unwrap();
    assert!(suite.wait(None).unwrap().unwrap().success());
    suite.end().unwrap();
    say("ended", neighbours.len() as u32);
    io::stdin().read_to_string(&mut String::new()).unwrap();
    let alive = neighbours
        .iter_mut()
        .all(|neighbour| neighbour.try_wait().unwrap().is_none());
    for neighbour in &mut neighbours {
        let _ = neighbour.kill();
        let _ = neighbour.wait();
    }
    assert!(alive, "a neighbour ended by itself and proves nothing");
}

/// A wrapper process and what it and its suite print.
struct Wrapper {
    child: Child,
    output: mpsc::Receiver<String>,
}

impl Wrapper {
    fn start(mode: &str, slot: &Path, suite: &str) -> Self {
        let mut child = fixture(mode)
            .env(SLOT, slot)
            .env(SUITE, suite)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, output }
    }

    /// Wait until every one of `names` was said, and return what was said.
    fn facts(&self, names: &[&str]) -> HashMap<String, u32> {
        let mut facts = HashMap::new();
        while !names.iter().all(|name| facts.contains_key(*name)) {
            let line = self
                .output
                .recv_timeout(PATIENCE)
                .unwrap_or_else(|_| panic!("only {facts:?} of {names:?}"));
            if let Some((name, value)) =
                line.strip_prefix('@').and_then(|line| line.split_once(' '))
            {
                if let Ok(value) = value.parse() {
                    facts.insert(name.to_owned(), value);
                }
            }
        }
        facts
    }

    /// End its input and wait for it. Returns its exit code, everything still
    /// said on standard output, which ends only when nobody holds that any
    /// more, and standard error.
    fn finish(mut self, input: &str) -> (Option<i32>, Vec<String>, String) {
        let mut stdin = self.child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let mut lines = Vec::new();
        loop {
            match self.output.recv_timeout(PATIENCE) {
                Ok(line) => lines.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("output still open: {lines:?}"),
            }
        }
        let mut errors = String::new();
        let mut stderr = self.child.stderr.take().unwrap();
        stderr.read_to_string(&mut errors).unwrap();
        let code = self.child.wait().unwrap().code();
        (code, lines, errors)
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Take the slot, polling as a real waiter would: a virus scanner may have the
/// file open for a moment.
fn take_soon(path: &Path) -> Slot {
    let deadline = Instant::now() + PATIENCE;
    loop {
        match try_take(path) {
            TakeSlot::Taken(slot) => return slot,
            TakeSlot::CutOff => panic!("the slot is cut off"),
            TakeSlot::Held => {}
        }
        assert!(Instant::now() < deadline, "the slot stays held");
        thread::sleep(Duration::from_millis(10));
    }
}

fn has_ended(process: &Process) -> bool {
    process.wait(Some(Duration::ZERO)).unwrap().is_some()
}

/// Fails if the slot is free while the suite or its grandchild lives, which a
/// slot that is held only by the wrapper, or by handles that the suite
/// inherits, is for a moment. Fails too if one of them survives the wrapper, or
/// if the slot never comes free.
#[test]
fn a_killed_wrapper_ends_the_suite_before_anyone_gets_the_slot() {
    for _ in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slot");
        let mut wrapper = Wrapper::start("wrapper", &path, "parent");
        let facts = wrapper.facts(&["suite", "grandchild", "keeper"]);
        let suite = ["suite", "grandchild"].map(|name| Process::open(facts[name]).unwrap());
        assert_eq!(slot_state(&path), SlotState::Held);

        let (trying, tries) = mpsc::channel();
        let taker = thread::spawn(move || {
            let deadline = Instant::now() + PATIENCE;
            let mut attempts = 0;
            loop {
                match try_take(&path) {
                    TakeSlot::Taken(_slot) => return suite.each_ref().map(has_ended),
                    TakeSlot::Held => {}
                    TakeSlot::CutOff => panic!("the keeper did not finish its work"),
                }
                attempts += 1;
                if attempts == 20 {
                    trying.send(()).unwrap();
                }
                assert!(Instant::now() < deadline, "the slot stays held");
            }
        });
        // Fails here if the slot could be had while the wrapper still ran.
        tries.recv_timeout(PATIENCE).unwrap();
        wrapper.child.kill().unwrap();
        assert_eq!(taker.join().unwrap(), [true, true], "suite, grandchild");
    }
}

/// Fails if the slot is given out when nobody is left who saw the suite end, if
/// the suite survives both, or if the slot stays lost once the logon session of
/// the suite is over.
#[test]
fn a_slot_whose_wrapper_and_keeper_are_both_killed_is_not_given_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slot");
    let mut wrapper = Wrapper::start("wrapper", &path, "parent");
    let facts = wrapper.facts(&["suite", "grandchild", "keeper"]);
    let suite = ["suite", "grandchild"].map(|name| Process::open(facts[name]).unwrap());
    let keeper = Process::open(facts["keeper"]).unwrap();

    let killed = Command::new("taskkill")
        .args(["/F", "/PID", &keeper.id().to_string()])
        .output()
        .unwrap();
    assert!(killed.status.success(), "{killed:?}");
    assert!(keeper.wait(Some(PATIENCE)).unwrap().is_some());
    // The wrapper alone still holds the slot and the suite.
    assert_eq!(slot_state(&path), SlotState::Held);
    assert!(!suite.iter().any(has_ended));

    wrapper.child.kill().unwrap();
    for process in &suite {
        assert!(process.wait(Some(PATIENCE)).unwrap().is_some());
    }
    let deadline = Instant::now() + PATIENCE;
    loop {
        match try_take(&path) {
            TakeSlot::Taken(_) => panic!("given out without proof"),
            TakeSlot::CutOff => break,
            TakeSlot::Held => assert!(Instant::now() < deadline, "still held"),
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(slot_state(&path), SlotState::CutOff);

    // As it looks after a restart: the session in the mark does not exist.
    fs::write(&path, "ffffffffffffffff\n").unwrap();
    assert_eq!(slot_state(&path), SlotState::Free);
    drop(take_soon(&path));
    assert_eq!(fs::read(&path).unwrap(), b"", "the old mark stayed");
}

/// Fails if a stream or the exit code does not come through, if a leftover
/// grandchild survives the run (it would keep standard output open), or if the
/// slot stays held or marked. The second round has no keeper any more when the
/// suite ends, so the wrapper has to do all of it alone.
#[test]
fn a_normal_end_passes_everything_on_and_frees_the_slot() {
    for kill_keeper in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slot");
        let wrapper = Wrapper::start("wrapper", &path, "ends");
        let facts = wrapper.facts(&["keeper"]);
        if kill_keeper {
            let keeper = Process::open(facts["keeper"]).unwrap();
            let killed = Command::new("taskkill")
                .args(["/F", "/PID", &keeper.id().to_string()])
                .output()
                .unwrap();
            assert!(killed.status.success(), "{killed:?}");
            assert!(keeper.wait(Some(PATIENCE)).unwrap().is_some());
        }
        let (code, lines, errors) = wrapper.finish("from the test's stdin");
        assert_eq!(code, Some(7), "{errors}");
        assert!(
            lines.iter().any(|line| line == "@from the test's stdin"),
            "{lines:?}"
        );
        assert!(errors.contains("@to-stderr 1"), "{errors}");
        drop(take_soon(&path));
        assert_eq!(fs::read(&path).unwrap(), b"");
    }
}

/// Fails if an ordinary child of the wrapper, which inherits every inheritable
/// handle of its moment, can get the slot's handle: it lives on and would hold
/// the slot. It can miss that only if no child is started in the wrong moment,
/// so many are.
#[test]
fn unrelated_children_started_meanwhile_do_not_keep_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slot");
    let wrapper = Wrapper::start("wrapper-with-neighbours", &path, "");
    let facts = wrapper.facts(&["ended"]);
    assert!(facts["ended"] > 0);
    drop(take_soon(&path));
    // The wrapper itself checks that the neighbours lived until now.
    let (code, lines, errors) = wrapper.finish("");
    assert_eq!(code, Some(0), "{lines:?} {errors}");
}

/// Fails if looking creates the file, takes the slot, or keeps a polling waiter
/// from getting it. Fails too if a slot that this process holds looks free.
#[test]
fn looking_at_a_slot_neither_takes_nor_blocks_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slot");
    assert_eq!(slot_state(&path), SlotState::Free);
    assert!(!path.exists());

    let slot = take_soon(&path);
    for _ in 0..10 {
        assert_eq!(slot_state(&path), SlotState::Held);
        assert!(matches!(try_take(&path), TakeSlot::Held));
    }
    drop(slot);

    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            // The limit is for a taker that failed and never says it is done.
            let deadline = Instant::now() + PATIENCE;
            while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
                assert_ne!(slot_state(&path), SlotState::CutOff);
                thread::sleep(Duration::from_millis(1));
            }
        });
        for _ in 0..20 {
            drop(take_soon(&path));
        }
        done.store(true, Ordering::Relaxed);
    });
}

/// Fails if the suite is started without a working keeper, or if the slot is
/// lost by the attempt.
#[test]
fn nothing_starts_without_a_working_keeper() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slot");
    let started = dir.path().join("started");
    let mut suite = fixture("touch");
    suite.env(SLOT, &started);
    let error = take_soon(&path).start(&fixture("3"), &suite).unwrap_err();
    assert!(error.to_string().contains("ended with code 3"), "{error}");
    // Nor if the suite itself cannot be started.
    let missing = Command::new("mv-core-no-such-program");
    let error = take_soon(&path)
        .start(&fixture("keeper"), &missing)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    drop(take_soon(&path));
    assert!(!started.exists());
}
