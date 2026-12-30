//! Port of Python's `herdr.ensure_codex_trusted` (`herdr.py:234-316`),
//! called from [`crate::runner::dispatch`] immediately before a Codex
//! seat is launched.
//!
//! Codex has no launch flag that skips its own interactive
//! directory-trust prompt, so the trust entries it would otherwise ask
//! about are written straight into that seat's `CODEX_HOME/config.toml`
//! first. Existing trusted entries are left alone, a missing project
//! table is appended, and an explicit, conflicting `trust_level` refuses
//! the launch rather than silently overriding a human's prior decision.
//!
//! Python hand-splices new `[projects."<path>"]` blocks into the file's
//! text to avoid disturbing anything else in it. This port uses
//! `toml_edit::DocumentMut` instead — the same format-preserving approach
//! `mv_config::edit` already uses for `config.toml`'s own targeted
//! edits — which keeps every comment and existing table untouched and
//! only appends what is missing, without hand-rolling TOML string
//! escaping or line-splicing.

use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::runner::lane_trust::{LaneEntry, LaneRecords, Vendor};

/// Everything that can go wrong persisting Codex trust.
#[derive(Debug, thiserror::Error)]
pub enum CodexTrustError {
    /// `config.toml` exists but is not valid TOML.
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml_edit::TomlError,
    },
    /// The `projects` key (or one project's own entry) exists but is not
    /// a TOML table.
    #[error("Codex projects table in {0} is not a table")]
    NotATable(PathBuf),
    /// An existing entry for `path` has a `trust_level` other than
    /// `"trusted"` — refused rather than silently overridden.
    #[error("Codex project {path:?} is explicitly not trusted")]
    ExplicitlyUntrusted { path: PathBuf },
    /// Could not acquire the exclusive lock on `config.toml`.
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
    /// Any other filesystem failure reading or writing `config.toml`.
    #[error(transparent)]
    Io(#[from] io::Error),
}

const CONFIG_FILENAME: &str = "config.toml";

/// Persist `trust_level = "trusted"` for `worktree` and `project_root` in
/// the Codex `config.toml` under `config_dir`, creating `config_dir` if
/// it does not already exist.
///
/// Both paths are canonicalized before use, so the same worktree reached
/// two different ways (a symlinked `/tmp`, say) collapses to one entry —
/// and a reader-mode dispatch, where `worktree == project_root`, writes
/// only one. Resolves a symlinked config before locking and writing,
/// refusing a dangling link or a target that is not a regular file owned
/// by the current user. Linked stores retain their ordinary permission bits.
/// Holds an exclusive `.<target filename>.lock` beside the target for the duration
/// (`.config.toml.lock` for a regular config), so concurrent launches
/// through aliases share the same lock.
///
/// `records` is Multiverse's own record for a lane worktree, `None` for a
/// launch without one. A lane entry is recorded there before the store gets
/// it, and none is added when that fails.
///
/// Returns the lane's entry when it is Multiverse's own: added by this call,
/// or recorded by an earlier one and still as that call wrote it.
///
/// On Windows only an entry that is already there is used. A missing one is an
/// error, because the form in which Codex writes a folder there is not known.
pub fn ensure_codex_trusted(
    config_dir: &Path,
    worktree: &Path,
    project_root: &Path,
    records: Option<&LaneRecords>,
) -> Result<Option<LaneEntry>, CodexTrustError> {
    fs::create_dir_all(config_dir)?;
    let store = TrustStore::resolve(config_dir, CONFIG_FILENAME)?;
    let config_path = &store.path;
    let _guard = lock_config(config_path, mv_core::lock::LOCK_ACQUIRE_TIMEOUT)?;

    let paths = trusted_paths(project_root, worktree)?;

    store.update(|text| {
        let mut doc: DocumentMut = text.parse().map_err(|source| CodexTrustError::Parse {
            path: config_path.clone(),
            source,
        })?;

        let projects = doc
            .entry("projects")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| CodexTrustError::NotATable(config_path.clone()))?;

        let mut changed = false;
        let mut lane_entry = None;
        for path in &paths {
            let key = entry_key(projects, path)?;
            let records = records.filter(|records| records.lane() == path);
            match projects.get_mut(&key) {
                Some(item) => {
                    let project = item
                        .as_table_like_mut()
                        .ok_or_else(|| CodexTrustError::NotATable(config_path.clone()))?;
                    match project.get("trust_level").and_then(Item::as_str) {
                        Some("trusted") => {
                            lane_entry = records
                                .and_then(|records| records.known(Vendor::Codex, config_path))
                                .filter(|_| is_plain_trust(project));
                        }
                        Some(_) => {
                            return Err(CodexTrustError::ExplicitlyUntrusted { path: path.clone() })
                        }
                        None => {
                            project.insert("trust_level", Item::Value("trusted".into()));
                            changed = true;
                        }
                    }
                }
                None => {
                    refuse_new_entry("Codex", path)?;
                    if let Some(records) = records {
                        let entry = LaneEntry {
                            vendor: Vendor::Codex,
                            config_dir: fs::canonicalize(config_dir)?,
                            store: config_path.clone(),
                            lane: path.clone(),
                            decided_at: None,
                        };
                        records.add(&entry)?;
                        lane_entry = Some(entry);
                    }
                    let mut table = Table::new();
                    table.insert("trust_level", Item::Value("trusted".into()));
                    projects.insert(&key, Item::Table(table));
                    changed = true;
                }
            }
        }

        if !changed {
            return Ok((None, lane_entry));
        }

        Ok((Some(doc.to_string().into_bytes()), lane_entry))
    })
}

/// The key of the entry for `path` in a vendor's table of folders: the text of
/// the path. On Windows, where one folder has several spellings, it is the key
/// that is there and [spells](spells_on_windows) the path; two such keys are an
/// error, since they may disagree.
pub(crate) fn entry_key(entries: &dyn TableLike, path: &Path) -> io::Result<String> {
    let text = path.to_string_lossy().into_owned();
    if !cfg!(windows) {
        return Ok(text);
    }
    let keys: Vec<&str> = entries
        .iter()
        .map(|(key, _)| key)
        .filter(|key| spells_on_windows(key, &text))
        .collect();
    match keys.as_slice() {
        [] => Ok(text),
        [key] => Ok(key.to_string()),
        [one, other, ..] => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("two entries name the same folder: {one:?} and {other:?}"),
        )),
    }
}

/// Whether two texts are spellings of one absolute Windows path: with either
/// separator, with or without `\\?\` in front of a drive and a separator at the
/// end, and in any case. By text alone, so a link is another path.
pub(crate) fn spells_on_windows(one: &str, other: &str) -> bool {
    fn folded(text: &str) -> String {
        let text = text.replace('/', r"\");
        let plain = match text.strip_prefix(r"\\?\") {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
            _ => text.as_str(),
        };
        plain.trim_end_matches('\\').to_lowercase()
    }
    folded(one) == folded(other)
}

/// Refuse to add an entry for `path` on Windows. The key would have to be in the
/// form in which the vendor writes it there. That form is not known for sure,
/// and an entry in another one could be ignored, or trust something else.
pub(crate) fn refuse_new_entry(vendor: &str, path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "adding {} to the folders {vendor} trusts is not supported on Windows yet; \
                 trust it in {vendor} itself",
                path.display()
            ),
        ))
    } else {
        Ok(())
    }
}

/// Whether a project's table says it is trusted and nothing else, as
/// [`ensure_codex_trusted`] writes it.
fn is_plain_trust(project: &dyn TableLike) -> bool {
    project.len() == 1 && project.get("trust_level").and_then(Item::as_str) == Some("trusted")
}

/// Remove the lane entry [`ensure_codex_trusted`] recorded in `records`, and
/// then the record. An entry that is gone, or that says anything more than
/// what was written, is not ours: only its record goes.
///
/// `wait` bounds the wait for the store's lock. `None` only looks: it takes
/// no lock and writes nothing. Returns whether the entry was, or would be,
/// removed.
pub(crate) fn remove_codex_lane(
    records: &LaneRecords,
    entry: &LaneEntry,
    wait: Option<Duration>,
) -> Result<bool, CodexTrustError> {
    let Some(store) = TrustStore::recorded(entry, CONFIG_FILENAME)? else {
        if wait.is_some() {
            records.remove(entry)?;
        }
        return Ok(false);
    };
    let config_path = &store.path;
    let _guard = wait
        .map(|wait| lock_config(config_path, wait))
        .transpose()?;
    // Without its record, nothing says the entry is ours.
    if records.read(Vendor::Codex, config_path)?.is_none() {
        return Ok(false);
    }
    let removed = store.update(|text| -> Result<_, CodexTrustError> {
        let mut doc: DocumentMut = text.parse().map_err(|source| CodexTrustError::Parse {
            path: config_path.clone(),
            source,
        })?;
        let removed = remove_lane_entry(&mut doc, "projects", &entry.lane, is_plain_trust);
        let bytes = (wait.is_some() && removed).then(|| doc.to_string().into_bytes());
        Ok((bytes, removed))
    })?;
    if wait.is_some() {
        records.remove(entry)?;
    }
    Ok(removed)
}

/// Drop `lane`'s table from `doc[section]` when `ours` accepts it, and the
/// section with it once empty. A table with a comment is somebody else's
/// work and stays. Returns whether `doc` changed.
pub(crate) fn remove_lane_entry(
    doc: &mut DocumentMut,
    section: &str,
    lane: &Path,
    ours: impl Fn(&dyn TableLike) -> bool,
) -> bool {
    let Some(entries) = doc.get_mut(section).and_then(Item::as_table_like_mut) else {
        return false;
    };
    let key = lane.to_string_lossy();
    let removable = entries
        .get(&key)
        .is_some_and(|entry| !has_comment(entry) && entry.as_table_like().is_some_and(&ours));
    if !removable {
        return false;
    }
    entries.remove(&key);
    if entries.is_empty() && !doc.get(section).is_some_and(has_comment) {
        doc.remove(section);
    }
    true
}

/// Whether a table has a comment above its header or among its own lines.
fn has_comment(item: &Item) -> bool {
    item.as_table().is_some_and(|table| {
        let above = table.decor().prefix().and_then(|prefix| prefix.as_str());
        above.is_some_and(|text| text.contains('#')) || table.to_string().contains('#')
    })
}

/// Take the exclusive `.<filename>.lock` beside a resolved `config.toml`.
fn lock_config(
    config_path: &Path,
    wait: Duration,
) -> Result<mv_core::lock::LockGuard, CodexTrustError> {
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(config_path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", config_path.display()),
        )
    })?);
    lock_name.push(".lock");
    let lock_path = config_path.with_file_name(lock_name);
    Ok(lock_trust_store(&lock_path, "codex-trust", wait)?)
}

/// A seat's trust file, resolved through an operator's symlink. Shared with
/// [`crate::grok_trust`], whose store has the same ownership rules.
pub(crate) struct TrustStore {
    /// The file to lock, read and replace: the link's target when linked.
    pub(crate) path: PathBuf,
    linked: bool,
    source: PathBuf,
}

impl TrustStore {
    /// Resolve `filename` in the existing directory `dir`. Done before
    /// locking so aliases share the target's lock and an atomic write
    /// replaces the target, preserving the operator's link.
    pub(crate) fn resolve(dir: &Path, filename: &str) -> io::Result<Self> {
        let path = dir.join(filename);
        if !path.is_symlink() {
            return Ok(Self {
                path: fs::canonicalize(dir)?.join(filename),
                linked: false,
                source: path,
            });
        }
        let target = fs::read_link(&path)?;
        let resolved = fs::canonicalize(&path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot resolve symlink {} -> {}: {error}",
                    path.display(),
                    target.display()
                ),
            )
        })?;
        // Stat before any lock-file open or store read: a FIFO must never
        // block a launch, and an invalid target must leave no sidecars.
        let metadata = fs::symlink_metadata(&resolved)?;
        let foreign = mv_core::private::belongs_to_another_user(&resolved)?;
        validate_symlink_target(&path, &resolved, &metadata, foreign)?;
        Ok(Self {
            path: resolved,
            linked: true,
            source: path,
        })
    }

    /// The store `entry` was recorded for, or `None` when its directory is
    /// gone. Creates nothing. One that now resolves to another file is
    /// refused: nothing recorded says what that file holds.
    pub(crate) fn recorded(entry: &LaneEntry, filename: &str) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(&entry.config_dir) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        let store = Self::resolve(&entry.config_dir, filename)?;
        if store.path != entry.store {
            return Err(io::Error::other(format!(
                "trust store now resolves to {}",
                store.path.display()
            )));
        }
        Ok(Some(store))
    }

    /// A store that must not be a link, as Antigravity requires.
    pub(crate) fn unlinked(path: &Path) -> io::Result<Self> {
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::other("store has no parent"))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("store has no UTF-8 filename"))?;
        let store = Self::resolve(dir, name)?;
        if store.linked {
            return Err(io::Error::other("trust store is no longer a regular file"));
        }
        Ok(store)
    }

    /// Refuse a re-pointed link or directory before reading or publishing.
    fn check_target(&self) -> io::Result<()> {
        let current = Self::resolve(
            self.source
                .parent()
                .ok_or_else(|| io::Error::other("store has no parent"))?,
            self.source
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other("store has no UTF-8 filename"))?,
        )?;
        if current.path != self.path || current.linked != self.linked {
            return Err(io::Error::other("trust store now resolves to another file"));
        }
        Ok(())
    }

    /// Keep bytes and inode identity together: an atomic replacement with
    /// identical text is still a new source and needs a fresh edit. Missing
    /// local stores read as empty. On Unix linked stores keep their ordinary
    /// mode; local stores are written with 0600. For Windows see
    /// [`StoreAccess`].
    fn read(&self) -> io::Result<StoreSnapshot> {
        self.check_target()?;
        let mut snapshot = StoreSnapshot {
            text: String::new(),
            access: NEW_STORE_ACCESS,
            identity: None,
        };
        match mv_core::atomic::open_owned_regular(&self.path) {
            Ok(mut file) => {
                snapshot.identity = Some(store_identity(&file)?);
                snapshot.access = self.access(&file)?;
                file.read_to_string(&mut snapshot.text)?;
            }
            Err(e) if !self.linked && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.check_target()?;
        #[cfg(test)]
        publish_test_hook::run(&self.path, publish_test_hook::Event::Read);
        Ok(snapshot)
    }

    /// What a replacement of the open store must keep.
    #[cfg(unix)]
    fn access(&self, file: &fs::File) -> io::Result<StoreAccess> {
        Ok(if self.linked {
            file.metadata()?.mode() & 0o777
        } else {
            NEW_STORE_ACCESS
        })
    }

    /// What a replacement of the open store must keep.
    #[cfg(windows)]
    fn access(&self, file: &fs::File) -> io::Result<StoreAccess> {
        Ok(match mv_core::secure_open::validate_private_file(file) {
            Ok(()) => StoreAccess::Private,
            Err(error) => StoreAccess::Other(error.to_string()),
        })
    }

    /// Prepare and sync the replacement before checking the source again.
    /// Vendor CLIs need not take our lock. This narrows the lost-update
    /// window to the final check/rename itself; it does not close it.
    /// A changing source gets three attempts, without sleeping. Errors leave
    /// removal records for retry and follow the caller's trust-write policy.
    pub(crate) fn update<T, E: From<io::Error>>(
        &self,
        mut edit: impl FnMut(&str) -> Result<(Option<Vec<u8>>, T), E>,
    ) -> Result<T, E> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("store has no parent"))?;
        for _ in 0..3 {
            let source = self.read()?;
            let (bytes, result) = edit(&source.text)?;
            let Some(bytes) = bytes else {
                return Ok(result);
            };
            let replacement = Replacement::prepare(&self.path, dir, &bytes, &source)?;
            #[cfg(test)]
            publish_test_hook::run(&self.path, publish_test_hook::Event::BeforePublish);
            let current = self.read()?;
            // The path may have been replaced while the final descriptor
            // was being read. Verify it still names the inode just read.
            let identity = named_store_identity(&self.path)?;
            if current != source || identity != source.identity {
                continue;
            }
            replacement.publish(&self.path)?;
            #[cfg(test)]
            publish_test_hook::run(&self.path, publish_test_hook::Event::Published);
            // On Windows a loss of power can bring the old store back; the next
            // launch or prune then makes the same change again.
            mv_core::atomic::flush_entries(dir)?;
            return Ok(result);
        }
        Err(io::Error::other("trust store kept changing before publication; left unchanged").into())
    }
}

#[derive(PartialEq, Eq)]
struct StoreSnapshot {
    text: String,
    access: StoreAccess,
    identity: Option<StoreIdentity>,
}

/// The permission bits of the replacement.
#[cfg(unix)]
type StoreAccess = u32;
#[cfg(unix)]
const NEW_STORE_ACCESS: StoreAccess = 0o600;

/// Whether a replacement, which is always private, has the access of the store.
#[cfg(windows)]
#[derive(PartialEq, Eq)]
enum StoreAccess {
    /// It does, or there is no store yet.
    Private,
    /// It would not, for this reason.
    Other(String),
}
#[cfg(windows)]
const NEW_STORE_ACCESS: StoreAccess = StoreAccess::Private;

/// Device, inode and mode, so that a changed mode is a new source too.
#[cfg(unix)]
type StoreIdentity = (u64, u64, u32);
#[cfg(windows)]
type StoreIdentity = mv_core::secure_open::FileIdentity;

#[cfg(unix)]
fn store_identity(file: &fs::File) -> io::Result<StoreIdentity> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino(), metadata.mode()))
}

#[cfg(windows)]
fn store_identity(file: &fs::File) -> io::Result<StoreIdentity> {
    mv_core::secure_open::file_identity(file)
}

/// The identity of what the name `path` leads to now, or `None` for nothing.
#[cfg(unix)]
fn named_store_identity(path: &Path) -> io::Result<Option<StoreIdentity>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some((meta.dev(), meta.ino(), meta.mode()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The identity of what the name `path` leads to now, or `None` for nothing.
#[cfg(windows)]
fn named_store_identity(path: &Path) -> io::Result<Option<StoreIdentity>> {
    use mv_core::secure_open::{open_plain, Plain};
    match open_plain(path) {
        Ok(Plain::File(file)) => store_identity(&file).map(Some),
        Ok(Plain::Link | Plain::Directory | Plain::Other) => {
            Err(io::Error::other("trust store is no longer a regular file"))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A complete new store beside the old one, removed unless it is published.
#[cfg(unix)]
struct Replacement(tempfile::NamedTempFile);

#[cfg(unix)]
impl Replacement {
    fn prepare(_: &Path, dir: &Path, bytes: &[u8], source: &StoreSnapshot) -> io::Result<Self> {
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(bytes)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(source.access))?;
        temp.as_file().sync_all()?;
        Ok(Self(temp))
    }

    fn publish(self, path: &Path) -> io::Result<()> {
        self.0.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

/// A complete new store beside the old one, removed unless it is published.
#[cfg(windows)]
struct Replacement {
    staged: mv_core::folder::Staged,
    folder: mv_core::folder::Folder,
    /// Whether there was a store. A new one never replaces what came meanwhile.
    replaces: bool,
}

#[cfg(windows)]
impl Replacement {
    /// Refuses a store with an access list of its own: the vendor or the user
    /// chose it, and a replacement cannot take it over yet.
    fn prepare(path: &Path, dir: &Path, bytes: &[u8], source: &StoreSnapshot) -> io::Result<Self> {
        if let StoreAccess::Other(reason) = &source.access {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{} was not changed: keeping the access list of an existing file when it \
                     is replaced is not supported on Windows yet ({reason})",
                    path.display()
                ),
            ));
        }
        let folder = mv_core::folder::Folder::open(dir)?;
        let (mut file, staged) = folder.stage()?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(Self {
            staged,
            folder,
            replaces: source.identity.is_some(),
        })
    }

    fn publish(self, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("store has no UTF-8 filename"))?;
        self.folder.publish(&self.staged, name, self.replaces)
    }
}

/// Per-thread deterministic seam, shared by all vendor tests. The guard
/// clears the hook even if an assertion unwinds; parallel tests are isolated.
#[cfg(test)]
pub(crate) mod publish_test_hook {
    use std::cell::RefCell;
    use std::path::Path;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Event {
        Read,
        BeforePublish,
        Published,
    }
    type Hook = Box<dyn FnMut(&Path, Event)>;
    thread_local! { static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) }; }

    pub(crate) struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            HOOK.with(|hook| *hook.borrow_mut() = None);
        }
    }
    pub(crate) fn install(hook: impl FnMut(&Path, Event) + 'static) -> Guard {
        HOOK.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(hook));
        });
        Guard
    }
    pub(super) fn run(path: &Path, event: Event) {
        HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(path, event);
            }
        });
    }
}

/// Take a trust store's exclusive lock, waiting up to `wait`. The lock file's
/// parent can belong to the operator, so acquiring it must never change its
/// permissions.
pub(crate) fn lock_trust_store(
    lock_path: &Path,
    name: &str,
    wait: Duration,
) -> Result<mv_core::lock::LockGuard, mv_core::lock::LockError> {
    mv_core::lock::acquire_with(lock_path, name, wait, || {
        mv_core::lock::open_lock_file(lock_path)
    })
}

/// The canonical paths a launch needs trusted: the project root, then the
/// worktree unless it is the same directory.
pub(crate) fn trusted_paths(project_root: &Path, worktree: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = vec![fs::canonicalize(project_root)?];
    let worktree = fs::canonicalize(worktree)?;
    if !paths.contains(&worktree) {
        paths.push(worktree);
    }
    Ok(paths)
}

pub(crate) fn validate_symlink_target(
    link: &Path,
    target: &Path,
    metadata: &fs::Metadata,
    foreign: bool,
) -> io::Result<()> {
    if !metadata.is_file() || foreign {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} -> {}: trust store target must be a regular file you own",
                link.display(),
                target.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn adds_entries_for_both_paths_without_disturbing_unrelated_content() {
        let home = mv_core::test_support::private_tempdir();
        let config_path = home.path().join("config.toml");
        let existing = mv_core::test_support::private_tempdir();
        let existing_resolved = fs::canonicalize(existing.path()).unwrap();
        fs::write(
            &config_path,
            format!(
                "model = \"preserve-me\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                existing_resolved.display()
            ),
        )
        .unwrap();

        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(home.path(), lane.path(), project.path(), None).unwrap();

        let rendered = fs::read_to_string(&config_path).unwrap();
        assert!(rendered.contains("model = \"preserve-me\""));
        let doc: DocumentMut = rendered.parse().unwrap();
        let projects = doc["projects"].as_table().unwrap();
        for path in [existing.path(), project.path(), lane.path()] {
            let resolved = fs::canonicalize(path).unwrap();
            let key = resolved.to_string_lossy().into_owned();
            assert_eq!(
                projects[key.as_str()]["trust_level"].as_str(),
                Some("trusted"),
                "{key} missing or untrusted in {rendered}"
            );
        }
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn a_second_call_is_a_byte_identical_no_op() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(home.path(), lane.path(), project.path(), None).unwrap();
        let first = fs::read(home.path().join("config.toml")).unwrap();
        ensure_codex_trusted(home.path(), lane.path(), project.path(), None).unwrap();
        let second = fs::read(home.path().join("config.toml")).unwrap();

        assert_eq!(first, second);
    }

    /// Card `20261229-b-fce3b7`. Revert: drop the comment, extra-key or
    /// record check and an entry somebody else owns goes with the lane.
    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn a_removed_lane_loses_only_its_own_recorded_plain_entry() {
        let home = mv_core::test_support::private_tempdir();
        let config_path = home.path().join("config.toml");
        fs::write(&config_path, "# kept\nmodel = \"x\"\n").unwrap();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();
        let lane = fs::canonicalize(lane.path()).unwrap();
        let state = mv_core::test_support::private_tempdir();
        let state = fs::canonicalize(state.path()).unwrap();
        let records = LaneRecords::for_test(&state, &lane);
        let trust = |root: &Path| {
            ensure_codex_trusted(home.path(), &lane, root, Some(&records))
                .unwrap()
                .unwrap()
        };
        let remove = |entry: &LaneEntry| {
            remove_codex_lane(&records, entry, Some(Duration::from_secs(30))).unwrap()
        };

        // A lane pre-trusted alone, then taken back, leaves no trace.
        let entry = trust(&lane);
        assert!(fs::read_to_string(&config_path)
            .unwrap()
            .contains(&*lane.to_string_lossy()));
        assert!(remove(&entry));
        assert_eq!(
            fs::read_to_string(&config_path).unwrap(),
            "# kept\nmodel = \"x\"\n"
        );
        assert!(!remove(&entry), "its record went with it");

        // The project root's entry outlives the lane's.
        ensure_codex_trusted(home.path(), project.path(), project.path(), None).unwrap();
        let without_lane = fs::read(&config_path).unwrap();
        let entry = trust(project.path());
        assert!(remove(&entry));
        assert_eq!(fs::read(&config_path).unwrap(), without_lane);

        // An entry holding anything else is not Multiverse's any more.
        let header = format!("[projects.\"{}\"]", lane.display());
        for edited in [
            format!("{header}\ntrust_level = \"trusted\"\nnote = \"mine\"\n"),
            format!("{header}\ntrust_level = \"untrusted\"\n"),
            format!("# mine\n{header}\ntrust_level = \"trusted\"\n"),
            format!("{header}\ntrust_level = \"trusted\" # mine\n"),
        ] {
            fs::write(&config_path, "").unwrap();
            let entry = trust(&lane);
            fs::write(&config_path, &edited).unwrap();
            assert!(!remove(&entry), "{edited}");
            assert_eq!(fs::read_to_string(&config_path).unwrap(), edited);
        }
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn a_reader_dispatch_with_one_path_adds_exactly_one_entry() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(home.path(), project.path(), project.path(), None).unwrap();

        let rendered = fs::read_to_string(home.path().join("config.toml")).unwrap();
        let doc: DocumentMut = rendered.parse().unwrap();
        assert_eq!(doc["projects"].as_table().unwrap().len(), 1);
    }

    #[test]
    fn refuses_an_explicit_untrusted_entry_rather_than_overriding_it() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        fs::write(
            home.path().join("config.toml"),
            format!(
                "[projects.'{}']\ntrust_level = \"untrusted\"\n",
                fs::canonicalize(project.path()).unwrap().display()
            ),
        )
        .unwrap();

        let err =
            ensure_codex_trusted(home.path(), project.path(), project.path(), None).unwrap_err();
        assert!(matches!(err, CodexTrustError::ExplicitlyUntrusted { .. }));
        // Refused before any write — the file on disk is untouched.
        let rendered = fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(rendered.contains("\"untrusted\""));
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn creates_config_dir_and_file_when_neither_exists() {
        let home = mv_core::test_support::private_tempdir();
        let config_dir = home.path().join("nested").join("codex-home");
        let project = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(&config_dir, project.path(), project.path(), None).unwrap();

        assert!(config_dir.join("config.toml").exists());
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_store_updates_target_and_preserves_link_and_modes() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = mv_core::test_support::private_tempdir();
        let home = root.path().join("seat");
        let dotfiles = root.path().join("dotfiles");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&dotfiles).unwrap();
        fs::set_permissions(&dotfiles, fs::Permissions::from_mode(0o755)).unwrap();
        let target = dotfiles.join("seat-trust.toml");
        fs::write(&target, "# kept\nmodel = \"x\"\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let link = home.join("config.toml");
        let destination = Path::new("../dotfiles/seat-trust.toml");
        symlink(destination, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(&home, lane.path(), project.path(), None).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), destination);
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            fs::canonicalize(&target).unwrap()
        );
        let rendered = fs::read_to_string(&target).unwrap();
        assert!(rendered.starts_with("# kept\nmodel = \"x\"\n"));
        let doc: DocumentMut = rendered.parse().unwrap();
        assert_eq!(doc["model"].as_str(), Some("x"));
        for path in [project.path(), lane.path()] {
            let resolved = fs::canonicalize(path).unwrap();
            let path_key = resolved.to_string_lossy();
            assert_eq!(
                doc["projects"][path_key.as_ref()]["trust_level"].as_str(),
                Some("trusted")
            );
        }
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(&dotfiles).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(dotfiles.join(".seat-trust.toml.lock").is_file());
        assert!(!home.join(".config.toml.lock").exists());
    }

    #[test]
    #[cfg(unix)]
    fn seat_local_fifo_is_refused_without_waiting_for_a_writer() {
        use std::os::unix::fs::FileTypeExt;
        use std::sync::mpsc;
        use std::time::Duration;

        let home = mv_core::test_support::private_tempdir();
        let home_path = fs::canonicalize(home.path()).unwrap();
        let store = home_path.join("config.toml");
        assert!(std::process::Command::new("mkfifo")
            .arg(&store)
            .status()
            .unwrap()
            .success());
        let metadata = fs::symlink_metadata(&store).unwrap();
        let project = mv_core::test_support::private_tempdir();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let project_path = fs::canonicalize(project.path()).unwrap();
            let result = ensure_codex_trusted(&home_path, &project_path, &project_path, None);
            send.send(result).ok();
        });

        let result = receive.recv_timeout(Duration::from_secs(2));
        if result.is_ok() {
            worker.join().unwrap();
        } else {
            // Detach on timeout so a regressed blocking open cannot hang the test.
            drop(worker);
        }
        let error = result
            .expect("trust store refusal must not wait for a FIFO writer")
            .unwrap_err();

        assert_eq!(error.to_string(), "migration target must be a regular file");
        let after = fs::symlink_metadata(&store).unwrap();
        assert!(after.file_type().is_fifo());
        assert_eq!(after.ino(), metadata.ino());
        assert_eq!(after.mode(), metadata.mode());
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_store_drops_special_permission_bits() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = mv_core::test_support::private_tempdir();
        let root_path = fs::canonicalize(root.path()).unwrap();
        let home = root_path.join("seat");
        fs::create_dir(&home).unwrap();
        let target = root_path.join("trust.toml");
        fs::write(&target, "# kept\nmodel = \"x\"\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o4644)).unwrap();
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o4644);
        let link = home.join("config.toml");
        symlink(&target, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();
        let project_path = fs::canonicalize(project.path()).unwrap();

        ensure_codex_trusted(&home, &project_path, &project_path, None).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o644);
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert!(fs::read_to_string(&target).unwrap().starts_with("# kept\n"));
    }

    #[test]
    #[cfg(unix)]
    fn non_regular_store_symlinks_are_refused_before_locking_or_reading() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::mpsc;
        use std::time::Duration;

        for kind in ["fifo", "directory"] {
            let root = mv_core::test_support::private_tempdir();
            let root_path = fs::canonicalize(root.path()).unwrap();
            let home = root_path.join("seat");
            let dotfiles = root_path.join("dotfiles");
            fs::create_dir(&home).unwrap();
            fs::create_dir(&dotfiles).unwrap();
            fs::set_permissions(&dotfiles, fs::Permissions::from_mode(0o755)).unwrap();
            let target = dotfiles.join("invalid-trust.toml");
            if kind == "fifo" {
                assert!(std::process::Command::new("mkfifo")
                    .arg(&target)
                    .status()
                    .unwrap()
                    .success());
            } else {
                fs::create_dir(&target).unwrap();
            }
            let metadata = fs::symlink_metadata(&target).unwrap();
            let link = home.join("config.toml");
            symlink(&target, &link).unwrap();
            let project = mv_core::test_support::private_tempdir();
            let (send, receive) = mpsc::channel();
            let worker_home = home.clone();
            let worker = std::thread::spawn(move || {
                let error =
                    ensure_codex_trusted(&worker_home, project.path(), project.path(), None)
                        .unwrap_err();
                send.send(error.to_string()).ok();
            });

            let message = receive
                .recv_timeout(Duration::from_secs(2))
                .expect("trust store refusal must not wait for a FIFO writer");
            worker.join().unwrap();

            assert_eq!(
                message,
                format!(
                    "{} -> {}: trust store target must be a regular file you own",
                    link.display(),
                    fs::canonicalize(&target).unwrap().display()
                )
            );
            assert_eq!(fs::read_link(&link).unwrap(), target);
            let after = fs::symlink_metadata(&target).unwrap();
            assert_eq!(after.ino(), metadata.ino());
            assert_eq!(after.mode(), metadata.mode());
            assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
            assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1);
            assert_eq!(fs::metadata(&dotfiles).unwrap().mode() & 0o777, 0o755);
        }
    }

    #[test]
    #[cfg(unix)]
    fn symlink_target_check_refuses_a_foreign_owner() {
        let root = mv_core::test_support::private_tempdir();
        let root_path = fs::canonicalize(root.path()).unwrap();
        let target = root_path.join("trust.toml");
        fs::write(&target, "# unchanged\n").unwrap();
        let link = root_path.join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let metadata = fs::symlink_metadata(&target).unwrap();
        assert!(validate_symlink_target(&link, &target, &metadata, false).is_ok());

        let error = validate_symlink_target(&link, &target, &metadata, true).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            format!(
                "{} -> {}: trust store target must be a regular file you own",
                link.display(),
                target.display()
            )
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "# unchanged\n");
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read_dir(&root_path).unwrap().count(), 2);
    }

    #[test]
    #[cfg(unix)]
    fn regular_store_is_written_with_private_mode() {
        use std::os::unix::fs::PermissionsExt;

        let home = mv_core::test_support::private_tempdir();
        let store = home.path().join("config.toml");
        fs::write(&store, "# kept\nmodel = \"x\"\n").unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o644)).unwrap();
        let project = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(home.path(), project.path(), project.path(), None).unwrap();

        assert_eq!(fs::metadata(&store).unwrap().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&store).unwrap().starts_with("# kept\n"));
    }

    #[test]
    #[cfg(unix)]
    fn dangling_store_symlink_is_refused_without_replacing_link() {
        let root = mv_core::test_support::private_tempdir();
        let link = root.path().join("config.toml");
        let destination = Path::new("missing-trust.toml");
        std::os::unix::fs::symlink(destination, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();

        let error =
            ensure_codex_trusted(root.path(), project.path(), project.path(), None).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("cannot resolve symlink"), "{message}");
        assert!(message.contains(link.to_str().unwrap()), "{message}");
        assert!(message.contains(destination.to_str().unwrap()), "{message}");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), destination);
        assert!(!root.path().join(destination).exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_target_owned_by_current_user_is_accepted() {
        let root = mv_core::test_support::private_tempdir();
        let home = root.path().join("seat");
        fs::create_dir(&home).unwrap();
        let target = root.path().join("trust.toml");
        fs::write(&target, "# kept\nmodel = \"x\"\n").unwrap();
        let link = home.join(CONFIG_FILENAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // The normal case: the operator owns the linked config, so passing
        // the real current uid to the target check must accept it.
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().uid(),
            mv_core::proc::current_uid()
        );
        let project = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(&home, project.path(), project.path(), None).unwrap();

        assert_eq!(fs::read_link(&link).unwrap(), target);
        let rendered = fs::read_to_string(&target).unwrap();
        assert!(rendered.starts_with("# kept\n"), "{rendered}");
        let doc: DocumentMut = rendered.parse().unwrap();
        let key = project.path().to_string_lossy();
        assert_eq!(
            doc["projects"][key.as_ref()]["trust_level"].as_str(),
            Some("trusted"),
            "{rendered}"
        );
    }

    #[test]
    fn windows_spellings_of_one_folder_are_told_from_other_folders() {
        let lane = r"\\?\C:\Code\lane";
        for same in [
            r"C:\Code\lane",
            r"\\?\c:\code\LANE\",
            "c:/Code/lane/",
            r"C:\Code/lane",
            lane,
        ] {
            assert!(spells_on_windows(same, lane), "{same}");
        }
        for other in [
            r"C:\Code\lane2",
            r"C:\Code",
            r"D:\Code\lane",
            r"Code\lane",
            r"\\?\UNC\C\Code\lane",
        ] {
            assert!(!spells_on_windows(other, lane), "{other}");
        }
    }

    /// A store with `text`, private like one this program wrote.
    fn private_store(home: &Path, text: &str) -> PathBuf {
        let store = home.join(CONFIG_FILENAME);
        mv_core::atomic::create_owner_read_write_only(&store, text.as_bytes()).unwrap();
        store
    }

    /// The project has its table already, so no system adds an entry. Revert:
    /// publish without looking again and the vendor's change is lost.
    #[test]
    fn a_store_changed_or_replaced_before_publication_is_read_again() {
        use publish_test_hook::Event;
        let project = mv_core::test_support::private_tempdir();
        let undecided = format!("[projects.'{}']\n", project.path().display());
        let changed = format!("model = \"theirs\"\n{undecided}");
        for replaced in [undecided.clone(), changed] {
            let home = mv_core::test_support::private_tempdir();
            let store = private_store(home.path(), &undecided);
            let theirs = replaced.clone();
            let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = attempts.clone();
            let _guard = publish_test_hook::install(move |path, event| {
                if event == Event::BeforePublish {
                    seen.set(seen.get() + 1);
                    if seen.get() == 1 {
                        mv_core::atomic::write_atomic(path, theirs.as_bytes()).unwrap();
                    }
                }
            });

            ensure_codex_trusted(home.path(), project.path(), project.path(), None).unwrap();

            assert_eq!(attempts.get(), 2);
            let written = fs::read_to_string(&store).unwrap();
            assert!(written.starts_with(&replaced), "{written}");
            assert!(written.contains("trust_level = \"trusted\""), "{written}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_to_add_an_entry_and_changes_nothing() {
        let home = mv_core::test_support::private_tempdir();
        let store = private_store(home.path(), "model = \"x\"\n");
        let lane = mv_core::test_support::private_tempdir();
        let lane = fs::canonicalize(lane.path()).unwrap();
        let state = mv_core::test_support::private_tempdir();
        let records = LaneRecords::for_test(state.path(), &lane);

        let error = ensure_codex_trusted(home.path(), &lane, &lane, Some(&records)).unwrap_err();

        let error = error.to_string();
        assert!(error.contains("not supported on Windows yet"), "{error}");
        assert_eq!(fs::read_to_string(&store).unwrap(), "model = \"x\"\n");
        let store = fs::canonicalize(&store).unwrap();
        assert!(records.read(Vendor::Codex, &store).unwrap().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_goes_by_an_entry_in_another_spelling() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let spelling = project.path().to_str().unwrap().to_uppercase();
        let spelling = spelling.trim_start_matches(r"\\?\").replace('\\', "/");
        let trusted = format!("[projects.'{spelling}']\ntrust_level = \"trusted\"\n");
        let store = private_store(home.path(), &trusted);
        let ensure = || ensure_codex_trusted(home.path(), project.path(), project.path(), None);

        assert!(ensure().unwrap().is_none());
        assert_eq!(fs::read_to_string(&store).unwrap(), trusted);

        fs::write(&store, trusted.replace("trusted\"", "untrusted\"")).unwrap();
        let error = ensure().unwrap_err();
        assert!(
            matches!(error, CodexTrustError::ExplicitlyUntrusted { .. }),
            "{error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_replaces_a_private_store_and_no_other() {
        let project = mv_core::test_support::private_tempdir();
        let undecided = format!("[projects.'{}']\n", project.path().display());
        let ensure = |home: &Path| ensure_codex_trusted(home, project.path(), project.path(), None);

        let home = mv_core::test_support::private_tempdir();
        let store = private_store(home.path(), &undecided);
        ensure(home.path()).unwrap();
        let written = fs::read_to_string(&store).unwrap();
        assert!(written.contains("trust_level = \"trusted\""), "{written}");
        assert!(mv_core::test_support::is_private(&store));

        // This one has the list it inherits from its folder, as a vendor's has.
        let home = mv_core::test_support::private_tempdir();
        let store = home.path().join(CONFIG_FILENAME);
        fs::write(&store, &undecided).unwrap();
        let error = ensure(home.path()).unwrap_err().to_string();
        assert!(error.contains("keeping the access list"), "{error}");
        assert_eq!(fs::read_to_string(&store).unwrap(), undecided);
    }
}
