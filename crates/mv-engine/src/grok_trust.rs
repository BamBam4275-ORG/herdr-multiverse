//! Grok's per-directory folder-trust store, pre-written by
//! [`crate::runner::dispatch`] immediately before a Grok seat is launched
//! — the Grok counterpart of [`crate::codex_trust`] (card
//! `20261122-b-1961a6`).
//!
//! Grok Build asks "Do you trust the contents of this directory?" the first
//! time it opens a folder that has project instructions, hooks, or other
//! project config, and parks there until a human answers. The answer lives
//! in `$GROK_HOME/trusted_folders.toml`, one table per canonical folder
//! path:
//!
//! ```toml
//! [folders."/canonical/path/to/project"]
//! trusted = true
//! decided_at = 1795347480
//! ```
//!
//! That shape was read off a throwaway `GROK_HOME` after `grok --trust
//! inspect` (Grok Build 1.0.92), and a hand-written entry of the same shape
//! was confirmed to flip `grok inspect`'s "Project trusted" line from `no`
//! to `yes` — `decided_at` is optional to Grok, but written anyway so an
//! entry this module adds reads like one Grok wrote itself. A nested git
//! checkout is a separate workspace to Grok, so the lane worktree gets its
//! own entry beside the project root's, exactly like Codex.
//!
//! Existing trusted entries are left alone, a missing folder table is
//! appended, and an explicit `trusted = false` refuses the launch rather
//! than silently overriding a human's prior decision — the same contract
//! [`crate::codex_trust::ensure_codex_trusted`] keeps. Edits go through
//! `toml_edit::DocumentMut` so every other entry and comment in the file
//! survives byte-for-byte.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mv_core::lock::LockGuard;
use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::codex_trust::{
    entry_key, lock_trust_store, refuse_new_entry, remove_lane_entry, trusted_paths, TrustStore,
};
use crate::runner::lane_trust::{LaneEntry, LaneRecords, Vendor};

/// Everything that can go wrong persisting Grok folder trust.
#[derive(Debug, thiserror::Error)]
pub enum GrokTrustError {
    /// `trusted_folders.toml` exists but is not valid TOML.
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml_edit::TomlError,
    },
    /// The `folders` key (or one folder's own entry) exists but is not a
    /// TOML table.
    #[error("Grok folders table in {0} is not a table")]
    NotATable(PathBuf),
    /// An existing entry for `path` says `trusted = false` (or anything
    /// other than `true`) — refused rather than silently overridden.
    #[error("Grok folder {path:?} is explicitly not trusted")]
    ExplicitlyUntrusted { path: PathBuf },
    /// Could not acquire the exclusive lock on `trusted_folders.toml`.
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
    /// Any other filesystem failure reading or writing the store.
    #[error(transparent)]
    Io(#[from] io::Error),
}

const STORE_FILENAME: &str = "trusted_folders.toml";

/// Persist `trusted = true` for `worktree` and `project_root` in the Grok
/// `trusted_folders.toml` under `grok_home`, creating `grok_home` if it
/// does not already exist.
///
/// Both paths are canonicalized before use (Grok keys the store by the
/// resolved path — `/private/var/...` on macOS, not `/var/...`), so the
/// same worktree reached two different ways collapses to one entry, and a
/// reader-mode dispatch, where `worktree == project_root`, writes only one.
/// A symlinked store is resolved before locking and writing, refusing a
/// dangling link or a target that is not a regular file owned by the current
/// user. Linked stores retain their ordinary permission bits. Locks the seat's
/// `trusted_folders.toml.lock` first, then the canonical `<target>.lock`
/// sidecar, so aliases serialize and both possible Grok lock paths are held.
///
/// `records` and the returned lane entry are as for
/// [`crate::codex_trust::ensure_codex_trusted`], and so is Windows, where only
/// an entry that is already there is used.
pub fn ensure_grok_trusted(
    grok_home: &Path,
    worktree: &Path,
    project_root: &Path,
    records: Option<&LaneRecords>,
) -> Result<Option<LaneEntry>, GrokTrustError> {
    fs::create_dir_all(grok_home)?;
    let store = TrustStore::resolve(grok_home, STORE_FILENAME)?;
    let store_path = &store.path;
    let _guards = lock_store(grok_home, store_path, mv_core::lock::LOCK_ACQUIRE_TIMEOUT)?;

    let paths = trusted_paths(project_root, worktree)?;

    store.update(|text| {
        let mut doc: DocumentMut = text.parse().map_err(|source| GrokTrustError::Parse {
            path: store_path.clone(),
            source,
        })?;

        let folders = doc
            .entry("folders")
            .or_insert_with(|| {
                let mut table = Table::new();
                table.set_implicit(true);
                Item::Table(table)
            })
            .as_table_like_mut()
            .ok_or_else(|| GrokTrustError::NotATable(store_path.clone()))?;

        let decided_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let decided_at = i64::try_from(decided_at).unwrap_or(i64::MAX);
        let mut changed = false;
        let mut lane_entry = None;
        for path in &paths {
            let key = entry_key(folders, path)?;
            let records = records.filter(|records| records.lane() == path);
            match folders.get_mut(&key) {
                Some(item) => {
                    let folder = item
                        .as_table_like_mut()
                        .ok_or_else(|| GrokTrustError::NotATable(store_path.clone()))?;
                    match folder.get("trusted") {
                        Some(value) if value.as_bool() == Some(true) => {
                            lane_entry = records
                                .and_then(|records| records.known(Vendor::Grok, store_path))
                                .filter(|entry| is_recorded_trust(folder, entry));
                        }
                        Some(_) => {
                            return Err(GrokTrustError::ExplicitlyUntrusted { path: path.clone() })
                        }
                        None => {
                            folder.insert("trusted", Item::Value(true.into()));
                            if folder.get("decided_at").is_none() {
                                folder.insert("decided_at", Item::Value(decided_at.into()));
                            }
                            changed = true;
                        }
                    }
                }
                None => {
                    refuse_new_entry("Grok", path)?;
                    if let Some(records) = records {
                        let entry = LaneEntry {
                            vendor: Vendor::Grok,
                            config_dir: fs::canonicalize(grok_home)?,
                            store: store_path.clone(),
                            lane: path.clone(),
                            decided_at: Some(decided_at),
                        };
                        records.add(&entry)?;
                        lane_entry = Some(entry);
                    }
                    let mut table = Table::new();
                    table.insert("trusted", Item::Value(true.into()));
                    table.insert("decided_at", Item::Value(decided_at.into()));
                    folders.insert(&key, Item::Table(table));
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

/// Whether a folder's table is exactly what [`ensure_grok_trusted`] wrote for
/// `entry`. Another `decided_at` is a later decision, Grok's or a human's.
fn is_recorded_trust(folder: &dyn TableLike, entry: &LaneEntry) -> bool {
    folder.len() == 2
        && folder.get("trusted").and_then(Item::as_bool) == Some(true)
        && entry.decided_at.is_some()
        && folder.get("decided_at").and_then(Item::as_integer) == entry.decided_at
}

/// The Grok counterpart of [`crate::codex_trust::remove_codex_lane`].
pub(crate) fn remove_grok_lane(
    records: &LaneRecords,
    entry: &LaneEntry,
    wait: Option<Duration>,
) -> Result<bool, GrokTrustError> {
    let Some(store) = TrustStore::recorded(entry, STORE_FILENAME)? else {
        if wait.is_some() {
            records.remove(entry)?;
        }
        return Ok(false);
    };
    let store_path = &store.path;
    let _guards = wait
        .map(|wait| lock_store(&entry.config_dir, store_path, wait))
        .transpose()?;
    // Read again under the lock: it holds the `decided_at` to look for.
    let Some(entry) = records.read(Vendor::Grok, store_path)? else {
        return Ok(false);
    };
    let removed = store.update(|text| -> Result<_, GrokTrustError> {
        let mut doc: DocumentMut = text.parse().map_err(|source| GrokTrustError::Parse {
            path: store_path.clone(),
            source,
        })?;
        let removed = remove_lane_entry(&mut doc, "folders", &entry.lane, |folder| {
            is_recorded_trust(folder, &entry)
        });
        let bytes = (wait.is_some() && removed).then(|| doc.to_string().into_bytes());
        Ok((bytes, removed))
    })?;
    if wait.is_some() {
        records.remove(&entry)?;
    }
    Ok(removed)
}

/// Always lock the seat path first, then the canonical target. This excludes
/// Grok whether it locks the seat path or resolves the link, while aliases
/// across seats serialize on the target lock.
/// `wait` bounds each of the two.
fn lock_store(
    grok_home: &Path,
    store_path: &Path,
    wait: Duration,
) -> Result<[LockGuard; 2], GrokTrustError> {
    let mut lock_path = store_path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let seat_lock_path = fs::canonicalize(grok_home)?.join("trusted_folders.toml.lock");
    let seat = lock_trust_store(&seat_lock_path, "grok-trust", wait)?;
    let target = lock_trust_store(&lock_path, "grok-trust", wait)?;
    Ok([target, seat])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::codex_trust::validate_symlink_target;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    fn folders(home: &Path) -> (String, DocumentMut) {
        let rendered = fs::read_to_string(home.join(STORE_FILENAME)).unwrap();
        let doc = rendered.parse().unwrap();
        (rendered, doc)
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn adds_entries_for_both_paths_without_disturbing_unrelated_content() {
        let home = mv_core::test_support::private_tempdir();
        let existing = mv_core::test_support::private_tempdir();
        let existing_resolved = fs::canonicalize(existing.path()).unwrap();
        fs::write(
            home.path().join(STORE_FILENAME),
            format!(
                "# kept\n[folders.\"{}\"]\ntrusted = true\ndecided_at = 1\n",
                existing_resolved.display()
            ),
        )
        .unwrap();

        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(home.path(), lane.path(), project.path(), None).unwrap();

        let (rendered, doc) = folders(home.path());
        assert!(rendered.starts_with(&format!(
            "# kept\n[folders.\"{}\"]\ntrusted = true\ndecided_at = 1\n",
            existing_resolved.display()
        )));
        let table = doc["folders"].as_table().unwrap();
        for path in [existing.path(), project.path(), lane.path()] {
            let resolved = fs::canonicalize(path).unwrap();
            let key = resolved.to_string_lossy().into_owned();
            assert_eq!(
                table[key.as_str()]["trusted"].as_bool(),
                Some(true),
                "{key} missing or untrusted in {rendered}"
            );
            assert!(table[key.as_str()]["decided_at"].as_integer().is_some());
        }
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn writes_the_shape_grok_itself_writes() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(home.path(), project.path(), project.path(), None).unwrap();

        let (rendered, _) = folders(home.path());
        let resolved = fs::canonicalize(project.path()).unwrap();
        let header = format!(
            "[folders.\"{}\"]\ntrusted = true\ndecided_at = ",
            resolved.display()
        );
        assert!(rendered.starts_with(&header), "{rendered}");
        assert!(!rendered.contains("[folders]\n"), "{rendered}");
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn a_second_call_is_a_byte_identical_no_op() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(home.path(), lane.path(), project.path(), None).unwrap();
        let first = fs::read(home.path().join(STORE_FILENAME)).unwrap();
        ensure_grok_trusted(home.path(), lane.path(), project.path(), None).unwrap();
        let second = fs::read(home.path().join(STORE_FILENAME)).unwrap();

        assert_eq!(first, second);
    }

    /// Card `20261229-b-fce3b7`. Revert: ignore `decided_at` and a later
    /// decision goes with the lane.
    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn a_removed_lane_loses_only_the_entry_recorded_for_it() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();
        let lane = fs::canonicalize(lane.path()).unwrap();
        let state = mv_core::test_support::private_tempdir();
        let state = fs::canonicalize(state.path()).unwrap();
        let records = LaneRecords::for_test(&state, &lane);
        let trust = || {
            ensure_grok_trusted(home.path(), &lane, project.path(), Some(&records))
                .unwrap()
                .unwrap()
        };
        let remove = |entry: &LaneEntry| {
            remove_grok_lane(&records, entry, Some(Duration::from_secs(30))).unwrap()
        };
        ensure_grok_trusted(home.path(), project.path(), project.path(), None).unwrap();
        let (before, _) = folders(home.path());

        let entry = trust();
        assert_ne!(folders(home.path()).0, before);
        assert!(remove(&entry));
        assert_eq!(folders(home.path()).0, before);

        let entry = trust();
        let edited = folders(home.path()).0.replace(
            &format!("decided_at = {}", entry.decided_at.unwrap()),
            "decided_at = 1",
        );
        fs::write(home.path().join(STORE_FILENAME), &edited).unwrap();
        assert!(!remove(&entry));
        assert_eq!(folders(home.path()).0, edited);
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn a_reader_dispatch_with_one_path_adds_exactly_one_entry() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(home.path(), project.path(), project.path(), None).unwrap();

        let (_, doc) = folders(home.path());
        assert_eq!(doc["folders"].as_table().unwrap().len(), 1);
    }

    #[test]
    fn refuses_an_explicit_untrusted_entry_rather_than_overriding_it() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        fs::write(
            home.path().join(STORE_FILENAME),
            format!(
                "[folders.'{}']\ntrusted = false\ndecided_at = 1\n",
                fs::canonicalize(project.path()).unwrap().display()
            ),
        )
        .unwrap();

        let err =
            ensure_grok_trusted(home.path(), project.path(), project.path(), None).unwrap_err();
        assert!(matches!(err, GrokTrustError::ExplicitlyUntrusted { .. }));
        let (rendered, _) = folders(home.path());
        assert!(rendered.contains("trusted = false"));
    }

    // Unix only: on Windows no entry is added yet.
    #[cfg(unix)]
    #[test]
    fn creates_grok_home_and_store_when_neither_exists() {
        let home = mv_core::test_support::private_tempdir();
        let grok_home = home.path().join("nested").join("grok-home");
        let project = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(&grok_home, project.path(), project.path(), None).unwrap();

        assert!(grok_home.join(STORE_FILENAME).exists());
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
        let link = home.join("trusted_folders.toml");
        let destination = Path::new("../dotfiles/seat-trust.toml");
        symlink(destination, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(&home, lane.path(), project.path(), None).unwrap();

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
                doc["folders"][path_key.as_ref()]["trusted"].as_bool(),
                Some(true)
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
        assert!(dotfiles.join("seat-trust.toml.lock").is_file());
        assert!(home.join("trusted_folders.toml.lock").is_file());
    }

    #[test]
    #[cfg(unix)]
    fn seat_local_fifo_is_refused_without_waiting_for_a_writer() {
        use std::os::unix::fs::FileTypeExt;
        use std::sync::mpsc;
        use std::time::Duration;

        let home = mv_core::test_support::private_tempdir();
        let home_path = fs::canonicalize(home.path()).unwrap();
        let store = home_path.join("trusted_folders.toml");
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
            let result = ensure_grok_trusted(&home_path, &project_path, &project_path, None);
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
        let link = home.join("trusted_folders.toml");
        symlink(&target, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();
        let project_path = fs::canonicalize(project.path()).unwrap();

        ensure_grok_trusted(&home, &project_path, &project_path, None).unwrap();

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
            let link = home.join("trusted_folders.toml");
            symlink(&target, &link).unwrap();
            let project = mv_core::test_support::private_tempdir();
            let (send, receive) = mpsc::channel();
            let worker_home = home.clone();
            let worker = std::thread::spawn(move || {
                let error = ensure_grok_trusted(&worker_home, project.path(), project.path(), None)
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
        let link = root_path.join("trusted_folders.toml");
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
        let store = home.path().join("trusted_folders.toml");
        fs::write(&store, "# kept\nmodel = \"x\"\n").unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o644)).unwrap();
        let project = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(home.path(), project.path(), project.path(), None).unwrap();

        assert_eq!(fs::metadata(&store).unwrap().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&store).unwrap().starts_with("# kept\n"));
    }

    #[test]
    #[cfg(unix)]
    fn dangling_store_symlink_is_refused_without_replacing_link() {
        let root = mv_core::test_support::private_tempdir();
        let link = root.path().join("trusted_folders.toml");
        let destination = Path::new("missing-trust.toml");
        std::os::unix::fs::symlink(destination, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();

        let error =
            ensure_grok_trusted(root.path(), project.path(), project.path(), None).unwrap_err();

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
        let link = home.join(STORE_FILENAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // The normal case: the operator owns the linked store, so passing
        // the real current uid to the target check must accept it.
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().uid(),
            mv_core::proc::current_uid()
        );
        let project = mv_core::test_support::private_tempdir();

        ensure_grok_trusted(&home, project.path(), project.path(), None).unwrap();

        assert_eq!(fs::read_link(&link).unwrap(), target);
        let rendered = fs::read_to_string(&target).unwrap();
        assert!(rendered.starts_with("# kept\n"), "{rendered}");
        let doc: DocumentMut = rendered.parse().unwrap();
        let key = project.path().to_string_lossy();
        assert_eq!(
            doc["folders"][key.as_ref()]["trusted"].as_bool(),
            Some(true),
            "{rendered}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_held_seat_lock_excludes_the_writer_until_released() {
        use std::sync::mpsc::{self, RecvTimeoutError};
        use std::time::Duration;

        // Seat-local: the seat lock is also the target lock. Symlinked: the
        // target lock is a different file, so only the seat lock can block.
        for linked in [false, true] {
            let root = mv_core::test_support::private_tempdir();
            let home = root.path().join("seat");
            fs::create_dir(&home).unwrap();
            let store = if linked {
                let target = root.path().join("trust.toml");
                fs::write(&target, "# kept\n").unwrap();
                std::os::unix::fs::symlink(&target, home.join(STORE_FILENAME)).unwrap();
                target
            } else {
                let store = home.join(STORE_FILENAME);
                fs::write(&store, "# kept\n").unwrap();
                store
            };
            let seat_lock_path = home.join("trusted_folders.toml.lock");
            let project = mv_core::test_support::private_tempdir();
            let project_path = project.path().to_path_buf();

            // The lock is reentrant per thread by path, so the holder must be
            // a thread other than the writer's worker.
            let (held_send, held_receive) = mpsc::channel();
            let (release_send, release_receive) = mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
                let guard = mv_core::lock::acquire_with(
                    &seat_lock_path,
                    "test-holder",
                    mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
                    || mv_core::lock::open_lock_file(&seat_lock_path),
                )
                .unwrap();
                held_send.send(()).unwrap();
                // Released on request, or when the test thread hangs up.
                release_receive.recv().ok();
                drop(guard);
            });
            held_receive
                .recv_timeout(Duration::from_secs(5))
                .expect("holder must acquire the seat lock");

            let (done_send, done_receive) = mpsc::channel();
            let worker_home = home.clone();
            let worker = std::thread::spawn(move || {
                let result = ensure_grok_trusted(&worker_home, &project_path, &project_path, None);
                done_send.send(result).ok();
            });

            let early = done_receive.recv_timeout(Duration::from_millis(300));
            let blocked = matches!(early, Err(RecvTimeoutError::Timeout));
            let while_held = fs::read_to_string(&store).unwrap();
            release_send.send(()).unwrap();
            holder.join().unwrap();
            let finished = match early {
                Ok(result) => Ok(result),
                Err(_) => done_receive.recv_timeout(Duration::from_secs(5)),
            };
            worker.join().unwrap();

            assert!(
                blocked,
                "linked={linked}: writer finished while seat lock held"
            );
            assert_eq!(while_held, "# kept\n", "linked={linked}");
            finished
                .expect("writer must finish within 5s of the seat lock's release")
                .unwrap();
            let rendered = fs::read_to_string(&store).unwrap();
            let doc: DocumentMut = rendered.parse().unwrap();
            let key = project.path().to_string_lossy();
            assert_eq!(
                doc["folders"][key.as_ref()]["trusted"].as_bool(),
                Some(true),
                "linked={linked}: {rendered}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_uses_an_entry_that_is_there_and_adds_none() {
        let home = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();
        let store = home.path().join(STORE_FILENAME);
        let trusted = format!(
            "[folders.'{}']\ntrusted = true\n",
            project.path().display().to_string().to_lowercase()
        );
        fs::write(&store, &trusted).unwrap();
        let ensure = |lane: &Path| ensure_grok_trusted(home.path(), lane, project.path(), None);

        assert!(ensure(project.path()).unwrap().is_none());
        let error = ensure(lane.path()).unwrap_err().to_string();
        assert!(error.contains("not supported on Windows yet"), "{error}");
        assert_eq!(fs::read_to_string(&store).unwrap(), trusted);
    }
}
