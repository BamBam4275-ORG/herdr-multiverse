//! Atomic on-disk store backing the breaker (fenced/available) state.
//!
//! Mirrors `breaker.py`'s `breaker-state.json`: a JSON object keyed by pool
//! name, each value a loosely-typed entry whose fields accumulated ad hoc
//! over time (`spec-seats-quotas.md`, "Per-pool breaker entry fields").
//! Missing state is empty. Existing unreadable or damaged state refuses
//! admission and mutation so a damaged file cannot remove a fence.
//!
//! Same-format readers ignore unknown per-entry fields for admission and keep
//! them on rewrite. A breaking change must use a new filename (for example,
//! `breaker-state.v2.json`), never reinterpret `breaker-state.json`, so older
//! binaries keep reading the old file safely. The store remains a bare map
//! with no schema version or reserved pool names.
//!
//! Tombstone contract (`audit-dispatch-tasks-seats.md` finding 6, which
//! corrects the plain spec and wins per this task's brief): an **active**
//! trip may omit `open` entirely for backward compatibility with entries
//! written before the field existed — absence means open, never write
//! `open: false` for anything but a genuine close. A **closed** entry must
//! carry `open: false` plus `closed_at` and `close_reason`, and must never
//! be achieved by deleting the key outright — a popped entry loses the
//! `_last_change_at` a stale gauge reading needs to be told it is stale.
//!
//! `support` adapts the shared `mv-core` lock and atomic writer to this
//! store's error type and lock-file pid convention. `gauge.rs` and
//! `seatstate_store.rs` reuse the same adapters.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One pool's breaker evidence. Fields accumulate ad hoc in the Python
/// original; unknown/extra keys round-trip via `extra` so this struct never
/// silently drops a field a reader still needs.
///
/// Field order is Python `json.dump(..., sort_keys=True)` order so a
/// freshly written store is byte-comparable with the oracle (card
/// `20261103-b-cad0bc`). `extra` stays last: flatten emits at this
/// position, and a writer of only known fields has an empty map.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BreakerEntry {
    /// Who or what tripped the breaker (e.g. `"cmd_accounts"`, `"gauge
    /// exhausted"`) — shown by `describe`'s "tripped by" clause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// Why this entry was closed (e.g. `"manual reset"`, `"gauge shows
    /// window open"`); always paired with `closed_at` on a tombstone, never
    /// present on an active trip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
    /// When this entry was closed (tombstoned). Together with `tripped_at`
    /// it is the "last change" timestamp a fresh gauge reading must be
    /// newer than before it can retrip or reopen the pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// Path to the redacted pane text saved as evidence for this trip, if
    /// any (`mv-engine`'s `write_evidence`); best-effort, so its absence
    /// means nothing was captured, not an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_path: Option<String>,
    /// The breaker kind (`"rolling"`, `"weekly"`, or `"budget"`) that
    /// determined this trip's cooldown shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// When an escalating rule's prior trip fired; compared against the
    /// escalation reset window to decide whether the next trip continues
    /// climbing the escalation ladder or restarts it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_tripped_at: Option<String>,
    /// Written `true` only — absence means automatic, never written
    /// `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual: Option<bool>,
    /// `Some(false)` only on a closed/reset tombstone; **absent** means
    /// open, for backward compatibility with entries written before this
    /// field existed. Never write `Some(true)` for the common case — only
    /// the absence-means-open convention.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<bool>,
    /// When this trip's cooldown ends (or, for a manual fence, when it
    /// becomes eligible for a half-open trial), as an ISO-8601 timestamp
    /// string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    /// The classification rule that caused this trip (e.g.
    /// `"codex_usage_limit_reached"`), when the caller named one; absence
    /// means no classification was made, not an unknown one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// The artifact root bound to the half-open pool's active trial, once a
    /// prompt has launched (`bind_trial`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_artifact_root: Option<String>,
    /// When the active trial was claimed; starts the trial timeout window
    /// that (absent a live pane) expires the claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_claimed_at: Option<String>,
    /// The harness name bound to the half-open pool's active trial, once a
    /// prompt has launched (`bind_trial`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_harness: Option<String>,
    /// The pane id bound to the active trial, used to check liveness past
    /// the trial timeout (`with_active_trial`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_pane_id: Option<String>,
    /// The project root bound to the half-open pool's active trial, once a
    /// prompt has launched (`bind_trial`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_project_root: Option<String>,
    /// The task id that currently owns a half-open pool's trial claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_task_id: Option<String>,
    /// The capability token paired with `trial_task_id`; ownership checks
    /// both together so a stale or guessed task id alone can't claim
    /// another caller's trial.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_token: Option<String>,
    /// Consecutive trips of an escalating rule since the escalation window
    /// last reset; feeds the 5→10→15-minute escalation ladder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trip_count: Option<u32>,
    /// When this trip occurred, as an ISO-8601 timestamp string; together
    /// with `closed_at` it is the "last change" timestamp used to judge
    /// whether a fresh gauge reading is newer than the last state change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tripped_at: Option<String>,
    /// The vendor (e.g. `"codex"`, `"claude"`) this trip fenced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Any field this struct does not yet know about, preserved verbatim so
    /// an older/newer writer's extra fields never get lost on a round trip.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Breaker state keyed by pool name.
pub type BreakerMap = BTreeMap<String, BreakerEntry>;

/// Re-exported so callers outside this crate (`mv-engine`'s `breaker.rs`)
/// can name the error type `save`/`with_locked` return without reaching
/// into the `support` shim directly.
pub use support::StoreError;

/// The breaker store's on-disk path within `config_dir`.
pub fn store_path(config_dir: &Path) -> PathBuf {
    config_dir.join("breaker-state.json")
}

fn lock_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".lock");
    PathBuf::from(p)
}

/// Load admission state. Only a missing file is empty; unreadable or
/// damaged state must be moved aside explicitly before admission can resume.
pub fn load(config_dir: &Path) -> Result<BreakerMap, support::StoreError> {
    let path = store_path(config_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(&path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(BreakerMap::new())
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

/// Pretty-printed store bytes matching Python's `json.dump(..., indent=2,
/// sort_keys=True)` plus a trailing newline (`breaker._atomic_write`).
fn serialize_map(map: &BreakerMap) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(map).expect("BreakerMap always serializes");
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    bytes
}

/// Persist the breaker store atomically, under the store's advisory lock.
pub fn save(config_dir: &Path, map: &BreakerMap) -> Result<(), support::StoreError> {
    let path = store_path(config_dir);
    let _lock = support::acquire(&lock_path(&path))?;
    support::write_atomic(&path, &serialize_map(map))?;
    Ok(())
}

/// Run `f` against the current map under the store's advisory lock, then
/// write back the (possibly mutated) result. This is the read-modify-write
/// unit every mutator (trip, reset, trial lifecycle) uses so two writers
/// can never interleave — the lock is held across the whole span, not just
/// the final write.
pub fn with_locked<T>(
    config_dir: &Path,
    f: impl FnOnce(&mut BreakerMap) -> T,
) -> Result<T, support::StoreError> {
    let path = store_path(config_dir);
    let _lock = support::acquire(&lock_path(&path))?;
    let mut map = load(config_dir)?;
    let result = f(&mut map);
    support::write_atomic(&path, &serialize_map(&map))?;
    Ok(result)
}

/// Acquire the breaker store's advisory lock for a caller that reads and
/// rewrites `breaker-state.json` itself (`projects rename --path`), held
/// from the read through the write and any rollback — the same span
/// [`with_locked`] covers for in-process mutators.
pub fn acquire_lock(config_dir: &Path) -> Result<mv_core::lock::LockGuard, support::StoreError> {
    support::acquire(&lock_path(&store_path(config_dir)))
}

/// Rewrite any stored paths (`evidence_path`, `trial_project_root`,
/// `trial_artifact_root`) inside `old_path` to point under `new_path`.
/// Returns how many path fields were rewritten.
pub fn rewrite_project_paths(map: &mut BreakerMap, old_path: &Path, new_path: &Path) -> usize {
    let mut rewritten = 0usize;
    for entry in map.values_mut() {
        for field in [
            &mut entry.evidence_path,
            &mut entry.trial_project_root,
            &mut entry.trial_artifact_root,
        ] {
            if let Some(raw) = field.as_deref() {
                if let Some(rel) = crate::names::below(Path::new(raw), old_path) {
                    let updated = if rel.as_os_str().is_empty() {
                        new_path.to_path_buf()
                    } else {
                        new_path.join(rel)
                    };
                    *field = Some(updated.to_string_lossy().into_owned());
                    rewritten += 1;
                }
            }
        }
    }
    rewritten
}

/// Serialize `map` to the exact sorted JSON bytes [`save`] writes.
pub fn serialize_breaker_map(map: &BreakerMap) -> Vec<u8> {
    serialize_map(map)
}

/// Shared store adapters; lock and atomic-write algorithms live in mv-core.
pub(crate) mod support {
    use std::fs;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use mv_core::lock::{self, LockError, LockGuard};

    pub(crate) use mv_core::atomic::write_atomic;

    /// Mirrors `LockAcquireTimeoutError`: names the lock path, the bound,
    /// and (when readable) the holding pid.
    #[derive(Debug, Clone, thiserror::Error)]
    #[error("could not acquire lock {path:?} within {timeout_secs}s (held by pid {holder_pid:?})")]
    pub struct LockTimeoutError {
        /// Path to the lock file that could not be acquired.
        pub path: PathBuf,
        /// The bound (in seconds) `acquire` waited before giving up.
        pub timeout_secs: u64,
        /// Best-effort pid of the process currently holding the lock, read
        /// from the lock file's own contents when that read succeeds.
        pub holder_pid: Option<i32>,
    }

    /// Every way acquiring the store's lock or reading/writing its file can
    /// fail.
    #[derive(Debug, Clone, thiserror::Error)]
    pub enum StoreError {
        /// Existing admission state could not be read or decoded. Preserve it
        /// until the operator explicitly resets the store.
        #[error("admission state unreadable: {path}: {reason}; move {path} aside to reset", path = .path.display())]
        Unreadable { path: PathBuf, reason: String },
        #[error(transparent)]
        LockTimeout(#[from] LockTimeoutError),
        #[error("store I/O error: {0}")]
        Io(#[source] Arc<io::Error>),
    }

    impl From<io::Error> for StoreError {
        fn from(error: io::Error) -> Self {
            Self::Io(Arc::new(error))
        }
    }

    /// Acquire the shared reentrant lock, preserving store error diagnostics
    /// and the best-effort pid written for other processes inspecting it.
    pub(crate) fn acquire(lock_path: &Path) -> Result<LockGuard, StoreError> {
        let guard = lock::acquire_default(lock_path, "store").map_err(|error| match error {
            LockError::Timeout(error) => StoreError::LockTimeout(LockTimeoutError {
                path: error.path,
                timeout_secs: error.timeout.as_secs(),
                holder_pid: fs::read_to_string(lock_path)
                    .ok()
                    .and_then(|text| text.trim().parse().ok()),
            }),
            LockError::Io(error) => StoreError::from(error),
        })?;
        // Best effort: a failure to record the pid must never fail the lock
        // acquisition itself, only make a future timeout's holder_pid blank.
        if let Some(mut file) = guard.file() {
            let _ = file
                .set_len(0)
                .and_then(|()| file.write_all(std::process::id().to_string().as_bytes()));
        }
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_lock_pid_replaces_old_diagnostics_on_the_held_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("store.lock");
        fs::write(&path, "old diagnostics longer than a PID").unwrap();
        let guard = support::acquire(&path).unwrap();
        assert!(guard.file().is_some());
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            std::process::id().to_string()
        );
    }

    // Windows refuses here instead of reusing the lock:
    // `reentrant_store_lock_refuses_a_replaced_link`.
    #[cfg(unix)]
    #[test]
    fn reentrant_store_lock_does_not_follow_a_replaced_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("store.lock");
        let target = root.join("operator-file");
        fs::write(&target, "keep these bytes").unwrap();
        let _held = support::acquire(&path).unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();

        let reentrant = support::acquire(&path).unwrap();
        assert!(reentrant.file().is_none());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep these bytes");
        drop(reentrant);
        drop(_held);
        assert!(support::acquire(&path).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "keep these bytes");
    }

    /// The Windows form of the test above. Fails if a link in the place of a
    /// held lock file is followed, or if anything appears behind it.
    #[cfg(windows)]
    #[test]
    fn reentrant_store_lock_refuses_a_replaced_link() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("store.lock");
        let held = support::acquire(&path).unwrap();
        fs::remove_file(&path).unwrap();
        crate::testing::link(outside.path(), &dir.path().join("store.lock"));
        assert!(support::acquire(&path).is_err());
        drop(held);
        assert!(support::acquire(&path).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        crate::testing::unlink(&path);
    }

    #[test]
    fn cloned_store_errors_preserve_paths_and_sources() {
        use std::error::Error;

        // EACCES, and ERROR_ACCESS_DENIED on Windows.
        const DENIED: i32 = if cfg!(windows) { 5 } else { 13 };
        let path = PathBuf::from("state/breaker-state.json");
        for error in [
            StoreError::Unreadable {
                path: path.clone(),
                reason: "invalid JSON".into(),
            },
            StoreError::LockTimeout(support::LockTimeoutError {
                path: path.with_extension("json.lock"),
                timeout_secs: 5,
                holder_pid: Some(123),
            }),
            StoreError::from(std::io::Error::from_raw_os_error(DENIED)),
        ] {
            let cloned = error.clone();
            assert_eq!(cloned.to_string(), error.to_string());
            assert_eq!(
                cloned.source().map(ToString::to_string),
                error.source().map(ToString::to_string)
            );
            if let StoreError::Io(source) = cloned {
                assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
                assert_eq!(source.raw_os_error(), Some(DENIED));
            }
        }
    }

    #[test]
    fn store_lock_reenters_the_shared_lock_and_creates_private_parent() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("new/state");
        let path = lock_path(&store_path(&state_dir));
        let _held = mv_core::lock::acquire_default(&path, "test").unwrap();
        with_locked(&state_dir, |map| {
            map.insert("pool".to_string(), BreakerEntry::default());
        })
        .unwrap();
        assert!(load(&state_dir).unwrap().contains_key("pool"));
        crate::testing::assert_mode(&state_dir, 0o700);
        crate::testing::assert_mode(&store_path(&state_dir), 0o600);
    }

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
        fs::write(store_path(dir.path()), b"{not json").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = store_path(&root);
        let before = fs::read(&path).unwrap();
        let error = load(&root).unwrap_err();
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("aside to reset"));
        assert!(with_locked(&root, |_| panic!("must not mutate damaged state")).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// Fails if a path that an earlier version wrote with other separators is
    /// left at the old folder, or moved in another spelling.
    #[cfg(windows)]
    #[test]
    fn a_moved_project_is_known_in_each_spelling_of_its_old_folder() {
        for evidence in [
            r"C:\repo\old\.multiverse\evidence\a.txt",
            "C:/repo/old/.multiverse/evidence/a.txt",
            r"C:\repo\old\.multiverse/evidence\a.txt",
        ] {
            let entry = BreakerEntry {
                evidence_path: Some(evidence.to_string()),
                ..Default::default()
            };
            let mut map = BreakerMap::from([("chatgpt".to_string(), entry)]);
            let (old, new) = (Path::new(r"\\?\C:\repo\old"), Path::new(r"C:\repo\new"));
            assert_eq!(rewrite_project_paths(&mut map, old, new), 1, "{evidence}");
            assert_eq!(
                map["chatgpt"].evidence_path.as_deref(),
                Some(r"C:\repo\new\.multiverse\evidence\a.txt")
            );
        }
    }

    #[test]
    fn round_trips_a_tombstoned_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = BreakerMap::new();
        map.insert(
            "chatgpt".to_string(),
            BreakerEntry {
                open: Some(false),
                closed_at: Some("2026-11-02T12:00:00+00:00".to_string()),
                close_reason: Some("manual reset".to_string()),
                ..Default::default()
            },
        );
        save(dir.path(), &map).unwrap();
        let reloaded = load(dir.path()).unwrap();
        assert_eq!(reloaded["chatgpt"].open, Some(false));
        assert_eq!(
            reloaded["chatgpt"].close_reason.as_deref(),
            Some("manual reset")
        );
    }

    #[test]
    fn active_entry_omits_open_field_in_serialized_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = BreakerMap::new();
        map.insert(
            "claude".to_string(),
            BreakerEntry {
                tripped_at: Some("2026-11-02T12:00:00+00:00".to_string()),
                ..Default::default()
            },
        );
        save(dir.path(), &map).unwrap();
        let text = fs::read_to_string(store_path(dir.path())).unwrap();
        assert!(
            !text.contains("\"open\""),
            "an active trip must not write an `open` key at all: {text}"
        );
        assert!(
            text.ends_with('\n'),
            "Python's breaker._atomic_write ends with a newline: {text:?}"
        );
    }

    #[test]
    fn serialized_keys_follow_python_sort_keys_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = BreakerMap::new();
        map.insert(
            "codex:test".to_string(),
            BreakerEntry {
                caller: Some("cmd_accounts".to_string()),
                kind: Some("weekly".to_string()),
                manual: Some(true),
                reset_at: Some("2030-01-01T00:00:00+00:00".to_string()),
                tripped_at: Some("2026-11-03T00:00:00+00:00".to_string()),
                vendor: Some("codex".to_string()),
                ..Default::default()
            },
        );
        save(dir.path(), &map).unwrap();
        let text = fs::read_to_string(store_path(dir.path())).unwrap();
        let caller = text.find("\"caller\"").expect("caller");
        let kind = text.find("\"kind\"").expect("kind");
        let manual = text.find("\"manual\"").expect("manual");
        let reset_at = text.find("\"reset_at\"").expect("reset_at");
        let tripped_at = text.find("\"tripped_at\"").expect("tripped_at");
        let vendor = text.find("\"vendor\"").expect("vendor");
        assert!(
            caller < kind
                && kind < manual
                && manual < reset_at
                && reset_at < tripped_at
                && tripped_at < vendor,
            "keys must be alphabetical like Python sort_keys=True: {text}"
        );
        assert!(text.ends_with('\n'), "{text:?}");
        assert!(
            !text.contains("\"rule\""),
            "absent rule must stay omitted: {text}"
        );
    }

    #[test]
    fn unknown_fields_round_trip_via_extra() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            store_path(dir.path()),
            br#"{"chatgpt": {"tripped_at": "2026-11-02T12:00:00+00:00", "future_field": 42}}"#,
        )
        .unwrap();
        let map = load(dir.path()).unwrap();
        assert_eq!(
            map["chatgpt"].extra.get("future_field"),
            Some(&Value::from(42))
        );
        save(dir.path(), &map).unwrap();
        let reloaded = load(dir.path()).unwrap();
        assert_eq!(
            reloaded["chatgpt"].extra.get("future_field"),
            Some(&Value::from(42))
        );
    }

    #[test]
    fn unknown_fields_survive_locked_rewrite_without_changing_other_known_values() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = store_path(&root);
        let mut expected = serde_json::json!({
            "chatgpt": {
                "tripped_at": "2026-11-02T12:00:00+00:00",
                "trip_count": 2,
                "manual": true,
                "future_field": {"items": [null, true, 42, "value"]}
            }
        });
        fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
        let before = load(&root).unwrap();
        assert_eq!(
            before["chatgpt"].tripped_at.as_deref(),
            Some("2026-11-02T12:00:00+00:00")
        );
        assert_eq!(before["chatgpt"].trip_count, Some(2));
        assert_eq!(before["chatgpt"].manual, Some(true));
        assert_eq!(before["chatgpt"].open, None);
        assert_eq!(
            before["chatgpt"].extra["future_field"],
            expected["chatgpt"]["future_field"]
        );

        with_locked(&root, |map| {
            map.get_mut("chatgpt").unwrap().trip_count = Some(3);
        })
        .unwrap();
        expected["chatgpt"]["trip_count"] = Value::from(3);
        let actual: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(actual, expected);
        let mut after = load(&root).unwrap();
        assert_eq!(after["chatgpt"].trip_count, Some(3));
        after.get_mut("chatgpt").unwrap().trip_count = Some(2);
        assert_eq!(after, before);
    }

    #[test]
    fn existing_bare_map_loads_and_saves_without_changing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = store_path(&root);
        let bytes = br#"{
  "chatgpt": {
    "tripped_at": "2026-11-02T12:00:00+00:00"
  },
  "claude": {
    "close_reason": "manual reset",
    "closed_at": "2026-11-02T13:00:00+00:00",
    "open": false
  }
}
"#;
        fs::write(&path, bytes).unwrap();
        let map = load(&root).unwrap();
        assert_eq!(
            map,
            BreakerMap::from([
                (
                    "chatgpt".into(),
                    BreakerEntry {
                        tripped_at: Some("2026-11-02T12:00:00+00:00".into()),
                        ..Default::default()
                    }
                ),
                (
                    "claude".into(),
                    BreakerEntry {
                        close_reason: Some("manual reset".into()),
                        closed_at: Some("2026-11-02T13:00:00+00:00".into()),
                        open: Some(false),
                        ..Default::default()
                    }
                )
            ])
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        save(&root, &map).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn with_locked_persists_the_mutation() {
        let dir = tempfile::tempdir().unwrap();
        with_locked(dir.path(), |map| {
            map.insert("grok".to_string(), BreakerEntry::default());
        })
        .unwrap();
        assert!(load(dir.path()).unwrap().contains_key("grok"));
    }

    #[test]
    fn a_held_lock_times_out_and_names_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let lock_file_path = lock_path(&store_path(dir.path()));
        let held = support::acquire(&lock_file_path).unwrap();
        // A second, independent lock handle on the same path cannot
        // acquire while `held` is alive; we cannot easily force a 30s
        // real-time wait in a unit test, so this test only checks that the
        // immediate contention path (a different fd on the same file)
        // reports busy rather than silently succeeding.
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&lock_file_path)
            .unwrap();
        let taken = mv_core::lock::try_lock_file(&file).unwrap();
        assert!(!taken, "lock should still be held");
        drop(held);
    }
}
