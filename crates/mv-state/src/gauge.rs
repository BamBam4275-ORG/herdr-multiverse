//! Atomic on-disk store for usage/quota gauges.
//!
//! Mirrors `limits.py`'s `gauge-state.json`. Per
//! `audit-dispatch-tasks-seats.md` finding 1 — which corrects
//! `spec-seats-quotas.md`'s "keyed by kind+config_dir" claim and wins per
//! this task's brief — the store is a JSON object **keyed by pool**, each
//! value carrying the full primary/secondary gauge fields plus an optional
//! probe timestamp. The on-disk field names for the secondary window are
//! pinned to Python's own spelling — `secondary_percent_left`,
//! `secondary_label`, `secondary_resets_at`, `secondary_window_minutes`
//! (`limits.py:1274-1288`, cited in `critic-history-compat.md` finding 3) —
//! via `#[serde(rename = ...)]` on this struct's Rust-named fields, so a
//! Python-written entry's secondary window is not silently dropped into
//! `extra`.
//!
//! The lock/atomic-write primitive is the same temporary shim documented in
//! [`crate::breaker_store`] — delete the `support` reuse here once
//! `mv-core::lock`/`mv-core::atomic` land. Unlike `breaker-state.json`'s
//! lock, which appends `.lock` to the full filename, this store's lock path
//! mirrors Python's `Path.with_suffix(".lock")` — it *replaces* the `.json`
//! extension, producing `gauge-state.lock` (`limits.py:1262`).
//!
//! `percent_left` serializes as a JSON integer, not a float, when it holds a
//! whole number: Python's `limits.py:1367-1373` `read_last_gauge` returns
//! `None` unless `isinstance(percent_left, int)`, so a Rust-written `42.0`
//! would read back on the Python side as "never probed"
//! (`critic-history-compat.md` finding 5).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::breaker_store::support;

/// Writes a whole-number `f64` as a bare JSON integer (`42`, not `42.0`) so
/// Python's `isinstance(percent_left, int)` check still holds after a Rust
/// write; a genuinely fractional value still serializes as a float.
fn serialize_percent_left<S>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        None => serializer.serialize_none(),
        Some(v) if v.is_finite() && v.fract() == 0.0 => serializer.serialize_i64(*v as i64),
        Some(v) => serializer.serialize_f64(*v),
    }
}

/// One pool's most recently observed quota gauge.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GaugeEntry {
    /// Which vendor this pool's quota belongs to (e.g. `"claude"`,
    /// `"chatgpt"`), for display and for matching a pool back to its
    /// vendor-specific probe logic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Percent of the primary window left (0-100), already range-checked by
    /// the caller — this store does not re-validate the range.
    #[serde(
        serialize_with = "serialize_percent_left",
        skip_serializing_if = "Option::is_none"
    )]
    pub percent_left: Option<f64>,
    /// Human-readable description of the primary window (e.g. a reset
    /// cadence), as reported by the vendor probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// When the primary window's quota is expected to reset, as reported
    /// by the vendor probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// When this gauge was last probed — the timestamp a reader uses to
    /// decide whether the stored percentage is still fresh enough to
    /// trust.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// Length of the primary window in minutes, as reported by the vendor
    /// probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u32>,
    /// Percent left in the secondary (longer-period) quota window, if the
    /// vendor reports one alongside the primary window.
    #[serde(
        rename = "secondary_percent_left",
        skip_serializing_if = "Option::is_none"
    )]
    pub percent_left_secondary: Option<f64>,
    /// Human-readable description of the secondary window.
    #[serde(rename = "secondary_label", skip_serializing_if = "Option::is_none")]
    pub label_secondary: Option<String>,
    /// When the secondary window's quota is expected to reset.
    #[serde(
        rename = "secondary_resets_at",
        skip_serializing_if = "Option::is_none"
    )]
    pub resets_at_secondary: Option<String>,
    /// Length of the secondary window in minutes.
    #[serde(
        rename = "secondary_window_minutes",
        skip_serializing_if = "Option::is_none"
    )]
    pub window_minutes_secondary: Option<u32>,
    /// A recovery-probe timestamp (`limits.py`'s `last_probe_at`) — never
    /// written by invoking a vendor CLI, just a marker of when a passive
    /// re-check last happened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_probe_at: Option<String>,
    /// Any field this struct does not yet know about, preserved verbatim.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Gauge state keyed by pool name.
pub type GaugeMap = BTreeMap<String, GaugeEntry>;

/// Path to this project's gauge store, inside its config dir.
pub fn store_path(config_dir: &Path) -> PathBuf {
    config_dir.join("gauge-state.json")
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

/// Suffix for a quarantined corrupt store: `<UTC YYYYMMDDTHHMMSSZ>`, plus a
/// `-<n>` counter when an earlier quarantine already took that second, so a
/// rename never replaces an earlier quarantined file.
pub(crate) fn quarantine_path(path: &Path, now: time::OffsetDateTime) -> PathBuf {
    let now = now.to_offset(time::UtcOffset::UTC);
    let stamp = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    );
    let mut base = path.as_os_str().to_owned();
    base.push(format!(".corrupt-{stamp}"));
    let mut candidate = PathBuf::from(&base);
    let mut n = 1u32;
    while candidate.symlink_metadata().is_ok() {
        let mut next = base.clone();
        next.push(format!("-{n}"));
        candidate = PathBuf::from(next);
        n += 1;
    }
    candidate
}

/// Read the store for a locked writer. A missing file is an empty map; an
/// unparseable one is renamed aside to `gauge-state.json.corrupt-<stamp>`
/// (bytes kept, never deleted), reported once on stderr, and replaced by an
/// empty map so the write still lands. Must be called under the store lock.
fn read_or_quarantine(path: &Path) -> Result<GaugeMap, support::StoreError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(GaugeMap::new()),
        Err(err) => return Err(err.into()),
    };
    if let Ok(map) = serde_json::from_slice(&bytes) {
        return Ok(map);
    }
    let quarantined = quarantine_path(path, mv_core::time::now_utc());
    fs::rename(path, &quarantined)?;
    eprintln!(
        "warning: gauge-state.json did not parse; moved it to {} and started an empty gauge store",
        quarantined.display()
    );
    Ok(GaugeMap::new())
}

/// Read `path` without following a symlink at its final component. A
/// symlink is `ELOOP`, a directory fails at `read` (`EISDIR`), and a
/// missing file keeps [`io::ErrorKind::NotFound`] so callers can tell
/// "absent" from "damaged". `O_NONBLOCK` keeps a FIFO from stalling the
/// open; it and any other special file are then refused unread. Shared by
/// this crate's tolerant display readers.
#[cfg(unix)]
pub(crate) fn read_nofollow(path: &Path) -> io::Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read;
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut file = fs::File::from(fd);
    let file_type = file.metadata()?.file_type();
    if !file_type.is_file() && !file_type.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The Windows form: any reparse point at the final component counts as a
/// link, and every refusal says what it found.
#[cfg(windows)]
pub(crate) fn read_nofollow(path: &Path) -> io::Result<Vec<u8>> {
    use mv_core::secure_open::{open_plain, Plain};
    use std::io::Read;
    let refused = |kind, message: &str| Err(io::Error::new(kind, message.to_owned()));
    match open_plain(path)? {
        Plain::File(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        }
        Plain::Link => refused(
            io::ErrorKind::InvalidInput,
            "is a link; refusing to follow it",
        ),
        Plain::Directory => refused(io::ErrorKind::IsADirectory, "is a folder"),
        Plain::Other => refused(io::ErrorKind::InvalidInput, "not a regular file"),
    }
}

/// One [`read`] of the gauge store: the map a display reader uses, plus a
/// one-line warning naming the file when it exists but could not be used.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GaugeRead {
    /// Every readable pool's gauge; empty when the store is missing or
    /// damaged.
    pub map: GaugeMap,
    /// `None` for a missing or healthy store; otherwise why the store was
    /// ignored, naming the file.
    pub warning: Option<String>,
}

/// Read the gauge store for display, failing open. A missing file is an
/// empty map with no warning. An empty, unparseable, or wrongly typed file
/// (there is no `schema_version`; an unknown field inside an entry is kept
/// in [`GaugeEntry::extra`], but an entry that is not an object fails), a
/// symlink (never followed), a directory, or an unreadable file is an empty
/// map plus a warning naming the file. Never rewrites, renames, or deletes
/// anything: quarantine belongs to the locked writer ([`with_locked`]).
pub fn read(config_dir: &Path) -> GaugeRead {
    let path = store_path(config_dir);
    let bytes = match read_nofollow(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return GaugeRead::default(),
        Err(err) => {
            return GaugeRead {
                map: GaugeMap::new(),
                warning: Some(format!(
                    "warning: gauge store {} is unreadable ({err}); quota gauges show as unknown",
                    path.display()
                )),
            }
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(map) => GaugeRead { map, warning: None },
        Err(err) => GaugeRead {
            map: GaugeMap::new(),
            warning: Some(format!(
                "warning: gauge store {} did not parse ({err}); quota gauges show as unknown",
                path.display()
            )),
        },
    }
}

/// Paths whose damaged-gauge warning this process already printed, so a
/// polling reader (`board --watch`, a dispatch drain) warns once, not per
/// frame.
static WARNED: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Load the gauge store, failing open (empty map) on a missing or damaged
/// file — but visibly: a damaged store prints [`read`]'s one-line warning
/// on stderr, once per process per store. The file is left as found.
pub fn load(config_dir: &Path) -> GaugeMap {
    let GaugeRead { map, warning } = read(config_dir);
    if let Some(warning) = warning {
        let first = WARNED
            .lock()
            .map(|mut warned| warned.insert(store_path(config_dir)))
            .unwrap_or(true);
        if first {
            eprintln!("{warning}");
        }
    }
    map
}

/// Persist the gauge store atomically, under the store's advisory lock.
pub fn save(config_dir: &Path, map: &GaugeMap) -> Result<(), support::StoreError> {
    let path = store_path(config_dir);
    let _lock = support::acquire(&lock_path(&path))?;
    let bytes = serde_json::to_vec_pretty(map).expect("GaugeMap always serializes");
    support::write_atomic(&path, &bytes)?;
    Ok(())
}

/// Read-modify-write under the store's advisory lock; see
/// [`crate::breaker_store::with_locked`] for the same pattern.
///
/// A missing file starts as an empty map. An unparseable `gauge-state.json` is
/// quarantined (see `read_or_quarantine`) and `f` runs against an empty map,
/// so one corrupt file never freezes later gauge writes; an unreadable file
/// still returns an error without invoking `f`.
pub fn with_locked<T>(
    config_dir: &Path,
    f: impl FnOnce(&mut GaugeMap) -> T,
) -> Result<T, support::StoreError> {
    let path = store_path(config_dir);
    let _lock = support::acquire(&lock_path(&path))?;
    let mut map = read_or_quarantine(&path)?;
    let result = f(&mut map);
    let bytes = serde_json::to_vec_pretty(&map).expect("GaugeMap always serializes");
    support::write_atomic(&path, &bytes)?;
    Ok(result)
}

/// A temporary state directory inside this worktree's `target/`, never the
/// system temp dir, for the damaged-state reader matrices.
#[cfg(test)]
pub(crate) fn target_tempdir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mv-state-reader-tests");
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Display policy: every damaged store reads as empty with a warning
    /// naming the file, and the read leaves the bytes exactly as found.
    #[test]
    fn damaged_store_matrix_fails_open_visibly_and_never_rewrites() {
        let good =
            br#"{"claude": {"percent_left": 40, "observed_at": "2026-12-01T00:00:00+00:00"}}"#;

        // Missing: empty, silent.
        let dir = target_tempdir();
        assert_eq!(read(dir.path()), GaugeRead::default());

        // No final newline: a complete object is accepted.
        fs::write(store_path(dir.path()), good).unwrap();
        let healthy = read(dir.path());
        assert_eq!(healthy.warning, None);
        assert_eq!(healthy.map["claude"].percent_left, Some(40.0));

        let path = store_path(dir.path());
        for (case, bytes) in [
            ("empty", &b""[..]),
            ("corrupt", &b"{\"claude\": {\"percent_left\": 4"[..]),
            // No schema_version exists; a future-shaped file whose top-level
            // value is not a pool entry fails the whole parse.
            (
                "future schema",
                &br#"{"schema_version": 2, "pools": {}}"#[..],
            ),
        ] {
            fs::write(&path, bytes).unwrap();
            let got = read(dir.path());
            assert!(got.map.is_empty(), "{case}");
            let warning = got.warning.unwrap_or_else(|| panic!("{case}: no warning"));
            assert!(
                warning.contains(&path.display().to_string()),
                "{case}: {warning}"
            );
            assert!(warning.contains("unknown"), "{case}: {warning}");
            assert!(load(dir.path()).is_empty(), "{case}");
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "{case}: read rewrote the store"
            );
        }

        // Symlink to a healthy store: never followed.
        fs::remove_file(&path).unwrap();
        let target = dir.path().join("elsewhere.json");
        fs::write(&target, good).unwrap();
        crate::testing::link(&target, &path);
        let got = read(dir.path());
        assert!(got.map.is_empty(), "symlink");
        assert!(got.warning.unwrap().contains("unreadable"), "symlink");
        assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), good);
        crate::testing::unlink(&path);

        // Directory.
        fs::create_dir(&path).unwrap();
        let got = read(dir.path());
        assert!(got.map.is_empty(), "directory");
        assert!(got.warning.unwrap().contains("unreadable"), "directory");
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();

        // Mode 000.
        fs::write(&path, good).unwrap();
        let Some(unreadable) = crate::testing::Unreadable::new(&path) else {
            eprintln!("note: skipping gauge mode-000 case; this process reads mode-000 files");
            return;
        };
        let got = read(dir.path());
        drop(unreadable);
        assert!(got.map.is_empty(), "mode 000");
        assert!(got.warning.unwrap().contains("unreadable"), "mode 000");
        assert_eq!(fs::read(&path).unwrap(), good);
    }

    /// Finding A33: opening a FIFO with no writer used to block forever.
    /// Windows keeps its pipes under names of their own, not in folders.
    #[cfg(unix)]
    #[test]
    fn a_fifo_store_is_refused_instead_of_hanging_the_reader() {
        let dir = mv_core::test_support::private_tempdir();
        let path = store_path(dir.path());
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel();
        let config_dir = dir.path().to_path_buf();
        std::thread::spawn(move || tx.send(read(&config_dir)));
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the read must not block on a FIFO");
        assert!(got.map.is_empty());
        let warning = got.warning.unwrap();
        assert!(warning.contains("not a regular file"), "{warning}");
    }

    #[test]
    fn missing_store_loads_as_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn corrupt_store_fails_open_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(store_path(dir.path()), b"not json at all").unwrap();
        assert!(load(dir.path()).is_empty());
    }

    fn quarantined_files(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("gauge-state.json.corrupt-"))
            })
            .collect();
        found.sort();
        found
    }

    fn pool_entry(percent_left: f64) -> GaugeEntry {
        GaugeEntry {
            vendor: Some("codex".to_string()),
            percent_left: Some(percent_left),
            ..Default::default()
        }
    }

    #[test]
    fn with_locked_quarantines_corrupt_store_and_still_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let corrupt = b"{corrupt gauge-state bytes\n\xff";
        fs::write(&path, corrupt).unwrap();
        assert!(load(dir.path()).is_empty(), "load stays fail-open");

        let mut seen_empty = false;
        with_locked(dir.path(), |map| {
            seen_empty = map.is_empty();
            map.insert("pool".to_string(), pool_entry(42.0));
        })
        .unwrap();
        assert!(seen_empty, "writer must start from an empty map");

        let quarantined = quarantined_files(dir.path());
        assert_eq!(quarantined.len(), 1, "exactly one quarantine file");
        assert_eq!(
            fs::read(&quarantined[0]).unwrap(),
            corrupt,
            "quarantined bytes must be byte-identical to the corrupt store"
        );
        assert_eq!(load(dir.path())["pool"].percent_left, Some(42.0));

        // A later fire-and-forget writer (the `let _ = with_locked(..)` shape
        // the vendor gauge writers use) updates normally.
        let _ = with_locked(dir.path(), |map| {
            map.entry("pool".to_string()).or_default().percent_left = Some(17.0);
            map.insert("other".to_string(), pool_entry(88.0));
        });
        let gauges = load(dir.path());
        assert_eq!(gauges["pool"].percent_left, Some(17.0));
        assert_eq!(gauges["other"].percent_left, Some(88.0));
        assert_eq!(quarantined_files(dir.path()), quarantined);
    }

    #[test]
    fn a_second_corruption_gets_a_second_distinct_quarantine_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let first = b"first corrupt store";
        let second = b"{\"second\": corrupt";

        fs::write(&path, first).unwrap();
        let _ = with_locked(dir.path(), |map| {
            map.insert("pool".to_string(), pool_entry(10.0));
        });
        fs::write(&path, second).unwrap();
        let _ = with_locked(dir.path(), |map| {
            map.insert("pool".to_string(), pool_entry(20.0));
        });

        let quarantined = quarantined_files(dir.path());
        assert_eq!(quarantined.len(), 2, "two distinct quarantine files");
        let mut contents: Vec<Vec<u8>> = quarantined.iter().map(|p| fs::read(p).unwrap()).collect();
        contents.sort();
        let mut expected = vec![first.to_vec(), second.to_vec()];
        expected.sort();
        assert_eq!(contents, expected, "both corrupt payloads are kept intact");
        assert_eq!(load(dir.path())["pool"].percent_left, Some(20.0));
    }

    #[test]
    fn quarantine_name_never_reuses_an_existing_file_in_the_same_second() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let now = time::macros::datetime!(2026-12-06 19:26:43 UTC);

        let first = quarantine_path(&path, now);
        assert_eq!(
            first.file_name().unwrap(),
            "gauge-state.json.corrupt-20261206T192643Z"
        );
        fs::write(&first, b"first").unwrap();
        let second = quarantine_path(&path, now);
        assert_eq!(
            second.file_name().unwrap(),
            "gauge-state.json.corrupt-20261206T192643Z-1"
        );
        fs::write(&second, b"second").unwrap();
        let third = quarantine_path(&path, now);
        assert_eq!(
            third.file_name().unwrap(),
            "gauge-state.json.corrupt-20261206T192643Z-2"
        );
    }

    #[test]
    fn round_trips_primary_and_secondary_windows() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = GaugeMap::new();
        map.insert(
            "claude".to_string(),
            GaugeEntry {
                vendor: Some("claude".to_string()),
                percent_left: Some(42.0),
                observed_at: Some("2026-11-02T12:00:00+00:00".to_string()),
                percent_left_secondary: Some(80.0),
                ..Default::default()
            },
        );
        save(dir.path(), &map).unwrap();
        let reloaded = load(dir.path());
        assert_eq!(reloaded["claude"].percent_left, Some(42.0));
        assert_eq!(reloaded["claude"].percent_left_secondary, Some(80.0));
    }

    #[test]
    fn keyed_by_pool_not_kind_plus_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = GaugeMap::new();
        map.insert("chatgpt".to_string(), GaugeEntry::default());
        save(dir.path(), &map).unwrap();
        let text = fs::read_to_string(store_path(dir.path())).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value.as_object().unwrap().contains_key("chatgpt"));
    }

    #[test]
    fn a_whole_number_percent_left_serializes_as_a_json_integer_not_a_float() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = GaugeMap::new();
        map.insert(
            "claude".to_string(),
            GaugeEntry {
                percent_left: Some(42.0),
                ..Default::default()
            },
        );
        save(dir.path(), &map).unwrap();
        let text = fs::read_to_string(store_path(dir.path())).unwrap();
        assert!(
            text.contains("\"percent_left\": 42") && !text.contains("42.0"),
            "Python's read_last_gauge requires isinstance(percent_left, int); got: {text}"
        );
    }

    #[test]
    fn lock_path_matches_pythons_with_suffix_not_a_json_lock_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        assert_eq!(
            lock_path(&path).file_name().unwrap(),
            "gauge-state.lock",
            "Python's limits.py uses Path.with_suffix(\".lock\"), which \
             replaces the .json extension rather than appending to it"
        );
    }

    #[test]
    fn a_python_written_entry_s_secondary_window_loads_into_the_typed_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            store_path(dir.path()),
            br#"{"chatgpt": {"percent_left": 40, "secondary_percent_left": 3,
                "secondary_label": "weekly", "secondary_resets_at": "2026-11-09T00:00:00+00:00",
                "secondary_window_minutes": 10080, "observed_at": "2026-11-02T00:00:00+00:00",
                "vendor": "chatgpt"}}"#,
        )
        .unwrap();
        let map = load(dir.path());
        let entry = &map["chatgpt"];
        assert_eq!(entry.percent_left_secondary, Some(3.0));
        assert_eq!(entry.label_secondary, Some("weekly".to_string()));
        assert_eq!(
            entry.resets_at_secondary,
            Some("2026-11-09T00:00:00+00:00".to_string())
        );
        assert_eq!(entry.window_minutes_secondary, Some(10080));
        assert!(
            entry.extra.is_empty(),
            "Python's own field names must bind to the typed struct, not fall through to extra"
        );
    }

    #[test]
    fn unrecognized_field_names_round_trip_via_extra() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            store_path(dir.path()),
            br#"{"chatgpt": {"percent_left": 10, "secondary_window_pct": 55}}"#,
        )
        .unwrap();
        let map = load(dir.path());
        assert_eq!(
            map["chatgpt"].extra.get("secondary_window_pct"),
            Some(&Value::from(55))
        );
    }
}
