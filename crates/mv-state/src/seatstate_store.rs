//! Atomic on-disk store for per-seat state.
//!
//! Stores cap/lend/prefer independently. This build is deliberately stricter
//! than Python: existing unreadable or invalid state refuses admission and
//! mutation, because defaulting would remove capacity and lending controls.
//! A missing file or absent seat still uses first-run defaults.
//!
//! The lock/atomic-write primitive is the same temporary shim documented in
//! [`crate::breaker_store`]. Unlike `breaker-state.json`'s lock, which
//! appends `.lock` to the full filename, this store's lock path mirrors
//! Python's `Path.with_suffix(".lock")` — it *replaces* the `.json`
//! extension, producing `seat-state.lock` (`seatstate.py:161`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::breaker_store::support;

/// One seat's cap/lend/prefer flags. Absent fields use engine defaults;
/// invalid field types reject the store rather than discard other seats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatEntry {
    /// Explicit capacity override set by `accounts limit`. `None` leaves the seat uncapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<u32>,
    /// Whether the seat is lent to other projects, set by `accounts lend`.
    /// `None` reads as lent (`true`) on the engine
    /// side, so an unmentioned seat is never accidentally blocked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lend: Option<bool>,
    /// Whether the seat is preferred for assignment, set by `accounts
    /// prefer`. `None` reads as not preferred
    /// (`false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefer: Option<bool>,
}

impl SeatEntry {
    /// True once `cap`, `lend`, and `prefer` are all unset, i.e. this
    /// entry has nothing left worth keeping. Callers that clear the last
    /// set field should pair this with [`prune_if_empty`] so the seat is
    /// dropped rather than left behind as a stray `{}`.
    pub fn is_empty(&self) -> bool {
        self.cap.is_none() && self.lend.is_none() && self.prefer.is_none()
    }
}

/// Seat state keyed by seat name.
pub type SeatMap = BTreeMap<String, SeatEntry>;

/// Path to this project's seat-state store, inside its config dir.
pub fn store_path(config_dir: &Path) -> PathBuf {
    config_dir.join("seat-state.json")
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

/// Load admission state. Only a missing file is empty; unreadable or
/// damaged state must be moved aside explicitly before admission can resume.
pub fn load(config_dir: &Path) -> Result<SeatMap, support::StoreError> {
    let path = store_path(config_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(&path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(SeatMap::new())
        }
        Err(error) => {
            return Err(support::StoreError::Unreadable {
                path,
                reason: error.to_string(),
            })
        }
    };
    serde_json::from_str(&text).map_err(|error| support::StoreError::Unreadable {
        path,
        reason: error.to_string(),
    })
}

/// Persist the seat-state store atomically, under the store's advisory
/// lock.
pub fn save(config_dir: &Path, map: &SeatMap) -> Result<(), support::StoreError> {
    let path = store_path(config_dir);
    let _lock = support::acquire(&lock_path(&path))?;
    let bytes = serde_json::to_vec_pretty(map).expect("SeatMap always serializes");
    support::write_atomic(&path, &bytes)?;
    Ok(())
}

/// Read-modify-write under the store's advisory lock; see
/// [`crate::breaker_store::with_locked`] for the same pattern. Callers that
/// clear the last of a seat's `cap`/`lend`/`prefer` should follow with
/// [`prune_if_empty`] so an emptied seat is popped rather than left as
/// `{}` (`seatstate.py:180-184,256-261`).
pub fn with_locked<T>(
    config_dir: &Path,
    f: impl FnOnce(&mut SeatMap) -> T,
) -> Result<T, support::StoreError> {
    let path = store_path(config_dir);
    let _lock = support::acquire(&lock_path(&path))?;
    let mut map = load(config_dir)?;
    let result = f(&mut map);
    let bytes = serde_json::to_vec_pretty(&map).expect("SeatMap always serializes");
    support::write_atomic(&path, &bytes)?;
    Ok(result)
}

/// Remove `seat`'s entry if it is now empty — matching Python's
/// pop-when-empty behavior rather than leaving a stray `{}`.
pub fn prune_if_empty(map: &mut SeatMap, seat: &str) {
    if map.get(seat).is_some_and(SeatEntry::is_empty) {
        map.remove(seat);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_store_loads_as_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn directory_store_refuses_reads_and_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = store_path(&root);
        fs::create_dir(&path).unwrap();
        assert!(load(&root)
            .unwrap_err()
            .to_string()
            .contains(&path.display().to_string()));
        assert!(with_locked(&root, |_| panic!("must not mutate unreadable state")).is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn damaged_store_refuses_reads_and_writes_without_changing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(store_path(dir.path()), b"{").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = store_path(&root);
        let before = fs::read(&path).unwrap();
        let error = load(&root).unwrap_err();
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("aside to reset"));
        assert!(with_locked(&root, |_| panic!("must not mutate damaged state")).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn lock_path_matches_pythons_with_suffix_not_a_json_lock_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        assert_eq!(
            lock_path(&path).file_name().unwrap(),
            "seat-state.lock",
            "Python's seatstate.py uses Path.with_suffix(\".lock\"), which \
             replaces the .json extension rather than appending to it"
        );
    }

    #[test]
    fn cap_lend_prefer_are_independently_settable() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = SeatMap::new();
        map.insert(
            "claude-1".to_string(),
            SeatEntry {
                cap: Some(2),
                lend: None,
                prefer: Some(true),
            },
        );
        save(dir.path(), &map).unwrap();
        let reloaded = load(dir.path()).unwrap();
        assert_eq!(reloaded["claude-1"].cap, Some(2));
        assert_eq!(reloaded["claude-1"].lend, None);
        assert_eq!(reloaded["claude-1"].prefer, Some(true));
    }

    #[test]
    fn setting_a_cap_does_not_disturb_that_seats_lend_flag() {
        let dir = tempfile::tempdir().unwrap();
        with_locked(dir.path(), |map| {
            map.entry("codex-1".to_string()).or_default().lend = Some(false);
        })
        .unwrap();
        with_locked(dir.path(), |map| {
            map.entry("codex-1".to_string()).or_default().cap = Some(1);
        })
        .unwrap();
        let reloaded = load(dir.path()).unwrap();
        assert_eq!(reloaded["codex-1"].lend, Some(false));
        assert_eq!(reloaded["codex-1"].cap, Some(1));
    }

    #[test]
    fn clearing_the_last_field_prunes_the_seat() {
        let dir = tempfile::tempdir().unwrap();
        with_locked(dir.path(), |map| {
            map.insert(
                "grok-1".to_string(),
                SeatEntry {
                    cap: None,
                    lend: Some(true),
                    prefer: None,
                },
            );
        })
        .unwrap();
        with_locked(dir.path(), |map| {
            if let Some(entry) = map.get_mut("grok-1") {
                entry.lend = None;
            }
            prune_if_empty(map, "grok-1");
        })
        .unwrap();
        assert!(!load(dir.path()).unwrap().contains_key("grok-1"));
    }

    #[test]
    fn an_entry_with_other_fields_set_is_not_pruned() {
        let mut map = SeatMap::new();
        map.insert(
            "claude-1".to_string(),
            SeatEntry {
                cap: Some(1),
                lend: None,
                prefer: None,
            },
        );
        prune_if_empty(&mut map, "claude-1");
        assert!(map.contains_key("claude-1"));
    }
}
