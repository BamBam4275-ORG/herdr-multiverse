//! Descriptor-relative filesystem access for the untrusted heavy queue.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{
    fchmod, fstat, mkdirat, open, openat, renameat, statat, unlinkat, AtFlags, Dir, FileType, Mode,
    OFlags,
};
use rustix::io::Errno;

const MAX_RECORD_BYTES: u64 = 64 * 1024;

const SAFE: OFlags = OFlags::NOFOLLOW
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

#[derive(Debug)]
pub(super) struct QueueDir {
    file: File,
    relative: PathBuf,
}

impl QueueDir {
    pub(super) fn open(state: &Path, create: bool) -> io::Result<Option<Self>> {
        // The state directory is trusted; only its heavy entry and everything
        // below that entry are queue-owned. Never run recursive setup below it.
        if create {
            fs::create_dir_all(state)?;
        }
        let file = match open(
            state,
            SAFE | OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(error) => return Err(context(Path::new("."), error)),
        };
        Self {
            file,
            relative: PathBuf::new(),
        }
        .child("heavy", create)
        .map(|dir| {
            dir.map(|mut dir| {
                dir.relative = PathBuf::new();
                dir
            })
        })
    }

    pub(super) fn child(&self, name: &str, create: bool) -> io::Result<Option<Self>> {
        self.check_name(name)?;
        let relative = self.relative.join(name);
        let flags = SAFE | OFlags::RDONLY | OFlags::DIRECTORY;
        let fd = match openat(&self.file, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if create => {
                match mkdirat(&self.file, name, Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(context(&relative, error)),
                }
                openat(&self.file, name, flags, Mode::empty())
                    .map_err(|error| context(&relative, error))?
            }
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(context(&relative, error)),
        };
        let info = fstat(&fd).map_err(|error| context(&relative, error))?;
        if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
            return Err(refused(&relative, "expected a directory"));
        }
        let dir = Self {
            file: File::from(fd),
            relative,
        };
        #[cfg(test)]
        AFTER_OPEN.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(&dir.relative);
            }
        });
        if create {
            dir.make_private()?;
        }
        Ok(Some(dir))
    }

    pub(super) fn make_private(&self) -> io::Result<()> {
        fchmod(&self.file, Mode::from_raw_mode(0o700))
            .map_err(|error| context(&self.relative, error))
    }

    pub(super) fn names(&self) -> io::Result<Vec<OsString>> {
        // Give each listing its own cursor even on implementations where
        // read_from duplicates a descriptor and shares its directory offset.
        let listing = openat(
            &self.file,
            ".",
            SAFE | OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(|error| context(&self.relative, error))?;
        let entries = Dir::read_from(&listing).map_err(|error| context(&self.relative, error))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| context(&self.relative, error))?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                let name = std::ffi::OsStr::from_bytes(name);
                if name.to_str().is_none() {
                    if self.relative.as_os_str().is_empty() {
                        continue;
                    }
                    return Err(refused(
                        &self.relative.join(name),
                        "entry name is not UTF-8",
                    ));
                }
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    pub(super) fn open_file(&self, name: &str, create: bool) -> io::Result<Option<File>> {
        self.check_name(name)?;
        let relative = self.relative.join(name);
        let flags = SAFE
            | if create {
                OFlags::RDWR | OFlags::APPEND
            } else {
                OFlags::RDONLY
            };
        // Avoid XNU's concurrent non-exclusive O_CREAT race. Bound retries
        // against an actor repeatedly removing the entry.
        for _ in 0..8 {
            match openat(&self.file, name, flags, Mode::empty()) {
                Ok(fd) => match self.verify_file(name, File::from(fd))? {
                    Some(file) => return Ok(Some(file)),
                    None if create => continue,
                    None => return Ok(None),
                },
                Err(Errno::NOENT) if create => {
                    match openat(
                        &self.file,
                        name,
                        flags | OFlags::CREATE | OFlags::EXCL,
                        Mode::from_raw_mode(0o600),
                    ) {
                        Ok(fd) => match self.verify_file(name, File::from(fd))? {
                            Some(file) => return Ok(Some(file)),
                            None => continue,
                        },
                        Err(Errno::EXIST) => continue,
                        Err(error) => return Err(context(&relative, error)),
                    }
                }
                Err(Errno::NOENT) => return Ok(None),
                Err(error) => return Err(context(&relative, error)),
            }
        }
        Err(refused(&relative, "entry changed repeatedly during open"))
    }

    pub(super) fn lock_file(&self) -> io::Result<File> {
        let file = self
            .open_file("heavy.lock", true)?
            .ok_or_else(|| refused(Path::new("heavy.lock"), "lock disappeared"))?;
        fchmod(&file, Mode::from_raw_mode(0o600))
            .map_err(|error| context(Path::new("heavy.lock"), error))?;
        Ok(file)
    }

    fn verify_file(&self, name: &str, file: File) -> io::Result<Option<File>> {
        let relative = self.relative.join(name);
        #[cfg(test)]
        AFTER_FILE_OPEN.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(&relative);
            }
        });
        let info = fstat(&file).map_err(|error| context(&relative, error))?;
        let named = match statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => info,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(context(&relative, error)),
        };
        // An unlinked or replaced descriptor is stale, not hostile. In
        // particular, nlink == 1 on the fd alone could be an outside file
        // whose queue hard link was just removed. Validate the name too,
        // before chmod, writes, flock or handing the descriptor to a caller.
        if info.st_nlink == 0
            || named.st_nlink == 0
            || (info.st_dev, info.st_ino) != (named.st_dev, named.st_ino)
        {
            return Ok(None);
        }
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
            || FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
            || named.st_nlink != 1
        {
            return Err(refused(&relative, "expected a regular file with one link"));
        }
        Ok(Some(file))
    }

    pub(super) fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.open_file(name, false)? else {
            return Ok(None);
        };
        let relative = self.relative.join(name);
        if file
            .metadata()
            .map_err(|error| context(&relative, error))?
            .len()
            > MAX_RECORD_BYTES
        {
            return Err(refused(&relative, "queue record exceeds 64 KiB"));
        }
        read_record(file, &relative).map(Some)
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        // This is a refusal check, not the escape defense: unlinkat never
        // follows the final entry, even if it changes after this open.
        if self.open_file(name, false)?.is_none() {
            return Ok(());
        }
        match unlinkat(&self.file, name, AtFlags::empty()) {
            Ok(()) => Ok(()),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(context(&self.relative.join(name), error)),
        }
    }

    pub(super) fn stage(&self) -> io::Result<(String, File)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..8 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let name = format!(
                ".tmp-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            match openat(
                &self.file,
                name.as_str(),
                SAFE | OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(fd) => {
                    let Some(file) = self.verify_file(&name, File::from(fd))? else {
                        continue;
                    };
                    fchmod(&file, Mode::from_raw_mode(0o600))
                        .map_err(|error| context(&self.relative.join(&name), error))?;
                    return Ok((name, file));
                }
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(context(&self.relative.join(&name), error)),
            }
        }
        Err(refused(&self.relative, "could not create staging file"))
    }

    // The caller holds heavy.lock. Only tickets use no-replace publication;
    // holder and grant updates intentionally replace the previous record.
    pub(super) fn publish_ticket(&self, staged: &str, name: &str) -> io::Result<()> {
        self.check_name(staged)?;
        self.check_name(name)?;
        self.open_file(staged, false)?
            .ok_or_else(|| refused(&self.relative.join(staged), "staging file disappeared"))?;
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        match rustix::fs::renameat_with(
            &self.file,
            staged,
            &self.file,
            name,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return self.sync(),
            Err(error)
                if [Errno::NOSYS, Errno::INVAL, Errno::OPNOTSUPP, Errno::NOTSUP]
                    .contains(&error) => {}
            Err(error) => return Err(context(&self.relative.join(name), error)),
        }
        self.publish_ticket_fallback(staged, name)
    }

    fn publish_ticket_fallback(&self, staged: &str, name: &str) -> io::Result<()> {
        // On systems/filesystems without no-replace rename, heavy.lock
        // serializes all cooperating ticket publishers across this check and
        // rename. A hostile writer can still forge queue contents (out of
        // scope), but renameat cannot follow its target outside the queue.
        match statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(context(&self.relative.join(name), Errno::EXIST)),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(context(&self.relative.join(name), error)),
        }
        renameat(&self.file, staged, &self.file, name)
            .map_err(|error| context(&self.relative.join(name), error))?;
        self.sync()
    }

    pub(super) fn publish(&self, staged: &str, name: &str) -> io::Result<()> {
        self.check_name(staged)?;
        self.check_name(name)?;
        self.open_file(staged, false)?
            .ok_or_else(|| refused(&self.relative.join(staged), "staging file disappeared"))?;
        self.open_file(name, false)?;
        renameat(&self.file, staged, &self.file, name)
            .map_err(|error| context(&self.relative.join(name), error))?;
        self.sync()
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.open_file(name, false)?;
        let (staged, mut file) = self.stage()?;
        let result = (|| {
            file.write_all(bytes)
                .map_err(|error| context(&self.relative.join(&staged), error))?;
            file.sync_all()
                .map_err(|error| context(&self.relative.join(&staged), error))?;
            self.publish(&staged, name)
        })();
        if result.is_err() {
            let _ = self.remove(&staged);
        }
        result
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        self.file
            .sync_all()
            .map_err(|error| context(&self.relative, error))
    }

    fn check_name(&self, name: &str) -> io::Result<()> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(refused(
                &self.relative.join(name),
                "expected one entry name",
            ));
        }
        Ok(())
    }
}

fn read_record(reader: impl Read, relative: &Path) -> io::Result<Vec<u8>> {
    // The metadata check is only an early rejection. A concurrent writer
    // can grow the inode afterwards, so bound the read itself as well.
    let mut bytes = Vec::new();
    reader
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| context(relative, error))?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(refused(relative, "queue record exceeds 64 KiB"));
    }
    Ok(bytes)
}

fn context(path: &Path, error: impl Into<io::Error>) -> io::Error {
    let error = error.into();
    io::Error::new(error.kind(), format!("heavy/{}: {error}", path.display()))
}

fn refused(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("heavy/{}: {reason}", path.display()),
    )
}

#[cfg(test)]
type OpenHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_FILE_OPEN: std::cell::RefCell<Option<OpenHook>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_OPEN: std::cell::RefCell<Option<OpenHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{flock, FlockOperation};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    struct FileHook;

    impl Drop for FileHook {
        fn drop(&mut self) {
            AFTER_FILE_OPEN.with(|hook| *hook.borrow_mut() = None);
        }
    }

    #[test]
    fn removed_outside_hard_link_is_never_returned_chmodded_or_locked() {
        for entry in ["heavy.lock", "local.slot.lock", "record.json"] {
            for replace in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
                let outside = temp.path().join("canary");
                fs::write(&outside, b"keep this outside file").unwrap();
                fs::set_permissions(&outside, fs::Permissions::from_mode(0o640)).unwrap();
                let path = temp.path().join("heavy").join(entry);
                fs::hard_link(&outside, &path).unwrap();
                let before = fs::metadata(&outside).unwrap();
                let fired = Arc::new(AtomicBool::new(false));
                let observed = Arc::clone(&fired);
                AFTER_FILE_OPEN.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move |opened| {
                        if opened == Path::new(entry) && !observed.swap(true, Ordering::SeqCst) {
                            fs::remove_file(&path).unwrap();
                            if replace {
                                fs::write(&path, b"replacement queue file").unwrap();
                            }
                        }
                    }));
                });
                let _hook = FileHook;
                let file = match entry {
                    "heavy.lock" => Some(root.lock_file().unwrap()),
                    "local.slot.lock" => root.open_file(entry, true).unwrap(),
                    _ => {
                        assert!(root.open_file(entry, false).unwrap().is_none());
                        None
                    }
                };
                assert!(fired.load(Ordering::SeqCst));
                if let Some(file) = &file {
                    assert_ne!(file.metadata().unwrap().ino(), before.ino());
                    flock(file, FlockOperation::NonBlockingLockExclusive).unwrap();
                }
                let canary = File::open(&outside).unwrap();
                flock(&canary, FlockOperation::NonBlockingLockExclusive).unwrap();
                assert_eq!(
                    canary.metadata().unwrap().permissions().mode(),
                    before.permissions().mode()
                );
                assert_eq!(fs::read(&outside).unwrap(), b"keep this outside file");
            }
        }
    }

    #[test]
    fn creating_open_retries_are_bounded_when_entries_keep_vanishing() {
        let temp = tempfile::tempdir().unwrap();
        let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
        let path = temp.path().join("heavy/slot");
        let calls = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&calls);
        AFTER_FILE_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                fs::remove_file(&path).unwrap();
            }));
        });
        let _hook = FileHook;
        let error = root.open_file("slot", true).unwrap_err().to_string();
        assert!(
            error.contains("entry changed repeatedly during open"),
            "{error}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn ticket_publication_does_not_replace_existing_name() {
        for fallback in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
            let mutex = root.lock_file().unwrap();
            flock(&mutex, FlockOperation::NonBlockingLockExclusive).unwrap();
            let (staged, mut file) = root.stage().unwrap();
            file.write_all(b"new ticket").unwrap();
            root.write("ticket.json", b"existing ticket").unwrap();
            let error = if fallback {
                root.publish_ticket_fallback(&staged, "ticket.json")
            } else {
                root.publish_ticket(&staged, "ticket.json")
            }
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert!(error.to_string().contains("ticket.json"));
            assert_eq!(
                root.read("ticket.json").unwrap().unwrap(),
                b"existing ticket"
            );
            assert_eq!(root.read(&staged).unwrap().unwrap(), b"new ticket");
        }
    }

    #[test]
    fn record_reads_are_bounded_even_if_the_file_grows_after_metadata() {
        struct GrowingRecord(u64);
        impl Read for GrowingRecord {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                self.0 += bytes.len() as u64;
                assert!(
                    self.0 <= MAX_RECORD_BYTES + 1,
                    "read exceeded its byte budget"
                );
                bytes.fill(b'x');
                Ok(bytes.len())
            }
        }
        let mut reader = GrowingRecord(0);
        let error = read_record(&mut reader, Path::new("growing.json")).unwrap_err();
        assert!(error
            .to_string()
            .contains("heavy/growing.json: queue record exceeds 64 KiB"));
        assert_eq!(reader.0, MAX_RECORD_BYTES + 1);
        let at_limit = vec![b'x'; MAX_RECORD_BYTES as usize];
        assert_eq!(
            read_record(at_limit.as_slice(), Path::new("limit.json")).unwrap(),
            at_limit
        );
    }
}
