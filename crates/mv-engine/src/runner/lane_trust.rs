//! Multiverse's own record of the folder-trust entries it adds for lane
//! worktrees, and their removal once a lane is gone.
//!
//! A vendor's store cannot say who added an entry, so fleet state does:
//! `<fleet-state>/lane-trust/<project-key>/tasks/<lane>/` holds one file per
//! store that was given an entry for that worktree. The record is written
//! before the entry and removed after it, both under the store's own lock. A
//! process killed at any point therefore leaves nothing, or a record with or
//! without its entry, and never an entry nobody can account for. That lock
//! guards the record too, so a dispatch waits for no lock it did not already
//! take.
//!
//! Only a recorded entry, for exactly this lane's path, still as it was
//! written, is ever removed. A project root's entry is never recorded.
//!
//! On Windows no entry is added yet, so none is recorded: see
//! [`codex_trust::ensure_codex_trusted`].

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::platform::{is_single_name, launch_state_dir, project_state_dirs};
use super::{agy_trust, PreparedLaunch, RunnerError};
use crate::{codex_trust, grok_trust};

/// What [`project_state_dirs`] names the records after.
const STATE_KIND: &str = "lane trust";

/// Whose store an entry is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Codex,
    Grok,
    Antigravity,
}

impl Vendor {
    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Antigravity => "antigravity",
        }
    }
}

/// One trust entry Multiverse adds for a lane, as its record holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneEntry {
    pub vendor: Vendor,
    /// The canonical directory the vendor looks for its store in.
    pub config_dir: PathBuf,
    /// The store file itself: the link's target when it is linked.
    pub store: PathBuf,
    /// The canonical lane worktree the entry trusts.
    pub lane: PathBuf,
    /// The `decided_at` of a Grok entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<i64>,
}

/// The records of one lane worktree. Reading or changing the one for a store
/// needs that store's lock.
#[derive(Debug, Clone)]
pub struct LaneRecords {
    dir: PathBuf,
    lane: PathBuf,
}

impl LaneRecords {
    /// The records of `launch`'s lane, or `None` when it runs in the project
    /// root, or in any other directory that is not one of its lanes.
    pub(super) fn for_launch(launch: &PreparedLaunch) -> Result<Option<Self>, RunnerError> {
        let project = fs::canonicalize(&launch.project_root)?;
        let cwd = fs::canonicalize(&launch.cwd)?;
        let Some(lane) = lane_name(&project, &cwd) else {
            return Ok(None);
        };
        let state = launch_state_dir(launch)?;
        let (_, tasks) = project_state_dirs(STATE_KIND, &state, &project)?;
        Ok(Some(Self::in_project(&tasks, &project, lane)))
    }

    fn in_project(tasks: &Path, project: &Path, lane: &str) -> Self {
        Self {
            dir: tasks.join(lane),
            lane: lanes_dir(project).join(lane),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(state: &Path, lane: &Path) -> Self {
        Self {
            dir: state.join("records"),
            lane: lane.to_path_buf(),
        }
    }

    /// The canonical path of the lane worktree.
    pub(crate) fn lane(&self) -> &Path {
        &self.lane
    }

    fn path(&self, vendor: Vendor, store: &Path) -> PathBuf {
        let store = mv_core::crc32::crc32_hex(store.as_os_str().as_encoded_bytes());
        self.dir.join(format!("{}-{store}.json", vendor.name()))
    }

    /// The entry recorded for `store`. A record that names another lane or
    /// store is an error.
    pub(crate) fn read(&self, vendor: Vendor, store: &Path) -> io::Result<Option<LaneEntry>> {
        self.read_file(&self.path(vendor, store))
            .and_then(|entry| match entry {
                Some(entry) if entry.store != store => Err(invalid_record("another store")),
                entry => Ok(entry),
            })
    }

    /// [`Self::read`], where a record that cannot be read proves nothing.
    pub(crate) fn known(&self, vendor: Vendor, store: &Path) -> Option<LaneEntry> {
        self.read(vendor, store).ok().flatten()
    }

    fn read_file(&self, path: &Path) -> io::Result<Option<LaneEntry>> {
        let mut file = match mv_core::atomic::open_owned_regular(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let entry: LaneEntry = serde_json::from_slice(&bytes)?;
        if entry.lane != self.lane {
            return Err(invalid_record("another lane"));
        }
        if self.path(entry.vendor, &entry.store) != path {
            return Err(invalid_record("another store"));
        }
        Ok(Some(entry))
    }

    /// Record `entry`, which its store does not hold yet.
    pub(crate) fn add(&self, entry: &LaneEntry) -> io::Result<()> {
        // Never replace a record that belongs to something else.
        self.read(entry.vendor, &entry.store)?;
        let path = self.path(entry.vendor, &entry.store);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid_record("no file name"))?;
        let mut bytes = serde_json::to_vec_pretty(entry)?;
        bytes.push(b'\n');
        mv_core::atomic::write_atomic_files_nofollow(&self.dir, &[(name, bytes.as_slice(), 0o600)])
    }

    /// Drop the record of `entry`, which its store no longer holds.
    pub(crate) fn remove(&self, entry: &LaneEntry) -> io::Result<()> {
        match fs::remove_file(self.path(entry.vendor, &entry.store)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        self.remove_empty_dir();
        Ok(())
    }

    /// Fails harmlessly while the lane still has a record. The project's own
    /// directories stay: another lane may be about to use them.
    fn remove_empty_dir(&self) {
        let _ = fs::remove_dir(&self.dir);
    }

    /// Every record there is, in a stable order, with its file.
    fn list(&self) -> io::Result<Vec<(PathBuf, io::Result<LaneEntry>)>> {
        let mut paths = Vec::new();
        for file in fs::read_dir(&self.dir)? {
            let path = file?.path();
            // Not a temporary file that a killed write left behind.
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths
            .into_iter()
            .filter_map(|path| {
                let entry = self.read_file(&path).transpose()?;
                Some((path, entry))
            })
            .collect())
    }

    /// Whether the worktree is known not to exist.
    fn lane_is_gone(&self) -> bool {
        fs::symlink_metadata(&self.lane).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }
}

fn invalid_record(names: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the lane trust record names {names}"),
    )
}

fn lanes_dir(project: &Path) -> PathBuf {
    project.join(".multiverse").join("worktrees")
}

/// The lane's name when `path` is directly below the canonical `project`'s
/// worktrees directory.
fn lane_name<'a>(project: &Path, path: &'a Path) -> Option<&'a str> {
    let name = path.strip_prefix(lanes_dir(project)).ok()?.to_str()?;
    is_single_name(name).then_some(name)
}

/// Remove `entry` from its vendor's store, and then its record. `wait`
/// bounds the wait for the store's lock; `None` only looks. Returns whether
/// the entry was, or would be, removed. On an error the record is kept.
pub(super) fn remove(
    records: &LaneRecords,
    entry: &LaneEntry,
    wait: Option<Duration>,
) -> Result<bool, String> {
    match entry.vendor {
        Vendor::Codex => {
            codex_trust::remove_codex_lane(records, entry, wait).map_err(|error| error.to_string())
        }
        Vendor::Grok => {
            grok_trust::remove_grok_lane(records, entry, wait).map_err(|error| error.to_string())
        }
        Vendor::Antigravity => {
            agy_trust::remove_lane(records, entry, wait).map_err(|error| error.to_string())
        }
    }
}

/// What [`prune_lane_trust`] did about one lane.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LaneTrustCleanup {
    /// The lane's directory name.
    pub lane: String,
    /// The stores its entry was, or in a dry run would be, removed from.
    pub removed: Vec<PathBuf>,
    /// One message per entry that could not be removed. Its record is kept,
    /// so the next prune tries again.
    pub warnings: Vec<String>,
}

/// Remove every trust entry Multiverse recorded for a lane of `project`
/// whose worktree does not exist: one that was just pruned, or one whose
/// dispatch was killed before the lane was admitted. Only lanes with
/// something to report are returned.
///
/// Each lane is looked at under the project lock, where every lane is
/// created, so none can be in the middle of being prepared. A vendor store
/// somebody else has locked is not waited for: a dispatch may be waiting for
/// the project lock with the fleet lock held.
///
/// `would_remove` makes it a dry run, which takes no lock and writes
/// nothing: the lanes named there count as gone.
///
/// `only` limits it to the lanes named there; every other lane is not read.
pub fn prune_lane_trust(
    state: &Path,
    project: &Path,
    would_remove: Option<&[String]>,
    only: Option<&[String]>,
) -> io::Result<Vec<LaneTrustCleanup>> {
    // No fleet state means no launch ever recorded anything.
    if !state.try_exists()? {
        return Ok(Vec::new());
    }
    let project = fs::canonicalize(project)?;
    let (_, tasks) = project_state_dirs(STATE_KIND, state, &project)?;
    let mut lanes = Vec::new();
    match fs::read_dir(&tasks) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    lanes.extend(entry.file_name().into_string().ok());
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    if let Some(only) = only {
        lanes.retain(|lane| only.contains(lane));
    }
    lanes.sort();
    let mut cleanups = Vec::new();
    for lane in lanes {
        let records = LaneRecords::in_project(&tasks, &project, &lane);
        let gone =
            || records.lane_is_gone() || would_remove.is_some_and(|lanes| lanes.contains(&lane));
        if !gone() {
            continue;
        }
        let mut cleanup = LaneTrustCleanup::default();
        let _project = if would_remove.is_none() {
            match mv_state::log::ProjectLog::new(&project).lock() {
                Ok(guard) => Some(guard),
                Err(error) => {
                    cleanup.warnings.push(format!("project lock: {error}"));
                    cleanup.lane = lane;
                    cleanups.push(cleanup);
                    // The other lanes would only wait for it again.
                    break;
                }
            }
        } else {
            None
        };
        // The lane may have been created while this waited for the lock.
        if !gone() {
            continue;
        }
        let wait = would_remove.is_none().then_some(Duration::ZERO);
        match records.list() {
            Ok(entries) => {
                for (path, entry) in entries {
                    match entry {
                        Ok(entry) => match remove(&records, &entry, wait) {
                            Ok(true) => cleanup.removed.push(entry.store),
                            Ok(false) => {}
                            Err(error) => cleanup
                                .warnings
                                .push(format!("{}: {error}", entry.store.display())),
                        },
                        Err(error) => cleanup
                            .warnings
                            .push(format!("{}: {error}", path.display())),
                    }
                }
                if wait.is_some() {
                    records.remove_empty_dir();
                }
            }
            Err(error) => cleanup
                .warnings
                .push(format!("{}: {error}", records.dir.display())),
        }
        if !cleanup.removed.is_empty() || !cleanup.warnings.is_empty() {
            cleanup.lane = lane;
            cleanups.push(cleanup);
        }
    }
    Ok(cleanups)
}

/// What needs no entry in a vendor's store, so it runs on Windows too.
#[cfg(test)]
mod record_tests {
    use super::*;

    #[test]
    fn a_record_is_private_and_read_only_for_its_own_lane_and_store() {
        let state = mv_core::test_support::private_tempdir();
        let lane = state.path().join("project").join("lane");
        let records = LaneRecords::for_test(state.path(), &lane);
        let entry = LaneEntry {
            vendor: Vendor::Grok,
            config_dir: state.path().join("seat"),
            store: state.path().join("seat").join("trusted_folders.toml"),
            lane,
            decided_at: Some(1),
        };
        assert_eq!(records.read(Vendor::Grok, &entry.store).unwrap(), None);

        records.add(&entry).unwrap();

        let read = records.read(Vendor::Grok, &entry.store).unwrap();
        assert_eq!(read.as_ref(), Some(&entry));
        assert_eq!(records.read(Vendor::Codex, &entry.store).unwrap(), None);
        let listed = records.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(mv_core::test_support::is_private(&records.dir));
        assert!(mv_core::test_support::is_private(&listed[0].0));
        let other = LaneRecords::for_test(state.path(), state.path());
        let error = other.read(Vendor::Grok, &entry.store).unwrap_err();
        assert!(error.to_string().contains("another lane"), "{error}");

        records.remove(&entry).unwrap();
        assert!(!records.dir.exists());
    }

    #[test]
    fn only_a_folder_directly_below_the_worktrees_is_a_lane() {
        let root = mv_core::test_support::private_tempdir();
        let lanes = lanes_dir(root.path());
        assert_eq!(lane_name(root.path(), &lanes.join("own")), Some("own"));
        for outside in [
            root.path().to_path_buf(),
            lanes.clone(),
            lanes.join("own").join("nested"),
        ] {
            assert_eq!(lane_name(root.path(), &outside), None, "{outside:?}");
        }
    }
}

// Unix only: each of these adds entries to vendor stores, which Windows does
// not do yet.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    const LANE: &str = "20261229-builder-ecf93f";
    const VENDORS: [Vendor; 3] = [Vendor::Codex, Vendor::Grok, Vendor::Antigravity];

    struct Fixture {
        _temp: tempfile::TempDir,
        base: PathBuf,
        state: PathBuf,
        seat: PathBuf,
        root: PathBuf,
        lane: PathBuf,
        records: LaneRecords,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = mv_core::test_support::private_tempdir();
            let base = fs::canonicalize(temp.path()).unwrap();
            let state = base.join("state");
            let seat = base.join("seat");
            let root = base.join("project");
            let lane = lanes_dir(&root).join(LANE);
            for dir in [&state, &seat, &lane] {
                fs::create_dir_all(dir).unwrap();
            }
            let (_, tasks) = project_state_dirs(STATE_KIND, &state, &root).unwrap();
            let records = LaneRecords::in_project(&tasks, &root, LANE);
            assert_eq!(records.lane(), lane);
            let fixture = Self {
                _temp: temp,
                base,
                state,
                seat,
                root,
                lane,
                records,
            };
            // Antigravity adds a lane only below a project already trusted.
            fixture.seed_agy(json!([fixture.root]));
            fixture
        }

        /// One launch's pre-trust of the lane and its project root.
        fn trust(&self, vendor: Vendor) -> Result<Option<LaneEntry>, String> {
            let records = Some(&self.records);
            match vendor {
                Vendor::Codex => {
                    codex_trust::ensure_codex_trusted(&self.seat, &self.lane, &self.root, records)
                        .map_err(|error| error.to_string())
                }
                Vendor::Grok => {
                    grok_trust::ensure_grok_trusted(&self.seat, &self.lane, &self.root, records)
                        .map_err(|error| error.to_string())
                }
                Vendor::Antigravity => agy_trust::ensure_trusted_with_warning(
                    &self.seat,
                    &self.lane,
                    &self.root,
                    LANE,
                    None,
                    records,
                    &mut |_| {},
                )
                .map(|(_, entry)| entry)
                .map_err(|error| error.to_string()),
            }
        }

        fn store(&self, vendor: Vendor) -> PathBuf {
            self.seat.join(match vendor {
                Vendor::Codex => "config.toml",
                Vendor::Grok => "trusted_folders.toml",
                Vendor::Antigravity => ".gemini/antigravity-cli/settings.json",
            })
        }

        fn text(&self, vendor: Vendor) -> String {
            fs::read_to_string(self.store(vendor)).unwrap()
        }

        fn trusts(&self, vendor: Vendor, path: &Path) -> bool {
            self.text(vendor)
                .contains(&format!("\"{}\"", path.display()))
        }

        fn seed_agy(&self, folders: Value) {
            let store = self.store(Vendor::Antigravity);
            fs::create_dir_all(store.parent().unwrap()).unwrap();
            let doc = json!({"model": "kept", "trustedWorkspaces": folders});
            let mut bytes = serde_json::to_vec_pretty(&doc).unwrap();
            bytes.push(b'\n');
            fs::write(&store, bytes).unwrap();
        }

        fn drop_lane(&self) {
            fs::remove_dir_all(&self.lane).unwrap();
        }

        fn prune(&self) -> Vec<LaneTrustCleanup> {
            prune_lane_trust(&self.state, &self.root, None, None).unwrap()
        }

        fn recorded(&self) -> usize {
            self.records.list().map_or(0, |records| records.len())
        }

        /// Every file below the fixture, with its bytes.
        fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
            fn walk(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        walk(&path, files);
                    } else {
                        files.insert(path.clone(), fs::read(&path).unwrap());
                    }
                }
            }
            let mut files = BTreeMap::new();
            walk(&self.base, &mut files);
            files
        }
    }

    #[derive(Clone, Copy)]
    enum StoreChange {
        Never,
        Once,
        Always,
        ReplaceIdentical,
        ReplaceDuringFinalRead,
    }

    #[derive(Debug, Default)]
    struct Publications {
        reads: usize,
        attempts: usize,
        writes: usize,
        external: Vec<u8>,
    }

    /// No clocks or cooperating vendor locks: change the temporary store
    /// after the edit is ready and before its final comparison.
    fn watch_store(
        f: &Fixture,
        vendor: Vendor,
        change: StoreChange,
    ) -> (
        crate::codex_trust::publish_test_hook::Guard,
        std::rc::Rc<std::cell::RefCell<Publications>>,
    ) {
        use crate::codex_trust::publish_test_hook::{self, Event};
        let store = f.store(vendor);
        // Exercise an existing inode even before the first trust write.
        if !store.exists() {
            fs::write(&store, "").unwrap();
        }
        let counts = std::rc::Rc::new(std::cell::RefCell::new(Publications::default()));
        let observed = counts.clone();
        let guard = publish_test_hook::install(move |path, event| {
            assert_eq!(path, store);
            let mut counts = observed.borrow_mut();
            match event {
                Event::Read => {
                    counts.reads += 1;
                    if matches!(change, StoreChange::ReplaceDuringFinalRead) && counts.reads == 2 {
                        let bytes = fs::read(path).unwrap();
                        mv_core::atomic::write_atomic(path, &bytes).unwrap();
                    }
                }
                Event::Published => counts.writes += 1,
                Event::BeforePublish => {
                    counts.attempts += 1;
                    if matches!(
                        change,
                        StoreChange::Never | StoreChange::ReplaceDuringFinalRead
                    ) || (counts.attempts > 1 && !matches!(change, StoreChange::Always))
                    {
                        return;
                    }
                    let bytes = fs::read(path).unwrap();
                    if matches!(change, StoreChange::ReplaceIdentical) {
                        mv_core::atomic::write_atomic(path, &bytes).unwrap();
                    } else {
                        let text = String::from_utf8(bytes).unwrap();
                        let bytes = if vendor == Vendor::Antigravity {
                            let mut doc: Value = serde_json::from_str(&text).unwrap();
                            doc["vendor_revision"] = json!(counts.attempts);
                            serde_json::to_vec_pretty(&doc).unwrap()
                        } else {
                            let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
                            doc["vendor_revision"] = toml_edit::value(counts.attempts as i64);
                            doc.to_string().into_bytes()
                        };
                        // In-place changes keep the inode, so byte comparison
                        // is necessary independently of identity comparison.
                        fs::write(path, &bytes).unwrap();
                        counts.external = bytes;
                    }
                }
            }
        });
        (guard, counts)
    }

    fn finish_edit(f: &Fixture, vendor: Vendor, removing: bool) {
        if removing {
            let cleanups = f.prune();
            assert_eq!(cleanups.len(), 1, "{vendor:?}");
            assert!(cleanups[0].warnings.is_empty(), "{cleanups:?}");
            assert_eq!(cleanups[0].removed, vec![f.store(vendor)]);
            assert_eq!(f.recorded(), 0);
        } else {
            assert!(f.trust(vendor).unwrap().is_some(), "{vendor:?}");
            assert_eq!(f.recorded(), 1);
        }
        assert_eq!(f.trusts(vendor, &f.lane), !removing, "{vendor:?}");
        assert!(f.trusts(vendor, &f.root), "{vendor:?}");
    }

    /// Task f536bf. Revert: publish the first edit without re-reading and
    /// the unrelated vendor write disappears, for both add and prune.
    #[test]
    fn each_vendor_retries_add_and_remove_on_an_external_write() {
        for vendor in VENDORS {
            for removing in [false, true] {
                let f = Fixture::new();
                if removing {
                    f.trust(vendor).unwrap().unwrap();
                    f.drop_lane();
                }
                let (_guard, counts) = watch_store(&f, vendor, StoreChange::Once);
                finish_edit(&f, vendor, removing);
                let text = f.text(vendor);
                let revision = if vendor == Vendor::Antigravity {
                    serde_json::from_str::<Value>(&text).unwrap()["vendor_revision"].as_i64()
                } else {
                    text.parse::<toml_edit::DocumentMut>().unwrap()["vendor_revision"].as_integer()
                };
                assert_eq!(revision, Some(1), "{vendor:?}: {text}");
                let counts = counts.borrow();
                assert_eq!((counts.reads, counts.attempts, counts.writes), (4, 2, 1));
            }
        }
    }

    /// Revert: ignore a changed snapshot or delete the record on retry
    /// exhaustion and the store/record assertions fail. No sleep is used.
    #[test]
    fn each_vendor_leaves_a_changing_store_and_its_record_for_retry() {
        for vendor in VENDORS {
            for removing in [false, true] {
                let f = Fixture::new();
                if removing {
                    f.trust(vendor).unwrap().unwrap();
                    f.drop_lane();
                }
                let (guard, counts) = watch_store(&f, vendor, StoreChange::Always);
                if removing {
                    let cleanups = f.prune();
                    assert_eq!(cleanups.len(), 1, "{vendor:?}");
                    assert!(cleanups[0].removed.is_empty());
                    assert_eq!(cleanups[0].warnings.len(), 1);
                    assert!(cleanups[0].warnings[0].contains("kept changing"));
                } else {
                    assert!(f.trust(vendor).unwrap_err().contains("kept changing"));
                }
                {
                    let counts = counts.borrow();
                    assert_eq!((counts.reads, counts.attempts, counts.writes), (6, 3, 0));
                    assert_eq!(fs::read(f.store(vendor)).unwrap(), counts.external);
                }
                assert_eq!(f.trusts(vendor, &f.lane), removing, "{vendor:?}");
                assert_eq!(f.recorded(), 1);
                assert!(f.records.read(vendor, &f.store(vendor)).unwrap().is_some());
                // Once the vendor stops changing it, the next attempt works.
                drop(guard);
                finish_edit(&f, vendor, removing);
            }
        }
    }

    /// Revert: remove the final source read and `reads` is one; retry an
    /// unchanged source or publish twice and the exact counts fail.
    #[test]
    fn each_vendor_checks_and_writes_an_unchanged_store_once() {
        for vendor in VENDORS {
            for removing in [false, true] {
                let f = Fixture::new();
                if removing {
                    f.trust(vendor).unwrap().unwrap();
                    f.drop_lane();
                }
                let (_guard, counts) = watch_store(&f, vendor, StoreChange::Never);
                finish_edit(&f, vendor, removing);
                let counts = counts.borrow();
                assert_eq!((counts.reads, counts.attempts, counts.writes), (2, 1, 1));
            }
        }
    }

    /// Revert: compare bytes alone and an identical atomic replacement
    /// publishes without the required retry from the new file identity.
    #[test]
    fn each_vendor_retries_a_replaced_inode_even_with_identical_bytes() {
        for vendor in VENDORS {
            for removing in [false, true] {
                let f = Fixture::new();
                if removing {
                    f.trust(vendor).unwrap().unwrap();
                    f.drop_lane();
                }
                let (_guard, counts) = watch_store(&f, vendor, StoreChange::ReplaceIdentical);
                finish_edit(&f, vendor, removing);
                let counts = counts.borrow();
                assert_eq!((counts.reads, counts.attempts, counts.writes), (4, 2, 1));
            }
        }
    }

    /// Revert: omit the final path identity check and a replacement made
    /// after opening the validating descriptor is silently overwritten.
    #[test]
    fn each_vendor_checks_the_path_still_names_the_last_inode_read() {
        for vendor in VENDORS {
            for removing in [false, true] {
                let f = Fixture::new();
                if removing {
                    f.trust(vendor).unwrap().unwrap();
                    f.drop_lane();
                }
                let (_guard, counts) = watch_store(&f, vendor, StoreChange::ReplaceDuringFinalRead);
                finish_edit(&f, vendor, removing);
                let counts = counts.borrow();
                assert_eq!((counts.reads, counts.attempts, counts.writes), (4, 2, 1));
            }
        }
    }

    /// Revert: do not re-resolve the source before publication and a
    /// re-pointed link silently writes the old target or the replacement.
    #[test]
    fn each_vendor_refuses_a_link_changed_before_add_or_remove_publication() {
        use crate::codex_trust::publish_test_hook::{self, Event};
        use std::os::unix::fs::symlink;
        for vendor in VENDORS {
            for removing in [false, true] {
                let f = Fixture::new();
                let store = f.store(vendor);
                if !store.exists() {
                    fs::write(&store, "").unwrap();
                }
                let old_target = f.base.join("old-target");
                if vendor != Vendor::Antigravity {
                    fs::rename(&store, &old_target).unwrap();
                    symlink(&old_target, &store).unwrap();
                }
                if removing {
                    f.trust(vendor).unwrap().unwrap();
                    f.drop_lane();
                }
                let old_bytes = if vendor == Vendor::Antigravity {
                    fs::read(&store).unwrap()
                } else {
                    fs::read(&old_target).unwrap()
                };
                let new_target = f.base.join("new-target");
                fs::write(&new_target, &old_bytes).unwrap();
                let source = store.clone();
                let target = new_target.clone();
                let _guard = publish_test_hook::install(move |_, event| {
                    if event == Event::BeforePublish {
                        fs::remove_file(&source).unwrap();
                        symlink(&target, &source).unwrap();
                    }
                });
                if removing {
                    let cleanups = f.prune();
                    assert_eq!(cleanups[0].warnings.len(), 1, "{vendor:?}");
                    assert!(cleanups[0].removed.is_empty());
                } else {
                    assert!(f.trust(vendor).is_err(), "{vendor:?}");
                }
                assert_eq!(f.recorded(), 1, "{vendor:?}");
                assert_eq!(fs::read(&new_target).unwrap(), old_bytes);
                if vendor != Vendor::Antigravity {
                    assert_eq!(fs::read(&old_target).unwrap(), old_bytes);
                }
                assert!(fs::symlink_metadata(&store).unwrap().is_symlink());
            }
        }
    }

    /// Revert: skip `remove` in `prune_lane_trust` and the entries stay.
    #[test]
    fn a_gone_lane_loses_its_entries_and_nothing_else_changes() {
        let f = Fixture::new();
        let sibling = f.lane.with_file_name("sibling");
        // A linked store with an operator's own mode, comments and order.
        let dotfile = f.base.join("dotfile.toml");
        fs::write(
            &dotfile,
            format!(
                "# first\nzeta = 1 # inline\nalpha = 2\n\n# about the sibling\n\
                 [projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                sibling.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&dotfile, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&dotfile, f.store(Vendor::Codex)).unwrap();
        f.seed_agy(json!([f.root, sibling]));
        // What each store holds without the lane: its project root is
        // trusted by a reader's launch first.
        codex_trust::ensure_codex_trusted(&f.seat, &f.root, &f.root, None).unwrap();
        grok_trust::ensure_grok_trusted(&f.seat, &f.root, &f.root, None).unwrap();
        let before = VENDORS.map(|vendor| f.text(vendor));

        for vendor in VENDORS {
            let entry = f.trust(vendor).unwrap().unwrap();
            assert_eq!(entry.vendor, vendor);
            assert!(f.trusts(vendor, &f.lane), "{vendor:?}");
            assert_eq!(f.trust(vendor).unwrap(), Some(entry), "still its own");
        }
        assert_eq!(f.recorded(), 3);
        // The worktree of a live or re-used lane keeps them.
        assert!(f.prune().is_empty());
        assert_eq!(f.recorded(), 3);

        f.drop_lane();
        let cleanups = f.prune();

        assert_eq!(cleanups.len(), 1);
        assert_eq!(cleanups[0].lane, LANE);
        assert!(cleanups[0].warnings.is_empty(), "{cleanups:?}");
        let mut removed = cleanups[0].removed.clone();
        removed.sort();
        let mut expected = vec![
            dotfile.clone(),
            f.store(Vendor::Grok),
            f.store(Vendor::Antigravity),
        ];
        expected.sort();
        assert_eq!(removed, expected);
        assert_eq!(VENDORS.map(|vendor| f.text(vendor)), before);
        assert_eq!(
            fs::metadata(&dotfile).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(fs::symlink_metadata(f.store(Vendor::Codex))
            .unwrap()
            .is_symlink());
        assert_eq!(f.recorded(), 0);
        assert!(f.prune().is_empty(), "a second pass finds nothing");
    }

    /// The record comes first: a store never gets an entry that could not be
    /// recorded. Revert: add the record after the store is written and the
    /// lane is in it.
    #[test]
    fn an_entry_that_cannot_be_recorded_is_not_added() {
        for vendor in VENDORS {
            let f = Fixture::new();
            fs::write(f.state.join("lane-trust"), "in the way").unwrap();
            assert!(f.trust(vendor).is_err(), "{vendor:?}");
            let text = fs::read_to_string(f.store(vendor)).unwrap_or_default();
            assert!(!text.contains(LANE), "{text}");
        }
    }

    /// Killed between the record and the entry. Revert: take a record for
    /// proof that the store has the entry and the next launch goes without.
    #[test]
    fn a_record_without_its_entry_is_harmless_and_used_again() {
        for vendor in VENDORS {
            let f = Fixture::new();
            let entry = f.trust(vendor).unwrap().unwrap();
            let with_entry = f.text(vendor);
            // The store as it was: the kill came before it was written.
            f.drop_lane();
            assert_eq!(f.prune().len(), 1);
            let without = f.text(vendor);
            f.records.add(&entry).unwrap();

            assert!(f.prune().is_empty(), "{vendor:?}: nothing to remove");
            assert_eq!(f.text(vendor), without);
            assert_eq!(f.recorded(), 0, "{vendor:?}");

            // The same kill, but the lane is prepared again before a prune.
            f.records.add(&entry).unwrap();
            fs::create_dir_all(&f.lane).unwrap();
            assert!(f.trust(vendor).unwrap().is_some(), "{vendor:?}");
            assert!(f.trusts(vendor, &f.lane), "{with_entry}");
            assert_eq!(f.recorded(), 1);
        }
    }

    /// Killed between the entry and admission. The next launch of the lane
    /// owns the entry; without one, prune removes it once the lane is gone.
    /// Revert: return only an entry this call added and nobody owns it.
    #[test]
    fn an_entry_left_by_a_killed_launch_is_owned_by_the_next_one() {
        for vendor in VENDORS {
            let f = Fixture::new();
            let left = f.trust(vendor).unwrap().unwrap();
            f.drop_lane();
            fs::create_dir_all(&f.lane).unwrap();

            let owned = f.trust(vendor).unwrap();
            assert_eq!(owned.as_ref(), Some(&left), "{vendor:?}");
            let wait = Some(Duration::from_secs(30));
            assert_eq!(remove(&f.records, &left, wait), Ok(true), "{vendor:?}");
            assert!(!f.trusts(vendor, &f.lane), "{vendor:?}");
            assert_eq!(f.recorded(), 0);

            f.trust(vendor).unwrap().unwrap();
            f.drop_lane();
            assert_eq!(f.prune()[0].removed, [f.store(vendor)]);
            assert!(!f.trusts(vendor, &f.lane), "{vendor:?}");
        }
    }

    /// Revert: record an entry that was already there and it goes too.
    #[test]
    fn an_entry_that_was_there_before_is_never_recorded_or_removed() {
        let f = Fixture::new();
        fs::write(
            f.store(Vendor::Codex),
            format!(
                "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                f.lane.display()
            ),
        )
        .unwrap();
        fs::write(
            f.store(Vendor::Grok),
            format!(
                "[folders.\"{}\"]\ntrusted = true\ndecided_at = 1\n",
                f.lane.display()
            ),
        )
        .unwrap();
        f.seed_agy(json!([f.root, f.lane]));
        for vendor in VENDORS {
            assert_eq!(f.trust(vendor).unwrap(), None, "{vendor:?}");
        }
        assert_eq!(f.recorded(), 0);

        f.drop_lane();
        assert!(f.prune().is_empty());
        for vendor in VENDORS {
            assert!(f.trusts(vendor, &f.lane), "{vendor:?}");
        }
    }

    /// Revert: remove whatever stands under the lane's path.
    #[test]
    fn an_entry_changed_since_is_kept() {
        let f = Fixture::new();
        for vendor in VENDORS {
            f.trust(vendor).unwrap().unwrap();
        }
        let codex = f
            .text(Vendor::Codex)
            .replace("\"trusted\"", "\"untrusted\"");
        let grok = f
            .text(Vendor::Grok)
            .replace("decided_at = ", "decided_at = 1");
        fs::write(f.store(Vendor::Codex), &codex).unwrap();
        fs::write(f.store(Vendor::Grok), &grok).unwrap();
        // Somebody trusted it a second time.
        f.seed_agy(json!([f.root, f.lane, f.lane]));
        let agy = f.text(Vendor::Antigravity);

        f.drop_lane();
        assert!(f.prune().is_empty());
        assert_eq!(
            VENDORS.map(|vendor| f.text(vendor)),
            [codex, grok, agy],
            "each store as it was"
        );
        assert_eq!(f.recorded(), 0, "they are not Multiverse's any more");
    }

    /// Revert: drop the lane check in `lane_name` or `read_file` and the
    /// project root's entry goes.
    #[test]
    fn a_project_roots_entry_is_never_recorded_or_removed() {
        let f = Fixture::new();
        for outside in [
            f.root.clone(),
            lanes_dir(&f.root),
            f.lane.join("nested"),
            f.base.join("elsewhere"),
        ] {
            assert_eq!(lane_name(&f.root, &outside), None, "{outside:?}");
        }
        assert_eq!(lane_name(&f.root, &f.lane), Some(LANE));

        let mut entry = f.trust(Vendor::Codex).unwrap().unwrap();
        let before = f.text(Vendor::Codex);
        // Even a record that says so does not make the root removable.
        entry.lane = f.root.clone();
        f.records.add(&entry).unwrap();
        f.drop_lane();
        let cleanups = f.prune();
        assert!(cleanups[0].removed.is_empty(), "{cleanups:?}");
        assert!(cleanups[0].warnings[0].contains("another lane"));
        assert_eq!(f.text(Vendor::Codex), before);
    }

    /// Revert: drop the record on an error and the last prune finds nothing.
    #[test]
    fn a_store_that_cannot_be_edited_is_reported_and_tried_again() {
        for vendor in VENDORS {
            let f = Fixture::new();
            f.trust(vendor).unwrap().unwrap();
            let store = f.store(vendor);
            let good = f.text(vendor);
            f.drop_lane();

            fs::write(&store, "not [ valid").unwrap();
            let cleanups = f.prune();
            assert!(cleanups[0].removed.is_empty(), "{vendor:?}");
            assert_eq!(cleanups[0].warnings.len(), 1, "{cleanups:?}");
            assert_eq!(f.text(vendor), "not [ valid");
            assert_eq!(f.recorded(), 1);

            // A link in its place leads to a file nothing was recorded for.
            let other = f.base.join("other");
            fs::write(&other, &good).unwrap();
            fs::remove_file(&store).unwrap();
            std::os::unix::fs::symlink(&other, &store).unwrap();
            assert_eq!(f.prune()[0].warnings.len(), 1, "{vendor:?}");
            assert_eq!(fs::read_to_string(&other).unwrap(), good);
            assert_eq!(f.recorded(), 1);

            fs::remove_file(&store).unwrap();
            fs::write(&store, &good).unwrap();
            assert_eq!(f.prune()[0].removed, std::slice::from_ref(&store));
            assert!(!f.trusts(vendor, &f.lane), "{vendor:?}");
        }
    }

    /// A deleted store, or seat, holds no entry: the record goes, and
    /// nothing is created in its place.
    #[test]
    fn a_store_that_is_gone_is_not_created_again() {
        for vendor in VENDORS {
            let f = Fixture::new();
            f.trust(vendor).unwrap().unwrap();
            f.drop_lane();
            fs::remove_file(f.store(vendor)).unwrap();
            assert!(f.prune().is_empty(), "{vendor:?}");
            assert!(!f.store(vendor).exists());
            assert_eq!(f.recorded(), 0);

            fs::create_dir_all(&f.lane).unwrap();
            f.seed_agy(json!([f.root]));
            f.trust(vendor).unwrap().unwrap();
            f.drop_lane();
            fs::remove_dir_all(&f.seat).unwrap();
            assert!(f.prune().is_empty(), "{vendor:?}");
            assert!(!f.seat.exists());
            assert_eq!(f.recorded(), 0);
        }
    }

    /// Revert: pass a wait in the dry run and it writes the stores and lock
    /// files; ignore `would_remove` and the live lane is not reported.
    #[test]
    fn a_dry_run_names_the_stores_and_writes_nothing() {
        let f = Fixture::new();
        for vendor in VENDORS {
            f.trust(vendor).unwrap().unwrap();
        }
        let mut stores = VENDORS.map(|vendor| f.store(vendor)).to_vec();
        stores.sort();
        // Locks a real prune would create again.
        for lock in [
            f.seat.join(".config.toml.lock"),
            f.seat.join("trusted_folders.toml.lock"),
            f.store(Vendor::Antigravity)
                .with_file_name(".settings.json.multiverse.lock"),
        ] {
            fs::remove_file(lock).unwrap();
        }
        let dry_run = |lanes: &[String]| {
            let before = f.files();
            let cleanups = prune_lane_trust(&f.state, &f.root, Some(lanes), None).unwrap();
            assert_eq!(f.files(), before);
            cleanups
        };
        let named = |cleanups: Vec<LaneTrustCleanup>| {
            assert_eq!(cleanups.len(), 1, "{cleanups:?}");
            assert!(cleanups[0].warnings.is_empty(), "{cleanups:?}");
            let mut removed = cleanups[0].removed.clone();
            removed.sort();
            assert_eq!(removed, stores);
        };

        assert!(dry_run(&[]).is_empty(), "the lane stays");
        named(dry_run(&[LANE.to_owned()]));
        f.drop_lane();
        named(dry_run(&[]));
        assert_eq!(f.recorded(), 3);
    }

    /// Two lanes are gone and one is named. Revert: ignore `only` and the
    /// other lane's entry goes too.
    #[test]
    fn only_the_named_lanes_entry_goes() {
        let f = Fixture::new();
        f.trust(Vendor::Codex).unwrap().unwrap();
        f.drop_lane();
        let named = |lane: &str, dry_run: bool| {
            let none: &[String] = &[];
            prune_lane_trust(
                &f.state,
                &f.root,
                dry_run.then_some(none),
                Some(&[lane.to_owned()]),
            )
            .unwrap()
        };

        for dry_run in [true, false] {
            assert!(named("another-lane", dry_run).is_empty());
            assert!(f.trusts(Vendor::Codex, &f.lane));
            assert_eq!(f.recorded(), 1);
        }
        assert_eq!(named(LANE, true)[0].removed, [f.store(Vendor::Codex)]);
        assert!(f.trusts(Vendor::Codex, &f.lane));
        assert_eq!(named(LANE, false)[0].removed, [f.store(Vendor::Codex)]);
        assert!(!f.trusts(Vendor::Codex, &f.lane));
        assert_eq!(f.recorded(), 0);
    }

    /// Prune waits for no vendor lock, because it holds the project lock.
    /// Revert: wait as a launch does and this takes 30 seconds.
    #[test]
    fn a_store_that_is_locked_is_left_for_the_next_prune() {
        for vendor in VENDORS {
            let f = Fixture::new();
            f.trust(vendor).unwrap().unwrap();
            f.drop_lane();
            let lock = match vendor {
                Vendor::Codex => f.seat.join(".config.toml.lock"),
                Vendor::Grok => f.seat.join("trusted_folders.toml.lock"),
                Vendor::Antigravity => f
                    .store(vendor)
                    .with_file_name(".settings.json.multiverse.lock"),
            };
            let held =
                mv_core::lock::acquire(&lock, "test", mv_core::lock::LOCK_ACQUIRE_TIMEOUT).unwrap();
            // Another thread: the locks are reentrant within one.
            let started = std::time::Instant::now();
            let cleanups = std::thread::scope(|scope| scope.spawn(|| f.prune()).join().unwrap());
            assert!(started.elapsed() < Duration::from_secs(20), "{vendor:?}");
            assert!(
                cleanups[0].warnings[0].contains("timed out"),
                "{cleanups:?}"
            );
            assert!(f.trusts(vendor, &f.lane));
            drop(held);
            assert_eq!(f.prune()[0].removed, [f.store(vendor)]);
        }
    }

    /// A dispatch that is creating the lane holds the project lock. Revert:
    /// look for the worktree without that lock, or only before it, and the
    /// entry of a lane that exists by then goes.
    #[test]
    fn a_lane_created_while_prune_waits_keeps_its_entry() {
        let f = Fixture::new();
        f.trust(Vendor::Codex).unwrap().unwrap();
        f.drop_lane();
        let preparing = mv_state::log::ProjectLog::new(&f.root).lock().unwrap();
        let lock_path = f.root.join(".multiverse/routing.log.lock");
        let cleanups = std::thread::scope(|scope| {
            let prune = scope.spawn(|| f.prune());
            mv_state::worktrees::test_support::wait_for_open_descriptors(&lock_path, 2);
            fs::create_dir_all(&f.lane).unwrap();
            drop(preparing);
            prune.join().unwrap()
        });
        assert!(cleanups.is_empty(), "{cleanups:?}");
        assert!(f.trusts(Vendor::Codex, &f.lane));
        assert_eq!(f.recorded(), 1);
    }
}
