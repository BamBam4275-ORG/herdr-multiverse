//! Windows placeholders must refuse before touching caller-owned data.
#![cfg(windows)]

use std::cell::Cell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use mv_core::{atomic, lock, proc, secure_open};

type Entry = (PathBuf, bool, bool, u64, SystemTime, Vec<u8>);

fn snapshot(root: &Path) -> Vec<Entry> {
    fn walk(root: &Path, path: &Path, entries: &mut Vec<Entry>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        entries.push((
            path.strip_prefix(root).unwrap().to_owned(),
            metadata.is_dir(),
            metadata.permissions().readonly(),
            metadata.len(),
            metadata.modified().unwrap(),
            if metadata.is_file() {
                fs::read(path).unwrap()
            } else {
                Vec::new()
            },
        ));
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &entry.unwrap().path(), entries);
            }
        }
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn refused<T>(root: &Path, before: &[Entry], result: io::Result<T>) {
    let error = match result {
        Ok(_) => panic!("unported operation succeeded"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{error}");
    assert!(
        error.to_string().contains("not supported on Windows yet"),
        "{error}"
    );
    assert_eq!(snapshot(root), before);
}

fn lock_result<T>(result: Result<T, lock::LockError>) -> io::Result<T> {
    match result {
        Err(lock::LockError::Io(error)) => Err(error),
        Err(error) => panic!("expected an unsupported error: {error}"),
        Ok(value) => Ok(value),
    }
}

#[test]
fn every_filesystem_entry_point_refuses_without_changes_or_callbacks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("existing"), b"keep these bytes").unwrap();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/child"), b"keep this child").unwrap();
    let before = snapshot(root);
    for path in [root.join("existing"), root.join("missing/parent/file")] {
        refused(root, &before, atomic::write_atomic(&path, b"replace"));
        refused(
            root,
            &before,
            atomic::write_atomic_with_mode(&path, b"replace", 0o600),
        );
        let called = Cell::new(false);
        refused(
            root,
            &before,
            atomic::write_atomic_new(&path, |_| {
                called.set(true);
                Ok(())
            }),
        );
        assert!(!called.get());
        refused(
            root,
            &before,
            atomic::create_owner_read_write_only(&path, b"replace"),
        );
        refused(root, &before, atomic::open_owned_regular(&path));
        refused(root, &before, lock::open_lock_file(&path));
        refused(
            root,
            &before,
            lock_result(lock::acquire(&path, "test", Duration::ZERO)),
        );
        refused(
            root,
            &before,
            lock_result(lock::acquire_fair(&path, "test", Duration::ZERO)),
        );
        refused(
            root,
            &before,
            lock_result(lock::acquire_default(&path, "test")),
        );
        refused(
            root,
            &before,
            lock_result(lock::acquire_sidecar_preserving_parent(&path, "test")),
        );
        refused(
            root,
            &before,
            lock_result(lock::acquire_with(&path, "test", Duration::ZERO, || {
                called.set(true);
                fs::File::create(&path)
            })),
        );
        assert!(!called.get());
    }
    for path in [root.join("tree"), root.join("missing/parent")] {
        refused(
            root,
            &before,
            atomic::write_atomic_files_nofollow(&path, &[("child", b"replace", 0o600)]),
        );
        refused(root, &before, atomic::remove_dir_tree_nofollow(&path, root));
        refused(root, &before, atomic::fsync_dir(&path));
    }
    refused(
        root,
        &before,
        secure_open::open_regular(root, Path::new("existing"), "test"),
    );
    refused(
        root,
        &before,
        secure_open::open_regular(root, Path::new("missing/file"), "test"),
    );
    #[cfg(feature = "test-support")]
    {
        refused(root, &before, mv_core::test_support::private_tempdir());
        refused(
            root,
            &before,
            mv_core::test_support::private_tempdir_in(root),
        );
        refused(
            root,
            &before,
            mv_core::test_support::private_dir_all(root.join("missing/parent")),
        );
    }
}

#[test]
fn process_entry_points_refuse_before_spawning_or_invoking_callbacks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let before = snapshot(root);
    let mut command = std::process::Command::new("cmd.exe");
    command
        .args(["/D", "/C", "echo changed>created"])
        .current_dir(root);
    refused(root, &before, proc::current_uid());
    refused(root, &before, proc::GroupChild::spawn(&mut command));
    let called = Cell::new(false);
    refused(
        root,
        &before,
        proc::GroupChild::spawn_with(&mut command, |command| {
            called.set(true);
            command.spawn()
        }),
    );
    assert!(!called.get());
    refused(
        root,
        &before,
        proc::run_bounded(
            &mut command,
            Some(b"input".to_vec()),
            proc::Limits::within(Duration::ZERO),
        ),
    );
    for pid in [0, 1, std::process::id(), u32::MAX] {
        for result in [
            proc::kill_own_group_pid(pid),
            proc::own_group_leader_pid(pid).map(|_| ()),
        ] {
            let result = match result {
                Err(proc::KillOwnGroupError::Io(error)) => Err(error),
                _ => panic!("expected an unsupported error"),
            };
            refused::<()>(root, &before, result);
        }
    }
    // These operations only build values; they do not execute git or query a process.
    let mut git = proc::git_command();
    proc::clear_git_location(&mut git);
    assert_eq!(proc::git_command_at("git-test").get_program(), "git-test");
    assert_eq!(proc::git_timeout(&["status"]), proc::LONG_GIT_TIMEOUT);
    assert_eq!(proc::git_timeout(&[]), proc::GIT_TIMEOUT);
    assert_eq!(
        proc::Limits::git(Duration::ZERO).term_grace,
        proc::GIT_TERM_GRACE
    );
    assert_eq!(proc::Pid::from_raw(7).unwrap().as_raw_pid(), 7);
    assert!(proc::Pid::from_raw(0).is_none());
    assert_eq!(snapshot(root), before);
}
