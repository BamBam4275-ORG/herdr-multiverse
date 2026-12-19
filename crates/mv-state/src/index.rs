//! Sidecar index over `routing.log`: JSON-lines entries, a
//! fingerprint, and a rebuild path when the fingerprint mismatches.
//! `records()` always scans the log bytes; the sidecar is still written
//! for writers and for [`read_index`] / Python-format compatibility.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
use std::cell::{Cell, RefCell};

use mv_core::atomic::write_atomic;
use serde::{Deserialize, Serialize};

use crate::log::{looks_versioned, split_fields, DamagedRecord, LogRecord};

const TASK_EVENTS: &[&str] = &[
    "dispatch",
    "pane",
    "started",
    "result",
    "supersede",
    "limit",
    "acknowledged",
    "stale-pane",
];

/// Which subset of routing-log entries a caller wants back; interpreted by
/// `Selector::matches` against each entry's indexed event/item/versioned
/// fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector {
    /// Every entry, including damaged/invalid-UTF-8 lines.
    All,
    /// Task lifecycle events (dispatch, started, result, …).
    Tasks,
    /// Backlog items and annotations that reference a backlog item.
    Backlog,
    /// Plain `update` events.
    Updates,
    /// Entries written in the versioned (JSON-field) log format, as opposed
    /// to legacy tab-separated lines.
    Versioned,
}

impl Selector {
    fn matches(self, entry: &IndexEntry) -> bool {
        match self {
            Self::All => true,
            Self::Tasks => TASK_EVENTS.contains(&entry.event.as_str()),
            Self::Backlog => {
                !entry.item.is_empty() && matches!(entry.event.as_str(), "backlog" | "annotation")
            }
            Self::Updates => entry.event == "update",
            Self::Versioned => entry.versioned,
        }
    }
}

impl std::str::FromStr for Selector {
    type Err = io::Error;

    /// Parses a selector from its CLI-facing lowercase name (`"all"`,
    /// `"tasks"`, `"backlog"`, `"updates"`, `"versioned"`).
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "all" => Ok(Self::All),
            "tasks" => Ok(Self::Tasks),
            "backlog" => Ok(Self::Backlog),
            "updates" => Ok(Self::Updates),
            "versioned" => Ok(Self::Versioned),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown log selector",
            )),
        }
    }
}

/// Python-compatible JSON-lines metadata. Offsets and lengths count bytes,
/// including the line's terminating newline when present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    /// On-disk schema version for this entry; lets a future format change
    /// be detected instead of silently misparsed.
    pub v: u32,
    /// Zero-based position of this line within the log file, in read order.
    pub ordinal: u64,
    /// Byte offset of this line's first byte within the log file.
    pub offset: u64,
    /// Length of this line in bytes, including its trailing newline when
    /// present.
    pub length: u64,
    /// Highest `seq` value seen at or before this entry, carried forward
    /// across lines that have no `seq` of their own. Lets a consistency
    /// check anchored at this entry cover every earlier line too, not just
    /// this one.
    pub high_water_seq: u64,
    /// This line's `event` field, or empty if the line doesn't carry one
    /// (e.g. a legacy or damaged line).
    pub event: String,
    /// This line's `task` field, or empty if absent.
    pub task: String,
    /// This line's `item` field (used for backlog/annotation entries), or
    /// empty if absent.
    pub item: String,
    /// This line's own `seq` field, if it has a parseable one (versioned
    /// lines only).
    pub seq: Option<u64>,
    /// Whether this line is in the versioned (JSON-field) log format rather
    /// than legacy tab-separated.
    pub versioned: bool,
    /// Whether this line's raw bytes fail to decode as UTF-8. Such lines
    /// stay indexed and selectable rather than being dropped.
    pub invalid_utf8: bool,
}

/// A selected physical line. Damaged/invalid-UTF-8 lines remain visible;
/// callers can classify them rather than silently losing evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedRecord {
    /// Indexed metadata for this line.
    pub entry: IndexEntry,
    /// The line's raw bytes exactly as stored in the log, including its
    /// trailing newline when present.
    pub bytes: Vec<u8>,
}

impl IndexedRecord {
    /// Parses this record's raw bytes as a log record, surfacing invalid
    /// UTF-8 or a malformed line as a `DamagedRecord` instead of panicking.
    pub fn parse(&self) -> Result<LogRecord, DamagedRecord> {
        let line = std::str::from_utf8(&self.bytes).map_err(|_| DamagedRecord {
            reason: "invalid UTF-8".into(),
            seq: self.entry.seq,
        })?;
        crate::log::parse(line)
    }
}

/// Identity of an opened routing log, taken with `fstat` on the file
/// descriptor before the bytes are read. A later poll can reuse a cached
/// fold only when this key still matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileKey {
    /// Device id of the file, from `fstat` on the opened descriptor.
    pub dev: u64,
    /// Inode number of the file, from `fstat` on the opened descriptor.
    pub ino: u64,
    /// Size in bytes reported by that `fstat`.
    pub len: u64,
    /// Modification time as nanoseconds from the Unix epoch.
    pub mtime_ns: i128,
    /// Status-change time as nanoseconds from the Unix epoch.
    pub ctime_ns: i128,
}

impl FileKey {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }
}

/// Bytes of a routing log plus the [`FileKey`] that identifies them, or
/// `None` for the key when a concurrent write made the read length disagree
/// with the pre-read `fstat` so the key must not be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSnapshot {
    /// Pre-read identity of the file, or `None` when the bytes must not be
    /// keyed (missing file, or `bytes.len()` disagreed with the `fstat`).
    pub key: Option<FileKey>,
    /// The bytes actually read from the opened descriptor.
    pub bytes: Vec<u8>,
}

#[cfg(test)]
type StatReadHook = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    static BETWEEN_STAT_AND_READ: RefCell<Option<StatReadHook>> =
        const { RefCell::new(None) };
    static SIDECAR_ACCESSES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
fn note_sidecar_access() {
    SIDECAR_ACCESSES.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn set_between_stat_and_read(hook: impl FnOnce(&Path) + 'static) {
    BETWEEN_STAT_AND_READ.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
fn sidecar_accesses() -> usize {
    SIDECAR_ACCESSES.with(|count| count.get())
}

#[cfg(test)]
fn reset_sidecar_accesses() {
    SIDECAR_ACCESSES.with(|count| count.set(0));
}

impl LogSnapshot {
    /// Open `path`, `fstat` the descriptor, then read. A missing file is an
    /// empty snapshot with no key. After `read_to_end`, if `bytes.len()`
    /// disagrees with the pre-read size, the bytes are kept and the key is
    /// dropped so a cache cannot claim a newer log than it holds.
    pub fn read(path: &Path) -> io::Result<Self> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    key: None,
                    bytes: Vec::new(),
                });
            }
            Err(error) => return Err(error),
        };
        let key = FileKey::from_metadata(&file.metadata()?);
        #[cfg(test)]
        if let Some(hook) = BETWEEN_STAT_AND_READ.with(|slot| slot.borrow_mut().take()) {
            hook(path);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let key = if bytes.len() as u64 == key.len {
            Some(key)
        } else {
            None
        };
        Ok(Self { key, bytes })
    }

    /// Select records from the already-read bytes. Always a full scan;
    /// never consults the sidecar index.
    pub fn records(&self, selector: Selector) -> Vec<IndexedRecord> {
        records_from_bytes(&self.bytes, selector)
    }
}

fn records_from_bytes(bytes: &[u8], selector: Selector) -> Vec<IndexedRecord> {
    scan(bytes)
        .into_iter()
        .filter(|entry| selector.matches(entry))
        .map(|entry| {
            let start = entry.offset as usize;
            let end = start + entry.length as usize;
            IndexedRecord {
                entry,
                bytes: bytes[start..end].to_vec(),
            }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    hash: String,
    boundary: u64,
    // Identity of the sidecar index file itself (not the log) as of when
    // this fingerprint was written. Lets an appender trust the index file
    // by identity instead of re-scanning its content, while still detecting
    // an index file tampered with or replaced out from under it (the
    // mtime/length pair almost never survives that).
    index_len: u64,
    index_mtime_secs: i64,
    index_mtime_nanos: i64,
    // Resume point for the fast append path: the index's own entry count
    // and last high-water seq as of this fingerprint. Carried here so an
    // appender can resume without decoding the index file at all. Not part
    // of this fingerprint's identity below — there is nothing independent
    // to check them against short of a full decode, so they are trusted
    // data once the identity fields above are confirmed unchanged.
    count: u64,
    high_water_seq: u64,
}

impl PartialEq for Fingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.hash == other.hash
            && self.boundary == other.boundary
            && self.index_len == other.index_len
            && self.index_mtime_secs == other.index_mtime_secs
            && self.index_mtime_nanos == other.index_mtime_nanos
    }
}

impl Eq for Fingerprint {}

struct Snapshot {
    bytes: Vec<u8>,
    dev: u64,
    ino: u64,
}

impl Snapshot {
    fn read(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Self {
            bytes,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn fingerprint(
        &self,
        boundary: usize,
        index: IndexStat,
        count: u64,
        high_water_seq: u64,
    ) -> Fingerprint {
        let bytes = &self.bytes[..boundary];
        let mut sampled = bytes[..bytes.len().min(4096)].to_vec();
        sampled.extend_from_slice(&bytes[bytes.len().saturating_sub(4096)..]);
        Fingerprint {
            dev: self.dev,
            ino: self.ino,
            hash: sha1_hex(&sampled),
            boundary: boundary as u64,
            index_len: index.len,
            index_mtime_secs: index.mtime_secs,
            index_mtime_nanos: index.mtime_nanos,
            count,
            high_water_seq,
        }
    }
}

/// Identity of the on-disk sidecar index file right now: its size and
/// modification time. Cheap (one `stat`) compared to re-decoding or
/// re-scanning its content to check it hasn't changed since it was trusted.
#[derive(Debug, Clone, Copy)]
struct IndexStat {
    len: u64,
    mtime_secs: i64,
    mtime_nanos: i64,
}

impl IndexStat {
    fn read(log_path: &Path) -> io::Result<Self> {
        #[cfg(test)]
        note_sidecar_access();
        let meta = fs::metadata(index_path(log_path))?;
        Ok(Self {
            len: meta.len(),
            mtime_secs: meta.mtime(),
            mtime_nanos: meta.mtime_nsec(),
        })
    }
}

/// Path of the sidecar index file for `log_path` (`<log>.index`).
pub fn index_path(log_path: &Path) -> PathBuf {
    let mut name = log_path.as_os_str().to_os_string();
    name.push(".index");
    name.into()
}

/// Path of the fingerprint file guarding `log_path`'s index (`<log>.index.fp`).
pub fn fingerprint_path(log_path: &Path) -> PathBuf {
    let mut name = index_path(log_path).into_os_string();
    name.push(".fp");
    name.into()
}

fn metadata(bytes: &[u8], ordinal: u64, offset: u64, previous: u64) -> IndexEntry {
    // Lossy conversion only to extract fields; `invalid_utf8` below is
    // computed from the original bytes, so damage is still reported
    // truthfully even though field parsing tolerates it.
    let text = String::from_utf8_lossy(bytes);
    let line = text.strip_suffix('\n').unwrap_or(&text);
    let (_, fields) = split_fields(line);
    let seq = fields
        .get("seq")
        .and_then(|value| value.parse::<u64>().ok());
    IndexEntry {
        v: 1,
        ordinal,
        offset,
        length: bytes.len() as u64,
        high_water_seq: previous.max(seq.unwrap_or(0)),
        event: fields.get("event").cloned().unwrap_or_default(),
        task: fields.get("task").cloned().unwrap_or_default(),
        item: fields.get("item").cloned().unwrap_or_default(),
        seq,
        versioned: looks_versioned(&fields),
        invalid_utf8: std::str::from_utf8(bytes).is_err(),
    }
}

fn scan(bytes: &[u8]) -> Vec<IndexEntry> {
    scan_from(bytes, 0, 0, 0, 0)
}

/// Like `scan`, but only decodes `bytes[start..]`, threading `ordinal`/
/// `offset`/`high_water` onward from the values they would already hold at
/// `start` in a full scan. Lets a caller that already trusts everything
/// before `start` extend an index without re-decoding it.
fn scan_from(
    bytes: &[u8],
    start: usize,
    ordinal_start: u64,
    offset_start: u64,
    high_water_start: u64,
) -> Vec<IndexEntry> {
    let mut entries = Vec::new();
    let mut offset = offset_start;
    let mut high_water = high_water_start;
    // high_water threads across lines so each entry's high_water_seq covers
    // every line scanned so far, not just its own seq.
    for (index, line) in bytes[start..]
        .split_inclusive(|byte| *byte == b'\n')
        .enumerate()
    {
        let entry = metadata(line, ordinal_start + index as u64, offset, high_water);
        offset += entry.length;
        high_water = entry.high_water_seq;
        entries.push(entry);
    }
    entries
}

fn decode(bytes: &[u8]) -> Option<Vec<IndexEntry>> {
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        return None;
    }
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// Validate *all* metadata against the ledger, not just offsets or a sampled
/// fingerprint. A tampered event/task/seq must never change what a selector sees.
fn trusted_entries(log_path: &Path, snapshot: &Snapshot) -> Option<Vec<IndexEntry>> {
    let fingerprint: Fingerprint =
        serde_json::from_slice(&fs::read(fingerprint_path(log_path)).ok()?).ok()?;
    let index_stat = IndexStat::read(log_path).ok()?;
    if fingerprint.boundary != snapshot.bytes.len() as u64
        || fingerprint
            != snapshot.fingerprint(
                snapshot.bytes.len(),
                index_stat,
                fingerprint.count,
                fingerprint.high_water_seq,
            )
    {
        return None;
    }
    #[cfg(test)]
    note_sidecar_access();
    let entries = decode(&fs::read(index_path(log_path)).ok()?)?;
    (entries == scan(&snapshot.bytes)).then_some(entries)
}

/// Cheap, validated high-water seq: trusts the fingerprint's cached
/// `high_water_seq` once the log's current length, identity, and sampled
/// bytes still match what the fingerprint recorded — the same identity
/// check `trusted_entries` performs, but without reading the index file's
/// content or the log's full bytes into memory. Costs a handful of small
/// reads regardless of log size. Returns `None` whenever that trust can't
/// be established (missing/corrupt fingerprint, no index file, or a log
/// that no longer matches), so the caller must fall back to a full read.
pub fn high_water_seq(log_path: &Path) -> io::Result<Option<u64>> {
    let fingerprint: Fingerprint = match fs::read(fingerprint_path(log_path)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(fingerprint) => fingerprint,
            Err(_) => return Ok(None),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let index_stat = match IndexStat::read(log_path) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(boundary) = usize::try_from(fingerprint.boundary) else {
        return Ok(None);
    };
    let mut file = match File::open(log_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if meta.len() as usize != boundary {
        return Ok(None);
    }
    // Same head+tail sample `Snapshot::fingerprint` hashes, read directly
    // from the file instead of slicing an in-memory copy of the whole log.
    let head_len = boundary.min(4096);
    let mut sampled = vec![0u8; head_len];
    file.read_exact(&mut sampled)?;
    let tail_len = boundary.min(4096);
    let mut tail = vec![0u8; tail_len];
    file.seek(SeekFrom::Start((boundary - tail_len) as u64))?;
    file.read_exact(&mut tail)?;
    sampled.extend_from_slice(&tail);
    let candidate = Fingerprint {
        dev: meta.dev(),
        ino: meta.ino(),
        hash: sha1_hex(&sampled),
        boundary: fingerprint.boundary,
        index_len: index_stat.len,
        index_mtime_secs: index_stat.mtime_secs,
        index_mtime_nanos: index_stat.mtime_nanos,
        count: fingerprint.count,
        high_water_seq: fingerprint.high_water_seq,
    };
    Ok((candidate == fingerprint).then_some(fingerprint.high_water_seq))
}

/// Read-only: always a full scan of the log bytes. A missing log is an
/// empty vec. Rendering can call this without creating any files in the
/// project. The sidecar index is not consulted; see [`read_index`].
pub fn records(log_path: &Path, selector: Selector) -> io::Result<Vec<IndexedRecord>> {
    Ok(LogSnapshot::read(log_path)?.records(selector))
}

/// Returns None for an untrusted sidecar; log I/O failures remain errors.
pub fn read_index(log_path: &Path) -> io::Result<Option<Vec<IndexEntry>>> {
    match Snapshot::read(log_path) {
        Ok(snapshot) => Ok(trusted_entries(log_path, &snapshot)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn json_bytes(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_index(log_path: &Path, snapshot: &Snapshot, entries: &[IndexEntry]) -> io::Result<()> {
    let mut bytes = Vec::new();
    for entry in entries {
        bytes.extend(json_bytes(entry)?);
    }
    // Write the index before the fingerprint: a crash between the two
    // writes leaves a fingerprint that no longer matches the new index, so
    // the next reader safely falls back to a full scan instead of trusting
    // a half-updated cache.
    write_atomic(&index_path(log_path), &bytes)?;
    let index_stat = IndexStat::read(log_path)?;
    let count = entries.len() as u64;
    let high_water_seq = entries.last().map_or(0, |entry| entry.high_water_seq);
    write_atomic(
        &fingerprint_path(log_path),
        &json_bytes(&snapshot.fingerprint(
            snapshot.bytes.len(),
            index_stat,
            count,
            high_water_seq,
        ))?,
    )
}

/// Caller must hold the routing-log project lock. Never rewrites the ledger.
pub fn rebuild(log_path: &Path) -> io::Result<Vec<IndexEntry>> {
    let snapshot = Snapshot::read(log_path)?;
    let entries = scan(&snapshot.bytes);
    write_index(log_path, &snapshot, &entries)?;
    Ok(entries)
}

/// Drop the fingerprint when it records a boundary past the log's current
/// EOF so readers take the existing rebuild/fallback path instead of
/// trusting a cache that points past the file. No-op when the sidecar is
/// missing, unreadable, or still inside the file.
pub(crate) fn invalidate_if_past_eof(log_path: &Path) -> io::Result<()> {
    let meta = match fs::metadata(log_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let fp_path = fingerprint_path(log_path);
    let fingerprint: Fingerprint = match fs::read(&fp_path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(fingerprint) => fingerprint,
            Err(_) => return Ok(()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if fingerprint.boundary > meta.len() {
        fs::remove_file(&fp_path)?;
    }
    Ok(())
}

/// Update after a durable append, under the same project lock. A missing index,
/// wrong boundary, rotation, truncation, or changed metadata rebuilds the cache.
pub fn append(log_path: &Path, append_offset: u64) -> io::Result<()> {
    let snapshot = Snapshot::read(log_path)?;
    let old_fingerprint = fs::read(fingerprint_path(log_path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Fingerprint>(&bytes).ok());
    let index_stat = IndexStat::read(log_path).ok();
    // Only trust the existing index as a prefix of the new one if: there is
    // an old fingerprint, the old boundary still lies inside the file, falls
    // exactly on a line end (not mid-line), the old fingerprint still
    // matches the log up to that boundary (no rewrite/rotation/truncation of
    // the prefix since it was last validated), and the index file's own
    // identity still matches what that fingerprint recorded (nobody
    // replaced or edited the sidecar itself since). If any of that fails,
    // something other than a clean append happened, so a full rebuild is
    // required instead of a cheap append. Trusting identity for the
    // unchanged prefix instead of re-decoding and re-scanning the index and
    // the log keeps the check — and the index file read itself — bounded by
    // the new bytes rather than the whole file.
    let boundary = usize::try_from(append_offset).ok();
    let valid = boundary
        .zip(index_stat)
        .zip(old_fingerprint.as_ref())
        .is_some_and(|((boundary, index_stat), old_fingerprint)| {
            boundary <= snapshot.bytes.len()
                && (boundary == 0 || snapshot.bytes[boundary - 1] == b'\n')
                && *old_fingerprint
                    == snapshot.fingerprint(
                        boundary,
                        index_stat,
                        old_fingerprint.count,
                        old_fingerprint.high_water_seq,
                    )
        });
    if !valid {
        let entries = scan(&snapshot.bytes);
        return write_index(log_path, &snapshot, &entries);
    }
    let boundary = boundary.expect("validated above");
    let old_fingerprint = old_fingerprint.expect("validated above");
    let new_entries = scan_from(
        &snapshot.bytes,
        boundary,
        old_fingerprint.count,
        boundary as u64,
        old_fingerprint.high_water_seq,
    );
    // Fast path: append only the new entries to the index file (opened for
    // append, not rewritten, and never read back), sync durably, then
    // update the fingerprint to cover the whole file.
    let mut file = crate::log::private_file(&index_path(log_path), true)?;
    for entry in &new_entries {
        file.write_all(&json_bytes(entry)?)?;
    }
    file.sync_all()?;
    let index_stat = IndexStat::read(log_path)?;
    let count = old_fingerprint.count + new_entries.len() as u64;
    let high_water_seq = new_entries
        .last()
        .map_or(old_fingerprint.high_water_seq, |entry| entry.high_water_seq);
    write_atomic(
        &fingerprint_path(log_path),
        &json_bytes(&snapshot.fingerprint(
            snapshot.bytes.len(),
            index_stat,
            count,
            high_water_seq,
        ))?,
    )
}

// SHA-1 is a compatibility fingerprint, not an authentication primitive.
// Keep the Python sidecar's hash format without expanding this lane's manifest.
fn sha1_hex(bytes: &[u8]) -> String {
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&(bytes.len() as u64 * 8).to_be_bytes());
    let mut state = [
        0x6745_2301u32,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    for block in padded.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (word, chunk) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in words.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (value, add) in state.iter_mut().zip([a, b, c, d, e]) {
            *value = value.wrapping_add(add);
        }
    }
    state.iter().map(|value| format!("{value:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{
        encode_versioned,
        tests::{TempProject, WHEN},
    };
    use std::fs::OpenOptions;
    use std::io::Write;

    #[test]
    fn fingerprint_sha1_matches_python_hashlib_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(&vec![b'a'; 1000]),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn all_selectors_preserve_byte_offsets_and_shared_high_water() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        let legacy = format!("{WHEN}\tevent=dispatch\ttask=20261102-fixer-aaaaaa\trole=fixer");
        guard.append(&legacy).unwrap();
        for (event, seq) in [
            ("message", 8),
            ("update", 3),
            ("backlog", 9),
            ("annotation", 10),
            ("close", 11),
        ] {
            let fields: &[(&str, &str)] = match event {
                "backlog" | "annotation" => &[("item", "20261102-b-aaaaaa"), ("note", "\"é\"")],
                _ => &[("note", "\"é\"")],
            };
            guard
                .append(&encode_versioned(WHEN, seq, event, fields).unwrap())
                .unwrap();
        }
        let all = records(log.path(), Selector::All).unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all[1].entry.offset, legacy.len() as u64 + 1);
        assert_eq!(all[2].entry.high_water_seq, 8);
        assert_eq!(all.last().unwrap().entry.high_water_seq, 11);
        let bytes = fs::read(log.path()).unwrap();
        for record in &all {
            let start = record.entry.offset as usize;
            assert_eq!(
                record.bytes,
                bytes[start..start + record.entry.length as usize]
            );
        }
        for (selector, count) in [
            (Selector::Tasks, 1),
            (Selector::Backlog, 2),
            (Selector::Updates, 1),
            (Selector::Versioned, 5),
        ] {
            assert_eq!(records(log.path(), selector).unwrap().len(), count);
        }
        for (text, selector) in [
            ("all", Selector::All),
            ("tasks", Selector::Tasks),
            ("backlog", Selector::Backlog),
            ("updates", Selector::Updates),
            ("versioned", Selector::Versioned),
        ] {
            assert_eq!(text.parse::<Selector>().unwrap(), selector);
        }
        assert!("misspelled".parse::<Selector>().is_err());
    }

    #[test]
    fn tampered_index_metadata_falls_back_to_log_then_rebuilds() {
        let project = TempProject::new();
        let log = project.log();
        log.append_versioned(WHEN, "update", &[("task", "20261102-fixer-aaaaaa")])
            .unwrap();
        let good = read_index(log.path()).unwrap().unwrap();
        for mutate in 0..7 {
            let mut bad = good.clone();
            match mutate {
                0 => bad[0].event = "backlog".into(),
                1 => bad[0].task = "other-task".into(),
                2 => bad[0].seq = Some(99),
                3 => bad[0].high_water_seq = 99,
                4 => bad[0].offset = u64::MAX,
                5 => bad[0].ordinal = 100,
                _ => bad[0].versioned = false,
            }
            fs::write(index_path(log.path()), json_bytes(&bad[0]).unwrap()).unwrap();
            assert!(read_index(log.path()).unwrap().is_none());
            assert_eq!(records(log.path(), Selector::Updates).unwrap().len(), 1);
            assert!(records(log.path(), Selector::Backlog).unwrap().is_empty());
        }
        log.append_versioned(WHEN, "message", &[]).unwrap();
        assert_eq!(read_index(log.path()).unwrap().unwrap().len(), 2);
    }

    #[test]
    fn same_size_rewrite_rotation_truncation_and_growth_invalidate_cache() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        let old = format!("{WHEN}\tevent=dispatch\ttask=old-task\n");
        let new = old.replace("old-task", "new-task");
        guard.append(old.trim_end_matches('\n')).unwrap();
        fs::write(log.path(), &new).unwrap();
        assert!(read_index(log.path()).unwrap().is_none());
        assert_eq!(
            records(log.path(), Selector::Tasks).unwrap()[0]
                .parse()
                .unwrap()
                .fields["task"],
            "new-task"
        );
        rebuild(log.path()).unwrap();
        let replacement = project.0.join("replacement");
        fs::write(&replacement, &new).unwrap();
        fs::rename(replacement, log.path()).unwrap();
        assert!(
            read_index(log.path()).unwrap().is_none(),
            "rotation changes inode even for equal bytes"
        );
        rebuild(log.path()).unwrap();
        fs::write(log.path(), b"").unwrap();
        assert!(read_index(log.path()).unwrap().is_none());
        assert!(records(log.path(), Selector::All).unwrap().is_empty());
        rebuild(log.path()).unwrap();
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(old.as_bytes()).unwrap();
        assert!(read_index(log.path()).unwrap().is_none());
        append(log.path(), 0).unwrap();
        assert_eq!(read_index(log.path()).unwrap().unwrap().len(), 1);
    }

    #[test]
    fn incremental_append_matches_full_rebuild_over_many_appends() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        for i in 0..60 {
            guard
                .append_versioned(WHEN, "update", &[("task", &format!("t{i}"))])
                .unwrap();
        }
        drop(guard);
        // What the fast path actually left on disk, versus an independent
        // full rebuild from scratch — not the rebuild compared to itself.
        let incremental = read_index(log.path()).unwrap().unwrap();
        let rebuilt = rebuild(log.path()).unwrap();
        assert_eq!(incremental, rebuilt);
        assert_eq!(incremental.len(), 60);
    }

    #[test]
    fn damaged_or_truncated_tail_falls_back_to_full_rebuild() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        for i in 0..10 {
            guard
                .append_versioned(WHEN, "update", &[("task", &format!("t{i}"))])
                .unwrap();
        }
        drop(guard);
        let full_len = fs::metadata(log.path()).unwrap().len();
        // Tear the tail mid-line, then report the append as if it had landed
        // at the file's old (now too-large) length: the reported boundary no
        // longer fits inside the truncated file, so the fast path must
        // refuse it and fall back to a full rebuild instead of trusting a
        // stale, now-torn prefix.
        let bytes = fs::read(log.path()).unwrap();
        fs::write(log.path(), &bytes[..bytes.len() - 3]).unwrap();
        append(log.path(), full_len).unwrap();
        let expected = scan(&fs::read(log.path()).unwrap());
        assert_eq!(read_index(log.path()).unwrap().unwrap(), expected);
    }

    #[test]
    fn invalidate_if_past_eof_drops_a_fingerprint_past_the_log() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        guard
            .append_versioned(WHEN, "update", &[("task", "t0")])
            .unwrap();
        guard
            .append_versioned(WHEN, "update", &[("task", "t1")])
            .unwrap();
        drop(guard);
        let full = fs::read(log.path()).unwrap();
        let first_end = full.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        fs::write(log.path(), &full[..first_end]).unwrap();
        assert!(high_water_seq(log.path()).unwrap().is_none());
        invalidate_if_past_eof(log.path()).unwrap();
        assert!(!fingerprint_path(log.path()).exists());
        assert!(high_water_seq(log.path()).unwrap().is_none());
        let entries = rebuild(log.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].length, first_end as u64);
        assert!(high_water_seq(log.path()).unwrap().is_some());
    }

    #[test]
    fn high_water_seq_matches_full_scan_across_appends_a_torn_tail_and_deleted_index() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        let full_scan_high_water = |log_path: &Path| {
            records(log_path, Selector::All)
                .unwrap()
                .last()
                .map_or(0, |record| record.entry.high_water_seq)
        };
        for i in 0..40 {
            guard
                .append_versioned(WHEN, "update", &[("task", &format!("t{i}"))])
                .unwrap();
            assert_eq!(
                high_water_seq(log.path()).unwrap(),
                Some(full_scan_high_water(log.path()))
            );
        }
        drop(guard);

        // Torn tail: the cached fingerprint's boundary no longer matches the
        // log's current length, so the cheap read must refuse to answer —
        // never guess from a prefix it can no longer trust — exactly like
        // `trusted_entries`' full-scan fallback does for the same log.
        let full_len = fs::metadata(log.path()).unwrap().len();
        let bytes = fs::read(log.path()).unwrap();
        fs::write(log.path(), &bytes[..bytes.len() - 3]).unwrap();
        assert_eq!(high_water_seq(log.path()).unwrap(), None);
        let after_tear = full_scan_high_water(log.path());

        // Recover the cache the same way a live appender would, then
        // confirm the cheap read resumes and still agrees with a full scan.
        append(log.path(), full_len).unwrap();
        assert_eq!(
            high_water_seq(log.path()).unwrap(),
            Some(full_scan_high_water(log.path()))
        );

        // Deleted sidecar: no fingerprint to trust at all.
        fs::remove_file(index_path(log.path())).unwrap();
        fs::remove_file(fingerprint_path(log.path())).unwrap();
        assert_eq!(high_water_seq(log.path()).unwrap(), None);
        assert_eq!(full_scan_high_water(log.path()), after_tear);
    }

    #[test]
    fn middle_edit_outside_fingerprint_samples_is_still_detected() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let padding = format!("legacy\tevent=padding\tnote={}\n", "x".repeat(5000));
        let middle = "legacy\tevent=dispatch\ttask=old\n";
        let bytes = format!("{padding}{middle}{padding}");
        fs::write(log.path(), &bytes).unwrap();
        rebuild(log.path()).unwrap();
        fs::write(log.path(), bytes.replace("task=old", "task=new")).unwrap();
        assert!(read_index(log.path()).unwrap().is_none());
        assert_eq!(
            records(log.path(), Selector::Tasks).unwrap()[0].entry.task,
            "new"
        );
    }

    #[test]
    fn missing_corrupt_and_unwritable_sidecars_allow_read_only_fallback() {
        let project = TempProject::new();
        let log = project.log();
        assert!(records(log.path(), Selector::All).unwrap().is_empty());
        assert!(!project.0.join(".multiverse").exists());
        let _guard = log.lock().unwrap();
        fs::write(log.path(), b"legacy\tevent=dispatch\ttask=test\n").unwrap();
        assert_eq!(records(log.path(), Selector::Tasks).unwrap().len(), 1);
        assert!(!index_path(log.path()).exists());
        for bytes in [b"not json\n".as_slice(), b"{}\n", b""] {
            fs::write(index_path(log.path()), bytes).unwrap();
            fs::write(fingerprint_path(log.path()), b"corrupt").unwrap();
            assert_eq!(records(log.path(), Selector::Tasks).unwrap().len(), 1);
            assert_eq!(fs::read(index_path(log.path())).unwrap(), bytes);
            assert_eq!(fs::read(fingerprint_path(log.path())).unwrap(), b"corrupt");
        }
        fs::remove_file(index_path(log.path())).unwrap();
        fs::create_dir(index_path(log.path())).unwrap();
        assert_eq!(records(log.path(), Selector::Tasks).unwrap().len(), 1);
    }

    #[test]
    fn damaged_crc_invalid_utf8_and_unterminated_lines_remain_visible() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let line = encode_versioned(WHEN, 7, "message", &[("body", "\"hello\"")])
            .unwrap()
            .replace("hello", "jello");
        let mut bytes = format!("{line}\n").into_bytes();
        bytes.extend_from_slice(b"legacy\tevent=dispatch\ttask=\xff\nunterminated");
        fs::write(log.path(), &bytes).unwrap();
        rebuild(log.path()).unwrap();
        let all = records(log.path(), Selector::All).unwrap();
        assert_eq!(all.len(), 3);
        assert!(all[0].parse().is_err());
        assert!(all[1].entry.invalid_utf8);
        assert!(all[1].parse().is_err());
        assert_eq!(all[2].bytes, b"unterminated");
        assert_eq!(all[2].entry.high_water_seq, 7);
        assert!(records(log.path(), Selector::Versioned).unwrap()[0]
            .parse()
            .is_err());
    }

    const SELECTORS: [Selector; 5] = [
        Selector::All,
        Selector::Tasks,
        Selector::Backlog,
        Selector::Updates,
        Selector::Versioned,
    ];

    fn assert_records_match_snapshot(path: &Path) {
        let snapshot = LogSnapshot::read(path).unwrap();
        for selector in SELECTORS {
            assert_eq!(
                records(path, selector).unwrap(),
                snapshot.records(selector),
                "{selector:?} at {}",
                path.display()
            );
        }
    }

    fn collect_routing_log_strings(value: &serde_json::Value, out: &mut Vec<Vec<u8>>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    if key.ends_with("routing.log") {
                        if let Some(text) = child.as_str() {
                            out.push(text.as_bytes().to_vec());
                        }
                    }
                    collect_routing_log_strings(child, out);
                }
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    collect_routing_log_strings(child, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn records_matches_log_snapshot_on_scenario_damaged_and_invalid_utf8_logs() {
        let project = TempProject::new();
        let mut logs: Vec<Vec<u8>> = Vec::new();
        let scenarios = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/scenarios");
        for entry in fs::read_dir(&scenarios).unwrap() {
            let entry = entry.unwrap();
            if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let parsed: serde_json::Value =
                serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            collect_routing_log_strings(&parsed, &mut logs);
        }
        assert!(
            !logs.is_empty(),
            "expected routing.log fixtures under conformance/scenarios"
        );

        let damaged = encode_versioned(WHEN, 7, "message", &[("body", "\"hello\"")])
            .unwrap()
            .replace("hello", "jello");
        logs.push(format!("{damaged}\n").into_bytes());
        logs.push(b"legacy\tevent=dispatch\ttask=\xff\nunterminated".to_vec());

        for (index, bytes) in logs.iter().enumerate() {
            let path = project.0.join(format!("fixture-{index}.log"));
            fs::write(&path, bytes).unwrap();
            assert_records_match_snapshot(&path);
        }
    }

    #[test]
    fn file_key_changes_on_append() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        fs::write(log.path(), b"line1\n").unwrap();
        let first = LogSnapshot::read(log.path()).unwrap();
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(b"line2\n").unwrap();
        drop(file);
        let second = LogSnapshot::read(log.path()).unwrap();
        assert!(first.key.is_some());
        assert!(second.key.is_some());
        assert_ne!(first.key, second.key);
    }

    #[test]
    fn file_key_changes_on_rename_replace() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        fs::write(log.path(), b"same-bytes\n").unwrap();
        let first = LogSnapshot::read(log.path()).unwrap();
        let replacement = project.0.join("replacement");
        fs::write(&replacement, b"same-bytes\n").unwrap();
        fs::rename(&replacement, log.path()).unwrap();
        let second = LogSnapshot::read(log.path()).unwrap();
        assert!(first.key.is_some());
        assert!(second.key.is_some());
        assert_ne!(
            first.key, second.key,
            "replacement by rename must change inode identity"
        );
    }

    #[test]
    fn file_key_is_not_stored_when_the_log_grows_between_stat_and_read() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        fs::write(log.path(), b"line1\n").unwrap();
        set_between_stat_and_read(|path| {
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"line2\n").unwrap();
        });
        let snapshot = LogSnapshot::read(log.path()).unwrap();
        assert_eq!(snapshot.bytes, b"line1\nline2\n");
        assert_eq!(
            snapshot.key, None,
            "a key that claims a newer log than the held bytes must not be stored"
        );
    }

    #[test]
    fn records_does_not_open_the_sidecar_index() {
        let project = TempProject::new();
        let log = project.log();
        log.append_versioned(WHEN, "update", &[("task", "20261102-fixer-aaaaaa")])
            .unwrap();
        let expected = records(log.path(), Selector::All).unwrap();
        assert!(!expected.is_empty());

        reset_sidecar_accesses();
        fs::remove_file(index_path(log.path())).unwrap();
        assert_eq!(records(log.path(), Selector::All).unwrap(), expected);
        assert_eq!(sidecar_accesses(), 0);

        rebuild(log.path()).unwrap();
        fs::write(index_path(log.path()), b"not json\n").unwrap();
        reset_sidecar_accesses();
        assert_eq!(records(log.path(), Selector::All).unwrap(), expected);
        assert_eq!(sidecar_accesses(), 0);

        reset_sidecar_accesses();
        assert!(
            read_index(log.path()).unwrap().is_none(),
            "read_index must still consult a corrupt sidecar"
        );
        assert!(
            sidecar_accesses() > 0,
            "read_index must keep opening the sidecar"
        );
    }
}
