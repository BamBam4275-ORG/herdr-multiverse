//! Atomic file writes on Windows: private temp file in the target's folder,
//! flush, one POSIX-style rename that is written through. The promises, and
//! where they differ from `unix.rs`, are in `docs/architecture.md`, "Atomic
//! replacement on Windows".
//!
//! Guarded multi-file writes, recursive deletion and `fsync_dir` still refuse.
//! Owned reads use the handle-relative reader and inspect ownership and
//! writing rights.
//!
//! `NamedTempFile` must not hold private data here: it ignores access lists, so
//! its files inherit whatever the folder grants.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsHandle;
use std::path::{Component, Path, Prefix};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mv_win::{Directory, NameHandle};

/// How long a rename keeps trying while another program is in the way, and how
/// long it sleeps in between. Scanners and indexers let go within this time.
const PUBLISH_WAIT: Duration = Duration::from_secs(1);
const PUBLISH_POLL: Duration = Duration::from_millis(20);

// Win32 error codes; mv-core does not depend on windows-sys.
const ACCESS_DENIED: i32 = 5;
const SHARING_VIOLATION: i32 = 32;
const DELETE_PENDING: i32 = 303;
const REPARSE_POINT_ENCOUNTERED: i32 = 4395;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic filesystem operations are not supported on Windows yet",
    )
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Write `contents` to `path` atomically, as a private file: the Windows form
/// of mode `0600`. See [`write_atomic_with_mode`].
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic_with_mode(path, contents, 0o600)
}

/// Create `path` atomically as a private file, refusing any existing entry
/// with `AlreadyExists`: a file, a folder, and a link of any kind, dangling or
/// not. `write` fills a temporary file in the same folder; an error drops that
/// file without publishing it.
///
/// The parent directory must exist. After an error nothing was published,
/// unless its text says that the new file is in place.
pub fn write_atomic_new(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    publish(path, false, write)
}

/// Write `contents` to `path` atomically: a temporary file in the same folder,
/// flushed, then renamed over `path` in one written-through step. A reader sees
/// the whole old or the whole new file, and one that has the old file open
/// keeps it.
///
/// A `mode` without any bit for group or others means private, whatever the
/// owner's bits say. Any other mode is refused with `Unsupported` before
/// anything is created. The new file always has its own private access list,
/// never that of the file it replaces.
///
/// As on Unix, a file or a link to a file under the name is replaced, also a
/// read-only one, and a link is never followed. A folder, a junction and a
/// link to a folder are refused. The folders above must be real ones on a local
/// drive: unlike on Unix, a link among them is refused too.
///
/// A program that has the target open without sharing deletion blocks this. It
/// is retried for a second, and is then an error. After an error the old file is
/// still in place, unless the text says that the new one is.
pub fn write_atomic_with_mode(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    require_private(mode)?;
    publish(path, true, |file| file.write_all(contents))
}

fn require_private(mode: u32) -> io::Result<()> {
    if mode & 0o077 == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "mode {mode:04o} gives the group or others access, which is not supported on Windows: \
             only a private file can be written, with a mode like 0600 or 0700"
        ),
    ))
}

fn publish(
    path: &Path,
    replace: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let (folder, name) = open_target_folder(path)?;
    let (mut file, temp) = Temp::create(&folder)?;
    fault(Step::Write)?;
    write(&mut file)?;
    fault(Step::Sync)?;
    file.sync_all()?;
    // Once published, a handle that may write would get in the way of readers
    // that do not share writing.
    drop(file);
    fault(Step::Rename)?;
    temp.publish(&folder, &name, replace)
}

/// The new file under its temporary name. Dropping it removes the file, unless
/// it was published.
struct Temp {
    handle: NameHandle,
    keep: bool,
}

impl Temp {
    /// `.tmp` is what readers of our folders skip and clean up on every system.
    /// The rest is as in `heavy_dir` of mv-state.
    fn create(folder: &Directory) -> io::Result<(File, Self)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..8 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let name = format!(
                ".tmp-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            match mv_win::create_unpublished_file(folder, OsStr::new(&name)) {
                Ok((file, handle)) => {
                    let temp = Self {
                        handle,
                        keep: false,
                    };
                    return Ok((file, temp));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        // Not AlreadyExists, which would be taken for an answer about the target.
        Err(io::Error::other(
            "every temporary name that was tried is taken",
        ))
    }

    fn publish(mut self, folder: &Directory, name: &OsStr, replace: bool) -> io::Result<()> {
        let deadline = Instant::now() + PUBLISH_WAIT;
        loop {
            // Microsoft documents that a folder is not replaced, but not for
            // POSIX semantics, where an empty one or a junction may be. A folder
            // that appears after this check is up to the rename.
            if replace && matches!(folder.entry_is_folder(name), Ok(Some(true))) {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("{name:?} is a folder or a link to one, and is not replaced"),
                ));
            }
            let renamed = self.handle.rename(folder, name, replace);
            let Err(error) = renamed.and_then(|()| fault(Step::Renamed)) else {
                self.keep = true;
                return Ok(());
            };
            if !matches!(
                error.raw_os_error(),
                Some(ACCESS_DENIED | SHARING_VIOLATION | DELETE_PENDING)
            ) {
                return Err(self.settle(folder, name, error));
            }
            // "Access denied" can hide an existing entry. That there is one is
            // asked, not guessed.
            if !replace && matches!(folder.entry_is_folder(name), Ok(Some(_))) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, error));
            }
            if Instant::now() >= deadline {
                return Err(blocked(&error, name));
            }
            thread::sleep(PUBLISH_POLL);
        }
    }

    /// Decide what an unexpected error means for the file. It is removed by
    /// handle, so if the rename did happen, removing it would take away the new
    /// file under its final name, with the old one already gone.
    fn settle(&mut self, folder: &Directory, name: &OsStr, error: io::Error) -> io::Error {
        if matches!(
            error.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::AlreadyExists
        ) {
            return error;
        }
        let state = match self.handle.has_name(folder, name) {
            Ok(false) => return error,
            Ok(true) => "the new file is in place, but may not survive a loss of power",
            Err(_) => "the new file may be in place, so nothing was removed",
        };
        self.keep = true;
        io::Error::new(error.kind(), format!("{state}: {error}"))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.keep {
            // As on Unix: the error that led here is the one to report.
            let _ = self.handle.discard();
        }
    }
}

fn blocked(error: &io::Error, name: &OsStr) -> io::Error {
    let kind = if error.raw_os_error() == Some(ACCESS_DENIED) {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::ResourceBusy
    };
    io::Error::new(
        kind,
        format!(
            "could not put the new file in place as {name:?} within {PUBLISH_WAIT:?}, and changed \
             nothing: another program has the old file open without sharing deletion, or its \
             access list or that of the folder forbids it: {error}"
        ),
    )
}

/// Hold the folder of `path` open, and return the last component as it was
/// written. Every folder on the way must be a real one, as for the reader in
/// `secure_open`, so that what is written here can be read there.
fn open_target_folder(path: &Path) -> io::Result<(Directory, OsString)> {
    // Split by hand: `Path` would drop a trailing separator or dot, and with
    // it change which file is meant.
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let split = units
        .iter()
        .rposition(|&unit| unit == u16::from(b'\\') || unit == u16::from(b'/'))
        .ok_or_else(|| invalid("atomic write path has no parent directory"))?;
    let name = OsString::from_wide(&units[split + 1..]);
    mv_win::check_name(&name)?;

    // Resolves a relative path and `..` by text alone, as Windows does.
    let parent = std::path::absolute(OsString::from_wide(&units[..=split]))?;
    let mut parts = parent.components();
    let drive = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return Err(invalid("network and device paths are not supported")),
        },
        _ => return Err(invalid("expected a path on a local drive")),
    };
    let mut folder = Directory::open_volume_root(drive)?;
    refuse_link(&folder)?;
    for part in parts {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => {
                folder = folder.open_directory(name).map_err(|error| {
                    if error.raw_os_error() == Some(REPARSE_POINT_ENCOUNTERED) {
                        return link_refusal();
                    }
                    error
                })?;
                refuse_link(&folder)?;
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(invalid("expected plain folder names on the way"));
            }
        }
    }
    Ok((folder, name))
}

fn refuse_link(folder: &Directory) -> io::Result<()> {
    if mv_win::reparse_tag(folder.as_handle())?.is_some() {
        return Err(link_refusal());
    }
    Ok(())
}

fn link_refusal() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "refusing a reparse point among the folders of an atomic write path",
    )
}

/// One fallible step of an atomic write, as in `unix.rs`, so that this
/// module's tests can inject a failure, or a look at the folder, just before
/// it. There is no step for the mode, which is part of creating the file.
/// `Renamed` stands for a rename that happened and still reports an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Write,
    Sync,
    Rename,
    Renamed,
}

/// Test-only fault seam called before each [`Step`]; otherwise `Ok(())`.
#[cfg(not(test))]
#[inline]
fn fault(_step: Step) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
fn fault(step: Step) -> io::Result<()> {
    tests::run_fault(step)
}

/// Open a regular single-link disk file through checked directory handles.
/// The owner must be the current user, Administrators or SYSTEM, and its ACL
/// may grant writing only to those principals. Public reading is allowed,
/// just as it is by the Unix reader. Unreadable or missing ACLs are refused.
pub fn open_owned_regular(path: &Path) -> io::Result<File> {
    let file = crate::secure_open::open_absolute_file(path, "migration target")?;
    if !mv_win::volume_facts(file.as_handle())?.enforces_access_lists {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the volume does not enforce access lists",
        ));
    }
    validate_owned_target(mv_win::write_access_facts(file.as_handle())?)?;
    Ok(file)
}

fn validate_owned_target(facts: mv_win::WriteAccessFacts) -> io::Result<()> {
    use mv_win::Owner;
    match facts.owner {
        Owner::CurrentUser | Owner::Administrators | Owner::System => {}
        Owner::Other => {
            return Err(io::Error::other(
                "migration target must be owned by the current user, Administrators or SYSTEM",
            ))
        }
    }
    if !facts.trusted_writers {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "migration target must allow writing only by the current user, Administrators or SYSTEM"));
    }
    Ok(())
}
/// Refuse before creating directories or publishing any files.
pub fn write_atomic_files_nofollow(_dir: &Path, _files: &[(&str, &[u8], u32)]) -> io::Result<()> {
    Err(unsupported())
}
/// Refuse before deleting any entry, including for a missing path.
pub fn remove_dir_tree_nofollow(_path: &Path, _root: &Path) -> io::Result<bool> {
    Err(unsupported())
}
/// Refuse rather than silently weaken the durability contract: Windows documents
/// no way to flush a folder. The atomic writes above do not need it.
pub fn fsync_dir(_dir: &Path) -> io::Result<()> {
    Err(unsupported())
}
/// Creates a brand-new file at `path` and writes `contents` to it, refusing
/// (`ErrorKind::AlreadyExists`) if anything is already there, including a
/// symlink.
///
/// The Windows form of mode `0600`: the file is owned by the current user, and
/// its protected access list names only that user, SYSTEM and Administrators.
/// Both are set at creation, not after, so there is no window where anyone
/// else can read it. A volume that does not enforce access lists is refused.
///
/// As on Unix this is not a crash-atomic write: an error can leave a partial
/// file, which is private too. If Windows did not keep the access list, the
/// error comes before anything is written, and leaves an empty file.
pub fn create_owner_read_write_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = mv_win::create_private_file(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

// The rules for the access list are tested in mv-win. These tests cover what
// this module promises on top of it.
#[cfg(test)]
mod tests {
    use super::*;
    use mv_win::{access_facts, open_for_access_query, AccessFacts, Owner};
    use std::cell::RefCell;
    use std::fs;
    use std::process::Command;

    type FaultHook = Box<dyn FnMut(Step) -> io::Result<()>>;

    thread_local! {
        static FAULT: RefCell<Option<FaultHook>> = const { RefCell::new(None) };
    }

    /// [`fault`]'s test body: run this thread's installed hook, if any.
    pub(super) fn run_fault(step: Step) -> io::Result<()> {
        FAULT.with(|hook| match hook.borrow_mut().as_mut() {
            Some(hook) => hook(step),
            None => Ok(()),
        })
    }

    /// Run `body` with `hook` called before every [`Step`] on this thread,
    /// uninstalling it afterwards even if `body` panics.
    fn with_fault<T>(
        hook: impl FnMut(Step) -> io::Result<()> + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        struct Uninstall;
        impl Drop for Uninstall {
            fn drop(&mut self) {
                FAULT.with(|hook| *hook.borrow_mut() = None);
            }
        }
        FAULT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let _uninstall = Uninstall;
        body()
    }

    fn fail_at(step: Step) -> impl FnMut(Step) -> io::Result<()> {
        move |at| {
            if at == step {
                return Err(io::Error::other(format!("injected {step:?} failure")));
            }
            Ok(())
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Every step before anything is published.
    const STEPS: [Step; 3] = [Step::Write, Step::Sync, Step::Rename];
    const MINE: AccessFacts = AccessFacts {
        owner: Owner::CurrentUser,
        private: true,
    };

    fn facts(path: &Path) -> AccessFacts {
        access_facts(open_for_access_query(path).unwrap().as_handle()).unwrap()
    }

    /// Fails if the target is touched before the rename, if a failure at any
    /// step leaves a temporary file, or if a step is never reached. Without a
    /// failure the new file is whole.
    #[test]
    fn a_failure_at_any_step_keeps_the_old_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        write_atomic(&path, b"old").unwrap();
        for step in STEPS {
            let error =
                with_fault(fail_at(step), || write_atomic(&path, b"new-and-longer")).unwrap_err();
            assert_eq!(error.to_string(), format!("injected {step:?} failure"));
            assert_eq!(fs::read(&path).unwrap(), b"old", "{step:?}");
            assert_eq!(names(dir.path()), ["store.json"], "{step:?}");
        }
        write_atomic(&path, b"new-and-longer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new-and-longer");
        assert_eq!(names(dir.path()), ["store.json"]);
    }

    /// Fails if an error after the rename removes the new file, which is then
    /// the only one, or is reported as if nothing had happened.
    #[test]
    fn an_error_after_the_rename_keeps_the_new_file_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let replaced = dir.path().join("replaced");
        let new = dir.path().join("new");
        write_atomic(&replaced, b"old").unwrap();
        let replacing = with_fault(fail_at(Step::Renamed), || write_atomic(&replaced, b"whole"));
        let creating = with_fault(fail_at(Step::Renamed), || {
            write_atomic_new(&new, |file| file.write_all(b"whole"))
        });
        for (path, result) in [(&replaced, replacing), (&new, creating)] {
            let text = result.unwrap_err().to_string();
            assert!(text.contains("the new file is in place"), "{text}");
            assert!(text.contains("injected Renamed failure"), "{text}");
            assert_eq!(fs::read(path).unwrap(), b"whole");
            assert_eq!(facts(path), MINE);
        }
        assert_eq!(names(dir.path()), ["new", "replaced"]);
    }

    /// Fails if anything appears under the name before the rename, or if a
    /// failed step or a failed callback leaves a temporary file.
    #[test]
    fn a_failure_at_any_step_of_a_new_file_publishes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        for step in STEPS {
            let error = with_fault(fail_at(step), || {
                write_atomic_new(&path, |file| file.write_all(b"whole"))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), format!("injected {step:?} failure"));
            assert!(names(dir.path()).is_empty(), "{step:?}");
        }
        let error = write_atomic_new(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("callback failure"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "callback failure");
        assert!(names(dir.path()).is_empty());
    }

    /// Fails if the temporary file is created with defaults, even if it were
    /// tightened later: it is read at every step, in a folder that grants
    /// everyone. The plain target must have that grant, so this fails too if
    /// `icacls` did not loosen the folder. Also fails if the name does not
    /// start with what the readers of our folders skip.
    #[test]
    fn the_temporary_file_is_private_at_every_step_in_a_loose_folder() {
        let dir = tempfile::tempdir().unwrap();
        let loose = loose_folder(dir.path());
        let path = loose.join("store.json");
        fs::write(&path, "old").unwrap();
        assert!(!facts(&path).private);

        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let (log, folder) = (seen.clone(), loose.clone());
        with_fault(
            move |step| {
                let names = names(&folder);
                if step == Step::Renamed {
                    assert_eq!(names, ["store.json"]);
                    return Ok(());
                }
                assert_eq!(names.len(), 2, "{names:?}");
                assert!(names[0].starts_with(".tmp"), "{names:?}");
                assert_eq!(facts(&folder.join(&names[0])), MINE, "{step:?}");
                log.borrow_mut().push(step);
                Ok(())
            },
            || write_atomic(&path, b"secret").unwrap(),
        );
        assert_eq!(*seen.borrow(), STEPS);
        assert_eq!(facts(&path), MINE);
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(names(&loose), ["store.json"]);
    }

    /// Fails if any owner bit makes a mode count as shared, or if a single bit
    /// for the group or others is accepted. The text must name the mode.
    #[test]
    fn only_modes_without_group_and_other_bits_are_private() {
        for mode in [0o600, 0o700, 0o400, 0o000] {
            require_private(mode).unwrap();
        }
        for bit in 0..6 {
            let mode = 0o600 | (1 << bit);
            let error = require_private(mode).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(
                error.to_string().contains(&format!("{mode:04o}")),
                "{error}"
            );
        }
    }

    /// A folder in `root` that grants everyone full access to what is created
    /// in it with defaults.
    fn loose_folder(root: &Path) -> std::path::PathBuf {
        fs::create_dir(root.join("loose")).unwrap();
        // S-1-1-0 is Everyone, whose name depends on the system's language.
        let output = Command::new("icacls")
            .args(["loose", "/grant", "*S-1-1-0:(OI)(CI)F"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls failed: {output:?}");
        root.join("loose")
    }

    /// Fails if the file is created with defaults, which take over the grant to
    /// everyone from the folder. The plain file must have it, so this fails too
    /// if `icacls` did not loosen the folder.
    #[test]
    fn create_owner_read_write_only_is_private_in_a_folder_open_to_everyone() {
        let dir = tempfile::tempdir().unwrap();
        let loose = loose_folder(dir.path());
        let plain = loose.join("plain");
        fs::write(&plain, "x").unwrap();
        assert!(!facts(&plain).private);

        let path = loose.join("backup");
        create_owner_read_write_only(&path, b"secret").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(facts(&path), MINE);
    }

    /// Fails if an existing file is overwritten, or if a missing folder is
    /// created on the way.
    #[test]
    fn create_owner_read_write_only_refuses_an_existing_file_and_a_missing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup");
        fs::write(&path, "keep").unwrap();
        let before = facts(&path);
        let error = create_owner_read_write_only(&path, b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        assert_eq!(facts(&path), before);

        let missing = dir.path().join("missing");
        let error = create_owner_read_write_only(&missing.join("backup"), b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(!missing.exists());
    }

    /// Fails if any untrusted owner or writer is accepted, or if the three
    /// trusted owners are not all accepted. Synthetic facts keep this policy
    /// check independent of the administrator rights on hosted Windows CI.
    #[test]
    fn owned_target_policy_requires_a_trusted_owner_and_writers() {
        for owner in [
            Owner::CurrentUser,
            Owner::Administrators,
            Owner::System,
            Owner::Other,
        ] {
            for trusted_writers in [true, false] {
                let result = validate_owned_target(mv_win::WriteAccessFacts {
                    owner,
                    trusted_writers,
                });
                assert_eq!(
                    result.is_ok(),
                    owner != Owner::Other && trusted_writers,
                    "{owner:?}, writers={trusted_writers}"
                );
            }
        }
    }
}
