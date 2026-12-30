//! Who started this process, and whether a folder is in use, with real
//! processes. The test binary starts itself as the others.
#![cfg(windows)]

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use mv_core::in_use::{check_in_use, FolderUsage};
use mv_core::proc::table::own_ancestors;

const MODE: &str = "MV_CORE_PROCESSES_TEST_CHILD";
/// Longer than the coarsest step of the system's clock, so that a process and
/// one that it starts afterwards are not created at the same time.
const CLOCK_STEP: Duration = Duration::from_millis(50);

/// This test binary, set to run only [`child`] in `mode`.
fn fixture(mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .env(MODE, mode)
        .stdin(Stdio::null());
    command
}

/// Print one fact on a line of its own, in one piece.
fn say(text: &str) {
    let line = format!("\n@{text}\n");
    io::stdout().lock().write_all(line.as_bytes()).unwrap();
}

#[test]
#[ignore = "child fixture, started only by the other tests"]
fn child() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    match mode.as_str() {
        "ancestors" => {
            for id in own_ancestors().unwrap().ids {
                say(&id.to_string());
            }
        }
        "between" => {
            thread::sleep(CLOCK_STEP);
            let status = fixture("ancestors").status().unwrap();
            assert!(status.success());
        }
        // Until the test closes its input, or is gone.
        "stay" => {
            say("ready");
            io::stdin().read_to_end(&mut Vec::new()).unwrap();
        }
        other => panic!("{other}"),
    }
}

/// Fails if the parent, or the parent's parent, is missing from the ancestors,
/// or if they come in another order.
#[test]
fn own_ancestors_start_with_the_parent_and_its_parent() {
    thread::sleep(CLOCK_STEP);
    let between = fixture("between").stdout(Stdio::piped()).spawn().unwrap();
    let id = between.id();
    let output = between.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let ancestors: Vec<u32> = text
        .lines()
        .filter_map(|line| line.strip_prefix('@'))
        .map(|id| id.parse().unwrap())
        .collect();
    assert!(
        ancestors.starts_with(&[id, std::process::id()]),
        "{ancestors:?}"
    );
}

/// A process whose current folder is `folder`.
struct Visitor(Child);

impl Visitor {
    fn enter(folder: &Path) -> Self {
        let mut child = fixture("stay")
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Ends with the child's output, if it dies before it is ready.
        let ready = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap() == "@ready");
        assert!(ready, "the child is not ready");
        Self(child)
    }

    fn leave(mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
    }
}

/// `Lane/sub/deeper/file` in a fresh folder, and a sibling of the lane.
fn lane() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("Lane/sub/deeper")).unwrap();
    fs::write(dir.path().join("Lane/sub/deeper/file"), "content").unwrap();
    fs::create_dir(dir.path().join("Lane-other")).unwrap();
    dir
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Fails if anything in the folder of [`lane`] has another name or content.
fn assert_unchanged(dir: &Path) {
    assert_eq!(names(dir), ["Lane", "Lane-other"]);
    let file = dir.join("Lane/sub/deeper/file");
    assert_eq!(fs::read(file).unwrap(), b"content");
}

fn assert_free(folder: &Path) {
    let answer = check_in_use(folder).unwrap();
    assert!(matches!(answer, FolderUsage::Free), "{answer:?}");
}

fn assert_in_use(folder: &Path) {
    let answer = check_in_use(folder).unwrap();
    assert!(matches!(answer, FolderUsage::InUse), "{answer:?}");
}

/// Fails if a process in a sibling whose name starts the same counts, or if the
/// folder comes back spelled as the caller spelled it.
#[test]
fn a_folder_that_nobody_uses_is_free_and_keeps_its_name() {
    let dir = lane();
    let neighbour = Visitor::enter(&dir.path().join("Lane-other"));
    for name in ["Lane", "LANE"] {
        assert_free(&dir.path().join(name));
        assert_unchanged(dir.path());
    }
    neighbour.leave();
}

/// Fails if a process that works in the folder, or anywhere below it, is not
/// noticed, or if the folder moved. Once the process is gone it is free again, so
/// it was the process that was noticed.
#[test]
fn a_folder_is_in_use_while_a_process_works_in_it_or_below() {
    for place in ["Lane", "Lane/sub", "Lane/sub/deeper"] {
        let dir = lane();
        let lane = dir.path().join("Lane");
        let visitor = Visitor::enter(&dir.path().join(place));
        assert_in_use(&lane);
        assert_unchanged(dir.path());
        visitor.leave();
        assert_free(&lane);
        assert_unchanged(dir.path());
    }
}

/// Fails if an open file is not noticed. It is open in the way that allows others
/// the most, deletion too.
#[test]
fn a_folder_is_in_use_while_a_file_below_is_open() {
    let dir = lane();
    let lane = dir.path().join("Lane");
    let file = File::open(lane.join("sub/deeper/file")).unwrap();
    assert_in_use(&lane);
    assert_unchanged(dir.path());
    drop(file);
    assert_free(&lane);
    assert_unchanged(dir.path());
}

/// Fails if a folder that cannot be asked about counts as free or in use, or if
/// a junction or what it leads to is renamed.
#[test]
fn what_is_no_real_folder_cannot_be_told() {
    let dir = lane();
    // Relative names, so the temporary path never needs cmd quoting.
    let output = Command::new("cmd")
        .args(["/c", "mklink", "/J", "junction", "Lane"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "mklink failed: {output:?}");
    for name in [
        "missing",
        "junction",
        "junction/sub",
        "Lane/sub/deeper/file",
    ] {
        let answer = check_in_use(&dir.path().join(name)).unwrap();
        assert!(
            matches!(answer, FolderUsage::CannotTell(_)),
            "{name}: {answer:?}"
        );
    }
    assert_eq!(names(dir.path()), ["Lane", "Lane-other", "junction"]);
    let file = dir.path().join("Lane/sub/deeper/file");
    assert_eq!(fs::read(file).unwrap(), b"content");
}
