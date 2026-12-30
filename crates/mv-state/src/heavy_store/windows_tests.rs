//! What is different about the heavy queue on Windows.

use super::*;
use crate::testing::link;
use mv_core::test_support::private_tempdir;

fn queue(state: &Path, project: &str) -> Ticket {
    let meta = TicketMeta {
        project: Some(project.into()),
        label: "check".into(),
        ..TicketMeta::default()
    };
    enqueue(state, "local", meta).unwrap()
}

/// Fails if a slot whose suite was cut off is given out, or is hidden.
#[test]
fn a_slot_whose_suite_was_cut_off_counts_as_held() {
    let dir = private_tempdir();
    let mut ticket = queue(dir.path(), "alpha");
    // A mark that nobody can read may stand for a suite that still lives.
    fs::write(slot_path(dir.path(), "local"), "damaged").unwrap();
    let pool = &snapshot(dir.path()).unwrap().pools[0];
    assert_eq!((pool.held, pool.orphaned), (1, true));
    assert!(ticket.try_admit(1).unwrap().is_none());
    let guard = ticket.try_admit(2).unwrap().expect("slot 1 is free");
    assert!(holder_path_at(dir.path(), "local", 1).is_file());
    assert_eq!(snapshot(dir.path()).unwrap().pools[0].held, 2);
    drop(guard.into_slot());
}

/// Run `act` at each moment around the opening of one slot.
fn at_slot<T>(act: impl FnMut(windows::Moment) + 'static, body: impl FnOnce() -> T) -> T {
    struct Uninstall;
    impl Drop for Uninstall {
        fn drop(&mut self) {
            windows::AT_SLOT.with(|hook| *hook.borrow_mut() = None);
        }
    }
    windows::AT_SLOT.with(|hook| *hook.borrow_mut() = Some(Box::new(act)));
    let _uninstall = Uninstall;
    body()
}

/// Move the queue's folder away and put another one in its place: an empty one,
/// or a junction to `outside`. Windows allows it while nothing below the folder
/// is open. Fails if it does not, because the test would then prove nothing.
fn replace_heavy(state: &Path, outside: Option<&Path>) {
    let heavy = heavy_dir(state);
    fs::rename(&heavy, state.join("moved")).unwrap();
    match outside {
        Some(outside) => link(outside, &heavy),
        None => fs::create_dir(&heavy).unwrap(),
    }
}

/// Fails if a slot is looked at by path: the folder is replaced just before the
/// look, and in the replacement the slot is missing, so it would be free. If the
/// replacement stays, the answer must be an error. If the folder is back before
/// the check that follows the look, it must be the slot's own state. The slot is
/// a cut-off one, because Windows does not move a folder with an open file in it.
#[test]
fn a_look_at_a_slot_is_not_led_to_a_replaced_folder() {
    for (junction, restored) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = private_tempdir();
        let outside = private_tempdir();
        let state = dir.path().to_path_buf();
        let root = QueueDir::open(&state, true).unwrap().unwrap();
        fs::write(slot_path(&state, "local"), "damaged").unwrap();
        let name = slot_name("local", 0);
        assert!(slot_is_held(&state, &root, &name).unwrap());

        let (base, target) = (state.clone(), outside.path().to_path_buf());
        let swap = move |moment| match moment {
            windows::Moment::Before => replace_heavy(&base, junction.then_some(target.as_path())),
            windows::Moment::After if restored => {
                fs::remove_dir(heavy_dir(&base)).unwrap();
                fs::rename(base.join("moved"), heavy_dir(&base)).unwrap();
            }
            windows::Moment::After => {}
        };
        let held = at_slot(swap, || slot_is_held(&state, &root, &name));
        if restored {
            assert!(held.unwrap(), "junction: {junction}");
        } else {
            let error = held.unwrap_err();
            assert!(error.to_string().contains("replaced"), "{error}");
        }
    }
}

/// Fails if a slot is taken by path: the folder is replaced just before the slot
/// is opened, and the slot file would be created in the replacement or behind the
/// junction. Fails too if the refused attempt leaves its file in the folder that
/// was moved away, or if it takes away a slot file that was there before.
#[test]
fn a_refused_attempt_on_a_slot_leaves_no_file_anywhere() {
    for (junction, existing) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = private_tempdir();
        let outside = private_tempdir();
        let state = dir.path().to_path_buf();
        let root = QueueDir::open(&state, true).unwrap().unwrap();
        let name = slot_name("local", 0);
        if existing {
            fs::write(slot_path(&state, "local"), "").unwrap();
        }

        let (base, target) = (state.clone(), outside.path().to_path_buf());
        let swap = move |moment| {
            if moment == windows::Moment::Before {
                replace_heavy(&base, junction.then_some(target.as_path()));
            }
        };
        let error = at_slot(swap, || take_slot(&state, &root, &name)).unwrap_err();
        assert!(error.to_string().contains("replaced"), "{error}");
        for empty in [heavy_dir(&state), outside.path().to_path_buf()] {
            assert_eq!(fs::read_dir(empty).unwrap().count(), 0, "{junction}");
        }
        let kept = state.join("moved").join(&name);
        assert_eq!(kept.exists(), existing, "junction: {junction}");
    }
}

/// Fails if two projects whose names differ only in case share a grant.
#[test]
fn grants_of_names_that_differ_only_in_case_stay_apart() {
    let dir = private_tempdir();
    let hour = Duration::from_secs(3600);
    set_grant(dir.path(), "Alpha", 1, 0, hour).unwrap();
    set_grant(dir.path(), "alpha", 2, 0, hour).unwrap();
    let grants = active_grants(dir.path()).unwrap();
    assert_eq!(grants["Alpha"].local_slots, 1);
    assert_eq!(grants["alpha"].local_slots, 2);
    revoke_grant(dir.path(), "Alpha").unwrap();
    let grants = active_grants(dir.path()).unwrap();
    assert_eq!(grants.keys().collect::<Vec<_>>(), ["alpha"]);
}

/// Fails if a pool can be named after a device, or if a junction in the place of
/// any folder of the queue is followed.
#[test]
fn device_names_and_junctions_are_refused() {
    let outside = private_tempdir();
    for pool in ["nul", "con", "com1"] {
        assert!(!is_valid_pool(pool), "{pool}");
    }
    let folders = [
        PathBuf::from("heavy"),
        Path::new("heavy").join("tickets"),
        Path::new("heavy").join("tickets").join("local"),
    ];
    for folder in folders {
        let dir = private_tempdir();
        let path = dir.path().join(&folder);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        link(outside.path(), &path);
        let meta = TicketMeta {
            label: "check".into(),
            ..TicketMeta::default()
        };
        assert!(
            enqueue(dir.path(), "local", meta).is_err(),
            "{}",
            folder.display()
        );
        assert!(snapshot(dir.path()).is_err(), "{}", folder.display());
        crate::testing::unlink(&path);
    }
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}
