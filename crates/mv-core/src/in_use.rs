//! Whether some process uses a folder, found out by renaming it: for a moment
//! ([`check_in_use`]), or to keep it under the other name ([`set_aside`]).
//! Windows only.
//!
//! Windows documents no way to ask which processes work in a folder. It does
//! document that a process's current folder can be neither deleted, moved nor
//! renamed ([SetCurrentDirectory](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setcurrentdirectory)),
//! and that a folder with an open file anywhere below it cannot be renamed
//! ([FILE_RENAME_INFORMATION](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information)).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::io::AsHandle;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use mv_win::{Directory, DirectoryUse, EntryName};

use crate::atomic::{hold_folder, open_real_folder, real_folder};

/// How long a folder must stay in use to be called so. A virus scanner or an
/// indexer opens files for a moment.
const PATIENCE: Duration = Duration::from_secs(1);
/// How long the way back is tried. Giving up leaves the folder under another
/// name, so this is longer.
const WAY_BACK_PATIENCE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

const ACCESS_DENIED: i32 = 5;
const SHARING_VIOLATION: i32 = 32;

/// The answer of [`check_in_use`].
#[derive(Debug)]
pub enum FolderUsage {
    /// The folder could be renamed, so at that moment no process had it or a
    /// folder below it as its current folder, and none had a file below it open.
    Free,
    /// Windows refused the rename for as long as it was tried.
    InUse,
    /// The folder was not renamed, and why says nothing about its use: it is
    /// missing, a link, on a network drive, or this user may not rename it.
    CannotTell(io::Error),
}

/// The folder was renamed and could not get its name back. It is whole, under
/// the name `aside`.
#[derive(Debug, thiserror::Error)]
#[error(
    "{} was renamed to {} to see whether it is in use, and could not be renamed back: {source}. \
     Nothing was deleted; give it its old name by hand",
    .original.display(),
    .aside.display()
)]
pub struct NotRenamedBack {
    pub original: PathBuf,
    pub aside: PathBuf,
    pub source: io::Error,
}

/// Why [`set_aside`] left a folder under its name.
#[derive(Debug, thiserror::Error)]
pub enum NotSetAside {
    /// As [`FolderUsage::InUse`].
    #[error("some process uses the folder")]
    InUse,
    /// As [`FolderUsage::CannotTell`].
    #[error("cannot tell whether some process uses the folder: {0}")]
    CannotTell(io::Error),
}

/// Rename the folder `path` to `name`, beside where it is, if no process uses
/// it, and return its new path. **This is the first step of a removal**: from
/// then on nobody finds the folder under its old name.
///
/// The rename itself decides, so nothing can come between the answer and the
/// new name. What it does not see is listed at [`check_in_use`]. The folder and
/// every one above it must be real ones on a local drive. Nothing is ever
/// replaced: if something has the name `name`, this is `CannotTell`. After any
/// error the folder has its old name.
///
/// No handle stays open, because a program could not start in the folder while
/// this process holds the right to rename it. So choose a `name` that nobody
/// else would use.
pub fn set_aside(path: &Path, name: &OsStr) -> Result<PathBuf, NotSetAside> {
    let target = Target::open(path).map_err(|error| match error.raw_os_error() {
        // See `check_with`.
        Some(SHARING_VIOLATION) => NotSetAside::InUse,
        _ => NotSetAside::CannotTell(error),
    })?;
    match target.rename(name, PATIENCE) {
        Ok(()) => Ok(target.parent.join(name)),
        Err(error) => Err(match target.why_refused(error) {
            FolderUsage::CannotTell(error) => NotSetAside::CannotTell(error),
            FolderUsage::Free | FolderUsage::InUse => NotSetAside::InUse,
        }),
    }
}

/// Give a folder that [`set_aside`] renamed its old path again. It is tried for
/// ten seconds, because giving up leaves the folder under the other name.
/// Whatever has the old name by now stays, and then this is an error.
pub fn put_back(aside: &Path, original: &Path) -> Result<(), NotRenamedBack> {
    let renamed = || {
        if aside.parent() != original.parent() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a folder goes back only beside where it is",
            ));
        }
        let name = original
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Target::open(aside)?.rename(name, WAY_BACK_PATIENCE)
    };
    renamed().map_err(|source| NotRenamedBack {
        original: original.to_owned(),
        aside: aside.to_owned(),
        source,
    })
}

/// Find out whether some process uses the folder `path`, by giving it a fresh
/// name beside its own and then its own name again.
///
/// **This is for the first step of a removal, never for a status query.** For a
/// moment the folder is not under its name. A program that looks for it then does
/// not find it, or creates another one in its place, and then the folder cannot
/// go back. If this process is killed in that moment, the folder stays under a
/// name that starts with `.mv-in-use-check-`.
///
/// The answer is about that moment only: a process can enter the folder right
/// afterwards. Not seen is
///
/// - a program that has only the folder itself open and allows its removal, such
///   as one that watches it for changes,
/// - a PowerShell that went there with `Set-Location`, because that does not
///   change the current folder of its process,
/// - who uses the folder.
///
/// It and every folder above it must be a real one on a local drive. Nothing is
/// ever deleted or replaced. The folder is renamed through one handle that is
/// open the whole time, so the way back cannot meet another folder.
pub fn check_in_use(path: &Path) -> Result<FolderUsage, NotRenamedBack> {
    check_with(path, |_| {})
}

/// [`check_in_use`], with a call in between that gets the other name.
fn check_with(path: &Path, meanwhile: impl FnOnce(&Path)) -> Result<FolderUsage, NotRenamedBack> {
    let (target, aside) = match Target::open(path).and_then(|target| Ok((target, fresh_name()?))) {
        Ok(opened) => opened,
        // Asking for the right to rename it is refused while a process has it as
        // its current folder.
        Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => {
            return Ok(FolderUsage::InUse)
        }
        Err(error) => return Ok(FolderUsage::CannotTell(error)),
    };
    if let Err(error) = target.rename(&aside, PATIENCE) {
        return Ok(target.why_refused(error));
    }
    let aside = target.parent.join(aside);
    meanwhile(&aside);
    match target.rename(&target.name, WAY_BACK_PATIENCE) {
        Ok(()) => Ok(FolderUsage::Free),
        Err(source) => Err(NotRenamedBack {
            original: target.parent.join(&target.name),
            aside,
            source,
        }),
    }
}

/// The folder that is asked about, held open with the right to rename it.
struct Target {
    parent: PathBuf,
    above: Directory,
    folder: Directory,
    /// As Windows spells it, not as the caller did, or the way back would change
    /// upper and lower case.
    name: OsString,
}

impl Target {
    fn open(path: &Path) -> io::Result<Self> {
        // Resolves a relative path and `..` by text alone, as Windows does.
        let path = std::path::absolute(path)?;
        let (Some(parent), Some(given)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a folder below the root of the drive",
            ));
        };
        let above = open_real_folder(parent)?;
        let given = EntryName::new(given)?;
        let folder = patiently(PATIENCE, &[SHARING_VIOLATION], || {
            real_folder(above.open_directory_for(&given, DirectoryUse::Remove))
        })?;
        let name = std::fs::canonicalize(&path)?
            .file_name()
            .map(OsStr::to_owned)
            .unwrap_or_default();
        // The spelling came from the path, so make sure that it is this folder's.
        // This also refuses a name that the way back could not give.
        let named = above.open_entry_for_query(&EntryName::new(&name)?)?;
        if mv_win::file_identity(named.as_handle())? != mv_win::file_identity(folder.as_handle())? {
            return Err(io::Error::other("the folder was replaced meanwhile"));
        }
        Ok(Self {
            parent: parent.to_owned(),
            above,
            folder,
            name,
        })
    }

    fn rename(&self, name: &OsStr, patience: Duration) -> io::Result<()> {
        patiently(patience, &[ACCESS_DENIED, SHARING_VIOLATION], || {
            mv_win::rename_folder(&self.folder, &self.above, name)
        })
    }

    /// Windows says "access denied" both to an open file below the folder and to
    /// a user who may not create a folder beside it. So that right is asked for by
    /// itself.
    fn why_refused(&self, error: io::Error) -> FolderUsage {
        match error.raw_os_error() {
            Some(SHARING_VIOLATION) => FolderUsage::InUse,
            Some(ACCESS_DENIED) => {
                match hold_folder(&self.parent, DirectoryUse::AddFolder, false) {
                    Ok(_) => FolderUsage::InUse,
                    Err(error) => FolderUsage::CannotTell(error),
                }
            }
            _ => FolderUsage::CannotTell(error),
        }
    }
}

/// A name that nothing beside the folder has. If something does, the rename
/// fails and changes nothing.
fn fresh_name() -> io::Result<OsString> {
    let mut random = [0u8; 8];
    mv_win::fill_random(&mut random)?;
    Ok(format!(".mv-in-use-check-{:016x}", u64::from_ne_bytes(random)).into())
}

/// Repeat `attempt` while its error is one of `busy`, for at most `limit`.
fn patiently<T>(
    limit: Duration,
    busy: &[i32],
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let deadline = Instant::now() + limit;
    loop {
        match attempt() {
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(|code| busy.contains(&code))
                    && Instant::now() < deadline =>
            {
                thread::sleep(POLL);
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Fails if a folder that cannot go back is lost, if the error does not say
    /// where it is, or if what took its name is touched.
    #[test]
    fn a_folder_that_cannot_go_back_is_named_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("lane");
        fs::create_dir(&lane).unwrap();
        fs::write(lane.join("file"), "content").unwrap();
        let error = check_with(&lane, |_| {
            fs::create_dir(&lane).unwrap();
            fs::write(lane.join("newcomer"), "stays").unwrap();
        })
        .unwrap_err();
        assert_eq!(error.source.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(error.original, lane);
        assert_ne!(error.aside, lane);
        let text = error.to_string();
        for path in [&error.original, &error.aside] {
            assert!(text.contains(&path.display().to_string()), "{text}");
        }
        assert_eq!(fs::read(error.aside.join("file")).unwrap(), b"content");
        assert_eq!(fs::read(lane.join("newcomer")).unwrap(), b"stays");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// Fails if a folder in use is renamed, if one that is free is not, if the
    /// way back changes it, or if something that has either name is replaced.
    #[test]
    fn a_folder_is_set_aside_only_while_nobody_uses_it() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("Lane");
        fs::create_dir(&lane).unwrap();
        fs::write(lane.join("file"), "content").unwrap();
        let name = OsStr::new(".aside");

        let open = fs::File::open(lane.join("file")).unwrap();
        let refused = set_aside(&lane, name);
        assert!(matches!(refused, Err(NotSetAside::InUse)), "{refused:?}");
        drop(open);

        let aside = set_aside(&lane, name).unwrap();
        assert_eq!(aside, dir.path().join(name));
        assert!(!lane.exists());
        fs::create_dir(&lane).unwrap();
        fs::write(lane.join("newcomer"), "stays").unwrap();
        let taken = set_aside(&lane, name);
        assert!(
            matches!(taken, Err(NotSetAside::CannotTell(_))),
            "{taken:?}"
        );
        let error = put_back(&aside, &lane).unwrap_err();
        assert_eq!(error.source.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(lane.join("newcomer")).unwrap(), b"stays");

        fs::rename(&lane, dir.path().join("other")).unwrap();
        put_back(&aside, &lane).unwrap();
        assert!(!aside.exists());
        assert_eq!(fs::read(lane.join("file")).unwrap(), b"content");
        let missing = set_aside(&aside, OsStr::new("x"));
        assert!(
            matches!(missing, Err(NotSetAside::CannotTell(_))),
            "{missing:?}"
        );
    }

    /// Fails if somebody who opens a file while the folder is aside, as a virus
    /// scanner may, keeps it from going back.
    #[test]
    fn a_short_visit_only_delays_the_way_back() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("lane");
        fs::create_dir(&lane).unwrap();
        fs::write(lane.join("file"), "content").unwrap();
        let mut visitor = None;
        let answer = check_with(&lane, |aside| {
            let file = fs::File::open(aside.join("file")).unwrap();
            visitor = Some(thread::spawn(move || {
                // Long enough that the first attempt meets the open file.
                thread::sleep(POLL * 10);
                drop(file);
            }));
        })
        .unwrap();
        visitor.unwrap().join().unwrap();
        assert!(matches!(answer, FolderUsage::Free), "{answer:?}");
        assert_eq!(fs::read(lane.join("file")).unwrap(), b"content");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
