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
