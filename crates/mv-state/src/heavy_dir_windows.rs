//! The Windows form of `heavy_dir.rs`: the untrusted heavy queue, reached
//! through held folders only. No link of any kind is followed below the state
//! folder, and only a regular file with one name is opened.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use mv_core::folder::{FileUse, Folder, FolderUse, Staged};

const MAX_RECORD_BYTES: u64 = 64 * 1024;

#[derive(Debug)]
pub(super) struct QueueDir {
    folder: Folder,
    relative: PathBuf,
}

impl QueueDir {
    /// The state folder is trusted as on Unix, but here every folder on the way
    /// to it must be a real one, too. Nothing is created behind a link.
    pub(super) fn open(state: &Path, create: bool) -> io::Result<Option<Self>> {
        let opened = if create {
            Folder::open_or_create(state)
        } else {
            Folder::open(state)
        };
        let folder = match opened {
            Ok(folder) => folder,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !create => return Ok(None),
            Err(error) => return Err(context(Path::new("."), error)),
        };
        let state = Self {
            folder,
            relative: PathBuf::new(),
        };
        let heavy = state.child("heavy", create)?;
        Ok(heavy.map(|dir| Self {
            relative: PathBuf::new(),
            ..dir
        }))
    }

    pub(super) fn child(&self, name: &str, create: bool) -> io::Result<Option<Self>> {
        let relative = self.relative.join(name);
        let opened = if create {
            self.folder
                .child_or_create(name, FolderUse::Manage)
                .map(Some)
        } else {
            self.folder.child(name, FolderUse::Manage)
        };
        let Some(folder) = opened.map_err(|error| context(&relative, error))? else {
            return Ok(None);
        };
        let dir = Self { folder, relative };
        if create {
            dir.make_private()?;
        }
        Ok(Some(dir))
    }

    pub(super) fn make_private(&self) -> io::Result<()> {
        self.folder
            .make_private()
            .map_err(|error| context(&self.relative, error))
    }

    pub(super) fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = self
            .folder
            .names()
            .map_err(|error| context(&self.relative, error))?;
        if self.relative.as_os_str().is_empty() {
            names.retain(|name| name.to_str().is_some());
        } else if let Some(name) = names.iter().find(|name| name.to_str().is_none()) {
            return Err(refused(
                &self.relative.join(name),
                "entry name is not Unicode",
            ));
        }
        Ok(names)
    }

    /// With `create`, for writing, and private if it is new. Writes go to the
    /// handle's position.
    pub(super) fn open_file(&self, name: &str, create: bool) -> io::Result<Option<File>> {
        let opened = if create {
            self.folder.open_or_create_file(name).map(Some)
        } else {
            self.folder.open_file(name, FileUse::Read)
        };
        opened.map_err(|error| context(&self.relative.join(name), error))
    }

    pub(super) fn lock_file(&self) -> io::Result<File> {
        let file = self
            .open_file("heavy.lock", true)?
            .ok_or_else(|| refused(Path::new("heavy.lock"), "lock disappeared"))?;
        mv_core::private::restrict_open_file(&file)
            .map_err(|error| context(Path::new("heavy.lock"), error))?;
        Ok(file)
    }

    pub(super) fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.open_file(name, false)? else {
            return Ok(None);
        };
        let relative = self.relative.join(name);
        // One byte more than allowed is enough to know, however large it is.
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| context(&relative, error))?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(refused(&relative, "queue record exceeds 64 KiB"));
        }
        Ok(Some(bytes))
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        self.folder
            .remove_file(name)
            .map_err(|error| context(&self.relative.join(name), error))
    }

    pub(super) fn stage(&self) -> io::Result<(Staged, File)> {
        let (file, staged) = self
            .folder
            .stage()
            .map_err(|error| context(&self.relative, error))?;
        Ok((staged, file))
    }

    /// Never replaces an entry. The rename is written through.
    pub(super) fn publish_ticket(&self, staged: &Staged, name: &str) -> io::Result<()> {
        self.folder
            .publish(staged, name, false)
            .map_err(|error| context(&self.relative.join(name), error))
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.open_file(name, false)?;
        let (staged, mut file) = self.stage()?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| self.folder.publish(&staged, name, true))
            .map_err(|error| context(&self.relative.join(name), error))
    }

    /// The held folder itself, for the slots of `mv_core::proc::suite`.
    pub(super) fn folder(&self) -> &Folder {
        &self.folder
    }

    /// Fails unless `path` leads to this folder now, so to the one that others
    /// use. It says nothing about a later moment: what is done in the folder goes
    /// through [`Self::folder`].
    pub(super) fn check_path(&self, path: &Path) -> io::Result<()> {
        let named = mv_core::secure_open::path_identity(path)
            .map_err(|error| context(&self.relative, error))?;
        if named != self.folder.identity()? {
            return Err(refused(&self.relative, "the folder was replaced"));
        }
        Ok(())
    }
}

fn context(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("heavy/{}: {error}", path.display()))
}

fn refused(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("heavy/{}: {reason}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_core::lock::{is_file_locked, try_lock_file};
    use mv_core::test_support::private_tempdir;
    use std::fs;

    /// Fails if a ticket replaces another one, or if publishing loses its lock.
    #[test]
    fn a_ticket_is_published_locked_and_never_replaces_one() {
        let temp = private_tempdir();
        let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
        let (staged, mut file) = root.stage().unwrap();
        file.write_all(b"new ticket").unwrap();
        root.write("ticket.json", b"existing ticket").unwrap();
        let error = root.publish_ticket(&staged, "ticket.json").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("ticket.json"), "{error}");
        assert_eq!(
            root.read("ticket.json").unwrap().unwrap(),
            b"existing ticket"
        );

        let (staged, file) = root.stage().unwrap();
        assert!(try_lock_file(&file).unwrap());
        root.publish_ticket(&staged, "second.json").unwrap();
        let other = root.open_file("second.json", false).unwrap().unwrap();
        assert!(is_file_locked(&other).unwrap());
        drop(file);
    }

    /// Fails if a junction, a folder or a file with a second name is taken for a
    /// queue entry, if the error does not name it, or if anything outside
    /// changes.
    #[test]
    fn hostile_entries_are_refused_by_name_and_stay() {
        let temp = private_tempdir();
        let outside = private_tempdir();
        fs::write(outside.path().join("kept"), "outside").unwrap();
        let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
        let heavy = temp.path().join("heavy");
        crate::testing::link(outside.path(), &heavy.join("junction"));
        fs::create_dir(heavy.join("folder")).unwrap();
        fs::hard_link(outside.path().join("kept"), heavy.join("second-name")).unwrap();
        for name in ["junction", "folder", "second-name"] {
            for error in [
                root.open_file(name, false).unwrap_err(),
                root.open_file(name, true).unwrap_err(),
                root.read(name).unwrap_err(),
                root.write(name, b"x").unwrap_err(),
                root.remove(name).unwrap_err(),
            ] {
                assert!(error.to_string().contains(name), "{name}: {error}");
            }
        }
        root.child("junction", false).unwrap_err();
        root.child("junction", true).unwrap_err();
        assert_eq!(
            fs::read_to_string(outside.path().join("kept")).unwrap(),
            "outside"
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    /// Fails if work in a held folder follows its old name to another folder.
    #[test]
    fn a_replaced_folder_is_noticed_and_never_written_to() {
        let temp = private_tempdir();
        let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
        let heavy = temp.path().join("heavy");
        root.check_path(&heavy).unwrap();
        // Windows allows this while nothing below the folder is open, because the
        // handle of `root` shares deletion. If it does not, this test must fail:
        // it would prove nothing.
        fs::rename(&heavy, temp.path().join("moved")).unwrap();
        root.check_path(&heavy).unwrap_err();
        fs::create_dir(&heavy).unwrap();
        root.check_path(&heavy).unwrap_err();
        root.write("record", b"x").unwrap();
        assert!(temp.path().join("moved").join("record").is_file());
        assert_eq!(fs::read_dir(&heavy).unwrap().count(), 0);
    }

    /// Fails if the state folder, or one above it, is created behind a junction.
    #[test]
    fn a_state_folder_behind_a_junction_is_not_created() {
        let temp = private_tempdir();
        let outside = private_tempdir();
        let link = temp.path().join("link");
        crate::testing::link(outside.path(), &link);
        for state in [link.clone(), link.join("state"), link.join("a").join("b")] {
            QueueDir::open(&state, true).unwrap_err();
        }
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        crate::testing::unlink(&link);
    }

    /// Fails if a record is read past its limit.
    #[test]
    fn records_are_bounded() {
        let temp = private_tempdir();
        let root = QueueDir::open(temp.path(), true).unwrap().unwrap();
        let limit = MAX_RECORD_BYTES as usize;
        root.write("limit", &vec![b'x'; limit]).unwrap();
        assert_eq!(root.read("limit").unwrap().unwrap().len(), limit);
        root.write("above", &vec![b'x'; limit + 1]).unwrap();
        let error = root.read("above").unwrap_err();
        assert!(error.to_string().contains("exceeds 64 KiB"), "{error}");
        assert!(root.read("missing").unwrap().is_none());
    }
}
