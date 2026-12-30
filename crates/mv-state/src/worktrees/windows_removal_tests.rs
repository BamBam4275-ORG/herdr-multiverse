//! Merging and removing lanes on Windows, with the real Git, real processes and
//! temporary repositories. No test here asks Herdr or reads a configuration.

use std::cell::RefCell;
use std::io::BufRead;
use std::os::windows::fs::OpenOptionsExt;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::process::{Child, Stdio};
use std::rc::Rc;

use super::windows::{drop_quarantined_caches, Moment, AT_MOMENT};
use super::*;
use crate::testing::{link, TempRepo};

const TASK: &str = "20260101-builder-aaaaaa";
/// Tells this test binary, started as a child, to be a [`Visitor`].
const VISITOR: &str = "MV_STATE_LANE_VISITOR";

/// Finds nothing in the way and records nothing.
struct NoPanes;

impl LaneObserver for NoPanes {
    fn check(&mut self, _: &Lane, _: bool) -> Result<()> {
        Ok(())
    }

    fn record_prune(&mut self, _: &Lane, _: &[crate::index::IndexedRecord]) -> Result<()> {
        Ok(())
    }
}

/// A project with one lane, whose task is done and whose branch is merged.
struct Fixture {
    repo: TempRepo,
    store: Worktrees,
    lane: Lane,
}

impl Fixture {
    fn new() -> Self {
        let repo = TempRepo::new();
        let store = Worktrees::new(&repo.0).unwrap();
        let lane = store.create(TASK, "HEAD").unwrap();
        let task = lane.path.join(".multiverse").join("tasks").join(TASK);
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("status"), "done\n").unwrap();
        fs::write(task.join("result.md"), "report\n").unwrap();
        Self { repo, store, lane }
    }

    fn report(&self) -> PathBuf {
        let tasks = self.repo.0.join(".multiverse").join("tasks");
        tasks.join(TASK).join("result.md")
    }

    /// Commit everything in the lane.
    fn commit(&self) {
        git(&self.lane.path, &["add", "."], None).unwrap();
        git(&self.lane.path, &["commit", "-m", "work"], None).unwrap();
    }

    /// `worktrees --prune --yes` without what the command does around it.
    fn prune(&self) -> PruneOutcome {
        let mut outcomes = self
            .store
            .prune_only(None, &mut NoPanes, false, false, true, true, &[])
            .unwrap();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        outcomes.remove(0)
    }

    #[track_caller]
    fn assert_kept(&self, expected: &str) {
        let outcome = self.prune();
        let PruneOutcome::Kept { reason, .. } = &outcome else {
            panic!("{outcome:?}");
        };
        assert!(reason.contains(expected), "{reason}");
        self.assert_untouched();
    }

    /// The lane is where it was, with its state and Git's record.
    #[track_caller]
    fn assert_untouched(&self) {
        self.store.registered(&self.lane).unwrap();
        assert_eq!(self.lane_names(), [TASK]);
        let state = self.lane.path.join(".multiverse");
        let report = state.join("tasks").join(TASK).join("result.md");
        assert_eq!(fs::read_to_string(report).unwrap(), "report\n");
        assert!(self.lane.path.join("README.md").is_file());
    }

    /// Nothing of the lane is left but what was archived.
    #[track_caller]
    fn assert_gone(&self) {
        assert!(self.lane_names().is_empty(), "{:?}", self.lane_names());
        let known = self.store.registrations().unwrap();
        assert!(!known.contains_key(&self.lane.path), "{known:?}");
        assert_eq!(fs::read_to_string(self.report()).unwrap(), "report\n");
        let copies = names(&self.repo.0.join(".multiverse").join("worktree-state"));
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(is_quarantine_of(&copies[0], TASK), "{copies:?}");
    }

    /// Everything in `.multiverse/worktrees`.
    fn lane_names(&self) -> Vec<String> {
        names(self.lane.path.parent().unwrap())
    }

    /// The lane's folder while it has another name.
    fn aside(&self) -> PathBuf {
        let names = self.lane_names();
        let name = names.iter().find(|name| name.starts_with(".mv-")).unwrap();
        self.lane.path.with_file_name(name)
    }

    fn head(&self) -> String {
        self.store.commit_at("HEAD").unwrap()
    }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[track_caller]
fn assert_removed(outcome: &PruneOutcome) {
    assert!(
        matches!(outcome, PruneOutcome::Removed { .. }),
        "{outcome:?}"
    );
}

/// Run `hook` when this thread's next removal or check reaches `moment`.
fn at(moment: Moment, hook: impl FnOnce() + 'static) {
    AT_MOMENT.with(|slot| *slot.borrow_mut() = Some((moment, Box::new(hook))));
}

#[track_caller]
fn assert_hook_ran() {
    assert!(AT_MOMENT.with(|slot| slot.borrow_mut().take()).is_none());
}

/// Run `body` and end it at `moment`, as if the process were killed: nothing
/// that it does after an error happens.
#[track_caller]
fn killed_at<T>(moment: Moment, body: impl FnOnce() -> T) {
    at(moment, || resume_unwind(Box::new("killed")));
    assert!(catch_unwind(AssertUnwindSafe(body)).is_err(), "{moment:?}");
    assert_hook_ran();
}

/// A process whose current folder is the given one.
struct Visitor(Child);

impl Visitor {
    fn enter(folder: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "worktrees::windows_removal_tests::visitor"])
            .args(["--ignored", "--nocapture"])
            .env(VISITOR, "1")
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Ends with the child's output, if it dies before it is ready.
        let ready = io::BufReader::new(child.stdout.take().unwrap())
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

#[test]
#[ignore = "child process, started only by the other tests"]
fn visitor() {
    if std::env::var_os(VISITOR).is_none() {
        return;
    }
    io::stdout().lock().write_all(b"\n@ready\n").unwrap();
    // Until the test closes this input, or is gone.
    io::stdin().read_to_end(&mut Vec::new()).unwrap();
}

/// Fails if a finished lane nobody uses stays, if its report is lost, if a
/// read-only file stops its removal, or if what a junction in it leads to is
/// touched.
#[test]
fn a_free_merged_lane_is_removed_and_nothing_behind_a_junction() {
    let f = Fixture::new();
    let outside = mv_core::test_support::private_tempdir();
    fs::write(outside.path().join("kept"), "outside").unwrap();
    let ignored = f.lane.path.join("ignored");
    fs::create_dir(&ignored).unwrap();
    link(outside.path(), &ignored.join("junction"));
    let read_only = ignored.join("read-only");
    fs::write(&read_only, "x").unwrap();
    let mut permissions = fs::metadata(&read_only).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&read_only, permissions).unwrap();

    assert_removed(&f.prune());
    f.assert_gone();
    assert_eq!(names(outside.path()), ["kept"]);
    let kept = fs::read_to_string(outside.path().join("kept")).unwrap();
    assert_eq!(kept, "outside");
}

/// Fails if a lane is removed, or left under another name, while a process has
/// it or a folder in it as its current folder, or a file in it open.
#[test]
fn a_lane_in_use_is_kept_until_nobody_uses_it() {
    let f = Fixture::new();
    let below = f.lane.path.join("ignored").join("deeper");
    fs::create_dir_all(&below).unwrap();
    for folder in [&f.lane.path, &below] {
        let visitor = Visitor::enter(folder);
        f.assert_kept("lane is in use");
        visitor.leave();
    }
    let open = File::open(f.lane.path.join("README.md")).unwrap();
    f.assert_kept("lane is in use");
    // Nothing is archived for a lane that stays.
    assert!(!f.repo.0.join(".multiverse").join("worktree-state").exists());
    drop(open);
    assert_removed(&f.prune());
    f.assert_gone();
}

/// Fails if a process that enters after the check before the removal, but before
/// its first step, does not keep the lane.
#[test]
fn the_first_step_of_the_removal_decides_for_itself() {
    let f = Fixture::new();
    let open = File::open(f.lane.path.join("README.md")).unwrap();
    let error = f
        .store
        .remove_lane(&f.lane, false, true, false, &[])
        .unwrap_err();
    assert!(error.to_string().contains("lane is in use"), "{error}");
    drop(open);
    f.assert_untouched();
}

/// Fails if a run that is killed after any step leaves something that the next
/// one does not settle, if a lane that Git still knows is not whole again, or if
/// one that Git forgot comes back.
#[test]
fn a_removal_that_was_cut_short_is_settled_by_the_next_run() {
    for (moment, comes_back) in [
        (Moment::Checking, true),
        (Moment::SetAside, true),
        (Moment::StateCopied, true),
        (Moment::StateMoved, true),
        (Moment::RecordGone, false),
    ] {
        let f = Fixture::new();
        killed_at(moment, || f.prune());
        let aside = f.aside();
        assert_eq!(
            Worktrees::task_set_aside(&aside).as_deref(),
            Some(TASK),
            "{moment:?}"
        );
        assert!(aside.join("README.md").is_file(), "{moment:?}");

        let other = ["20260101-builder-bbbbbb".to_string()];
        let lines = f.store.recover_set_aside(Some(&other)).unwrap();
        assert!(lines.is_empty(), "{moment:?}: {lines:?}");
        let lines = f.store.recover_set_aside(None).unwrap();
        assert_eq!(lines.len(), 1, "{moment:?}: {lines:?}");
        if comes_back {
            assert!(lines[0].contains("has its name back"), "{lines:?}");
            f.assert_untouched();
            assert_removed(&f.prune());
        } else {
            assert!(lines[0].contains("is deleted"), "{lines:?}");
        }
        f.assert_gone();
        let lines = f.store.recover_set_aside(None).unwrap();
        assert!(lines.is_empty(), "{moment:?}: {lines:?}");
    }

    let f = Fixture::new();
    killed_at(Moment::FolderGone, || f.prune());
    assert!(f.store.recover_set_aside(None).unwrap().is_empty());
    f.assert_gone();
    f.store.reclaim(TASK).unwrap();
}

/// Fails if a crash in the middle of the deletion is not finished, or if the
/// rests are taken for a new lane with the same task id.
#[test]
fn rests_of_an_old_lane_do_not_disturb_a_new_one() {
    let f = Fixture::new();
    killed_at(Moment::RecordGone, || f.prune());
    let aside = f.aside();
    fs::remove_file(aside.join(".git")).unwrap();
    f.store.reclaim(TASK).unwrap();
    f.store.create(TASK, "HEAD").unwrap();
    let state = f.lane.path.join(".multiverse");
    let task = state.join("tasks").join(TASK);
    fs::create_dir_all(&task).unwrap();
    fs::write(task.join("status"), "done\n").unwrap();
    fs::write(task.join("result.md"), "report\n").unwrap();
    // The new lane's removal is cut short as well.
    killed_at(Moment::SetAside, || f.prune());
    assert_eq!(f.lane_names().len(), 2);

    let lines = f.store.recover_set_aside(None).unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("has its name back"), "{lines:?}");
    assert!(lines[1].contains("is deleted"), "{lines:?}");
    f.assert_untouched();
}

/// Fails if a lane whose state is not archived is deleted because Git's record
/// of it is gone, or if something at its old path is replaced.
#[test]
fn a_lane_that_fits_no_step_is_kept_and_named() {
    let f = Fixture::new();
    killed_at(Moment::StateCopied, || f.prune());
    let aside = f.aside();
    let kept = |expected: &str| {
        let lines = f.store.recover_set_aside(None).unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("kept "), "{lines:?}");
        assert!(lines[0].contains(expected), "{lines:?}");
        assert!(aside.join("README.md").is_file());
    };
    fs::create_dir(&f.lane.path).unwrap();
    fs::write(f.lane.path.join("newcomer"), "stays").unwrap();
    kept("something else is at");
    assert_eq!(names(&f.lane.path), ["newcomer"]);
    fs::remove_file(f.lane.path.join("newcomer")).unwrap();
    fs::remove_dir(&f.lane.path).unwrap();
    git(&f.repo.0, &["worktree", "prune", "--expire", "now"], None).unwrap();
    kept("no longer has a record");

    // A mere check archived nothing, whatever is missing.
    let f = Fixture::new();
    killed_at(Moment::Checking, || f.prune());
    git(&f.repo.0, &["worktree", "prune", "--expire", "now"], None).unwrap();
    let aside = f.aside();
    fs::remove_dir_all(aside.join(".multiverse")).unwrap();
    let lines = f.store.recover_set_aside(None).unwrap();
    assert!(lines[0].starts_with("kept "), "{lines:?}");
    assert!(aside.join("README.md").is_file());
}

/// Fails if a file that is opened during the deletion makes the removal a
/// failure, is not reported by leaving the folder, or keeps it for good.
#[test]
fn a_file_opened_during_the_deletion_only_delays_it() {
    const FILE_SHARE_READ: u32 = 1;
    let f = Fixture::new();
    let held = Rc::new(RefCell::new(None));
    let lanes = f.lane.path.parent().unwrap().to_owned();
    let slot = held.clone();
    at(Moment::RecordGone, move || {
        let aside = lanes.join(&names(&lanes)[0]);
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(aside.join("README.md"));
        *slot.borrow_mut() = Some(file.unwrap());
    });
    assert_removed(&f.prune());
    assert_hook_ran();
    assert!(f.aside().join("README.md").is_file());
    let lines = f.store.recover_set_aside(None).unwrap();
    assert!(lines[0].starts_with("kept "), "{lines:?}");
    drop(held.borrow_mut().take());
    let lines = f.store.recover_set_aside(None).unwrap();
    assert!(lines[0].contains("is deleted"), "{lines:?}");
    f.assert_gone();
}

/// Fails if anything is deleted, or the lane is not put back, when its report
/// cannot be archived: before the removal, or once it has begun.
#[test]
fn a_lane_that_cannot_be_archived_is_kept_whole() {
    let f = Fixture::new();
    fs::create_dir_all(f.report().parent().unwrap()).unwrap();
    fs::write(f.report(), "another report\n").unwrap();
    f.assert_kept("rescue conflict");
    fs::remove_file(f.report()).unwrap();

    let report = f.report();
    at(Moment::SetAside, move || {
        fs::write(report, "another report\n").unwrap();
    });
    f.assert_kept("rescue conflict");
    assert_hook_ran();
    assert_eq!(fs::read_to_string(f.report()).unwrap(), "another report\n");
}

/// Fails if what is written between the checks and the first step is lost.
#[test]
fn a_late_write_keeps_the_lane() {
    let f = Fixture::new();
    let lanes = f.lane.path.parent().unwrap().to_owned();
    at(Moment::SetAside, move || {
        let aside = lanes.join(&names(&lanes)[0]);
        fs::write(aside.join("late"), "work").unwrap();
    });
    f.assert_kept("late checkout write");
    assert_hook_ran();
    assert_eq!(fs::read(f.lane.path.join("late")).unwrap(), b"work");
    fs::remove_file(f.lane.path.join("late")).unwrap();

    let lanes = f.lane.path.parent().unwrap().to_owned();
    at(Moment::SetAside, move || {
        let state = lanes.join(&names(&lanes)[0]).join(".multiverse");
        fs::write(state.join("late"), "work").unwrap();
    });
    f.assert_kept("late state write");
    assert_hook_ran();
    let late = f.lane.path.join(".multiverse").join("late");
    assert_eq!(fs::read(late).unwrap(), b"work");
}

/// Fails if a lane goes with a change or a commit that is nowhere else.
#[test]
fn uncommitted_and_unmerged_work_keeps_the_lane() {
    let f = Fixture::new();
    fs::write(f.lane.path.join("new"), "work").unwrap();
    f.assert_kept("uncommitted changes");
    f.commit();
    f.assert_kept("not merged into HEAD");
}

/// Fails if a lane goes with a repository in its state that has a commit on no
/// remote, or a stash.
#[test]
fn unpushed_and_stashed_work_in_a_lane_keeps_it() {
    let f = Fixture::new();
    let path = f.lane.path.join(".multiverse").join("nested");
    fs::create_dir(&path).unwrap();
    // Not a `TempRepo` of its own, which would delete the folder.
    let nested = std::mem::ManuallyDrop::new(TempRepo::init(path, "main"));
    // The first commit can be the very one that the project has, if both were made
    // in the same second.
    nested.fixture_git(&["commit", "--allow-empty", "-m", "only here"]);
    f.assert_kept("commit(s) and no remote");
    // Every commit is saved, and only the stash is not.
    let project = f.repo.0.to_str().unwrap();
    nested.fixture_git(&["push", project, "main:refs/heads/nested"]);
    fs::write(nested.0.join("README.md"), "changed\n").unwrap();
    nested.fixture_git(&["stash"]);
    f.assert_kept("a stash");
}

/// Fails if Git or the removal leaves out a path of more than 260 characters.
#[test]
fn long_paths_are_merged_and_removed() {
    let f = Fixture::new();
    let name = "d".repeat(60);
    let long = |folder: &str| {
        let mut path = f.lane.path.join(folder);
        (0..4).for_each(|_| path.push(&name));
        fs::create_dir_all(&path).unwrap();
        path.push("file");
        fs::write(&path, "deep\n").unwrap();
        assert!(path.as_os_str().len() > 260);
        path
    };
    let tracked = long("tracked");
    f.assert_kept("uncommitted changes");
    f.commit();
    long("ignored");
    // The merge refuses ignored files that nobody declared.
    let merged = f
        .store
        .merge(TASK, &unscanned(), &["ignored/".to_string()])
        .unwrap();
    assert_eq!(merged.sha, f.head());
    let relative = tracked.strip_prefix(&f.lane.path).unwrap();
    // The project may have its files with CR LF.
    let landed = fs::read_to_string(f.repo.0.join(relative)).unwrap();
    assert_eq!(landed.trim_end(), "deep");
    assert_removed(&f.prune());
    f.assert_gone();
}

/// A scanner that is not installed, and may be missing.
fn unscanned() -> SecretsScan {
    SecretsScan {
        gitleaks: "mv-test-no-such-gitleaks".into(),
        required: false,
        ..SecretsScan::default()
    }
}

/// Fails if a merge skips a missing scanner in silence or goes on without a
/// required one, if it takes a lane in use or with uncommitted work, or if it
/// leaves the lane under another name.
#[test]
fn a_merge_makes_every_check_first() {
    let f = Fixture::new();
    fs::write(f.lane.path.join("new"), "work").unwrap();
    let before = f.head();
    let refused = |expected: &str| {
        let error = f.store.merge(TASK, &unscanned(), &[]).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(f.head(), before);
        f.assert_untouched();
    };
    refused("uncommitted changes");
    f.commit();
    let visitor = Visitor::enter(&f.lane.path);
    refused("lane is in use");
    visitor.leave();

    let required = SecretsScan {
        required: true,
        ..unscanned()
    };
    let error = f.store.merge(TASK, &required, &[]).unwrap_err();
    assert!(matches!(error, MergeError::ScannerMissing(_)), "{error}");
    assert_eq!(f.head(), before);

    let merged = f.store.merge(TASK, &unscanned(), &[]).unwrap();
    assert!(
        merged
            .warnings
            .iter()
            .any(|line| line.contains("unscanned")),
        "{:?}",
        merged.warnings
    );
    assert_eq!(merged.sha, f.head());
    assert!(f.repo.0.join("new").is_file());
    f.assert_untouched();
}

/// Fails if a cache stays in the archived copy, if one with a repository in it
/// or a file with a cache's name goes, or if the copy looks newer afterwards.
#[test]
fn only_caches_are_dropped_from_the_archived_copy() {
    let dir = mv_core::test_support::private_tempdir();
    let copy = dir.path().join("copy");
    let task = copy.join("tasks").join(TASK);
    for folder in ["target", "node_modules"] {
        fs::create_dir_all(task.join(folder).join("deep")).unwrap();
        fs::write(task.join(folder).join("deep").join("file"), "x").unwrap();
    }
    fs::create_dir(task.join("node_modules").join(".git")).unwrap();
    fs::write(task.join("venv"), "a file").unwrap();
    fs::write(task.join("result.md"), "report").unwrap();
    let before = deep_prune_newest_mtime(&copy).unwrap();
    // So that a time that the removal renews is a later one.
    std::thread::sleep(Duration::from_millis(50));

    drop_quarantined_caches(&copy).unwrap();
    assert_eq!(names(&task), ["node_modules", "result.md", "venv"]);
    assert!(deep_prune_newest_mtime(&copy).unwrap() <= before);
}
