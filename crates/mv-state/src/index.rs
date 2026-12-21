//! Sidecar index over `routing.log`: JSON-lines entries, a
//! fingerprint, and a rebuild path when the fingerprint mismatches.
//! `records()` always scans the log bytes; the sidecar is still written
//! for writers and for [`read_index`] / Python-format compatibility.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
use std::cell::{Cell, RefCell};

use mv_core::atomic::write_atomic;
use serde::{Deserialize, Serialize};

use crate::log::{DamagedRecord, LogRecord, VERSIONED_EVENTS};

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
        // Also accept older sidecars that retained a CRLF line's final `\r`.
        // Newly scanned metadata normalizes the complete line terminator.
        let event = entry.event.strip_suffix('\r').unwrap_or(&entry.event);
        let item = entry.item.strip_suffix('\r').unwrap_or(&entry.item);
        match self {
            Self::All => true,
            Self::Tasks => TASK_EVENTS.contains(&event),
            Self::Backlog => !item.is_empty() && matches!(event, "backlog" | "annotation"),
            Self::Updates => event == "update",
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
        let line = std::str::from_utf8(&self.bytes)
            .map_err(|_| DamagedRecord::new("invalid UTF-8", self.entry.seq))?;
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
    // Whole-log reads by `Snapshot::read`, and bytes read by `append`'s
    // bounded fast path, so tests can tell which path an append took.
    static FULL_LOG_READS: Cell<usize> = const { Cell::new(0) };
    static BOUNDED_READ_BYTES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
fn note_sidecar_access() {
    SIDECAR_ACCESSES.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn reset_log_reads() {
    FULL_LOG_READS.with(|count| count.set(0));
    BOUNDED_READ_BYTES.with(|count| count.set(0));
}

#[cfg(test)]
fn full_log_reads() -> usize {
    FULL_LOG_READS.with(|count| count.get())
}

#[cfg(test)]
fn bounded_read_bytes() -> usize {
    BOUNDED_READ_BYTES.with(|count| count.get())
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
        Self::read_open(&mut file, path)
    }

    /// [`LogSnapshot::read`] for a descriptor the caller already opened
    /// (and vetted): `fstat` it, then read it. `path` only names the file
    /// for a test hook; it is never opened again.
    pub fn read_open(file: &mut File, path: &Path) -> io::Result<Self> {
        let key = FileKey::from_metadata(&file.metadata()?);
        #[cfg(test)]
        if let Some(hook) = BETWEEN_STAT_AND_READ.with(|slot| slot.borrow_mut().take()) {
            hook(path);
        }
        #[cfg(not(test))]
        let _ = path;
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

/// Invalidate caches built before complete CRLF metadata normalization.
/// The index and fingerprint schemas stay unchanged; old fingerprints fail
/// identity validation and force a scan before a sequence can be allocated.
fn metadata_hash(sampled: &[u8]) -> String {
    format!("crlf-v2:{}", sha1_hex(sampled))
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
        #[cfg(test)]
        FULL_LOG_READS.with(|count| count.set(count.get() + 1));
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        // One allocation of the size just `fstat`ed and one copy out of the
        // page cache. A log that grew since the stat still reads to EOF.
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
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
            hash: metadata_hash(&sampled),
            boundary: boundary as u64,
            index_len: index.len,
            index_mtime_secs: index.mtime_secs,
            index_mtime_nanos: index.mtime_nanos,
            count,
            high_water_seq,
        }
    }
}

/// The part of the log `append`'s fast path reads instead of all of it:
/// the fingerprint's head sample, plus every byte from the old boundary's
/// tail sample to EOF. That window covers the tail sample, the byte before
/// the boundary, and the newly appended bytes, so the old fingerprint can
/// be checked and the new one written without reading the trusted middle.
struct BoundedView {
    dev: u64,
    ino: u64,
    /// `bytes[..4096]`, read only when `start > 0`; otherwise the window
    /// already begins at offset 0 and holds the head itself.
    head: Vec<u8>,
    /// Offset in the log of `window[0]`.
    start: usize,
    /// `bytes[start..]`, read to EOF as the file stands at read time.
    window: Vec<u8>,
}

impl BoundedView {
    /// Read the view for an old `boundary` from `file`, already opened and
    /// `fstat`ed as `meta`. A file that has shrunk below `boundary` yields a
    /// short window rather than an error; `extends` rejects it.
    fn read(file: &mut File, meta: &fs::Metadata, boundary: usize) -> io::Result<Self> {
        let start = boundary.saturating_sub(4096);
        let head = if start == 0 {
            Vec::new()
        } else {
            read_from(file, 0, Some(4096))?
        };
        let window = read_from(file, start as u64, None)?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            head,
            start,
            window,
        })
    }

    /// Log length as of the window read.
    fn len(&self) -> usize {
        self.start + self.window.len()
    }

    /// The same check `append` made against a full snapshot: the old
    /// boundary still lies inside the file, ends a line, and the old
    /// fingerprint still matches the log up to it.
    fn extends(&self, boundary: usize, index: IndexStat, old: &Fingerprint) -> bool {
        boundary <= self.len()
            && (self.start == 0 || self.head.len() == 4096)
            && (boundary == 0 || self.window[boundary - 1 - self.start] == b'\n')
            && *old == self.fingerprint(boundary, index, old.count, old.high_water_seq)
    }

    /// `Snapshot::fingerprint` over the same log, for a `boundary` between
    /// the old boundary `read` was given and `len`.
    fn fingerprint(
        &self,
        boundary: usize,
        index: IndexStat,
        count: u64,
        high_water_seq: u64,
    ) -> Fingerprint {
        let head = if self.start == 0 {
            &self.window[..boundary.min(4096)]
        } else {
            &self.head[..]
        };
        let tail = &self.window[boundary.saturating_sub(4096) - self.start..boundary - self.start];
        let mut sampled = head.to_vec();
        sampled.extend_from_slice(tail);
        Fingerprint {
            dev: self.dev,
            ino: self.ino,
            hash: metadata_hash(&sampled),
            boundary: boundary as u64,
            index_len: index.len,
            index_mtime_secs: index.mtime_secs,
            index_mtime_nanos: index.mtime_nanos,
            count,
            high_water_seq,
        }
    }
}

/// Read from `offset` to EOF, or at most `limit` bytes. A file shorter
/// than asked for is a short read, not an error.
fn read_from(file: &mut File, offset: u64, limit: Option<u64>) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    match limit {
        Some(limit) => Read::by_ref(file).take(limit).read_to_end(&mut bytes)?,
        None => file.read_to_end(&mut bytes)?,
    };
    #[cfg(test)]
    BOUNDED_READ_BYTES.with(|count| count.set(count.get() + bytes.len()));
    Ok(bytes)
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

/// The only fields an [`IndexEntry`] reads, borrowed from one decoded line.
/// Same rules as `log::split_fields` — the `when` column is skipped, a part
/// without `=` is ignored, a key ends at its first `=`, and the last of a
/// duplicated key wins — plus `log::looks_versioned`, but without building
/// an owned map of every field on every line. Rebuild runs this once per
/// log line, so that map was its dominant per-line cost.
#[derive(Default)]
struct IndexedFields<'a> {
    event: Option<&'a str>,
    task: Option<&'a str>,
    item: Option<&'a str>,
    seq: Option<&'a str>,
    has_v: bool,
    has_crc32: bool,
}

impl<'a> IndexedFields<'a> {
    fn parse(line: &'a str) -> Self {
        let mut fields = Self::default();
        for (key, value) in line
            .split('\t')
            .skip(1)
            .filter_map(|part| part.split_once('='))
        {
            match key {
                "event" => fields.event = Some(value),
                "task" => fields.task = Some(value),
                "item" => fields.item = Some(value),
                "seq" => fields.seq = Some(value),
                "v" => fields.has_v = true,
                "crc32" => fields.has_crc32 = true,
                _ => {}
            }
        }
        fields
    }

    /// `log::looks_versioned` over the same line.
    fn versioned(&self) -> bool {
        self.has_v
            || self.seq.is_some()
            || self.has_crc32
            || self
                .event
                .is_some_and(|event| VERSIONED_EVENTS.contains(&event))
    }
}

fn metadata(bytes: &[u8], ordinal: u64, offset: u64, previous: u64) -> IndexEntry {
    // Validate once: a valid line is borrowed as-is, and only a damaged one
    // pays for the lossy copy. Lossy text is used only to extract fields;
    // `invalid_utf8` reports the original bytes, so damage is still
    // reported truthfully even though field parsing tolerates it.
    let (text, invalid_utf8) = match std::str::from_utf8(bytes) {
        Ok(text) => (Cow::Borrowed(text), false),
        Err(_) => (String::from_utf8_lossy(bytes), true),
    };
    let line = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    let fields = IndexedFields::parse(line);
    let seq = fields.seq.and_then(|value| value.parse::<u64>().ok());
    IndexEntry {
        v: 1,
        ordinal,
        offset,
        length: bytes.len() as u64,
        high_water_seq: previous.max(seq.unwrap_or(0)),
        event: fields.event.unwrap_or_default().to_owned(),
        task: fields.task.unwrap_or_default().to_owned(),
        item: fields.item.unwrap_or_default().to_owned(),
        seq,
        versioned: fields.versioned(),
        invalid_utf8,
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
        hash: metadata_hash(&sampled),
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

/// Serialize `value` as one compact JSON line onto the end of `out`. Same
/// bytes as `serde_json::to_vec` plus a newline, without a temporary
/// buffer per value.
fn write_json_line(out: &mut Vec<u8>, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
    out.push(b'\n');
    Ok(())
}

fn json_bytes(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    write_json_line(&mut bytes, value)?;
    Ok(bytes)
}

/// Bytes of the literal parts of one entry line: every key, its quotes,
/// colon and comma, the braces, the three string values' quotes, and the
/// newline. Everything else in the line is a number, `null`, a boolean, or
/// string contents.
const ENTRY_LINE_FIXED: usize = r#"{"v":,"ordinal":,"offset":,"length":,"high_water_seq":,"event":"","task":"","item":"","seq":,"versioned":,"invalid_utf8":}"#.len() + 1;

/// Decimal digits in `value`, as `u64`'s `Display` and serde_json print it.
fn decimal_len(value: u64) -> usize {
    value.checked_ilog10().map_or(1, |log| log as usize + 1)
}

/// Length of the line `write_entry_line` writes for `entry`: exact unless a
/// string field needs JSON escaping, in which case it is a lower bound.
/// Lets `write_index` size its buffer once instead of regrowing it.
fn entry_line_len(entry: &IndexEntry) -> usize {
    let flag = |value: bool| -> usize {
        if value {
            4
        } else {
            5
        }
    };
    ENTRY_LINE_FIXED
        + decimal_len(u64::from(entry.v))
        + decimal_len(entry.ordinal)
        + decimal_len(entry.offset)
        + decimal_len(entry.length)
        + decimal_len(entry.high_water_seq)
        + entry.event.len()
        + entry.task.len()
        + entry.item.len()
        + entry.seq.map_or("null".len(), decimal_len)
        + flag(entry.versioned)
        + flag(entry.invalid_utf8)
}

fn push_u64(out: &mut Vec<u8>, mut value: u64) {
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[start..]);
}

fn push_bool(out: &mut Vec<u8>, value: bool) {
    let text: &[u8] = if value { b"true" } else { b"false" };
    out.extend_from_slice(text);
}

/// One [`IndexEntry`] as a compact JSON line onto the end of `out`: the
/// same bytes `write_json_line` writes through the derived `Serialize`
/// (field order, `null` for a missing `seq`), without the serializer's
/// per-field key handling. String values still go through serde_json, so
/// their escaping is serde_json's own. Rebuild writes one per log line;
/// the golden index fixture pins the format.
fn write_entry_line(out: &mut Vec<u8>, entry: &IndexEntry) -> io::Result<()> {
    out.extend_from_slice(br#"{"v":"#);
    push_u64(out, u64::from(entry.v));
    out.extend_from_slice(br#","ordinal":"#);
    push_u64(out, entry.ordinal);
    out.extend_from_slice(br#","offset":"#);
    push_u64(out, entry.offset);
    out.extend_from_slice(br#","length":"#);
    push_u64(out, entry.length);
    out.extend_from_slice(br#","high_water_seq":"#);
    push_u64(out, entry.high_water_seq);
    out.extend_from_slice(br#","event":"#);
    serde_json::to_writer(&mut *out, &entry.event).map_err(io::Error::other)?;
    out.extend_from_slice(br#","task":"#);
    serde_json::to_writer(&mut *out, &entry.task).map_err(io::Error::other)?;
    out.extend_from_slice(br#","item":"#);
    serde_json::to_writer(&mut *out, &entry.item).map_err(io::Error::other)?;
    out.extend_from_slice(br#","seq":"#);
    match entry.seq {
        Some(seq) => push_u64(out, seq),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(br#","versioned":"#);
    push_bool(out, entry.versioned);
    out.extend_from_slice(br#","invalid_utf8":"#);
    push_bool(out, entry.invalid_utf8);
    out.extend_from_slice(b"}\n");
    Ok(())
}

/// Every entry as index-file bytes, in one buffer sized up front.
fn index_bytes(entries: &[IndexEntry]) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(entries.iter().map(entry_line_len).sum());
    for entry in entries {
        write_entry_line(&mut bytes, entry)?;
    }
    Ok(bytes)
}

fn write_index(log_path: &Path, snapshot: &Snapshot, entries: &[IndexEntry]) -> io::Result<()> {
    let bytes = index_bytes(entries)?;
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
///
/// The fast path never reads the whole log: it reads the fingerprint's
/// head sample and the bytes from the old tail sample to EOF (see
/// `BoundedView`). Only the rebuild fallback reads every byte.
pub fn append(log_path: &Path, append_offset: u64) -> io::Result<()> {
    let mut file = File::open(log_path)?;
    let meta = file.metadata()?;
    #[cfg(test)]
    if let Some(hook) = BETWEEN_STAT_AND_READ.with(|slot| slot.borrow_mut().take()) {
        hook(log_path);
    }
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
    // the new bytes rather than the whole file. Every check runs on the
    // bytes actually read, never on the `fstat` length, so a log that grew
    // between the stat and the read is indexed up to what was read, just
    // as a full read would have.
    let boundary = usize::try_from(append_offset).ok();
    let view = match boundary.zip(index_stat).zip(old_fingerprint.as_ref()) {
        Some(((boundary, index_stat), old_fingerprint)) => {
            let view = BoundedView::read(&mut file, &meta, boundary)?;
            view.extends(boundary, index_stat, old_fingerprint)
                .then_some(view)
        }
        None => None,
    };
    let Some(view) = view else {
        let snapshot = Snapshot::read(log_path)?;
        let entries = scan(&snapshot.bytes);
        return write_index(log_path, &snapshot, &entries);
    };
    let boundary = boundary.expect("validated above");
    let old_fingerprint = old_fingerprint.expect("validated above");
    let new_entries = scan_from(
        &view.window,
        boundary - view.start,
        old_fingerprint.count,
        boundary as u64,
        old_fingerprint.high_water_seq,
    );
    // Fast path: append only the new entries to the index file (opened for
    // append, not rewritten, and never read back), sync durably, then
    // update the fingerprint to cover the whole file.
    let bytes = index_bytes(&new_entries)?;
    let mut file = crate::log::private_file(&index_path(log_path), true)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    let index_stat = IndexStat::read(log_path)?;
    let count = old_fingerprint.count + new_entries.len() as u64;
    let high_water_seq = new_entries
        .last()
        .map_or(old_fingerprint.high_water_seq, |entry| entry.high_water_seq);
    write_atomic(
        &fingerprint_path(log_path),
        &json_bytes(&view.fingerprint(view.len(), index_stat, count, high_water_seq))?,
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
        encode_versioned, looks_versioned, split_fields,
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

    /// Every `routing.log` body embedded in the conformance scenarios.
    fn scenario_logs() -> Vec<Vec<u8>> {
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
        logs
    }

    #[test]
    fn records_matches_log_snapshot_on_scenario_damaged_and_invalid_utf8_logs() {
        let project = TempProject::new();
        let mut logs = scenario_logs();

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

    /// The index `rebuild` writes for [`mixed_fixture_log`]. Computed
    /// independently of this crate, from the field rules `metadata` had
    /// before card 20261219-b-997c5c, so it pins the format rather than
    /// whatever the current code happens to emit.
    const MIXED_INDEX_GOLDEN: &[u8] = include_bytes!("../tests/fixtures/index/mixed.index.jsonl");

    /// Normal legacy and versioned lines, unknown and duplicated fields,
    /// unicode, invalid UTF-8, CRLF, text that needs JSON escaping, odd
    /// `seq` values, an empty line, a damaged CRC and a torn tail. Kept in
    /// code rather than as a checked-in log so no editor can repair the
    /// torn tail, the CRLF or the invalid bytes.
    fn mixed_fixture_log() -> Vec<u8> {
        let message = encode_versioned(
            WHEN,
            5,
            "message",
            &[
                ("id", "fixture-1"),
                ("from", "source"),
                ("to", "scale"),
                ("body", "\"café ü 日本\""),
            ],
        )
        .unwrap();
        let update = encode_versioned(
            WHEN,
            3,
            "update",
            &[
                ("task", "20261102-builder-aaaaaa"),
                ("zeta", "1"),
                ("x-unknown", "ü=β"),
            ],
        )
        .unwrap();
        let backlog = encode_versioned(
            WHEN,
            9,
            "backlog",
            &[("item", "カード-ü"), ("role", "Builder")],
        )
        .unwrap();
        let damaged = encode_versioned(WHEN, 30, "message", &[("body", "\"history\"")])
            .unwrap()
            .replace("history", "damaged");
        let lines: Vec<Vec<u8>> = vec![
            format!("{WHEN}\tevent=dispatch\ttask=20261102-builder-aaaaaa\trole=builder\taccount=synthetic\n").into_bytes(),
            format!("{message}\n").into_bytes(),
            format!("{update}\n").into_bytes(),
            format!("{backlog}\n").into_bytes(),
            format!("{WHEN}\tevent=annotation\titem=20261102-b-aaaaaa\tnote=\"é\"\n").into_bytes(),
            // Duplicates (last wins), a bare part, an empty part, an empty key.
            format!("{WHEN}\tevent=dispatch\ttask=first\torphan\t\t=nokey\tevent=update\ttask=second\n").into_bytes(),
            // The `when` column is never a field, even when it holds `=`.
            b"when=seq=77\tevent=started\ttask=20261102-scout-bbbbbb\n".to_vec(),
            b"legacy\tevent=dispatch\ttask=\xff\xfe-bad\tev\xffent=ghost\n".to_vec(),
            b"legacy\tv=1\tseq=1\xff\tevent=message\n".to_vec(),
            format!("{WHEN}\tevent=result\ttask=crlf-task\r\n").into_bytes(),
            format!("{WHEN}\tevent=backlog\titem=\"quoted\"\\path\u{1b}\ttask=tab-free\n").into_bytes(),
            format!("{WHEN}\tseq=+12\tevent=close\n").into_bytes(),
            format!("{WHEN}\tseq=18446744073709551616\tevent=message\n").into_bytes(),
            format!("{WHEN}\tseq=\tevent=update\n").into_bytes(),
            b"\n".to_vec(),
            format!("{WHEN}\tevent=pane\ttask=t\tcrc32=deadbeef\n").into_bytes(),
            format!("{WHEN}\tv=2\tevent=limit\n").into_bytes(),
            format!("{WHEN}\tseq=0018\tevent=stale-pane\ttask=20261102-builder-aaaaaa\n").into_bytes(),
            format!("{damaged}\n").into_bytes(),
            format!("{WHEN}\tv=1\tseq=40\tevent=message\tbody=\"torn").into_bytes(),
        ];
        let bytes = lines.concat();
        assert_eq!(bytes.len(), 1344, "fixture drifted from its golden index");
        bytes
    }

    /// `metadata` as it was before card 20261219-b-997c5c: an owned map of
    /// every field on every line, and a second UTF-8 validation. Kept only
    /// as the reference the borrowed field pass must agree with.
    fn map_metadata(bytes: &[u8], ordinal: u64, offset: u64, previous: u64) -> IndexEntry {
        let text = String::from_utf8_lossy(bytes);
        let line = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(&text);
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

    #[test]
    fn pre_crlf_metadata_cache_cannot_reuse_a_future_records_sequence() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        let future = format!("{WHEN}\tv=2\tevent=update\tseq=5000\r\n");
        fs::write(log.path(), &future).unwrap();
        let snapshot = Snapshot::read(log.path()).unwrap();
        // Reproduce the old parser's entry and its matching old fingerprint.
        let mut entries = scan(&snapshot.bytes);
        entries[0].seq = None;
        entries[0].high_water_seq = 0;
        write_index(log.path(), &snapshot, &entries).unwrap();
        let mut fingerprint = read_fingerprint(log.path());
        let bytes = &snapshot.bytes;
        let mut sampled = bytes[..bytes.len().min(4096)].to_vec();
        sampled.extend_from_slice(&bytes[bytes.len().saturating_sub(4096)..]);
        fingerprint.hash = sha1_hex(&sampled);
        fs::write(
            fingerprint_path(log.path()),
            json_bytes(&fingerprint).unwrap(),
        )
        .unwrap();

        assert_eq!(high_water_seq(log.path()).unwrap(), None);
        assert_eq!(read_index(log.path()).unwrap(), None);
        assert_eq!(
            guard.append_versioned(WHEN, "update", &[]).unwrap().seq,
            Some(5001)
        );
        assert_eq!(high_water_seq(log.path()).unwrap(), Some(5001));
        let records = records(log.path(), Selector::All).unwrap();
        assert_eq!(records[0].bytes, future.as_bytes());
        assert_eq!(records[1].entry.offset, future.len() as u64);
    }

    #[test]
    fn rebuild_writes_the_golden_index_for_a_mixed_log() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let bytes = mixed_fixture_log();
        fs::write(log.path(), &bytes).unwrap();
        let entries = rebuild(log.path()).unwrap();
        let written = fs::read(index_path(log.path())).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&written),
            String::from_utf8_lossy(MIXED_INDEX_GOLDEN)
        );
        assert_eq!(written, MIXED_INDEX_GOLDEN);
        assert_eq!(decode(MIXED_INDEX_GOLDEN), Some(entries.clone()));
        assert_eq!(read_index(log.path()).unwrap(), Some(entries.clone()));
        let all = records(log.path(), Selector::All).unwrap();
        assert_eq!(
            all.iter()
                .map(|record| record.entry.clone())
                .collect::<Vec<_>>(),
            entries
        );
        assert_eq!(
            all.last().unwrap().bytes,
            format!("{WHEN}\tv=1\tseq=40\tevent=message\tbody=\"torn").into_bytes()
        );
    }

    #[test]
    fn incremental_append_over_the_mixed_log_writes_the_golden_index() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let bytes = mixed_fixture_log();
        // A complete-line prefix ending after the CRLF line (ordinal 9).
        let boundary = 790;
        assert_eq!(&bytes[boundary - 2..boundary], b"\r\n");
        fs::write(log.path(), &bytes[..boundary]).unwrap();
        rebuild(log.path()).unwrap();
        let index_inode = fs::metadata(index_path(log.path())).unwrap().ino();
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(&bytes[boundary..]).unwrap();
        drop(file);
        assert_eq!(append_via(log.path(), boundary as u64), AppendPath::Bounded);
        assert_eq!(
            fs::metadata(index_path(log.path())).unwrap().ino(),
            index_inode,
            "the fast path appends to the index in place instead of rebuilding it"
        );
        assert_eq!(
            fs::read(index_path(log.path())).unwrap(),
            MIXED_INDEX_GOLDEN
        );
    }

    #[test]
    fn field_pass_matches_the_owned_map_reference_line_by_line() {
        let edge_lines: [&[u8]; 22] = [
            b"",
            b"\t",
            b"=",
            b"\t=",
            b"a\tevent",
            b"a\tevent=",
            b"a\tEVENT=update",
            b"a\tevent=update\tevent=dispatch",
            b"a\tevent=dispatch\tevent=update",
            b"a\tevent=message\r",
            b"a\tseq=-1",
            b"a\tseq= 1",
            b"a\tseq=1_000",
            b"a\tseq=5\tseq=x",
            b"a\tseq=x\tseq=5\n",
            b"a\tv\tcrc32",
            b"a\tv=\tcrc32=",
            b"\xff\tevent=update",
            b"a\tevent=upd\xffate\n",
            b"a\tte\xffsk=x\ttask=y\xfe\n",
            b"a\titem=\xe2\x82\n",
            b"a\ttask=one\ttask=two\titem=x\titem=\n",
        ];
        let mut logs = scenario_logs();
        logs.push(mixed_fixture_log());
        logs.push(edge_lines.join(&b"\n"[..]));
        logs.extend(edge_lines.iter().map(|line| line.to_vec()));
        for bytes in &logs {
            for (ordinal, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
                for previous in [0, 10, u64::MAX] {
                    assert_eq!(
                        metadata(line, ordinal as u64, 7, previous),
                        map_metadata(line, ordinal as u64, 7, previous),
                        "{:?}",
                        String::from_utf8_lossy(line)
                    );
                }
            }
        }
    }

    /// Every entry the scan derives from the conformance, mixed and edge
    /// logs, plus hand-made entries at the edges of each field's range and
    /// with every character serde_json escapes.
    fn serializer_entries() -> Vec<IndexEntry> {
        let mut logs = scenario_logs();
        logs.push(mixed_fixture_log());
        logs.push(b"\n\n\t\na\t=\r\n\xff\xfe".to_vec());
        let mut entries: Vec<IndexEntry> = logs.iter().flat_map(|bytes| scan(bytes)).collect();
        let every_ascii: String = (0u8..=0x7f).map(char::from).collect();
        let strings = [
            String::new(),
            every_ascii,
            "\"\\/\u{7f}\u{80}\u{2028}\u{2029}\u{fffd}é日本🦀".to_owned(),
            "plain-task_20261219".to_owned(),
        ];
        for (i, text) in strings.iter().enumerate() {
            for (number, seq) in [
                (0, None),
                (9, Some(0)),
                (10, Some(10)),
                (u64::MAX, Some(u64::MAX)),
            ] {
                entries.push(IndexEntry {
                    v: if number == u64::MAX { u32::MAX } else { 1 },
                    ordinal: number,
                    offset: number / 3,
                    length: number.saturating_add(1),
                    high_water_seq: number / 7,
                    event: text.clone(),
                    task: strings[(i + 1) % strings.len()].clone(),
                    item: strings[(i + 2) % strings.len()].clone(),
                    seq,
                    versioned: number.is_multiple_of(2),
                    invalid_utf8: seq.is_none() || number == 10,
                });
            }
        }
        assert!(entries.iter().any(|entry| entry.invalid_utf8));
        assert!(entries
            .iter()
            .any(|entry| entry.event.contains('\u{1b}') || entry.item.contains('\u{1b}')));
        entries
    }

    #[test]
    fn entry_lines_are_the_bytes_serde_json_writes() {
        for entry in serializer_entries() {
            let mut expected = serde_json::to_vec(&entry).unwrap();
            expected.push(b'\n');
            let mut line = Vec::new();
            write_entry_line(&mut line, &entry).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&line),
                String::from_utf8_lossy(&expected)
            );
            assert_eq!(line, expected);
            let escapes = [&entry.event, &entry.task, &entry.item]
                .iter()
                .any(|text| text.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\'));
            if escapes {
                assert!(entry_line_len(&entry) < line.len(), "{entry:?}");
            } else {
                assert_eq!(entry_line_len(&entry), line.len(), "{entry:?}");
            }
        }
    }

    #[test]
    fn index_bytes_match_per_entry_serde_lines_and_fill_their_reservation() {
        let entries = serializer_entries();
        let mut expected = Vec::new();
        for entry in &entries {
            write_json_line(&mut expected, entry).unwrap();
        }
        assert_eq!(index_bytes(&entries).unwrap(), expected);
        assert!(index_bytes(&[]).unwrap().is_empty());

        // A scale-shaped log with no escaping: one buffer, sized exactly.
        let mut log = Vec::new();
        for i in 0..2_000u64 {
            log.extend_from_slice(
                format!(
                    "{WHEN}\tv=1\tseq={}\tevent=dispatch\ttask=t{i}\titem=\n",
                    i + 1
                )
                .as_bytes(),
            );
        }
        let entries = scan(&log);
        let bytes = index_bytes(&entries).unwrap();
        assert_eq!(bytes.capacity(), bytes.len());
        assert_eq!(decode(&bytes), Some(entries));
    }

    #[test]
    fn decimal_len_counts_display_digits() {
        for value in [
            0,
            1,
            9,
            10,
            99,
            100,
            999_999,
            1_000_000,
            u64::MAX / 10,
            u64::MAX,
        ] {
            assert_eq!(decimal_len(value), value.to_string().len(), "{value}");
            let mut out = Vec::new();
            push_u64(&mut out, value);
            assert_eq!(out, value.to_string().into_bytes());
        }
        for power in 0..20 {
            let value = 10u64.pow(power);
            assert_eq!(decimal_len(value), power as usize + 1);
            assert_eq!(decimal_len(value - 1), (power as usize).max(1));
        }
    }

    /// Which path an `append` call took: the bounded fast path never calls
    /// `Snapshot::read`, and every fallback calls it exactly once.
    #[derive(Debug, PartialEq, Eq)]
    enum AppendPath {
        Bounded,
        Rebuilt,
    }

    fn append_via(log_path: &Path, append_offset: u64) -> AppendPath {
        reset_log_reads();
        append(log_path, append_offset).unwrap();
        match full_log_reads() {
            0 => AppendPath::Bounded,
            1 => AppendPath::Rebuilt,
            reads => panic!("append read the whole log {reads} times"),
        }
    }

    fn read_fingerprint(log_path: &Path) -> Fingerprint {
        serde_json::from_slice(&fs::read(fingerprint_path(log_path)).unwrap()).unwrap()
    }

    /// What `append` left on disk must be what a from-scratch `rebuild`
    /// writes for the same log: the same index bytes, and the same
    /// fingerprint apart from the index file's mtime, which the rebuild's
    /// rewrite moves. `read_index` must also trust the sidecar as `append`
    /// left it, so that fingerprint really describes the log.
    fn assert_matches_rebuild(log_path: &Path, case: &str) {
        let index = fs::read(index_path(log_path)).unwrap();
        let fingerprint = read_fingerprint(log_path);
        assert_eq!(
            read_index(log_path).unwrap(),
            Some(scan(&fs::read(log_path).unwrap())),
            "{case}: append left a sidecar that does not describe the log"
        );
        rebuild(log_path).unwrap();
        assert_eq!(index, fs::read(index_path(log_path)).unwrap(), "{case}");
        let rebuilt = read_fingerprint(log_path);
        assert_eq!(
            (
                fingerprint.dev,
                fingerprint.ino,
                &fingerprint.hash,
                fingerprint.boundary,
                fingerprint.index_len,
                fingerprint.count,
                fingerprint.high_water_seq,
            ),
            (
                rebuilt.dev,
                rebuilt.ino,
                &rebuilt.hash,
                rebuilt.boundary,
                rebuilt.index_len,
                rebuilt.count,
                rebuilt.high_water_seq,
            ),
            "{case}"
        );
    }

    /// `count` legacy lines numbered from `first`, each exactly 64 bytes,
    /// so 64 of them fill one 4 KiB fingerprint sample. Each carries an
    /// out-of-order `seq` so the high-water mark has to thread correctly.
    fn fixed_lines(first: usize, count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for i in first..first + count {
            let mut line = format!(
                "legacy\tevent=update\tseq={}\ttask=t{i}\tpad=",
                (i * 37) % 101
            );
            line.push_str(&"x".repeat(63 - line.len()));
            line.push('\n');
            assert_eq!(line.len(), 64);
            bytes.extend_from_slice(line.as_bytes());
        }
        bytes
    }

    fn append_bytes(log_path: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new().append(true).open(log_path).unwrap();
        file.write_all(bytes).unwrap();
    }

    /// Write `old`, index it, then append `new` behind the index's back,
    /// leaving the sidecar exactly as `append` would find it after a write.
    fn indexed_then_grown(log_path: &Path, old: &[u8], new: &[u8]) {
        fs::write(log_path, old).unwrap();
        rebuild(log_path).unwrap();
        append_bytes(log_path, new);
    }

    #[test]
    fn bounded_append_matches_rebuild_across_the_sample_edges() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        // Old boundaries below, at and above one and two 4 KiB samples, and
        // new tails shorter than, equal to and longer than one sample.
        for prefix in [0, 1, 63, 64, 65, 127, 128, 129, 300] {
            for suffix in [1, 63, 64, 65, 200] {
                let case = format!("{prefix} lines + {suffix}");
                let old = fixed_lines(0, prefix);
                let new = fixed_lines(prefix, suffix);
                indexed_then_grown(log.path(), &old, &new);
                assert_eq!(
                    append_via(log.path(), old.len() as u64),
                    AppendPath::Bounded,
                    "{case}"
                );
                assert!(
                    bounded_read_bytes() <= 2 * 4096 + new.len(),
                    "{case}: read {} bytes",
                    bounded_read_bytes()
                );
                assert_matches_rebuild(log.path(), &case);
            }
        }
    }

    #[test]
    fn bounded_append_from_every_line_end_of_the_mixed_log_writes_the_golden_index() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let bytes = mixed_fixture_log();
        let line_ends = bytes
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .map(|(at, _)| at + 1);
        for boundary in std::iter::once(0).chain(line_ends) {
            indexed_then_grown(log.path(), &bytes[..boundary], &bytes[boundary..]);
            assert_eq!(
                append_via(log.path(), boundary as u64),
                AppendPath::Bounded,
                "boundary {boundary}"
            );
            assert_eq!(
                fs::read(index_path(log.path())).unwrap(),
                MIXED_INDEX_GOLDEN,
                "boundary {boundary}"
            );
            assert_matches_rebuild(log.path(), &format!("boundary {boundary}"));
        }
    }

    #[test]
    fn bounded_append_rebuilds_a_truncated_log() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let old = fixed_lines(0, 200);

        // Shrunk below the old boundary.
        fs::write(log.path(), &old).unwrap();
        rebuild(log.path()).unwrap();
        fs::write(log.path(), &old[..150 * 64]).unwrap();
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "shrunk");

        // Shrunk, then regrown past the old boundary with other lines: the
        // boundary still ends a line, but the bytes before it changed.
        fs::write(log.path(), &old).unwrap();
        rebuild(log.path()).unwrap();
        let mut regrown = old[..150 * 64].to_vec();
        regrown.extend_from_slice(&fixed_lines(1000, 60));
        fs::write(log.path(), &regrown).unwrap();
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "regrown");
    }

    #[test]
    fn bounded_append_rebuilds_a_replaced_log() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let old = fixed_lines(0, 200);
        let new = fixed_lines(200, 3);

        // Same size and inode, different head: only the separate head read
        // can see this, since the tail sample is unchanged.
        fs::write(log.path(), &old).unwrap();
        rebuild(log.path()).unwrap();
        let mut replaced = old.clone();
        replaced[..64].copy_from_slice(&fixed_lines(500, 1));
        fs::write(log.path(), &replaced).unwrap();
        append_bytes(log.path(), &new);
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "same inode, new head");

        // Same bytes, new inode.
        fs::write(log.path(), &old).unwrap();
        rebuild(log.path()).unwrap();
        let replacement = project.0.join("replacement");
        fs::write(&replacement, [old.as_slice(), new.as_slice()].concat()).unwrap();
        fs::rename(&replacement, log.path()).unwrap();
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "renamed over");
    }

    #[test]
    fn bounded_append_handles_torn_tails() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let old = fixed_lines(0, 200);

        // New bytes end mid-line: still an extension, indexed as-is.
        let mut torn = fixed_lines(200, 2);
        torn.extend_from_slice(b"legacy\tevent=update\tseq=500\ttask=torn");
        indexed_then_grown(log.path(), &old, &torn);
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Bounded
        );
        assert_matches_rebuild(log.path(), "torn new tail");

        // The indexed prefix itself ended mid-line, so the old boundary is
        // not a line end and the bytes after it continue that line.
        let mut torn_old = old.clone();
        torn_old.extend_from_slice(b"legacy\tevent=update\ttask=torn");
        indexed_then_grown(log.path(), &torn_old, &fixed_lines(200, 2));
        assert_eq!(
            append_via(log.path(), torn_old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "torn old boundary");

        // Torn back inside the last indexed line.
        indexed_then_grown(log.path(), &old, &[]);
        fs::write(log.path(), &old[..old.len() - 3]).unwrap();
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "torn below boundary");
    }

    #[test]
    fn bounded_append_reads_what_is_there_after_a_change_between_stat_and_read() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let old = fixed_lines(0, 200);
        let new = fixed_lines(200, 3);

        // Grown after the stat: indexed up to what was read, as a full
        // read would have been.
        indexed_then_grown(log.path(), &old, &new);
        let late = fixed_lines(203, 2);
        let written = late.clone();
        set_between_stat_and_read(move |path| append_bytes(path, &written));
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Bounded
        );
        assert_eq!(
            read_fingerprint(log.path()).boundary,
            (old.len() + new.len() + late.len()) as u64
        );
        assert_matches_rebuild(log.path(), "grown after stat");

        // Truncated below the old boundary after the stat.
        indexed_then_grown(log.path(), &old, &new);
        set_between_stat_and_read(|path| {
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(100 * 64)
                .unwrap();
        });
        assert_eq!(
            append_via(log.path(), old.len() as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "truncated after stat");
    }

    #[test]
    fn bounded_append_rebuilds_from_a_corrupt_or_mismatched_cache() {
        let project = TempProject::new();
        let log = project.log();
        let _guard = log.lock().unwrap();
        let old = fixed_lines(0, 200);
        let new = fixed_lines(200, 3);
        type Damage = (&'static str, fn(&Path));
        let damages: [Damage; 4] = [
            ("corrupt fingerprint", |log_path: &Path| {
                fs::write(fingerprint_path(log_path), b"corrupt").unwrap();
            }),
            ("missing index", |log_path: &Path| {
                fs::remove_file(index_path(log_path)).unwrap();
            }),
            ("edited index", |log_path: &Path| {
                let mut file = OpenOptions::new()
                    .append(true)
                    .open(index_path(log_path))
                    .unwrap();
                file.write_all(b"{}\n").unwrap();
            }),
            ("missing fingerprint", |log_path: &Path| {
                fs::remove_file(fingerprint_path(log_path)).unwrap();
            }),
        ];
        for (case, damage) in damages {
            indexed_then_grown(log.path(), &old, &new);
            damage(log.path());
            assert_eq!(
                append_via(log.path(), old.len() as u64),
                AppendPath::Rebuilt,
                "{case}"
            );
            assert_matches_rebuild(log.path(), case);
        }

        // A reported offset other than the indexed boundary, even one on a
        // line end inside the file.
        indexed_then_grown(log.path(), &old, &new);
        assert_eq!(
            append_via(log.path(), (old.len() - 64) as u64),
            AppendPath::Rebuilt
        );
        assert_matches_rebuild(log.path(), "other offset");
    }
}
