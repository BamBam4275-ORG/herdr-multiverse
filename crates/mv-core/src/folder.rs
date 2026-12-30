//! A folder that is held open, for work below it that no link may redirect.
//! Windows only: on Unix the callers use `openat` and its relatives directly.
//!
//! Every name is one checked component, looked up in the held folder and never
//! by path. A reparse point of any kind (a link, a junction, a mounted folder,
//! a cloud placeholder) is refused, not followed. Replacing the folder's own
//! name meanwhile redirects nothing. `docs/architecture.md`, "Guarded folders
//! on Windows", has the reasons.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::os::windows::io::AsHandle;
use std::path::Path;

use mv_win::{Directory, DirectoryUse, DiskKind, EntryName};

use crate::atomic::{
    fault, hold_folder, link_refusal, make_private, open_real_folder, patiently, real_folder,
    refuse_link, Step, Temp,
};
use crate::secure_open::FileIdentity;

/// How often an open starts again because the entry was replaced meanwhile.
const ATTEMPTS: usize = 8;

/// What a folder below a held one is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderUse {
    /// To list it and to reach what is in it.
    Look,
    /// Also for [`Folder::make_private`].
    Manage,
}

/// What a file is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileUse {
    Read,
    /// Reading and writing. Writes go to the handle's position, so seek first.
    Update,
}

/// An existing folder, held open.
#[derive(Debug)]
pub struct Folder {
    held: Directory,
}

impl Folder {
    /// Hold an existing folder. It and every folder above it must be a real one
    /// on a local drive. This handle is only for reaching what is below:
    /// [`Self::names`] and [`Self::make_private`] need one from [`Self::child`].
    pub fn open(path: &Path) -> io::Result<Self> {
        open_real_folder(path).map(|held| Self { held })
    }

    /// [`Self::open`], creating what is missing. New folders are private; an
    /// existing one is not changed. Nothing is created behind a link.
    pub fn open_or_create(path: &Path) -> io::Result<Self> {
        hold_folder(path, DirectoryUse::Traverse, true).map(|held| Self { held })
    }

    /// Which folder this is. Compare it while both folders are held.
    pub fn identity(&self) -> io::Result<FileIdentity> {
        mv_win::file_identity(self.held.as_handle())
    }

    /// Hold the folder `name` in this one, or `None` if there is no such entry.
    /// A file or a link under the name is an error.
    pub fn child(&self, name: &str, usage: FolderUse) -> io::Result<Option<Self>> {
        let name = EntryName::new(OsStr::new(name))?;
        let usage = match usage {
            FolderUse::Look => DirectoryUse::List,
            FolderUse::Manage => DirectoryUse::Manage,
        };
        match real_folder(self.held.open_directory_for(&name, usage)) {
            Ok(held) => Ok(Some(Self { held })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// [`Self::child`], creating a missing folder, which is then private. An
    /// existing one is not changed.
    pub fn child_or_create(&self, name: &str, usage: FolderUse) -> io::Result<Self> {
        for _ in 0..ATTEMPTS {
            if let Some(child) = self.child(name, usage)? {
                return Ok(child);
            }
            match self
                .held
                .create_private_directory(&EntryName::new(OsStr::new(name))?)
            {
                Ok(_) => {}
                // Somebody else was faster, so it is an existing one.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(changing(name))
    }

    /// Make this folder private: see [`crate::private::restrict_dir`]. It must
    /// have been opened with [`FolderUse::Manage`].
    pub fn make_private(&self) -> io::Result<()> {
        make_private(&self.held)
    }

    /// Every name in the folder, in the order Windows gives them.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let names = self.held.names()?;
        Ok(names.iter().map(EntryName::to_os_string).collect())
    }

    /// Open the regular file `name`, or `None` if there is no such entry. What
    /// was opened must still have the name afterwards, and no other name:
    /// anything but a regular file with one name is an error, before a byte of
    /// it is read or changed.
    pub fn open_file(&self, name: &str, usage: FileUse) -> io::Result<Option<File>> {
        for _ in 0..ATTEMPTS {
            let opened = match usage {
                FileUse::Read => self.held.open_file(OsStr::new(name)),
                FileUse::Update => self.held.open_file_to_update(OsStr::new(name)),
            };
            let file = match opened {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(self.explain(name, error)),
            };
            if self.verify(name, &file)? {
                return Ok(Some(file));
            }
        }
        Err(changing(name))
    }

    /// Create the private file `name`. Anything that has the name already is
    /// `AlreadyExists` and stays as it is.
    pub fn create_file(&self, name: &str) -> io::Result<File> {
        mv_win::create_unpublished_file(&self.held, OsStr::new(name)).map(|(file, _)| file)
    }

    /// [`Self::open_file`] for writing, creating a missing file, which is then
    /// private. An existing one is not changed.
    pub fn open_or_create_file(&self, name: &str) -> io::Result<File> {
        for _ in 0..ATTEMPTS {
            if let Some(file) = self.open_file(name, FileUse::Update)? {
                return Ok(file);
            }
            match self.create_file(name) {
                Ok(file) if self.verify(name, &file)? => return Ok(file),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(changing(name))
    }

    /// Open the regular file `name`, creating a missing one, so that nobody else
    /// can open it to read, write or delete it until the last handle to this
    /// opening is closed, in whatever process that is. While somebody else has it
    /// open, this is Windows' sharing violation. An existing file is made private.
    ///
    /// `true` says that this call created the file. Then the handle may also be
    /// passed to [`mv_win::remove_entry`]. After an error nothing new is there.
    pub(crate) fn open_unshared(&self, name: &str) -> io::Result<(File, bool)> {
        for _ in 0..ATTEMPTS {
            let file = match self.held.open_file_unshared(OsStr::new(name)) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match self.held.create_file_unshared(OsStr::new(name)) {
                        Ok(file) => return Ok((file, true)),
                        // Somebody else was faster, so it is an existing one.
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(self.explain(name, error)),
            };
            if self.verify(name, &file)? {
                crate::lock::tighten(&file)?;
                return Ok((file, false));
            }
        }
        Err(changing(name))
    }

    /// Create a private file under a temporary name that starts with `.tmp`.
    /// It is removed with the returned [`Staged`], unless it was published.
    pub fn stage(&self) -> io::Result<(File, Staged)> {
        let (file, temp) = Temp::create(&self.held, ".tmp")?;
        let name = temp.name().to_owned();
        Ok((
            file,
            Staged {
                name,
                temp: RefCell::new(Some(temp)),
            },
        ))
    }

    /// Give a staged file its real name in one step, written through as by
    /// [`crate::atomic::write_atomic`]. Without `replace`, any existing entry is
    /// `AlreadyExists`. After an error the staged file is gone. A handle to the
    /// file, and a lock on it, stay valid.
    pub fn publish(&self, staged: &Staged, name: &str, replace: bool) -> io::Result<()> {
        mv_win::check_name(OsStr::new(name))?;
        let temp = staged.temp.borrow_mut().take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the staged file is gone already")
        })?;
        temp.publish(&self.held, OsStr::new(name), replace)
    }

    /// Remove the regular file `name`. A missing one is no error; a folder, a
    /// link or a file with a second name is, and stays.
    ///
    /// The file is removed through the very handle that was looked at. If
    /// something else takes the name after the look, that stays, and the file
    /// that was looked at goes.
    pub fn remove_file(&self, name: &str) -> io::Result<()> {
        let entry_name = EntryName::new(OsStr::new(name))?;
        for _ in 0..ATTEMPTS {
            let looked = patiently(&entry_name, || {
                fault(Step::Look)?;
                let entry = self.held.open_entry_to_remove(&entry_name)?;
                Ok(self.verify(name, &entry)?.then_some(entry))
            });
            let entry = match looked {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            // Later attempts keep this handle, so they cannot meet another file.
            return patiently(&entry_name, || {
                fault(Step::Remove)?;
                match mv_win::remove_entry(entry.as_handle()) {
                    // Somebody else removed this very file meanwhile.
                    Err(_) if matches!(mv_win::link_count(entry.as_handle()), Ok(0)) => Ok(()),
                    result => result,
                }
            });
        }
        Err(changing(name))
    }

    /// Remove whatever has the name, and for a real folder everything in it. A
    /// link of any kind is removed itself; nothing where it leads is touched. A
    /// folder is emptied and removed through the handle that proved it is one.
    ///
    /// The first entry that cannot be removed ends this, with what is left in
    /// place. An entry that is already gone is an error, too.
    pub fn remove_tree(&self, name: &OsStr) -> io::Result<()> {
        remove_tree(&self.held, &EntryName::new(name)?)
    }

    /// Whether `file` is a regular file whose only name is `name` in here.
    /// `false` means that the name was removed or given to something else.
    fn verify(&self, name: &str, file: &impl AsHandle) -> io::Result<bool> {
        refuse_link(file)?;
        let named = match self
            .held
            .open_entry_for_query(&EntryName::new(OsStr::new(name))?)
        {
            Ok(named) => named,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if mv_win::file_identity(named.as_handle())? != mv_win::file_identity(file.as_handle())? {
            return Ok(false);
        }
        if mv_win::disk_kind(file.as_handle())? != DiskKind::File {
            return Err(not_plain(name));
        }
        match mv_win::link_count(file.as_handle())? {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(not_plain(name)),
        }
    }

    /// Windows says "access denied" to an opening of a folder as a file, and
    /// has a code of its own for a link. Say what is there.
    fn explain(&self, name: &str, error: io::Error) -> io::Error {
        const REPARSE_POINT_ENCOUNTERED: i32 = 4395;
        if error.raw_os_error() == Some(REPARSE_POINT_ENCOUNTERED) {
            return link_refusal();
        }
        if matches!(self.held.entry_is_folder(OsStr::new(name)), Ok(Some(true))) {
            return not_plain(name);
        }
        error
    }
}

/// A new file under its temporary name, which it derefs to.
#[derive(Debug)]
pub struct Staged {
    name: String,
    temp: RefCell<Option<Temp>>,
}

impl Deref for Staged {
    type Target = str;

    fn deref(&self) -> &str {
        &self.name
    }
}

fn remove_tree(above: &Directory, name: &EntryName) -> io::Result<()> {
    let folder = patiently(name, || {
        let entry = above.open_entry_to_remove(name)?;
        if mv_win::reparse_tag(entry.as_handle())?.is_none()
            && mv_win::disk_kind(entry.as_handle())? == DiskKind::Directory
        {
            // Listing it takes more rights than a file might grant, so it is
            // opened again, and that handle is looked at too.
            drop(entry);
            return real_folder(above.open_directory_for(name, DirectoryUse::Remove)).map(Some);
        }
        mv_win::remove_entry(entry.as_handle()).map(|()| None)
    })?;
    let Some(folder) = folder else {
        return Ok(());
    };
    for name in folder.names()? {
        remove_tree(&folder, &name)?;
    }
    patiently(name, || mv_win::remove_entry(folder.as_handle()))
}

fn not_plain(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{name}: expected a regular file with one link"),
    )
}

fn changing(name: &str) -> io::Error {
    io::Error::other(format!("{name}: entry changed repeatedly during open"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic::{at_nth, with_fault};
    use std::fs;
    use std::io::{Read, Write};
    use std::process::Command;

    fn held(dir: &Path) -> Folder {
        let above = Folder::open(dir.parent().unwrap()).unwrap();
        let name = dir.file_name().unwrap().to_str().unwrap();
        above.child(name, FolderUse::Manage).unwrap().unwrap()
    }

    fn junction(root: &Path, name: &str, target: &Path) {
        let output = Command::new("cmd.exe")
            .current_dir(root)
            .args(["/D", "/C", "mklink", "/J", name])
            .arg(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink failed: {output:?}");
    }

    /// The canonical temporary folder without its `\\?\` prefix, so that no
    /// short name or link in `TEMP` is refused here.
    fn root(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().canonicalize().unwrap();
        path.to_str().unwrap().trim_start_matches(r"\\?\").into()
    }

    /// Fails if a missing entry is an error or is created by looking, or if
    /// what was created cannot be read back.
    #[test]
    fn creates_reads_lists_and_removes_below_the_held_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = root(&dir);
        let folder = held(&root);
        assert!(folder.child("sub", FolderUse::Look).unwrap().is_none());
        assert!(folder.open_file("file", FileUse::Read).unwrap().is_none());
        folder.remove_file("file").unwrap();
        assert!(folder.names().unwrap().is_empty());

        let sub = folder.child_or_create("sub", FolderUse::Manage).unwrap();
        let mut file = sub.open_or_create_file("file").unwrap();
        file.write_all(b"text").unwrap();
        let mut text = String::new();
        sub.open_file("file", FileUse::Read)
            .unwrap()
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "text");
        assert_eq!(sub.names().unwrap(), ["file"]);
        // Also while another handle that shares deletion is open.
        sub.remove_file("file").unwrap();
        assert!(sub.names().unwrap().is_empty());
    }

    /// Fails if a junction is followed, or if a folder or a file with a second
    /// name is handed out or removed as a plain file.
    #[test]
    fn links_folders_and_second_names_are_refused_and_stay() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = root(&dir);
        fs::write(outside.path().join("kept"), "outside").unwrap();
        junction(&root, "link", outside.path());
        fs::create_dir(root.join("folder")).unwrap();
        fs::write(root.join("one"), "text").unwrap();
        fs::hard_link(root.join("one"), root.join("two")).unwrap();

        let folder = held(&root);
        folder.child("link", FolderUse::Look).unwrap_err();
        folder
            .child_or_create("link", FolderUse::Manage)
            .unwrap_err();
        for name in ["link", "folder", "one", "two"] {
            folder.open_file(name, FileUse::Read).unwrap_err();
            folder.open_file(name, FileUse::Update).unwrap_err();
            folder.open_or_create_file(name).unwrap_err();
            folder.remove_file(name).unwrap_err();
        }
        for name in ["..", "a\\b", "a/b", "a:b", "nul", "dot."] {
            folder.open_or_create_file(name).unwrap_err();
            folder.child_or_create(name, FolderUse::Look).unwrap_err();
        }
        assert_eq!(folder.names().unwrap().len(), 4);
        assert_eq!(
            fs::read_to_string(outside.path().join("kept")).unwrap(),
            "outside"
        );
    }

    /// Fails if a file with a second name that takes the place of the entry goes
    /// in its stead: before the entry is opened it must be refused, and after the
    /// look only the file that was looked at may go. A look through one handle and
    /// a removal through another, which does not count the names, fails the first
    /// round.
    #[test]
    fn a_hard_link_that_takes_the_name_during_a_removal_stays() {
        for step in [Step::Look, Step::Remove] {
            let dir = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let root = root(&dir);
            let kept = outside.path().join("kept");
            fs::write(&kept, "outside").unwrap();
            fs::write(root.join("ticket"), "mine").unwrap();
            let folder = held(&root);
            let (base, target) = (root.clone(), kept.clone());
            let swap = move || {
                fs::rename(base.join("ticket"), base.join("moved"))?;
                fs::hard_link(&target, base.join("ticket"))
            };
            let removed = with_fault(at_nth(step, 1, swap), || folder.remove_file("ticket"));
            if step == Step::Look {
                let error = removed.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
                assert_eq!(fs::read(root.join("moved")).unwrap(), b"mine");
            } else {
                removed.unwrap();
                assert!(!root.join("moved").exists());
            }
            assert_eq!(fs::read(root.join("ticket")).unwrap(), b"outside");
            let link = File::open(&kept).unwrap();
            assert_eq!(mv_win::link_count(link.as_handle()).unwrap(), 2);
        }
    }

    /// Fails if a removal that Windows refuses at first opens the name again: by
    /// then an ordinary file has it, which nobody asked to remove.
    #[test]
    fn a_file_that_takes_the_name_between_two_removal_attempts_stays() {
        const ACCESS_DENIED: i32 = 5;
        let dir = tempfile::tempdir().unwrap();
        let root = root(&dir);
        fs::write(root.join("ticket"), "mine").unwrap();
        let folder = held(&root);
        let base = root.clone();
        let swap = move || {
            fs::rename(base.join("ticket"), base.join("moved"))?;
            fs::write(base.join("ticket"), "another")?;
            Err(io::Error::from_raw_os_error(ACCESS_DENIED))
        };
        with_fault(at_nth(Step::Remove, 1, swap), || {
            folder.remove_file("ticket")
        })
        .unwrap();
        assert!(!root.join("moved").exists());
        assert_eq!(fs::read(root.join("ticket")).unwrap(), b"another");
    }

    /// Fails if a missing folder is created behind a junction, if what is created
    /// is loose, or if an existing folder is changed.
    #[test]
    fn a_folder_is_created_on_the_way_but_not_behind_a_junction() {
        let private = |path: &Path| {
            let entry = mv_win::open_for_access_query(path).unwrap();
            mv_win::access_facts(entry.as_handle()).unwrap().private
        };
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = root(&dir);
        let leaf = root.join("one").join("two");
        let folder = Folder::open_or_create(&leaf).unwrap();
        folder.create_file("file").unwrap();
        assert!(leaf.join("file").is_file());
        assert!(private(&root.join("one")) && private(&leaf));

        fs::create_dir(root.join("loose")).unwrap();
        Folder::open_or_create(&root.join("loose")).unwrap();
        assert!(!private(&root.join("loose")));

        junction(&root, "link", outside.path());
        Folder::open_or_create(&root.join("link")).unwrap_err();
        Folder::open_or_create(&root.join("link").join("new")).unwrap_err();
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    /// Fails if removing a tree reaches through a junction, stops at a read-only
    /// file, or takes more than the one name.
    #[test]
    fn a_tree_goes_with_its_links_but_not_with_what_they_lead_to() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = root(&dir);
        fs::write(outside.path().join("kept"), "outside").unwrap();
        fs::create_dir_all(root.join("tree").join("deep")).unwrap();
        fs::write(root.join("tree").join("deep").join("file"), "x").unwrap();
        let read_only = root.join("tree").join("read-only");
        fs::write(&read_only, "x").unwrap();
        let mut permissions = fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&read_only, permissions).unwrap();
        junction(&root.join("tree"), "link", outside.path());
        junction(&root, "alone", outside.path());
        fs::write(root.join("sibling"), "x").unwrap();

        let folder = held(&root);
        for name in ["tree", "alone"] {
            folder.remove_tree(OsStr::new(name)).unwrap();
        }
        assert_eq!(folder.names().unwrap(), ["sibling"]);
        assert!(folder.remove_tree(OsStr::new("tree")).is_err());
        assert_eq!(
            fs::read_to_string(outside.path().join("kept")).unwrap(),
            "outside"
        );
    }

    /// Fails if publishing replaces when it must not, leaves a temporary file,
    /// or loses the lock that the open file has.
    #[test]
    fn a_staged_file_is_published_once_and_keeps_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let folder = held(&root(&dir));
        let (mut file, staged) = folder.stage().unwrap();
        assert!(staged.starts_with(".tmp"));
        file.write_all(b"new").unwrap();
        assert!(crate::lock::try_lock_file(&file).unwrap());
        folder.publish(&staged, "ticket", false).unwrap();
        assert_eq!(folder.names().unwrap(), ["ticket"]);
        let other = folder.open_file("ticket", FileUse::Read).unwrap().unwrap();
        assert!(crate::lock::is_file_locked(&other).unwrap());
        folder.publish(&staged, "ticket", false).unwrap_err();
        drop(file);
        // Microsoft gives no time by which a closed handle's lock is gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::lock::is_file_locked(&other).unwrap() {
            assert!(std::time::Instant::now() < deadline, "the lock stays");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let (_file, second) = folder.stage().unwrap();
        let error = folder.publish(&second, "ticket", false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(folder.names().unwrap(), ["ticket"]);
        drop(folder.stage().unwrap());
        assert_eq!(folder.names().unwrap(), ["ticket"]);
    }
}
