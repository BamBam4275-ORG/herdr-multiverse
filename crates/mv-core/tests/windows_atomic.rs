//! Atomic writes on Windows, through the public functions only. These tests
//! run in the Windows MSVC mv-core/mv-win job. Failures at each step, and the
//! access list of the temporary file, are tested beside the code.
//!
//! Hosted CI runs elevated on NTFS. Two things it cannot show: that symlinks
//! can be made without privilege, and that another user is really kept out.
//! For the second, the tests read the stored access list and never try an open
//! that should be refused.
#![cfg(windows)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{symlink_dir, symlink_file, OpenOptionsExt};
use std::os::windows::io::AsHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use mv_core::atomic::{write_atomic, write_atomic_new, write_atomic_with_mode};
use mv_core::lock::{acquire, LockError};
use mv_win::{access_facts, open_for_access_query, AccessFacts, Owner};

const CHILD_ROOT: &str = "MV_WINDOWS_ATOMIC_TEST_ROOT";
const BOUND: Duration = Duration::from_secs(15);

/// FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
const NO_DELETE_SHARING: u32 = 3;

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn assert_private(path: &Path) {
    assert_eq!(
        access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap(),
        AccessFacts {
            owner: Owner::CurrentUser,
            private: true,
        },
        "{path:?}"
    );
}

fn junction(root: &Path, name: &str, target: &str) {
    // Relative names, so the temporary path never needs cmd quoting.
    let output = Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J", name, target])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "mklink failed: {output:?}");
}

/// Two texts of different length, neither a prefix of the other, long enough
/// that a write is not one disk sector.
fn text(byte: u8) -> Vec<u8> {
    vec![byte; 50_000 + usize::from(byte) * 100]
}

fn assert_whole(contents: &[u8]) {
    assert!(
        contents == text(b'a') || contents == text(b'b'),
        "{} bytes, starting with {:?}",
        contents.len(),
        contents.first()
    );
}

/// Fails if a new or a replaced file is torn, public, or leaves a temporary
/// file, or if a private mode is refused.
#[test]
fn every_private_mode_creates_and_replaces_a_private_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    write_atomic(&path, b"first and longer").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"first and longer");
    assert_private(&path);
    for mode in [0o600, 0o700, 0o400] {
        let contents = format!("{mode:o}");
        write_atomic_with_mode(&path, contents.as_bytes(), mode).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        assert_private(&path);
        assert!(!fs::metadata(&path).unwrap().permissions().readonly());
    }
    assert_eq!(names(dir.path()), ["store.json"]);
}

/// Fails if a shared mode silently becomes private, or is refused only after
/// something happened: the missing folder would then be the error.
#[test]
fn a_mode_that_lets_others_in_is_refused_before_anything_happens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service");
    fs::write(&path, "old").unwrap();
    for mode in [0o644, 0o640, 0o755, 0o444, 0o601] {
        for path in [&path, &dir.path().join("missing/service")] {
            let error = write_atomic_with_mode(path, b"new", mode).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{error}");
            assert!(error.to_string().contains(&format!("{mode:04o}")));
        }
    }
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["service"]);
}

/// Fails if an open reader that shares deletion blocks the replace, or sees
/// the new contents through its old handle.
#[test]
fn a_reader_that_shares_deletion_keeps_the_old_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    write_atomic(&path, b"old").unwrap();
    let mut reader = File::open(&path).unwrap();
    write_atomic(&path, b"new").unwrap();
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "old");
    assert_eq!(fs::read(&path).unwrap(), b"new");
}

/// Fails if the replace goes around such a reader by deleting or copying, if
/// it gives up at once or never, or if the error does not say what is wrong.
/// The same write works as soon as the reader is gone.
#[test]
fn a_reader_that_does_not_share_deletion_blocks_for_a_bounded_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    write_atomic(&path, b"old").unwrap();
    let reader = OpenOptions::new()
        .read(true)
        .share_mode(NO_DELETE_SHARING)
        .open(&path)
        .unwrap();
    let started = Instant::now();
    let error = write_atomic(&path, b"new").unwrap_err();
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(1), "{waited:?}");
    assert!(waited < BOUND, "{waited:?}");
    assert!(
        error.to_string().contains("without sharing deletion"),
        "{error}"
    );
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["store.json"]);
    drop(reader);
    write_atomic(&path, b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
}

/// Fails if there is no retry: the reader lets go well within the second.
#[test]
fn a_reader_that_lets_go_in_time_does_not_cause_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    write_atomic(&path, b"old").unwrap();
    let reader = OpenOptions::new()
        .read(true)
        .share_mode(NO_DELETE_SHARING)
        .open(&path)
        .unwrap();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(reader);
    });
    write_atomic(&path, b"new").unwrap();
    release.join().unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
}

/// Fails if a read-only file stops the replace, which it does not on Unix, or
/// if the new file takes over the attribute.
#[test]
fn a_read_only_target_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    fs::write(&path, "old").unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    write_atomic(&path, b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    assert!(!fs::metadata(&path).unwrap().permissions().readonly());
}

/// Fails if a link is followed: what it points to would change, or be created
/// for the dangling one. Making the links needs an administrator or Developer
/// Mode; without either this test fails, it does not pass.
#[test]
fn a_file_link_is_replaced_and_never_followed() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    let nowhere = dir.path().join("nowhere");
    fs::write(&outside, "marker").unwrap();
    symlink_file(&outside, dir.path().join("link")).unwrap();
    symlink_file(&nowhere, dir.path().join("dangling")).unwrap();
    for name in ["link", "dangling"] {
        let path = dir.path().join(name);
        write_atomic(&path, b"new").unwrap();
        assert!(
            fs::symlink_metadata(&path).unwrap().is_file(),
            "{name}: still a link"
        );
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_private(&path);
    }
    assert_eq!(fs::read(&outside).unwrap(), b"marker");
    assert!(!nowhere.exists());
    assert_eq!(names(dir.path()), ["dangling", "link", "outside"]);
}

/// Fails if any folder is replaced, an empty one and the links included, if
/// the refusal waits as if a reader were in the way, or if the target of a
/// junction or a folder link is touched.
#[test]
fn a_folder_a_junction_and_a_folder_link_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("outside")).unwrap();
    fs::write(root.join("outside/marker"), "marker").unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    fs::create_dir(root.join("full")).unwrap();
    fs::write(root.join("full/child"), "child").unwrap();
    junction(root, "junction", "outside");
    symlink_dir(root.join("outside"), root.join("folder-link")).unwrap();
    let before = names(root);
    for name in ["empty", "full", "junction", "folder-link"] {
        let started = Instant::now();
        let error = write_atomic(&root.join(name), b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::IsADirectory, "{name}: {error}");
        assert!(started.elapsed() < Duration::from_secs(1), "{name}");
        assert!(fs::metadata(root.join(name)).unwrap().is_dir(), "{name}");
    }
    assert_eq!(names(root), before);
    assert_eq!(fs::read(root.join("full/child")).unwrap(), b"child");
    for name in ["outside", "junction", "folder-link"] {
        assert_eq!(names(&root.join(name)), ["marker"], "{name}");
    }
    assert_eq!(fs::read(root.join("outside/marker")).unwrap(), b"marker");
}

/// Fails if publishing a new file replaces or follows any kind of entry, or
/// if Windows' error for one of them is passed on as something else than
/// "already exists". A free name in the same folder works.
#[test]
fn a_new_file_is_refused_where_anything_exists() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("file"), "old").unwrap();
    fs::create_dir(root.join("folder")).unwrap();
    symlink_file(root.join("file"), root.join("link")).unwrap();
    symlink_file(root.join("nowhere"), root.join("dangling")).unwrap();
    symlink_dir(root.join("folder"), root.join("folder-link")).unwrap();
    junction(root, "junction", "folder");
    let before = names(root);
    for name in [
        "file",
        "folder",
        "link",
        "dangling",
        "folder-link",
        "junction",
    ] {
        let error = write_atomic_new(&root.join(name), |file| file.write_all(b"new")).unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "{name}: {error}"
        );
    }
    assert_eq!(names(root), before);
    assert_eq!(fs::read(root.join("file")).unwrap(), b"old");
    assert!(names(&root.join("folder")).is_empty());

    let free = root.join("free");
    write_atomic_new(&free, |file| {
        file.write_all(b"new")?;
        assert!(!free.exists(), "visible before it is complete");
        Ok(())
    })
    .unwrap();
    assert_eq!(fs::read(&free).unwrap(), b"new");
    assert_private(&free);
}

/// Fails if two that publish the same new name can both succeed, or if the
/// loser's text ends up in the file.
#[test]
fn only_one_of_two_writers_publishes_a_new_file() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let results = thread::scope(|scope| {
            [b'a', b'b']
                .map(|byte| {
                    let path = &path;
                    scope.spawn(move || {
                        write_atomic_new(path, |file| file.write_all(&text(byte)))
                            .map_err(|error| error.kind())
                    })
                })
                .map(|writer| writer.join().unwrap())
        });
        let winner = match results {
            [Ok(()), Err(io::ErrorKind::AlreadyExists)] => b'a',
            [Err(io::ErrorKind::AlreadyExists), Ok(())] => b'b',
            other => panic!("{other:?}"),
        };
        assert!(fs::read(&path).unwrap() == text(winner));
        assert_eq!(names(dir.path()), ["record"]);
    }
}

/// Fails if a reader ever finds the name missing or a file that is partly one
/// text and partly the other, or if two writers get in each other's way.
#[test]
fn two_writers_and_a_reader_never_see_a_mixed_or_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    write_atomic(&path, &text(b'a')).unwrap();
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let mut reads = 0;
            while !done.load(Ordering::SeqCst) {
                assert_whole(&fs::read(&path).unwrap());
                reads += 1;
            }
            reads
        });
        let writers = [b'a', b'b'].map(|byte| {
            let path = &path;
            scope.spawn(move || {
                for _ in 0..100 {
                    write_atomic(path, &text(byte)).unwrap();
                }
            })
        });
        let writers = writers.map(|writer| writer.join());
        // Before any unwrap, or a failed writer would leave the reader looping.
        done.store(true, Ordering::SeqCst);
        for writer in writers {
            writer.unwrap();
        }
        assert!(reader.join().unwrap() > 0, "nothing was read meanwhile");
    });
    assert_whole(&fs::read(&path).unwrap());
    assert_eq!(names(dir.path()), ["store.json"]);
}

/// Fails if the folder is opened by one long path without the `\\?\` form,
/// which stops at 260 characters.
#[test]
fn a_long_path_works() {
    let dir = tempfile::tempdir().unwrap();
    let mut folder = dir.path().to_owned();
    while folder.as_os_str().len() < 300 {
        folder.push("a-folder-name-of-some-length");
        fs::create_dir(&folder).unwrap();
    }
    let path = folder.join("store.json");
    write_atomic(&path, b"old").unwrap();
    write_atomic(&path, b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    write_atomic_new(&folder.join("other"), |file| file.write_all(b"x")).unwrap();
    assert_eq!(names(&folder), ["other", "store.json"]);
}

/// Fails if a junction or a folder link above the file is followed. Unix
/// follows it; here it is refused, and the marker behind it stays alone.
#[test]
fn a_link_among_the_folders_above_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("outside/sub")).unwrap();
    junction(root, "junction", "outside");
    symlink_dir(root.join("outside"), root.join("link")).unwrap();
    for folder in ["junction", "junction/sub", "link", "link/sub"] {
        let path = root.join(folder).join("store.json");
        for error in [
            write_atomic(&path, b"new").unwrap_err(),
            write_atomic_new(&path, |_| panic!("callback was called")).unwrap_err(),
        ] {
            assert_eq!(
                error.kind(),
                io::ErrorKind::PermissionDenied,
                "{folder}: {error}"
            );
            assert!(error.to_string().contains("reparse point"), "{error}");
        }
    }
    assert_eq!(names(&root.join("outside")), ["sub"]);
    assert!(names(&root.join("outside/sub")).is_empty());
}

/// Fails if a path that names no plain file on a local drive gets as far as
/// creating something, or if a missing folder is created on the way.
#[test]
fn paths_without_a_plain_name_or_a_local_folder_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut invalid: Vec<PathBuf> = [
        "",
        "store.json",
        "C:store.json",
        r"\\server\share\store.json",
        r"\\.\pipe\store.json",
    ]
    .map(PathBuf::from)
    .to_vec();
    for name in ["\\", "\\.", "\\..", "\\a:b", "\\NUL", "\\a.", "\\a?"] {
        let mut path = dir.path().as_os_str().to_owned();
        path.push(name);
        invalid.push(path.into());
    }
    for path in invalid {
        for error in [
            write_atomic(&path, b"new").unwrap_err(),
            write_atomic_new(&path, |_| panic!("callback was called")).unwrap_err(),
        ] {
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidInput,
                "{path:?}: {error}"
            );
        }
    }
    let error = write_atomic(&dir.path().join("missing/store.json"), b"new").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert!(names(dir.path()).is_empty());
}

/// Fails if writing next to a held lock file is blocked by it, or disturbs it:
/// another thread must still find the lock held afterwards.
#[test]
fn a_lock_on_another_file_in_the_folder_does_not_matter() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("fleet.lock");
    let path = dir.path().join("store.json");
    let held = acquire(&lock, "holder", BOUND).unwrap();
    write_atomic(&path, b"old").unwrap();
    write_atomic(&path, b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    let other = thread::scope(|scope| {
        scope
            .spawn(|| {
                matches!(
                    acquire(&lock, "other", Duration::from_millis(100)),
                    Err(LockError::Timeout(_))
                )
            })
            .join()
            .unwrap()
    });
    assert!(other, "the lock was lost");
    drop(held);
}

/// Not a test of its own: the process that the next test kills. It stops by
/// itself if that test is gone.
#[test]
fn atomic_process_helper() {
    let Some(root) = std::env::var_os(CHILD_ROOT) else {
        return;
    };
    let root = PathBuf::from(root);
    let started = Instant::now();
    while started.elapsed() < BOUND {
        for byte in [b'b', b'a'] {
            write_atomic(&root.join("store.json"), &text(byte)).unwrap();
        }
        // Only now, so that the kill never comes before the loop runs.
        if !root.join("ready").exists() {
            fs::write(root.join("ready"), "ready").unwrap();
        }
    }
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Fails if a process that dies while writing leaves the name missing or the
/// file partly written, or if what it leaves behind is public or has a name
/// that readers do not know as ours. The moment of death differs per round.
/// This covers the death of a process, not a loss of power.
#[test]
fn a_writer_that_is_killed_leaves_a_whole_file() {
    for round in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        write_atomic(&path, &text(b'a')).unwrap();
        let mut child = Killed(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "atomic_process_helper", "--nocapture"])
                .env(CHILD_ROOT, dir.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + BOUND;
        while !dir.path().join("ready").exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "the writer ended by itself"
            );
            assert!(Instant::now() < deadline, "the writer never started");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(3 * round));
        child.0.kill().unwrap();
        assert!(
            !child.0.wait().unwrap().success(),
            "the writer was not killed"
        );

        assert_whole(&fs::read(&path).unwrap());
        assert_private(&path);
        for name in names(dir.path()) {
            if name == "store.json" || name == "ready" {
                continue;
            }
            assert!(name.starts_with(".tmp"), "{name}");
            assert_private(&dir.path().join(name));
        }
        // What the dead writer left does not stop the next one.
        write_atomic(&path, b"next").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"next");
    }
}
