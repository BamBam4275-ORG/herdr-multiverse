//! `routing.log`: tab-separated `key=value` records, `v=1` envelope,
//! crc32 trailer, fsync + 0600 + project lock on append. What 0600 and 0400
//! stand for on Windows is in `mv_core::private` and `has_tombstone_mode`.
//!
//! This is the project's durable, append-only history of routing events
//! (dispatches, messages, backlog items, etc.); other `mv-state` modules
//! build their higher-level views on top of what this module decodes.
//! Decoding also accepts legacy pre-`v=1` lines unmodified, so a project's
//! existing history stays readable across the format upgrade — including
//! records written with retired role names, which this module treats as
//! opaque text (see `history_fixtures_keep_old_roles_and_free_text_backlog_roles`
//! in the tests below).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mv_core::atomic::flush_entries;
use mv_core::crc32::crc32_hex;
use mv_core::lock::{self, LockAcquireTimeoutError, LockError, LockGuard};
use mv_core::private;
use mv_core::secure_open::{open_plain, Plain};
use mv_core::time::parse_flexible;

use crate::index::{self, Selector};

/// Subdirectory under the hub project's `.multiverse/` that holds its mail
/// routing log, lock, fingerprint, and the fingerprint's rewrite temp files.
pub const HUB_MAIL_SUBDIR: &str = "mail";

/// Filename of the append-only routing log inside its mail directory.
pub const ROUTING_LOG_FILENAME: &str = "routing.log";

/// Filename of the sibling project lock beside `routing.log`.
pub const ROUTING_LOG_LOCK_FILENAME: &str = "routing.log.lock";

type HubRootMemo = BTreeMap<PathBuf, Option<PathBuf>>;
static HUB_ROOTS: OnceLock<Mutex<HubRootMemo>> = OnceLock::new();

/// An invalid envelope is evidence to report, never a valid activity record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("damaged routing record: {reason}")]
pub struct DamagedRecord {
    /// Human-readable explanation of what failed to parse or validate;
    /// this is also what the `Display`/error message above renders.
    pub reason: String,
    /// The record's sequence number, when one could still be read before
    /// the failure was detected — lets callers report which record in the
    /// log is damaged even though the record itself is being rejected.
    pub seq: Option<u64>,
    /// Whether the record declares a newer envelope version (`v=2` or
    /// above) than this reader decodes. Such a record is not damage:
    /// readers skip it with a warning so a newer writer never bricks an
    /// older reader, and the board counts it apart from damaged lines.
    pub future_version: bool,
}

impl DamagedRecord {
    /// A damaged (not newer-schema) record with `reason` and `seq`.
    pub fn new(reason: impl Into<String>, seq: Option<u64>) -> Self {
        Self {
            reason: reason.into(),
            seq,
            future_version: false,
        }
    }
}

/// The storage codec deliberately leaves role names and event payloads opaque.
/// Activity, task and backlog modules apply their own semantic validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// Raw timestamp field exactly as it appeared in the record. Kept as
    /// text rather than a parsed type since this module only validates it;
    /// callers parse it with their own flexible timestamp handling.
    pub when: String,
    /// Every `key=value` field from the record, including `event`, `seq`,
    /// `v` and `crc32` for versioned records. Deliberately untyped: this
    /// module validates the envelope only, not role names or payloads.
    pub fields: BTreeMap<String, String>,
    /// The record's sequence number, if its `seq` field was present and
    /// parsed as a valid integer.
    pub seq: Option<u64>,
    /// Whether this record was decoded under the `v=1` envelope rules
    /// (and therefore had its sequence and checksum validated), as
    /// opposed to a legacy, pre-versioning line.
    pub versioned: bool,
}

impl LogRecord {
    /// Convenience accessor for the `event` field, defaulting to an empty
    /// string rather than `Option` since every versioned record requires
    /// one and callers mostly branch on its value directly.
    pub fn event(&self) -> &str {
        self.fields.get("event").map(String::as_str).unwrap_or("")
    }
}

pub(crate) const VERSIONED_EVENTS: &[&str] =
    &["message", "update", "backlog", "annotation", "close"];

/// Split at the first `=` only: JSON strings and reasons may contain `=`.
/// Legacy lines may contain bare, unknown fields; ignore those as Python does.
pub(crate) fn split_fields(line: &str) -> (&str, BTreeMap<String, String>) {
    let mut parts = line.split('\t');
    let when = parts.next().unwrap_or("");
    let fields = parts
        .filter_map(|part| part.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    (when, fields)
}

pub(crate) fn looks_versioned(fields: &BTreeMap<String, String>) -> bool {
    fields.contains_key("v")
        || fields.contains_key("seq")
        || fields.contains_key("crc32")
        || fields
            .get("event")
            .is_some_and(|event| VERSIONED_EVENTS.contains(&event.as_str()))
}

/// Drop one line terminator. `\r\n` reads as its `\n` equivalent, so a log
/// that passed through a CRLF-translating tool decodes unchanged.
fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line)
}

/// Decode a legacy record or validate the shared v=1 envelope.
/// CRC is checked over the original UTF-8 bytes, before any normalization;
/// the only normalization is reading a `\r\n` terminator as `\n`.
///
/// A versioned record whose `v` is an integer above 1 comes from a newer
/// writer: it is rejected with [`DamagedRecord::future_version`] set, so a
/// reader can skip it with a warning instead of counting it as damage.
pub fn parse(line: &str) -> Result<LogRecord, DamagedRecord> {
    let line = strip_line_ending(line);
    let (when, fields) = split_fields(line);
    let seq = fields.get("seq").and_then(|value| value.parse().ok());
    let versioned = looks_versioned(&fields);
    let damaged = |reason: &str| DamagedRecord::new(reason, seq);
    if versioned {
        match fields.get("v").map(String::as_str) {
            Some("1") => {}
            Some(version) if is_future_version(version) => {
                return Err(DamagedRecord {
                    reason: format!("newer schema version v={version}"),
                    seq,
                    future_version: true,
                });
            }
            _ => return Err(damaged("missing or unsupported version")),
        }
        if seq.is_none() {
            return Err(damaged("missing or invalid nonnegative sequence"));
        }
        if !valid_timestamp(when) {
            return Err(damaged("invalid timestamp"));
        }
        if fields.get("event").is_none_or(String::is_empty) {
            return Err(damaged("missing event"));
        }
        // A duplicate key would otherwise silently shadow one of its
        // values once collected into `fields`'s map; reject that instead
        // of picking a winner.
        let mut keys = std::collections::HashSet::new();
        for part in line.split('\t').skip(1) {
            let Some((key, _)) = part.split_once('=') else {
                return Err(damaged("bare field in versioned envelope"));
            };
            if key.is_empty() || !keys.insert(key) {
                return Err(damaged("empty or duplicate field"));
            }
        }
        if !line.contains("\tcrc32=") {
            return Err(damaged("missing checksum trailer"));
        }
        if !checksum_trailer_matches(line) {
            return Err(damaged("checksum mismatch or invalid trailer"));
        }
    }
    Ok(LogRecord {
        when: when.to_owned(),
        fields,
        seq,
        versioned,
    })
}

/// `v=2` and above: a decimal integer greater than the one version this
/// reader decodes. Anything else in `v` is damage, not a newer schema.
fn is_future_version(version: &str) -> bool {
    !version.is_empty()
        && version.bytes().all(|byte| byte.is_ascii_digit())
        && version.parse::<u64>().map_or(true, |version| version > 1)
}

/// Whether `line` (without its terminator) ends in a well-formed
/// `\tcrc32=<8 hex>` trailer matching the crc32 of everything before it.
fn checksum_trailer_matches(line: &str) -> bool {
    line.rsplit_once("\tcrc32=")
        .is_some_and(|(prefix, checksum)| {
            checksum.len() == 8
                && checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
                && checksum.eq_ignore_ascii_case(&crc32_hex(prefix.as_bytes()))
        })
}

/// Only a validated v=1 envelope proves a routing tail is whole. Legacy
/// TSV and unknown schemas cannot prove that later fields were not torn off.
fn routing_tail_is_complete(line: &str) -> bool {
    parse(line).is_ok_and(|record| record.versioned)
}

/// Encode fields in caller-supplied order. Payload JSON encoding and redaction
/// belong to the owning module; tabs/newlines here must already be escaped.
pub fn encode_versioned(
    when: &str,
    seq: u64,
    event: &str,
    fields: &[(&str, &str)],
) -> Result<String, DamagedRecord> {
    if !valid_timestamp(when) || event.is_empty() || event.contains(['=', '\t', '\r', '\n']) {
        return Err(DamagedRecord::new(
            "invalid timestamp or unsafe event",
            Some(seq),
        ));
    }
    let mut line = format!("{when}\tv=1\tseq={seq}\tevent={event}");
    for (key, value) in fields {
        if key.is_empty()
            || key.contains(['=', '\t', '\r', '\n'])
            || value.contains(['\t', '\r', '\n'])
        {
            return Err(DamagedRecord::new(
                "unsafe field in routing record",
                Some(seq),
            ));
        }
        line.push('\t');
        line.push_str(key);
        line.push('=');
        line.push_str(value);
    }
    let checksum = crc32_hex(line.as_bytes());
    line.push_str("\tcrc32=");
    line.push_str(&checksum);
    parse(&line)?;
    Ok(line)
}

#[derive(Debug, thiserror::Error)]
/// Failure modes for acquiring the project lock and reading/writing
/// `routing.log`. Distinct from [`DamagedRecord`], which is a decode
/// failure on content already successfully read from disk.
pub enum LogError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Damaged(#[from] DamagedRecord),
    #[error(transparent)]
    LockTimeout(#[from] LockAcquireTimeoutError),
    #[error("routing sequence exhausted")]
    SequenceExhausted,
}

/// Retry `f` when it fails with [`LogError::LockTimeout`].
///
/// One initial call plus at most two extra attempts. Any other error is
/// returned immediately.
pub fn with_lock_retry<T, F>(mut f: F) -> Result<T, LogError>
where
    F: FnMut() -> Result<T, LogError>,
{
    let mut result = f();
    for _ in 0..2 {
        if !matches!(result, Err(LogError::LockTimeout(_))) {
            return result;
        }
        #[cfg(test)]
        run_lock_retry_hook();
        result = f();
    }
    result
}

fn normalize_path_best_effort(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if !parent.as_os_str().is_empty() {
            return normalize_path_best_effort(parent).join(name);
        }
    }
    path.to_path_buf()
}

/// Resolve the configured `HUB_PROJECT_NAME` root via `mv-config`, including
/// its pathless default, without hard-coding the state path. An unconfigured
/// hub (including a missing config file) is `Ok(None)`, not a resolution
/// failure. Successful results are memoized per resolved config path for this
/// process; lookup errors are not cached. A poisoned memo recovers via
/// `into_inner`. Restart long-running callers after configuration changes.
/// Callers own diagnostics.
pub fn resolve_configured_hub_root(
    config_override: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let path = mv_config::load::resolve_config_path_from_env(config_override)
        .map_err(|error| error.to_string())?;
    let mut roots = HUB_ROOTS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = roots.get(&path) {
        return Ok(cached.clone());
    }
    let value = load_configured_hub_root(&path)?;
    roots.insert(path, value.clone());
    Ok(value)
}

fn load_configured_hub_root(path: &Path) -> Result<Option<PathBuf>, String> {
    if !path.try_exists().map_err(|error| error.to_string())? {
        return Ok(None);
    }
    let config = mv_config::load::load_config(path).map_err(|error| error.to_string())?;
    let Some(project) = config.projects.get(crate::activity::HUB_PROJECT_NAME) else {
        return Ok(None);
    };
    let root = project
        .path
        .value()
        .ok_or_else(|| "hub project has no usable configured root".to_string())?;
    Ok(Some(PathBuf::from(root)))
}

/// Hub `mail/routing.log` coexists with a non-empty leftover at the legacy
/// `routing.log` path. Display text is stable for existing callers; match
/// with [`is_forked_hub_log_error`] rather than that text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "forked hub routing logs: legacy {} is not a migration tombstone while {}/routing.log exists; stop old binaries and reconcile both logs before continuing",
    legacy_log.display(),
    mail.display()
)]
pub struct ForkedHubRoutingLogs {
    /// Path of the leftover `<hub>/.multiverse/routing.log`.
    pub legacy_log: PathBuf,
    /// Path of the migrated `<hub>/.multiverse/mail` directory.
    pub mail: PathBuf,
}

/// Whether `error` carries a [`ForkedHubRoutingLogs`] inner error.
pub fn is_forked_hub_log_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<ForkedHubRoutingLogs>().is_some())
}

fn forked_hub_routing_logs_error(legacy_log: &Path, mail: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        ForkedHubRoutingLogs {
            legacy_log: legacy_log.to_path_buf(),
            mail: mail.to_path_buf(),
        },
    )
}

/// Whether `path` is the hub migration tombstone: an empty regular file at
/// mode `0400` left at `<hub>/.multiverse/routing.log` after migrating into
/// `.multiverse/mail/`.
fn is_tombstone(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_file() && meta.len() == 0 && has_tombstone_mode(&meta),
        Err(_) => false,
    }
}

/// Mode `0400`. Windows has no mode bits: there it is the read-only attribute,
/// which also makes an old binary's open for writing fail.
fn has_tombstone_mode(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o777) == 0o400
    }
    #[cfg(windows)]
    {
        meta.permissions().readonly()
    }
}

/// Empty regular file at `path`, regardless of mode. A widened tombstone
/// (`chmod -R u+w` turning `0400` into `0600`) still looks like this.
fn is_empty_regular_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_file() && meta.len() == 0,
        Err(_) => false,
    }
}

fn tombstone_without_mail_dir_error(legacy_log: &Path, mail_dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "hub routing log tombstone found at {} ({}, empty), but migrated mail directory {} is missing; restore the mail directory or inspect the hub before continuing",
            legacy_log.display(),
            if cfg!(windows) { "read-only" } else { "mode 0400" },
            mail_dir.display()
        ),
    )
}

fn reject_forked_hub_log(legacy_log: &Path, mail: &Path) -> io::Result<()> {
    if legacy_log.exists() && !is_empty_regular_file(legacy_log) {
        return Err(forked_hub_routing_logs_error(legacy_log, mail));
    }
    Ok(())
}

/// Whether `project_root` identifies the configured hub project
/// (`HUB_PROJECT_NAME` via `mv-config`), or already carries hub mail layout
/// markers on disk (the `.multiverse/mail/` directory or the legacy migration
/// tombstone at `.multiverse/routing.log`).
pub fn is_hub_root_with_config(project_root: &Path, config_override: Option<&Path>) -> bool {
    let state_dir = project_root.join(".multiverse");
    if state_dir.join(HUB_MAIL_SUBDIR).is_dir()
        || is_tombstone(&state_dir.join(ROUTING_LOG_FILENAME))
    {
        return true;
    }
    resolve_configured_hub_root(config_override)
        .ok()
        .flatten()
        .is_some_and(|hub_root| {
            normalize_path_best_effort(project_root) == normalize_path_best_effort(&hub_root)
        })
}

/// Like [`is_hub_root_with_config`], resolving the config path from the
/// process environment.
pub fn is_hub_root(project_root: &Path) -> bool {
    is_hub_root_with_config(project_root, None)
}

/// The single resolver for the directory holding `routing.log` (and its lock
/// and fingerprint) for `project_root`.
///
/// - Ordinary projects (`is_hub == false`): `<project_root>/.multiverse`.
/// - Hub project (`is_hub == true`):
///   1. If `<hub>/.multiverse/mail/routing.log` exists, returns `mail/`,
///      rejecting any non-empty leftover legacy log as a fork. An empty
///      leftover is treated as the tombstone (writers restore mode `0400`
///      under the legacy lock).
///   2. Otherwise, if `<hub>/.multiverse/routing.log` exists:
///      - If it is the migration tombstone (empty file at mode `0400`):
///        returns `mail/` when that directory exists, or a clear error when
///        `mail/` is missing rather than treating the log as empty.
///      - Otherwise (pre-migration legacy log): returns `<hub>/.multiverse`
///        so reads and writes remain compatible before migration.
///   3. Otherwise (fresh hub with no legacy log): returns `mail/`.
pub fn mail_dir(project_root: &Path, is_hub: bool) -> io::Result<PathBuf> {
    let state_dir = project_root.join(".multiverse");
    if !is_hub {
        return Ok(state_dir);
    }
    let mail = state_dir.join(HUB_MAIL_SUBDIR);
    let legacy_log = state_dir.join(ROUTING_LOG_FILENAME);
    if mail.join(ROUTING_LOG_FILENAME).exists() {
        reject_forked_hub_log(&legacy_log, &mail)?;
        return Ok(mail);
    }
    if legacy_log.exists() {
        if is_tombstone(&legacy_log) {
            if mail.is_dir() {
                return Ok(mail);
            }
            return Err(tombstone_without_mail_dir_error(&legacy_log, &mail));
        }
        return Ok(state_dir);
    }
    Ok(mail)
}

/// Resolve the mail directory for `project_root`, identifying the hub via
/// [`is_hub_root`].
pub fn mail_dir_for_root(project_root: &Path) -> io::Result<PathBuf> {
    mail_dir(project_root, is_hub_root(project_root))
}

/// Resolve `routing.log`'s path for `project_root` via [`mail_dir`].
pub fn routing_log_path(project_root: &Path, is_hub: bool) -> io::Result<PathBuf> {
    Ok(mail_dir(project_root, is_hub)?.join(ROUTING_LOG_FILENAME))
}

/// Resolve `routing.log`'s path for `project_root`, identifying the hub via
/// [`is_hub_root`].
pub fn routing_log_path_for_root(project_root: &Path) -> io::Result<PathBuf> {
    Ok(mail_dir_for_root(project_root)?.join(ROUTING_LOG_FILENAME))
}

/// Resolve `routing.log.lock`'s path for `project_root` via [`mail_dir`].
pub fn routing_log_lock_path(project_root: &Path, is_hub: bool) -> io::Result<PathBuf> {
    Ok(mail_dir(project_root, is_hub)?.join(ROUTING_LOG_LOCK_FILENAME))
}

/// Whether the system refused a write to this process, as it does for a
/// sandboxed worker or on a read-only volume.
#[cfg(unix)]
fn is_sandbox_or_readonly_error(error: &io::Error) -> bool {
    use rustix::io::Errno;
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    if let Some(code) = error.raw_os_error() {
        return code == Errno::ACCESS.raw_os_error()
            || code == Errno::PERM.raw_os_error()
            || code == Errno::ROFS.raw_os_error();
    }
    false
}

/// Whether the system refused a write to this process. Only Windows's own
/// codes count: our refusal of a link or of somebody else's file is
/// `PermissionDenied` too, and must not pass for a sandbox.
#[cfg(windows)]
fn is_sandbox_or_readonly_error(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_WRITE_PROTECT: i32 = 19;
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_WRITE_PROTECT)
    )
}

#[cfg(unix)]
fn open_migration_lock_file(path: &Path) -> io::Result<File> {
    use rustix::fs::{fchmod, Mode, OFlags};
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let _ = fchmod(&file, Mode::from_raw_mode(0o600));
    Ok(file)
}

#[cfg(windows)]
fn open_migration_lock_file(path: &Path) -> io::Result<File> {
    lock::open_lock_file(path)
}

fn restore_tombstone_mode(legacy_log: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(legacy_log)?;
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        file
    };
    #[cfg(windows)]
    let file = {
        let file = private_file(legacy_log, false)?;
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions)?;
        file
    };
    file.sync_all()?;
    if let Some(parent) = legacy_log.parent() {
        flush_entries(parent)?;
    }
    Ok(())
}

/// Create the tombstone, or fail with `AlreadyExists`.
#[cfg(unix)]
fn create_tombstone(legacy_log: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(legacy_log)?;
    file.set_permissions(fs::Permissions::from_mode(0o400))?;
    file.sync_all()?;
    if let Some(parent) = legacy_log.parent() {
        flush_entries(parent)?;
    }
    Ok(())
}

/// Create the tombstone, or fail with `AlreadyExists`. A crash between the two
/// steps leaves an empty file, which the next migration turns into one.
#[cfg(windows)]
fn create_tombstone(legacy_log: &Path) -> io::Result<()> {
    mv_core::atomic::write_atomic_new(legacy_log, |_| Ok(()))?;
    restore_tombstone_mode(legacy_log)
}

fn write_tombstone(legacy_log: &Path) -> io::Result<()> {
    match create_tombstone(legacy_log) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if is_tombstone(legacy_log) {
                Ok(())
            } else if is_empty_regular_file(legacy_log) {
                restore_tombstone_mode(legacy_log)
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

fn finish_post_rename_migration(
    legacy_lock: &Path,
    legacy_log: &Path,
    mail: &Path,
    mail_lock: &Path,
) -> io::Result<()> {
    let _legacy_guard = match lock::acquire_with(
        legacy_lock,
        "hub-mail-migration",
        lock::LOCK_ACQUIRE_TIMEOUT,
        || open_migration_lock_file(legacy_lock),
    ) {
        Ok(guard) => guard,
        Err(LockError::Io(error)) if is_sandbox_or_readonly_error(&error) => return Ok(()),
        Err(LockError::Io(error)) => return Err(error),
        Err(LockError::Timeout(error)) => {
            return Err(io::Error::new(io::ErrorKind::TimedOut, error));
        }
    };
    if !mail_lock.exists() {
        open_migration_lock_file(mail_lock)?;
        flush_entries(mail)?;
    }
    reject_forked_hub_log(legacy_log, mail)?;
    write_tombstone(legacy_log)?;
    Ok(())
}

/// Idempotently and crash-safely migrate a hub project's legacy
/// `.multiverse/routing.log` and sidecars into `.multiverse/mail/` under the
/// legacy `routing.log.lock`, returning the active mail directory to use.
///
/// - If `<hub>/.multiverse/mail/routing.log` already exists, returns `mail/`
///   (and finishes a missing tombstone if a prior run crashed
///   right after the atomic rename). An empty leftover legacy log is
///   restored to the `0400` tombstone under the legacy lock; a non-empty
///   leftover is a fork error.
/// - If a legacy tombstone exists without a `mail/` directory, returns a
///   clear error rather than treating the log as empty.
/// - If neither `mail/routing.log` nor legacy `routing.log` exists (a fresh
///   hub), returns `mail/` without mutating disk.
/// - If legacy `routing.log` exists and this process cannot open and lock
///   the legacy `routing.log.lock` (for example, a sandboxed worker lane),
///   skips migration silently and returns `<hub>/.multiverse`.
/// - Otherwise, under the legacy lock: creates `mail/` at mode `0700`,
///   creates and locks `mail/routing.log.lock` at mode `0600`, renames
///   `routing.log.index` and `routing.log.index.fp` into `mail/`, atomically
///   renames `routing.log` into `mail/`, fsyncs both directories, leaves an
///   empty `0400` tombstone at legacy `routing.log` so stale old binaries
///   fail loudly instead of splitting the log, and leaves the legacy lock in
///   place.
pub fn migrate_hub_mail(hub_root: &Path) -> io::Result<PathBuf> {
    let state_dir = hub_root.join(".multiverse");
    let mail = state_dir.join(HUB_MAIL_SUBDIR);
    let legacy_log = state_dir.join(ROUTING_LOG_FILENAME);
    let legacy_lock = state_dir.join(ROUTING_LOG_LOCK_FILENAME);
    let mail_log = mail.join(ROUTING_LOG_FILENAME);
    let mail_lock = mail.join(ROUTING_LOG_LOCK_FILENAME);

    if mail_log.exists() {
        reject_forked_hub_log(&legacy_log, &mail)?;
        if !is_tombstone(&legacy_log) {
            finish_post_rename_migration(&legacy_lock, &legacy_log, &mail, &mail_lock)?;
        }
        return Ok(mail);
    }
    if legacy_log.exists() && is_tombstone(&legacy_log) {
        if mail.is_dir() {
            return Ok(mail);
        }
        return Err(tombstone_without_mail_dir_error(&legacy_log, &mail));
    }
    if !legacy_log.exists() {
        return Ok(mail);
    }

    let _legacy_guard = match lock::acquire_with(
        &legacy_lock,
        "hub-mail-migration",
        lock::LOCK_ACQUIRE_TIMEOUT,
        || open_migration_lock_file(&legacy_lock),
    ) {
        Ok(guard) => guard,
        Err(LockError::Io(error)) if is_sandbox_or_readonly_error(&error) => {
            return Ok(state_dir);
        }
        Err(LockError::Io(error)) => return Err(error),
        Err(LockError::Timeout(error)) => {
            return Err(io::Error::new(io::ErrorKind::TimedOut, error));
        }
    };

    if mail_log.exists() {
        reject_forked_hub_log(&legacy_log, &mail)?;
        if !mail_lock.exists() {
            open_migration_lock_file(&mail_lock)?;
            flush_entries(&mail)?;
        }
        if !is_tombstone(&legacy_log) {
            write_tombstone(&legacy_log)?;
        }
        return Ok(mail);
    }
    if !legacy_log.exists() {
        return Ok(mail);
    }
    if is_tombstone(&legacy_log) {
        if mail.is_dir() {
            return Ok(mail);
        }
        return Err(tombstone_without_mail_dir_error(&legacy_log, &mail));
    }

    match ensure_single_dir(&mail) {
        Ok(()) => {}
        Err(error) if is_sandbox_or_readonly_error(&error) => return Ok(state_dir),
        Err(error) => return Err(error),
    }
    if let Err(error) = private::restrict_dir(&mail) {
        if is_sandbox_or_readonly_error(&error) {
            return Ok(state_dir);
        }
        return Err(error);
    }

    let _mail_guard = lock::acquire_with(
        &mail_lock,
        "hub-mail-migration-target",
        lock::LOCK_ACQUIRE_TIMEOUT,
        || {
            let file = open_migration_lock_file(&mail_lock)?;
            flush_entries(&mail)?;
            Ok(file)
        },
    )
    .map_err(|error| match error {
        LockError::Io(error) => error,
        LockError::Timeout(error) => io::Error::new(io::ErrorKind::TimedOut, error),
    })?;

    for src in [
        index::index_path(&legacy_log),
        index::fingerprint_path(&legacy_log),
    ] {
        if let Some(name) = src.file_name() {
            let dst = mail.join(name);
            match fs::rename(&src, &dst) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    fs::rename(&legacy_log, &mail_log)?;
    flush_entries(&mail)?;
    flush_entries(&state_dir)?;

    write_tombstone(&legacy_log)?;
    Ok(mail)
}

/// Prepare `<hub_root>/.multiverse/mail/` on a non-sandboxed host caller
/// before launching a worker whose sandbox grants write access only to
/// `mail/`: migrates any legacy hub `routing.log` first, and ensures `mail/`
/// exists at mode `0700` on a fresh hub so the worker never needs write
/// access on `<hub_root>/.multiverse`.
pub fn prepare_hub_mail_dir(hub_root: &Path) -> io::Result<PathBuf> {
    let dir = migrate_hub_mail(hub_root)?;
    let mail = hub_root.join(".multiverse").join(HUB_MAIL_SUBDIR);
    if dir == mail {
        ensure_state_dir(&mail)?;
        private::restrict_dir(&mail)?;
    }
    Ok(dir)
}

/// The authoritative log lives in the project, never in fleet runtime state.
#[derive(Debug, Clone)]
pub struct ProjectLog {
    root: PathBuf,
    is_hub: bool,
    path: PathBuf,
}

impl ProjectLog {
    /// Point at `project_root`'s `routing.log` without touching the
    /// filesystem; the directory and lock are only created on first use.
    pub fn new(project_root: impl AsRef<Path>) -> Self {
        let root = project_root.as_ref();
        Self::new_for_project(root, is_hub_root(root))
    }

    /// Like [`Self::new`], with hub status supplied explicitly by callers
    /// that already know whether the project is `HUB_PROJECT_NAME`.
    pub fn new_for_project(project_root: impl AsRef<Path>, is_hub: bool) -> Self {
        let root = project_root.as_ref().to_path_buf();
        let dir = mail_dir(&root, is_hub).unwrap_or_else(|_| {
            if is_hub {
                root.join(".multiverse").join(HUB_MAIL_SUBDIR)
            } else {
                root.join(".multiverse")
            }
        });
        Self {
            root,
            is_hub,
            path: dir.join(ROUTING_LOG_FILENAME),
        }
    }

    /// The log file's path as constructed, before the canonicalization
    /// [`Self::lock_timeout`] applies when actually opening it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acquire the project lock using the default timeout.
    pub fn lock(&self) -> Result<ProjectLock, LogError> {
        self.lock_timeout(lock_acquire_timeout())
    }

    /// Acquire the project lock, waiting up to `timeout`. Exposed
    /// separately from [`lock`] so tests (and callers that only want a
    /// quick "is this already locked" check) can pass a short timeout.
    pub fn lock_timeout(&self, timeout: Duration) -> Result<ProjectLock, LogError> {
        let parent = if self.is_hub {
            migrate_hub_mail(&self.root)?
        } else {
            mail_dir(&self.root, false)?
        };
        ensure_state_dir(&parent)?;
        let path = fs::canonicalize(&parent)?.join(ROUTING_LOG_FILENAME);
        let lock_path = path.with_extension("log.lock");
        // Reuse an already-held guard for this thread so a nested call
        // (e.g. an outer append holding the lock while an inner lookup
        // also locks the same path) does not deadlock against itself.
        let existing = HELD_LOCKS.with(|held| held.borrow().get(&lock_path).cloned());
        let file = if let Some(file) = existing {
            file
        } else {
            // Keep the established 0600 lock-file mode; mv-core owns locking.
            private_file(&lock_path, false)?;
            let guard =
                lock::acquire(&lock_path, "project", timeout).map_err(|error| match error {
                    LockError::Timeout(timeout_err) => LogError::LockTimeout(timeout_err),
                    LockError::Io(error) => LogError::Io(error),
                })?;
            Rc::new(guard)
        };
        HELD_LOCKS.with(|held| {
            held.borrow_mut().insert(lock_path.clone(), file.clone());
        });
        Ok(ProjectLock {
            path,
            lock_path,
            file,
        })
    }

    /// Lock, then append one already-encoded line. Prefer
    /// [`Self::append_versioned`] for new writes; this exists for legacy
    /// callers and tests that already have a formatted line in hand.
    pub fn append(&self, line: &str) -> Result<u64, LogError> {
        self.lock()?.append(line)
    }

    /// Lock, encode, and append one `v=1` record in a single call — the
    /// common path for new writers. Callers that need to read and then
    /// append under the same lock should hold a [`ProjectLock`] instead.
    pub fn append_versioned(
        &self,
        when: &str,
        event: &str,
        fields: &[(&str, &str)],
    ) -> Result<LogRecord, LogError> {
        self.lock()?.append_versioned(when, event, fields)
    }
}

/// A routing log that exists but cannot be read as history: a directory,
/// a symlink, another non-regular file, or a read that failed (mode 000,
/// I/O error). A command that reports history must fail on this rather
/// than show the empty view a missing log would give.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("routing history unreadable: {}: {reason}; inspect {}; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history)", path.display(), path.display())]
pub struct HistoryUnreadable {
    /// The `routing.log` path (or, when the path itself could not be
    /// resolved, the project's `.multiverse/` directory).
    pub path: PathBuf,
    /// Why it could not be read.
    pub reason: String,
}

/// Open `path` once as routing history: `Ok(None)` for a missing log,
/// else the vetted descriptor every later read goes through. The open
/// refuses a symlink at `path` without following it (`O_NOFOLLOW`), and
/// `O_NONBLOCK` keeps a FIFO from stalling it; `fstat` on the opened
/// descriptor then refuses a directory or any other non-regular file. A
/// failed open (mode 000, ...) is refused too. Checking the descriptor
/// rather than the path leaves no window for a swap between the check and
/// the read.
fn open_history(path: &Path) -> Result<Option<File>, HistoryUnreadable> {
    let unreadable = |reason: String| HistoryUnreadable {
        path: path.to_path_buf(),
        reason,
    };
    match open_plain(path) {
        Ok(Plain::File(file)) => Ok(Some(file)),
        Ok(Plain::Link) => Err(unreadable("is a symlink; refusing to follow it".into())),
        Ok(Plain::Directory) => Err(unreadable("is a directory".into())),
        Ok(Plain::Other) => Err(unreadable("is not a regular file".into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(error.to_string())),
    }
}

/// Whether `path` can be read as routing history, without reading it:
/// `Ok(true)` for a regular file that opens, `Ok(false)` for a missing log
/// (a project with no history yet). A symlink at `path` is refused without
/// being followed, as is a directory or any other non-regular file, and a
/// failed open (mode 000, ...) is refused too.
pub fn probe_history(path: &Path) -> Result<bool, HistoryUnreadable> {
    Ok(open_history(path)?.is_some())
}

/// [`probe_history`] for `project_root`'s own routing log.
pub fn probe_history_for_root(project_root: &Path) -> Result<bool, HistoryUnreadable> {
    probe_history(&history_path_for_root(project_root)?)
}

fn history_path_for_root(project_root: &Path) -> Result<PathBuf, HistoryUnreadable> {
    routing_log_path_for_root(project_root).map_err(|error| HistoryUnreadable {
        path: project_root.join(".multiverse"),
        reason: error.to_string(),
    })
}

/// Read `path` as routing history for a command that must tell an
/// unreadable log apart from an empty one: [`probe_history`]'s refusals,
/// else the bytes. A missing log is an empty snapshot.
pub fn read_history(path: &Path) -> Result<index::LogSnapshot, HistoryUnreadable> {
    let Some(mut file) = open_history(path)? else {
        return Ok(index::LogSnapshot {
            key: None,
            bytes: Vec::new(),
        });
    };
    #[cfg(test)]
    if let Some(hook) = AFTER_HISTORY_OPEN.with(|slot| slot.borrow_mut().take()) {
        hook(path);
    }
    index::LogSnapshot::read_open(&mut file, path).map_err(|error| HistoryUnreadable {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })
}

#[cfg(test)]
type HistoryOpenHook = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs once in [`read_history`] after the descriptor is vetted and
    /// before it is read, so a test can swap the path in that window.
    static AFTER_HISTORY_OPEN: RefCell<Option<HistoryOpenHook>> = const { RefCell::new(None) };
}

/// [`read_history`] for `project_root`'s own routing log, resolving the
/// hub's `mail/` layout the same way every reader does.
pub fn read_history_for_root(
    project_root: &Path,
) -> Result<(PathBuf, index::LogSnapshot), HistoryUnreadable> {
    let path = history_path_for_root(project_root)?;
    let snapshot = read_history(&path)?;
    Ok((path, snapshot))
}

/// One stderr-ready warning per line that routing folds skip, naming the
/// log and the 1-based line: damaged lines (bad checksum, invalid UTF-8,
/// a torn tail, ...) and newer-schema records, worded apart so an
/// operator can tell lost history from history this build cannot read.
/// Empty for a healthy log.
pub fn history_warnings(path: &Path, records: &[index::IndexedRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|record| {
            let damaged = record.parse().err()?;
            let what = if damaged.future_version {
                "skipped a record from a newer schema"
            } else {
                "skipped a damaged record"
            };
            Some(format!(
                "warning: routing log {} line {}: {what} ({})",
                path.display(),
                record.entry.ordinal + 1,
                damaged.reason
            ))
        })
        .collect()
}

/// Check `project_root`'s routing history before a command reports or
/// reconciles from it: the warnings [`history_warnings`] gives for every
/// skipped line, or [`HistoryUnreadable`] when the log cannot be read.
pub fn check_history(project_root: &Path) -> Result<Vec<String>, HistoryUnreadable> {
    let (path, snapshot) = read_history_for_root(project_root)?;
    Ok(history_warnings(&path, &snapshot.records(Selector::All)))
}

/// Read the newest `event=dispatch` record for `task_id` from
/// `project_root`'s `routing.log` through [`read_history_for_root`],
/// without creating an index or writing anything to disk. `Ok(None)` when
/// the log is absent or has no dispatch record for `task_id` (a damaged
/// line is skipped like every fold skips it); [`HistoryUnreadable`] when
/// the log exists but cannot be read, never "not found".
pub fn latest_dispatch_record(
    project_root: &Path,
    task_id: &str,
) -> Result<Option<LogRecord>, HistoryUnreadable> {
    let (_, snapshot) = read_history_for_root(project_root)?;
    Ok(snapshot
        .records(Selector::Tasks)
        .iter()
        .filter_map(|record| record.parse().ok())
        .rfind(|record| {
            record.event() == "dispatch"
                && record.fields.get("task").is_some_and(|id| id == task_id)
        }))
}

// Lifetime adapter: retain the shared guard until the last project guard drops,
// including when callers drop the outer guard before a nested one.
thread_local! {
    static HELD_LOCKS: RefCell<HashMap<PathBuf, Rc<LockGuard>>> = RefCell::new(HashMap::new());
}

#[cfg(test)]
thread_local! {
    static APPEND_LINES_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_LOCK_TIMEOUT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    static APPEND_FAIL_AT_LINE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static APPEND_FAIL_AT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static APPEND_FAIL_SIDECAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SIDECAR_FAIL_AT: std::cell::Cell<Option<SidecarStep>> = const { std::cell::Cell::new(None) };
    static TORN_WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn lock_acquire_timeout() -> Duration {
    #[cfg(test)]
    if let Some(timeout) = TEST_LOCK_TIMEOUT.with(std::cell::Cell::get) {
        return timeout;
    }
    lock::LOCK_ACQUIRE_TIMEOUT
}

#[cfg(test)]
pub(crate) fn with_test_lock_timeout<T>(timeout: Duration, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_LOCK_TIMEOUT.with(|slot| slot.set(self.0));
        }
    }
    let previous = TEST_LOCK_TIMEOUT.with(|slot| slot.replace(Some(timeout)));
    let _restore = Restore(previous);
    f()
}

#[cfg(test)]
thread_local! {
    static LOCK_RETRY_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_lock_retry_hook() {
    let hook = LOCK_RETRY_HOOK.with(std::cell::RefCell::take);
    if let Some(mut hook) = hook {
        hook();
        LOCK_RETRY_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    }
}

/// Run `f` with `hook` called on this thread each time [`with_lock_retry`]
/// is about to retry after a `LockTimeout`, so a test can release a held
/// lock exactly when the first attempt has timed out instead of guessing
/// with a sleep.
#[cfg(test)]
pub(crate) fn with_lock_retry_hook<T>(hook: impl FnMut() + 'static, f: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            LOCK_RETRY_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    LOCK_RETRY_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    let _restore = Restore;
    f()
}

#[cfg(test)]
pub(crate) fn reset_append_lines_calls() {
    APPEND_LINES_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn append_lines_calls() -> usize {
    APPEND_LINES_CALLS.with(std::cell::Cell::get)
}

/// Run `f` with the append writer failing after a short write of `line_index`
/// (0-based) so tests can inject ENOSPC without filling a real disk.
#[cfg(test)]
pub(crate) fn with_append_write_failure<T>(line_index: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            APPEND_FAIL_AT_LINE.with(|slot| slot.set(self.0));
        }
    }
    let previous = APPEND_FAIL_AT_LINE.with(|slot| slot.replace(Some(line_index)));
    let _restore = Restore(previous);
    f()
}

/// Run `f` with the sync after a batch write failing, so tests can inject
/// a post-write durability failure without filling a real disk.
#[cfg(test)]
pub(crate) fn with_append_sync_failure<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            APPEND_FAIL_AT_SYNC.with(|slot| slot.set(self.0));
        }
    }
    let previous = APPEND_FAIL_AT_SYNC.with(|slot| slot.replace(true));
    let _restore = Restore(previous);
    f()
}

/// Run `f` with torn-sidecar creation failing, so tests can cover the
/// "preserve the evidence" refusal without depending on directory mode.
#[cfg(test)]
pub(crate) fn with_torn_sidecar_write_failure<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            APPEND_FAIL_SIDECAR.with(|slot| slot.set(self.0));
        }
    }
    let previous = APPEND_FAIL_SIDECAR.with(|slot| slot.replace(true));
    let _restore = Restore(previous);
    f()
}

#[cfg(test)]
pub(crate) fn take_torn_warnings() -> Vec<String> {
    TORN_WARNINGS.with(|warnings| std::mem::take(&mut *warnings.borrow_mut()))
}

#[cfg(test)]
pub(crate) fn any_lock_held_on_thread() -> bool {
    HELD_LOCKS.with(|held| !held.borrow().is_empty())
}

/// A held project lock, returned by [`ProjectLog::lock`]/`lock_timeout`.
/// Bundles the resolved log path with read/check/append so a caller can
/// perform several operations without racing another process — or
/// another lock already held on this same thread (see `HELD_LOCKS`).
pub struct ProjectLock {
    path: PathBuf,
    lock_path: PathBuf,
    file: Rc<LockGuard>,
}

impl std::fmt::Debug for ProjectLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectLock")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        HELD_LOCKS.with(|held| {
            // Map + this guard are the final two owners.
            if Rc::strong_count(&self.file) == 2 {
                held.borrow_mut().remove(&self.lock_path);
            }
        });
    }
}

/// The highest `seq` a damaged line can hold against reuse. A damaged line
/// normally still reserves its number, but one past this is corruption, not
/// history: honouring a number at or near `u64::MAX` would leave none to
/// assign and block every later append.
const MAX_DAMAGED_SEQ: u64 = u64::MAX / 2;

/// Whether a line carrying `seq` keeps that number from being assigned
/// again. `line` is parsed only for a `seq` past `MAX_DAMAGED_SEQ`, where
/// just an intact record (or one from a newer schema) still counts.
pub(crate) fn line_reserves_seq(
    seq: u64,
    line: impl FnOnce() -> Result<LogRecord, DamagedRecord>,
) -> bool {
    seq <= MAX_DAMAGED_SEQ
        || match line() {
            Ok(_) => true,
            Err(damaged) => damaged.future_version,
        }
}

impl ProjectLock {
    /// Exposes read/check/append under one lock for idempotent higher layers.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Assign the next sequence number, encode, and append — all while
    /// already holding the lock, so no concurrent writer can observe or
    /// claim the same sequence in between.
    pub fn append_versioned(
        &self,
        when: &str,
        event: &str,
        fields: &[(&str, &str)],
    ) -> Result<LogRecord, LogError> {
        // Base the next sequence on the fingerprint's cached high-water mark
        // rather than re-parsing every record; holding the lock already
        // rules out a concurrent writer moving it underneath us. Prefer the
        // cheap, validated read that costs a handful of small reads
        // regardless of log size; fall back to the full log scan whenever
        // that trust can't be established (missing/stale fingerprint, torn
        // tail).
        let high_water_seq = match index::high_water_seq(&self.path)? {
            Some(high_water_seq) => high_water_seq,
            None => index::records(&self.path, Selector::All)?
                .last()
                .map_or(0, |record| record.entry.high_water_seq),
        };
        // Both fold every line's `seq`, damaged or not. Past the point
        // where a damaged one is implausible, recompute without those.
        let high_water_seq = if high_water_seq > MAX_DAMAGED_SEQ {
            index::records(&self.path, Selector::All)?
                .iter()
                .filter_map(|record| {
                    let seq = record.entry.seq?;
                    line_reserves_seq(seq, || record.parse()).then_some(seq)
                })
                .max()
                .unwrap_or(0)
        } else {
            high_water_seq
        };
        let seq = high_water_seq
            .checked_add(1)
            .ok_or(LogError::SequenceExhausted)?;
        let line = encode_versioned(when, seq, event, fields)?;
        self.append(&line)?;
        Ok(parse(&line)?)
    }

    /// Append exactly one record. A torn existing tail is copied to a
    /// sidecar and truncated to the last newline rather than concatenating
    /// onto damaged evidence; if that sidecar cannot be written, the
    /// append is refused so the fragment stays in place.
    pub fn append(&self, line: &str) -> Result<u64, LogError> {
        let line = validate_append_line(line)?;
        let offsets = self.append_validated_lines(&[line])?;
        Ok(offsets[0])
    }

    /// Append a batch of pre-encoded records under this held lock: validate
    /// every line first (rejecting the whole batch before touching disk),
    /// recover a torn existing tail once, write each complete line with its
    /// own `write_all`, `sync_all` once (plus `flush_entries` when
    /// creating the file), and update the fingerprint once from the first written
    /// offset. A failed write or sync truncates back to the pre-batch
    /// offset before the original error is returned.
    ///
    /// Returns the byte offset of each appended line, or an empty `Vec`
    /// without touching disk when `lines` is empty.
    pub fn append_lines(&self, lines: &[String]) -> Result<Vec<u64>, LogError> {
        if lines.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(test)]
        APPEND_LINES_CALLS.with(|count| count.set(count.get() + 1));
        let validated: Vec<&str> = lines
            .iter()
            .map(|line| validate_append_line(line))
            .collect::<Result<Vec<_>, _>>()?;
        self.append_validated_lines(&validated)
    }

    fn append_validated_lines(&self, lines: &[&str]) -> Result<Vec<u64>, LogError> {
        // Remembered so the directory entry only needs an extra fsync
        // below when this call is the one creating the file; an existing
        // file's directory entry is already durable.
        let existed = self.path.exists();
        let mut file = private_file(&self.path, true)?;
        let offsets = append_complete_lines(&mut file, &self.path, lines)?;
        if !existed {
            flush_entries(self.path.parent().expect("log parent"))?;
        }
        // The ledger is committed. Cache failures must never turn a successful
        // write into a retry that could duplicate the authoritative record.
        let first_offset = offsets.first().copied().unwrap_or(0);
        let _ = index::append(&self.path, first_offset);
        Ok(offsets)
    }
}

/// Write `lines` (without trailing newlines) as complete records. Recovers
/// an unterminated tail first; on any write or sync failure, truncates back
/// to the pre-batch offset so a torn fragment from this call is never
/// published. Caller must already hold the routing-log lock.
pub(crate) fn append_complete_lines(
    file: &mut File,
    path: &Path,
    lines: &[&str],
) -> Result<Vec<u64>, LogError> {
    append_complete_lines_for(file, path, lines, AppendKind::Routing)
}

/// Select the writer's durability policy, warning label and index ownership.
#[derive(Clone, Copy)]
pub(crate) enum AppendKind {
    Routing,
    MailEvents,
    QueueTelemetry,
}

impl AppendKind {
    fn sync(self, file: &File) -> io::Result<()> {
        match self {
            Self::QueueTelemetry => file.sync_data(),
            Self::Routing | Self::MailEvents => file.sync_all(),
        }
    }

    fn invalidate_index(self, path: &Path) {
        if matches!(self, Self::Routing) {
            let _ = index::invalidate_if_past_eof(path);
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Routing => "routing log",
            Self::MailEvents => "mail events",
            Self::QueueTelemetry => "queue telemetry",
        }
    }

    /// Complete only self-verifying routing records or self-delimiting JSON.
    /// Checksum-free TSV has no way to distinguish a whole line from a prefix.
    fn tail_is_complete_record(self, fragment: &[u8]) -> bool {
        match self {
            Self::Routing => std::str::from_utf8(fragment).is_ok_and(routing_tail_is_complete),
            Self::MailEvents => false,
            // A JSON object cannot be cut short and still parse.
            Self::QueueTelemetry => serde_json::from_slice::<serde_json::Value>(fragment)
                .is_ok_and(|value| value.is_object()),
        }
    }
}

/// The shared append transaction. The caller holds the file's writer lock
/// and supplies validated lines without their terminating newlines.
pub(crate) fn append_complete_lines_for(
    file: &mut File,
    path: &Path,
    lines: &[&str],
    kind: AppendKind,
) -> Result<Vec<u64>, LogError> {
    let first_offset = recover_unterminated_tail(file, path, file.metadata()?.len(), kind)?;
    // Only a Unix handle appends by itself: see `private::open_file`.
    file.seek(SeekFrom::Start(first_offset))?;
    match write_batch_lines(file, lines, first_offset, kind) {
        Ok(offsets) => Ok(offsets),
        Err(error) => {
            rollback_failed_batch(file, path, first_offset, kind);
            Err(error.into())
        }
    }
}

fn write_batch_lines(
    file: &mut File,
    lines: &[&str],
    first_offset: u64,
    kind: AppendKind,
) -> io::Result<Vec<u64>> {
    let mut offsets = Vec::with_capacity(lines.len());
    let mut offset = first_offset;
    for (index, line) in lines.iter().enumerate() {
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        write_all_line(file, &bytes, index)?;
        offsets.push(offset);
        offset += bytes.len() as u64;
    }
    sync_log_file(file, kind)?;
    Ok(offsets)
}

fn rollback_failed_batch(file: &File, path: &Path, first_offset: u64, kind: AppendKind) {
    let _ = file.set_len(first_offset);
    let _ = kind.sync(file);
    kind.invalidate_index(path);
}

fn write_all_line(file: &mut File, bytes: &[u8], line_index: usize) -> io::Result<()> {
    #[cfg(not(test))]
    let _ = line_index;
    #[cfg(test)]
    if APPEND_FAIL_AT_LINE.with(std::cell::Cell::get) == Some(line_index) {
        let keep = bytes.len() / 2;
        if keep > 0 {
            file.write_all(&bytes[..keep])?;
        }
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "injected ENOSPC",
        ));
    }
    file.write_all(bytes)
}

fn sync_log_file(file: &File, kind: AppendKind) -> io::Result<()> {
    #[cfg(test)]
    if APPEND_FAIL_AT_SYNC.with(std::cell::Cell::get) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "injected ENOSPC at sync",
        ));
    }
    kind.sync(file)
}

/// If the log's last byte is not a newline, decide what the unterminated
/// fragment after the last newline is. A provably complete record
/// ([`AppendKind::tail_is_complete_record`]) only lacks its
/// newline, which is written here so the batch starts on a fresh line and
/// the record survives. Otherwise quarantine conservatively: copy it to
/// `<log>.torn-<unix-ts>` (mode 0600, atomically published and directory-synced),
/// then truncate to the last newline. Refuse with the damaged-tail error
/// when durable publication fails, so the evidence stays in the log.
pub(crate) fn recover_unterminated_tail(
    file: &mut File,
    path: &Path,
    len: u64,
    kind: AppendKind,
) -> Result<u64, LogError> {
    if len == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut tail = [0];
    file.read_exact(&mut tail)?;
    if tail == *b"\n" {
        return Ok(len);
    }
    let last_nl = find_last_newline(file, len)?;
    let keep = last_nl.map_or(0, |offset| offset + 1);
    let mut fragment = vec![0u8; (len - keep) as usize];
    file.seek(SeekFrom::Start(keep))?;
    file.read_exact(&mut fragment)?;
    if kind.tail_is_complete_record(&fragment) {
        // A later batch failure rolls back to `len + 1`, keeping the
        // completed record; the batch's own sync makes it durable.
        file.seek(SeekFrom::End(0))?;
        file.write_all(b"\n")?;
        return Ok(len + 1);
    }
    let sidecar = match write_torn_sidecar(path, &fragment) {
        Ok(sidecar) => sidecar,
        Err(_) => {
            return Err(DamagedRecord::new("existing log has an unterminated tail", None).into());
        }
    };
    file.set_len(keep)?;
    kind.sync(file)?;
    kind.invalidate_index(path);
    warn_torn_sidecar(path, &sidecar, kind);
    Ok(keep)
}

fn find_last_newline(file: &mut File, len: u64) -> io::Result<Option<u64>> {
    const CHUNK: usize = 8192;
    let mut pos = len;
    while pos > 0 {
        let start = pos.saturating_sub(CHUNK as u64);
        let n = (pos - start) as usize;
        let mut buf = vec![0u8; n];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        if let Some(index) = buf.iter().rposition(|&byte| byte == b'\n') {
            return Ok(Some(start + index as u64));
        }
        pos = start;
    }
    Ok(None)
}

fn torn_sidecar_path(log_path: &Path, stamp: u64, n: u32) -> PathBuf {
    let mut name = log_path.as_os_str().to_os_string();
    if n == 0 {
        name.push(format!(".torn-{stamp}"));
    } else {
        name.push(format!(".torn-{stamp}-{n}"));
    }
    PathBuf::from(name)
}

fn write_torn_sidecar(log_path: &Path, fragment: &[u8]) -> io::Result<PathBuf> {
    #[cfg(test)]
    if APPEND_FAIL_SIDECAR.with(std::cell::Cell::get) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected sidecar failure",
        ));
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let dir = log_path.parent().unwrap_or_else(|| Path::new("."));
    // The temp guard removes unpublished evidence on every error. A hard
    // link publishes the fully synced inode atomically without clobbering.
    #[cfg(unix)]
    let temp = {
        use std::os::unix::fs::PermissionsExt;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        temp.write_all(fragment)?;
        temp.as_file().sync_all()?;
        temp
    };
    let mut last_exists = None;
    for n in 0..32 {
        let path = torn_sidecar_path(log_path, stamp, n);
        sidecar_fault(SidecarStep::Publish)?;
        #[cfg(unix)]
        let published = fs::hard_link(temp.path(), &path);
        #[cfg(windows)]
        let published = mv_core::atomic::write_atomic_new(&path, |file| file.write_all(fragment));
        match published {
            Ok(()) => {
                sidecar_fault(SidecarStep::DirectorySync)?;
                flush_entries(dir)?;
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_exists = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_exists.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AlreadyExists, "torn sidecar name exhausted")
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidecarStep {
    Publish,
    DirectorySync,
}

fn sidecar_fault(step: SidecarStep) -> io::Result<()> {
    #[cfg(not(test))]
    let _ = step;
    #[cfg(test)]
    if SIDECAR_FAIL_AT.with(std::cell::Cell::get) == Some(step) {
        return Err(io::Error::other("injected sidecar publication failure"));
    }
    Ok(())
}

fn warn_torn_sidecar(log_path: &Path, sidecar: &Path, kind: AppendKind) {
    let message = format!(
        "warning: {} {} had an unterminated tail; moved the fragment to {}",
        kind.label(),
        log_path.display(),
        sidecar.display()
    );
    eprintln!("{message}");
    #[cfg(test)]
    TORN_WARNINGS.with(|warnings| warnings.borrow_mut().push(message));
}

fn validate_append_line(line: &str) -> Result<&str, DamagedRecord> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains(['\n', '\r']) || line.is_empty() {
        return Err(DamagedRecord::new(
            "append requires exactly one nonempty line",
            None,
        ));
    }
    parse(line)?;
    Ok(line)
}

fn ensure_single_dir(path: &Path) -> io::Result<()> {
    match private::create_dir(path) {
        Ok(()) => {
            // Durably create the new state dir: fsync the directory
            // itself, then fsync its parent so the new directory entry
            // also survives a crash.
            flush_entries(path)?;
            flush_entries(path.parent().expect("state parent"))?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

fn ensure_state_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if path.file_name() == Some(OsStr::new(HUB_MAIL_SUBDIR)) {
        if let Some(state_dir) = path.parent() {
            if state_dir.file_name() == Some(OsStr::new(".multiverse")) && !state_dir.is_dir() {
                ensure_single_dir(state_dir)?;
            }
        }
    }
    ensure_single_dir(path)
}

/// Open (creating 0600) a private routing-log, index or lock file. The
/// final path component must not be a symlink (`O_NOFOLLOW`, `ELOOP`): a
/// symlinked `routing.log` is refused by readers too
/// ([`read_history`]), so no writer may append through one either.
pub(crate) fn private_file(path: &Path, append: bool) -> io::Result<File> {
    private::open_file(path, append)
}

// The ledger historically rejects year zero and leap seconds, which RFC 3339
// otherwise permits. Calendar/offset parsing belongs to mv-core.
fn valid_timestamp(value: &str) -> bool {
    parse_flexible(value)
        .is_ok_and(|instant| instant.year() != 0 && value.as_bytes().get(17..19) != Some(b"60"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::{assert_mode, link, unlink, Unreadable};
    use std::fs::OpenOptions;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Instant;

    pub(crate) const WHEN: &str = "2026-11-02T12:00:00+00:00";

    pub(crate) struct TempProject(pub PathBuf);

    impl TempProject {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let path = std::env::temp_dir().join(format!(
                    "mv-state-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("temporary project: {error}"),
                }
            }
        }

        /// Like [`Self::new`], but under the workspace's own git-ignored
        /// `target/` rather than the shared system temp directory.
        pub(crate) fn in_target() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mv-state-tests");
            fs::create_dir_all(&base).unwrap();
            loop {
                let path = base.join(format!(
                    "p-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("temporary project: {error}"),
                }
            }
        }

        pub(crate) fn log(&self) -> ProjectLog {
            ProjectLog::new(&self.0)
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn python_crc_golden_vectors() {
        assert_eq!(crc32_hex(b""), "00000000");
        assert_eq!(crc32_hex(b"123456789"), "cbf43926");
        assert_eq!(crc32_hex("é".as_bytes()), "0e048d3e");
        let line = encode_versioned(
            WHEN,
            42,
            "message",
            &[
                ("id", "20000101-fixer-000001"),
                ("from", "multiverse"),
                ("to", "example"),
                ("body", "\"hello world\""),
            ],
        )
        .unwrap();
        assert!(line.ends_with("\tcrc32=00fbbb8f"));
        assert_eq!(parse(&line).unwrap().seq, Some(42));
    }

    /// Finding A27: one damaged line holding the maximum `seq` made every
    /// later append fail. An intact record holding it still does.
    #[test]
    fn a_damaged_maximum_sequence_does_not_block_appends_but_an_intact_one_does() {
        let project = TempProject::new();
        let log = project.log();
        log.append_versioned(WHEN, "message", &[("body", "\"one\"")])
            .unwrap();
        for seq in [u64::MAX, u64::MAX - 1] {
            let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
            writeln!(
                file,
                "{WHEN}\tv=1\tseq={seq}\tevent=message\tbody=\"x\"\tcrc32=00000000"
            )
            .unwrap();
        }
        for expected in [2, 3] {
            let record = log
                .append_versioned(WHEN, "message", &[("body", "\"next\"")])
                .unwrap();
            assert_eq!(record.seq, Some(expected));
        }

        let intact = encode_versioned(WHEN, u64::MAX, "message", &[("body", "\"x\"")]).unwrap();
        log.append(&intact).unwrap();
        assert!(matches!(
            log.append_versioned(WHEN, "message", &[("body", "\"no\"")]),
            Err(LogError::SequenceExhausted)
        ));
    }

    #[test]
    fn history_fixtures_keep_old_roles_and_free_text_backlog_roles() {
        for fixture in [
            include_str!("../../../conformance/scenarios/history-tasks-reads-old-role-names.json"),
            include_str!(
                "../../../conformance/scenarios/history-mixed-old-and-new-role-names.json"
            ),
        ] {
            let fixture: serde_json::Value = serde_json::from_str(fixture).unwrap();
            let log = fixture["projects"]["sandbox"]["files"][".multiverse/routing.log"]
                .as_str()
                .unwrap();
            for line in log.lines() {
                let record = parse(line).unwrap();
                if record.event() == "dispatch" {
                    assert!(
                        ["fixer", "oracle", "reviewer"].contains(&record.fields["role"].as_str())
                    );
                    assert!(!record.versioned);
                } else if record.event() == "backlog" {
                    assert_eq!(record.fields["role"], "builder");
                    assert!(record.versioned);
                }
            }
        }
        let record = parse("legacy\tevent=dispatch\treason=a=b\trole=fixer\tbare").unwrap();
        assert_eq!(record.fields["reason"], "a=b");
    }

    #[test]
    fn damaged_envelopes_never_decode_as_valid_records() {
        let line = encode_versioned(WHEN, 7, "message", &[("body", "\"hello\"")]).unwrap();
        for damaged in [
            line.replace("hello", "jello"),
            line.replace("v=1", "v=2"),
            line.replace("seq=7", "seq=-1"),
            line.replace("seq=7\t", ""),
            line.replace("2026-11-02", "2026-02-30"),
            line.split("\tcrc32=").next().unwrap().to_owned(),
            format!("{line}\textra=yes"),
            format!("{line}\tcrc32=00000000"),
            format!("{WHEN}\tevent=backlog\titem=legacy"),
        ] {
            assert!(parse(&damaged).is_err(), "accepted {damaged}");
        }
        assert!(encode_versioned(WHEN, 1, "message", &[("body", "two\nlines")]).is_err());
        assert!(encode_versioned(WHEN, 1, "message", &[("seq", "2")]).is_err());
        assert!(encode_versioned(WHEN, 1, "message\trole=injected", &[]).is_err());
        for stamp in ["2026-11-02T12:00:00Z", "2026-11-02T12:00:00.123-05:00"] {
            assert!(parse(&encode_versioned(stamp, 0, "future-event", &[]).unwrap()).is_ok());
        }
    }

    #[test]
    fn shared_parser_preserves_ledger_timestamp_constraints() {
        for stamp in [
            "2026-11-02 12:00:00+00:00",
            "2026-11-02t12:00:00z",
            "2026-11-02T12:00:00.123456789123-05:00",
        ] {
            assert!(
                encode_versioned(stamp, 1, "message", &[]).is_ok(),
                "{stamp}"
            );
        }
        for stamp in [
            "0000-01-01T00:00:00Z",
            "2026-11-02T12:00:60Z",
            "2026-11-02T12:00:00",
        ] {
            assert!(
                encode_versioned(stamp, 1, "message", &[]).is_err(),
                "{stamp}"
            );
        }
    }

    #[test]
    fn durable_append_modes_nested_locks_and_torn_tail() {
        let project = TempProject::new();
        let log = project.log();
        let outer = log.lock().unwrap();
        let inner = log.lock_timeout(Duration::ZERO).unwrap();
        drop(outer);
        inner.append_versioned(WHEN, "message", &[]).unwrap();
        let other_log = log.clone();
        let blocked = thread::spawn(move || {
            matches!(
                other_log.lock_timeout(Duration::from_millis(60)),
                Err(LogError::LockTimeout(_))
            )
        })
        .join()
        .unwrap();
        assert!(
            blocked,
            "nested guard must retain the lock after outer drop"
        );
        drop(inner);
        log.append_versioned(WHEN, "update", &[]).unwrap();
        for path in [
            log.path().to_owned(),
            log.path().with_extension("log.lock"),
            index::fingerprint_path(log.path()),
        ] {
            assert_mode(&path, 0o600);
        }
        assert_mode(&project.0.join(".multiverse"), 0o700);
        let _ = take_torn_warnings();
        fs::write(log.path(), b"torn").unwrap();
        log.append("legacy\tevent=dispatch").unwrap();
        let sidecars = torn_sidecars(log.path());
        assert_eq!(sidecars.len(), 1);
        assert_eq!(fs::read(&sidecars[0]).unwrap(), b"torn");
        let after = fs::read_to_string(log.path()).unwrap();
        assert!(after.starts_with("legacy\tevent=dispatch\n"));
        assert_eq!(take_torn_warnings().len(), 1);
    }

    fn sample_lock_timeout() -> LogError {
        LogError::LockTimeout(LockAcquireTimeoutError {
            lock_name: "project".into(),
            path: PathBuf::from("/tmp/routing.log.lock"),
            timeout: Duration::from_secs(30),
        })
    }

    #[test]
    fn with_lock_retry_retries_lock_timeout_then_succeeds() {
        let mut calls = 0;
        let result = with_lock_retry(|| {
            calls += 1;
            if calls < 2 {
                Err(sample_lock_timeout())
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 2);
    }

    #[test]
    fn with_lock_retry_does_not_retry_a_different_error() {
        let mut calls = 0;
        let result: Result<(), _> = with_lock_retry(|| {
            calls += 1;
            Err(LogError::SequenceExhausted)
        });
        assert!(matches!(result, Err(LogError::SequenceExhausted)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn with_lock_retry_gives_up_after_the_bound() {
        let mut calls = 0;
        let result: Result<(), _> = with_lock_retry(|| {
            calls += 1;
            Err(sample_lock_timeout())
        });
        assert!(matches!(result, Err(LogError::LockTimeout(_))));
        assert_eq!(calls, 3);
    }

    #[test]
    fn lock_timeout_display_includes_the_waited_duration() {
        let inner = LockAcquireTimeoutError {
            lock_name: "project".into(),
            path: PathBuf::from("/tmp/routing.log.lock"),
            timeout: Duration::from_secs(30),
        };
        let error = LogError::LockTimeout(inner.clone());
        assert_eq!(error.to_string(), inner.to_string());
        let text = error.to_string();
        assert!(
            text.contains(&format!("after {:?}", Duration::from_secs(30))),
            "{text}"
        );
        assert!(text.contains("/tmp/routing.log.lock"), "{text}");
    }

    #[test]
    fn append_versioned_seqs_match_the_full_scan_baseline_even_without_a_fingerprint() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        for i in 0..50 {
            let expected_next = index::records(log.path(), Selector::All)
                .unwrap()
                .last()
                .map_or(0, |record| record.entry.high_water_seq)
                + 1;
            let record = guard
                .append_versioned(WHEN, "update", &[("task", &format!("t{i}"))])
                .unwrap();
            assert_eq!(record.seq, Some(expected_next));
        }
        // Deleting the fingerprint outright forces the next call back onto
        // the full-scan path; the assigned seq must still agree with it,
        // not skip or repeat the last cached value.
        fs::remove_file(index::fingerprint_path(log.path())).unwrap();
        for i in 50..55 {
            let expected_next = index::records(log.path(), Selector::All)
                .unwrap()
                .last()
                .map_or(0, |record| record.entry.high_water_seq)
                + 1;
            let record = guard
                .append_versioned(WHEN, "update", &[("task", &format!("t{i}"))])
                .unwrap();
            assert_eq!(record.seq, Some(expected_next));
        }
        assert_eq!(
            index::records(log.path(), Selector::All)
                .unwrap()
                .last()
                .unwrap()
                .entry
                .high_water_seq,
            55
        );
    }

    #[test]
    fn cache_failure_does_not_fail_a_committed_append() {
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        fs::create_dir(index::fingerprint_path(log.path())).unwrap();
        guard
            .append(&encode_versioned(WHEN, 1, "message", &[]).unwrap())
            .unwrap();
        let records = index::records(log.path(), Selector::All).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].parse().unwrap().seq, Some(1));
    }

    fn last_lines(bytes: &[u8], n: usize) -> String {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }

    #[test]
    fn append_process_worker() {
        let Some(root) = std::env::var_os("MV_STATE_APPEND_TEST_PROJECT") else {
            return;
        };
        let log = ProjectLog::new(PathBuf::from(root));
        let start = Instant::now();
        let barrier = log.path().parent().unwrap().parent().unwrap().join("start");
        while !barrier.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "barrier timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // LockTimeout is the production project-lock budget; two workers on a
        // loaded host can exhaust it on a correct run. Retry only that error.
        let retry_until = Instant::now() + Duration::from_secs(120);
        for _ in 0..50 {
            loop {
                match log.append_versioned(WHEN, "message", &[("body", "\"concurrent\"")]) {
                    Ok(_) => break,
                    Err(LogError::LockTimeout(_)) if Instant::now() < retry_until => continue,
                    Err(error) => panic!("{error}"),
                }
            }
        }
    }

    #[test]
    fn two_processes_append_one_hundred_complete_sequenced_records() {
        let project = TempProject::new();
        let executable = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for _ in 0..2 {
            children.push(
                Command::new(&executable)
                    .args([
                        "--exact",
                        "log::tests::append_process_worker",
                        "--nocapture",
                    ])
                    .env("MV_STATE_APPEND_TEST_PROJECT", &project.0)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
        }
        fs::write(project.0.join("start"), b"go").unwrap();
        // Card `20261123-b-c2b3f1`: waits for each worker however long a
        // loaded host makes it take; a 20s cap here failed a correct run.
        let mut failures = Vec::new();
        for child in children {
            let output = child.wait_with_output().unwrap();
            if !output.status.success() {
                failures.push(format!(
                    "child exited {}; stderr tail:\n{}",
                    output.status,
                    last_lines(&output.stderr, 40)
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
        let log = project.log();
        let records = index::records(log.path(), Selector::All).unwrap();
        assert_eq!(records.len(), 100);
        for (i, record) in records.iter().enumerate() {
            assert_eq!(record.parse().unwrap().seq, Some(i as u64 + 1));
            assert!(record.bytes.ends_with(b"\n"));
        }
        assert_eq!(index::high_water_seq(log.path()).unwrap(), Some(100));
    }

    #[test]
    fn latest_dispatch_record_returns_newest_dispatch_without_creating_index() {
        let project = TempProject::new();
        assert_eq!(
            latest_dispatch_record(&project.0, "20261204-builder-aaaaaa"),
            Ok(None)
        );

        let state_dir = project.0.join(".multiverse");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            state_dir.join("routing.log"),
            "2026-12-04T00:00:00Z\tevent=dispatch\ttask=20261204-builder-aaaaaa\taccount=old\tbranch=multiverse/20261204-builder-aaaaaa\n\
             2026-12-04T00:01:00Z\tevent=result\ttask=20261204-builder-aaaaaa\tstatus=done\n\
             2026-12-04T00:02:00Z\tevent=dispatch\ttask=20261204-builder-aaaaaa\taccount=new\tbranch=multiverse/20261204-builder-aaaaaa\n\
             2026-12-04T00:03:00Z\tevent=dispatch\ttask=20261204-builder-bbbbbb\taccount=new\tbranch=multiverse/20261204-builder-aaaaaa\n",
        )
        .unwrap();

        let orig = latest_dispatch_record(&project.0, "20261204-builder-aaaaaa")
            .unwrap()
            .unwrap();
        assert_eq!(orig.fields.get("account").map(String::as_str), Some("new"));
        assert_eq!(
            orig.fields.get("branch").map(String::as_str),
            Some("multiverse/20261204-builder-aaaaaa")
        );

        let fix = latest_dispatch_record(&project.0, "20261204-builder-bbbbbb")
            .unwrap()
            .unwrap();
        assert_eq!(
            fix.fields.get("branch").map(String::as_str),
            Some("multiverse/20261204-builder-aaaaaa")
        );

        assert_eq!(
            latest_dispatch_record(&project.0, "20261204-builder-cccccc"),
            Ok(None)
        );
        // Read-only lookup must not create routing.idx or any lock file.
        assert_eq!(fs::read_dir(&state_dir).unwrap().count(), 1);
    }

    /// Revert check: fold an unreadable log back to `None` (the old
    /// `fs::read_to_string(..).ok()?`) and the lookup reads "never
    /// dispatched" for a log that holds the record behind a refusal.
    #[test]
    fn latest_dispatch_record_refuses_unreadable_history_instead_of_not_found() {
        let project = TempProject::in_target();
        let state_dir = project.0.join(".multiverse");
        fs::create_dir_all(&state_dir).unwrap();
        let target = state_dir.join("elsewhere.log");
        fs::write(
            &target,
            "2026-12-04T00:00:00Z\tevent=dispatch\ttask=20261204-builder-aaaaaa\taccount=a\n",
        )
        .unwrap();
        let log = state_dir.join("routing.log");
        link(&target, &log);
        let error = latest_dispatch_record(&project.0, "20261204-builder-aaaaaa").unwrap_err();
        assert_eq!(error.path, log);
        assert!(error.reason.contains("is a symlink"), "{error}");
        unlink(&log);
        fs::create_dir(&log).unwrap();
        let error = latest_dispatch_record(&project.0, "20261204-builder-aaaaaa").unwrap_err();
        assert!(error.reason.contains("is a directory"), "{error}");
    }

    #[test]
    fn append_lines_rejects_whole_batch_when_any_line_is_invalid() {
        // Fresh project: an invalid line in the middle must reject the batch
        // before creating routing.log.
        let fresh = TempProject::new();
        let fresh_log = fresh.log();
        let guard = fresh_log.lock().unwrap();
        let bad_versioned = format!("{WHEN}\tevent=backlog\titem=missing-v-and-crc");
        let batch = vec![
            format!(
                "{WHEN}\tevent=result\ttask=t1\tstatus=done\tstate=reconciled\trevisions=0\tpane="
            ),
            bad_versioned.clone(),
            format!(
                "{WHEN}\tevent=result\ttask=t2\tstatus=done\tstate=reconciled\trevisions=0\tpane="
            ),
        ];
        assert!(matches!(
            guard.append_lines(&batch),
            Err(LogError::Damaged(_))
        ));
        assert!(
            !fresh_log.path().exists(),
            "invalid batch must not create routing.log"
        );

        // Existing log: invalid line (embedded newline, empty line, or bad
        // envelope) must leave existing bytes untouched.
        let existing = TempProject::new();
        let existing_log = existing.log();
        let seed = format!("{WHEN}\tevent=dispatch\ttask=t1\tbranch=main\trole=builder");
        existing_log.append(&seed).unwrap();
        let before = fs::read(existing_log.path()).unwrap();
        let guard = existing_log.lock().unwrap();
        for invalid in [
            String::new(),
            format!("{WHEN}\tevent=result\ttask=t1\n{WHEN}\tevent=result\ttask=t2"),
            format!("{WHEN}\tevent=result\ttask=t1\r"),
            bad_versioned,
        ] {
            let mixed = vec![
                format!("{WHEN}\tevent=result\ttask=t1\tstatus=done\tstate=reconciled\trevisions=0\tpane="),
                invalid,
            ];
            assert!(matches!(
                guard.append_lines(&mixed),
                Err(LogError::Damaged(_))
            ));
            assert_eq!(fs::read(existing_log.path()).unwrap(), before);
        }
    }

    fn result_line(task: &str) -> String {
        format!(
            "{WHEN}\tevent=result\ttask={task}\tstatus=done\tstate=reconciled\trevisions=0\tpane="
        )
    }

    fn torn_sidecars(log_path: &Path) -> Vec<PathBuf> {
        let Some(parent) = log_path.parent() else {
            return Vec::new();
        };
        let prefix = format!("{}.torn-", log_path.file_name().unwrap().to_string_lossy());
        let mut paths: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
            .collect();
        paths.sort();
        paths
    }

    #[cfg(unix)]
    struct DirModeRestore<'a> {
        path: &'a Path,
        original: fs::Permissions,
    }

    #[cfg(unix)]
    impl<'a> DirModeRestore<'a> {
        fn new(path: &'a Path, mode: u32) -> Self {
            let original = fs::metadata(path).unwrap().permissions();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            Self { path, original }
        }
    }

    #[cfg(unix)]
    impl Drop for DirModeRestore<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.path, self.original.clone());
        }
    }

    #[test]
    fn append_lines_recovers_a_torn_existing_tail_into_a_sidecar() {
        let _ = take_torn_warnings();
        let project = TempProject::new();
        let log = project.log();
        let first = format!("{WHEN}\tevent=dispatch\ttask=t1\tbranch=main\trole=builder");
        log.append(&first).unwrap();
        let complete = fs::read(log.path()).unwrap();
        let mut torn = complete.clone();
        torn.extend_from_slice(b"partial-record-without-newline");
        fs::write(log.path(), &torn).unwrap();

        let guard = log.lock().unwrap();
        let batch = vec![result_line("t1"), result_line("t2")];
        guard.append_lines(&batch).unwrap();
        drop(guard);

        let sidecars = torn_sidecars(log.path());
        assert_eq!(sidecars.len(), 1);
        assert_eq!(
            fs::read(&sidecars[0]).unwrap(),
            b"partial-record-without-newline"
        );
        assert_mode(&sidecars[0], 0o600);

        let after = fs::read(log.path()).unwrap();
        assert!(after.starts_with(&complete));
        assert!(after.ends_with(b"\n"));
        let records = index::records(log.path(), Selector::All).unwrap();
        assert_eq!(records.len(), 3);
        for record in &records {
            assert!(record.parse().is_ok(), "{:?}", record.bytes);
            assert!(record.bytes.ends_with(b"\n"));
            assert!(record.entry.offset + record.entry.length <= after.len() as u64);
        }
        assert!(
            index::high_water_seq(log.path()).unwrap().is_some(),
            "fingerprint is trusted after recovered append"
        );
        let warnings = take_torn_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains(&sidecars[0].display().to_string()),
            "{}",
            warnings[0]
        );
    }

    // Windows has no folder mode that forbids new files to its owner. There
    // `publication_failures_preserve_the_source_and_clean_up_temp_files` covers
    // the same refusal through an injected failure.
    #[cfg(unix)]
    #[test]
    fn append_refuses_a_torn_tail_when_the_sidecar_cannot_be_written() {
        let _ = take_torn_warnings();
        let project = TempProject::new();
        let log = project.log();
        let guard = log.lock().unwrap();
        fs::write(log.path(), b"torn-line-without-newline").unwrap();
        let dir = log.path().parent().unwrap().to_path_buf();
        let _restore = DirModeRestore::new(&dir, 0o555);
        let err = guard.append_lines(&[result_line("t1")]);
        drop(_restore);
        assert!(matches!(err, Err(LogError::Damaged(_))), "{err:?}");
        assert_eq!(fs::read(log.path()).unwrap(), b"torn-line-without-newline");
        assert!(torn_sidecars(log.path()).is_empty());
        assert!(take_torn_warnings().is_empty());
    }

    #[test]
    fn append_lines_rolls_back_when_the_second_line_write_fails() {
        let project = TempProject::new();
        let log = project.log();
        log.append(&format!(
            "{WHEN}\tevent=dispatch\ttask=t1\tbranch=main\trole=builder"
        ))
        .unwrap();
        let before = fs::read(log.path()).unwrap();
        let guard = log.lock().unwrap();
        let err = with_append_write_failure(1, || {
            guard.append_lines(&[result_line("t1"), result_line("t2")])
        });
        match &err {
            Err(LogError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::StorageFull, "{err:?}")
            }
            other => panic!("expected StorageFull, got {other:?}"),
        }
        assert_eq!(fs::read(log.path()).unwrap(), before);
        assert!(
            index::high_water_seq(log.path()).unwrap().is_some(),
            "pre-batch fingerprint stays trusted"
        );
    }

    #[test]
    fn append_lines_rolls_back_when_sync_fails() {
        let project = TempProject::new();
        let log = project.log();
        log.append(&format!(
            "{WHEN}\tevent=dispatch\ttask=t1\tbranch=main\trole=builder"
        ))
        .unwrap();
        let before = fs::read(log.path()).unwrap();
        let guard = log.lock().unwrap();
        let err = with_append_sync_failure(|| {
            guard.append_lines(&[result_line("t1"), result_line("t2")])
        });
        match &err {
            Err(LogError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::StorageFull, "{err:?}")
            }
            other => panic!("expected StorageFull, got {other:?}"),
        }
        assert_eq!(fs::read(log.path()).unwrap(), before);
    }

    #[test]
    fn append_lines_writes_all_records_and_updates_the_fingerprint() {
        let project = TempProject::new();
        let log = project.log();
        log.append(&format!(
            "{WHEN}\tevent=dispatch\ttask=t1\tbranch=main\trole=builder"
        ))
        .unwrap();
        let guard = log.lock().unwrap();
        let batch = vec![
            format!("{WHEN}\tevent=result\ttask=t1\tstatus=done\tstate=reconciled\trevisions=0\tpane=p1"),
            format!("{WHEN}\tevent=result\ttask=t2\tstatus=failed\tstate=reconciled\trevisions=0\tpane="),
            format!("{WHEN}\tevent=result\ttask=t3\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p3"),
        ];
        let offsets = guard.append_lines(&batch).unwrap();
        assert_eq!(offsets.len(), 3);
        assert!(offsets[0] < offsets[1] && offsets[1] < offsets[2]);
        assert!(guard.append_lines(&[]).unwrap().is_empty());
        drop(guard);

        assert!(
            index::high_water_seq(log.path()).unwrap().is_some(),
            "fingerprint stays trusted after batched append"
        );
        let records = index::records(log.path(), Selector::All).unwrap();
        assert_eq!(records.len(), 4);
        for (record, offset) in records[1..].iter().zip(offsets) {
            assert_eq!(record.entry.offset, offset);
        }
    }

    // Revert note: returning `.multiverse` for the hub or `mail/` for non-hub projects breaks the path assertions.
    #[test]
    fn mail_dir_selects_mail_subdir_for_hub_and_legacy_for_other_projects() {
        let hub = TempProject::new();
        let other = TempProject::new();
        let config_dir = TempProject::new();
        let config = config_dir.0.join("config.toml");
        fs::write(
            &config,
            format!(
                "[projects.multiverse]\npath = {:?}\n\n[projects.other]\npath = {:?}\n",
                hub.0.to_str().unwrap(),
                other.0.to_str().unwrap()
            ),
        )
        .unwrap();

        assert!(is_hub_root_with_config(&hub.0, Some(&config)));
        assert!(!is_hub_root_with_config(&other.0, Some(&config)));
        assert_eq!(
            mail_dir(&hub.0, true).unwrap(),
            hub.0.join(".multiverse/mail")
        );
        assert_eq!(
            mail_dir(&other.0, false).unwrap(),
            other.0.join(".multiverse")
        );
        assert_eq!(
            routing_log_path(&hub.0, true).unwrap(),
            hub.0.join(".multiverse/mail/routing.log")
        );
        assert_eq!(
            routing_log_lock_path(&other.0, false).unwrap(),
            other.0.join(".multiverse/routing.log.lock")
        );
    }

    // Revert note: reparsing a cached config or sharing one root across config paths breaks the snapshot assertions.
    #[test]
    fn configured_hub_root_is_cached_per_config_path() {
        let temp = TempProject::new();
        let first = temp.0.join("first.toml");
        let second = temp.0.join("second.toml");
        fs::write(
            &first,
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                temp.0.to_str().unwrap()
            ),
        )
        .unwrap();
        fs::write(&second, "[projects]\n").unwrap();
        let root = resolve_configured_hub_root(Some(&first)).unwrap();
        assert_eq!(root, Some(temp.0.clone()));
        fs::write(&first, "invalid config [").unwrap();
        assert_eq!(resolve_configured_hub_root(Some(&first)).unwrap(), root);
        assert_eq!(resolve_configured_hub_root(Some(&second)).unwrap(), None);
    }

    // Revert note: caching the Err in the hub-root memo makes the second call
    // keep failing after the config is repaired.
    #[test]
    fn hub_root_lookup_error_is_not_cached() {
        let temp = TempProject::new();
        let config = temp.0.join("hub.toml");
        fs::write(&config, "invalid config [").unwrap();
        assert!(resolve_configured_hub_root(Some(&config)).is_err());
        fs::write(
            &config,
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                temp.0.to_str().unwrap()
            ),
        )
        .unwrap();
        assert_eq!(
            resolve_configured_hub_root(Some(&config)).unwrap(),
            Some(temp.0.clone())
        );
    }

    // Revert note: expect("hub root cache poisoned") panics here instead of
    // returning the memoized Ok after into_inner recovery.
    #[test]
    fn poisoned_hub_root_memo_recovers() {
        let temp = TempProject::new();
        let config = temp.0.join("hub.toml");
        fs::write(
            &config,
            format!(
                "[projects.multiverse]\npath = {:?}\n",
                temp.0.to_str().unwrap()
            ),
        )
        .unwrap();
        let root = resolve_configured_hub_root(Some(&config)).unwrap();
        assert_eq!(root, Some(temp.0.clone()));

        let mutex = HUB_ROOTS.get_or_init(Mutex::default);
        let join = thread::spawn(move || {
            let _guard = mutex.lock().unwrap();
            panic!("poison hub root memo");
        })
        .join();
        assert!(join.is_err());

        fs::write(&config, "invalid config [").unwrap();
        assert_eq!(
            resolve_configured_hub_root(Some(&config)).unwrap(),
            root,
            "recovery must keep the memo via into_inner, not recompute"
        );
    }

    // Revert note: recognizing only mail/routing.log misses a prepared fresh hub; treating a mail file as a marker misidentifies ordinary projects.
    #[test]
    fn empty_mail_directory_marks_a_fresh_hub_without_config() {
        let hub = TempProject::new();
        let config = hub.0.join("missing.toml");
        let mail = prepare_hub_mail_dir(&hub.0).unwrap();
        assert!(mail.is_dir());
        assert!(!mail.join(ROUTING_LOG_FILENAME).exists());
        assert!(is_hub_root_with_config(&hub.0, Some(&config)));
        assert!(is_hub_root(&hub.0));
        assert_eq!(
            ProjectLog::new(&hub.0).path(),
            mail.join(ROUTING_LOG_FILENAME)
        );
        fs::remove_dir(&mail).unwrap();
        fs::write(&mail, b"not a directory").unwrap();
        assert!(!is_hub_root_with_config(&hub.0, Some(&config)));
    }

    // Revert note: omitting sidecar moves, tombstone mode 0400, legacy lock retention, or idempotency fails the migration assertions.
    #[test]
    fn hub_mail_migration_moves_files_leaves_tombstone_and_is_idempotent() {
        let hub = TempProject::new();
        let legacy_log = ProjectLog::new_for_project(&hub.0, false);
        let first = legacy_log
            .append_versioned(WHEN, "message", &[("body", "\"before\"")])
            .unwrap();
        assert_eq!(first.seq, Some(1));

        let state_dir = hub.0.join(".multiverse");
        let old_log = state_dir.join("routing.log");
        let old_lock = state_dir.join("routing.log.lock");
        let old_index = index::index_path(&old_log);
        let old_fp = index::fingerprint_path(&old_log);
        let original_bytes = fs::read(&old_log).unwrap();
        // Left by an earlier version; migration still takes it along.
        fs::write(&old_index, b"{}\n").unwrap();
        assert!(old_fp.is_file());
        assert!(old_lock.is_file());

        // Before migration, the resolver still points at the legacy layout.
        assert_eq!(mail_dir(&hub.0, true).unwrap(), state_dir);

        let migrated = migrate_hub_mail(&hub.0).unwrap();
        let mail = state_dir.join("mail");
        assert_eq!(migrated, mail);
        assert_mode(&mail, 0o700);
        assert_eq!(fs::read(mail.join("routing.log")).unwrap(), original_bytes);
        assert!(mail.join("routing.log.lock").is_file());
        assert_mode(&mail.join("routing.log.lock"), 0o600);
        assert!(mail.join("routing.log.index").is_file());
        assert!(mail.join("routing.log.index.fp").is_file());
        assert!(!old_index.exists());
        assert!(!old_fp.exists());
        assert!(old_lock.is_file(), "legacy lock must remain in place");

        // Tombstone at legacy routing.log: empty, mode 0400, refuses appends.
        let tomb_meta = fs::symlink_metadata(&old_log).unwrap();
        assert_eq!(tomb_meta.len(), 0);
        assert!(is_tombstone(&old_log));
        #[cfg(unix)]
        assert_eq!(tomb_meta.permissions().mode() & 0o777, 0o400);
        // Windows enforces the read-only attribute for administrators too.
        #[cfg(windows)]
        let probe_append_ok = false;
        #[cfg(unix)]
        let probe_append_ok = {
            let probe = hub.0.join(".mode-probe");
            fs::write(&probe, b"").unwrap();
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o400)).unwrap();
            let probe_append_ok = OpenOptions::new().append(true).open(&probe).is_ok();
            let _ = fs::set_permissions(&probe, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_file(&probe);
            probe_append_ok
        };
        if probe_append_ok {
            eprintln!(
                "skipping tombstone append-denied check in hub_mail_migration_moves_files_leaves_tombstone_and_is_idempotent: \
                 (permission bits not enforced, e.g. uid 0)"
            );
        } else {
            assert!(
                OpenOptions::new().append(true).open(&old_log).is_err(),
                "stale old binary appending to tombstone must fail loudly"
            );
        }

        // Idempotent: a second migration call succeeds and changes nothing.
        assert_eq!(migrate_hub_mail(&hub.0).unwrap(), mail);
        assert_eq!(mail_dir(&hub.0, true).unwrap(), mail);
        assert_eq!(fs::read(mail.join("routing.log")).unwrap(), original_bytes);
        assert_eq!(fs::symlink_metadata(&old_log).unwrap().len(), 0);
    }

    // Revert note: propagating PermissionDenied from the legacy lock breaks the silent-skip assertion.
    #[cfg(unix)]
    #[test]
    fn hub_mail_migration_skips_silently_when_legacy_lock_cannot_be_opened() {
        let hub = TempProject::new();
        let state_dir = hub.0.join(".multiverse");
        fs::create_dir_all(&state_dir).unwrap();
        let old_log = state_dir.join("routing.log");
        let old_lock = state_dir.join("routing.log.lock");
        let line = encode_versioned(WHEN, 1, "message", &[("body", "\"legacy\"")]).unwrap();
        fs::write(&old_log, format!("{line}\n")).unwrap();
        fs::write(&old_lock, b"").unwrap();
        fs::set_permissions(&old_lock, fs::Permissions::from_mode(0o400)).unwrap();
        if OpenOptions::new().write(true).open(&old_lock).is_ok() {
            eprintln!(
                "skipping hub_mail_migration_skips_silently_when_legacy_lock_cannot_be_opened: \
                 this process can still write routing.log.lock after chmod 0o400 \
                 (permission bits not enforced, e.g. uid 0)"
            );
            let _ = fs::set_permissions(&old_lock, fs::Permissions::from_mode(0o600));
            return;
        }

        let dir = migrate_hub_mail(&hub.0).unwrap();
        // Restore lock mode before assertions so TempProject drop always cleans up.
        let _ = fs::set_permissions(&old_lock, fs::Permissions::from_mode(0o600));

        assert_eq!(dir, state_dir);
        assert!(!state_dir.join("mail").exists());
        assert!(old_log.is_file());
        assert!(!is_tombstone(&old_log));
    }

    /// The Windows form of the test above. Fails if the error of a write that
    /// Windows refuses is returned instead of skipping, or if a lock that is a
    /// link, which is our own refusal, is skipped like a sandbox.
    #[cfg(windows)]
    #[test]
    fn hub_mail_migration_skips_only_what_windows_itself_refuses() {
        let hub = TempProject::new();
        let state_dir = hub.0.join(".multiverse");
        fs::create_dir_all(&state_dir).unwrap();
        let old_log = state_dir.join("routing.log");
        let old_lock = state_dir.join("routing.log.lock");
        let line = encode_versioned(WHEN, 1, "message", &[("body", "\"legacy\"")]).unwrap();
        fs::write(&old_log, format!("{line}\n")).unwrap();
        fs::write(&old_lock, b"").unwrap();
        let original = fs::metadata(&old_lock).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&old_lock, readonly).unwrap();
        let skipped = migrate_hub_mail(&hub.0);
        fs::set_permissions(&old_lock, original).unwrap();
        assert_eq!(skipped.unwrap(), state_dir);
        assert!(!state_dir.join("mail").exists());
        assert!(!is_tombstone(&old_log));

        fs::remove_file(&old_lock).unwrap();
        let elsewhere = TempProject::new();
        link(&elsewhere.0, &old_lock);
        migrate_hub_mail(&hub.0).unwrap_err();
        assert!(!state_dir.join("mail").exists());
        unlink(&old_lock);
    }

    // Revert note: returning legacy path or empty success on a missing mail/ dir fails the error assertion.
    #[test]
    fn tombstone_without_mail_dir_reports_clear_error() {
        let hub = TempProject::new();
        let state_dir = hub.0.join(".multiverse");
        fs::create_dir_all(&state_dir).unwrap();
        let old_log = state_dir.join("routing.log");
        write_tombstone(&old_log).unwrap();

        let err = mail_dir(&hub.0, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!is_forked_hub_log_error(&err), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("tombstone") && msg.contains("mail"), "{msg}");

        let migrate_err = migrate_hub_mail(&hub.0).unwrap_err();
        assert_eq!(migrate_err.kind(), io::ErrorKind::InvalidData);

        let lock_err = ProjectLog::new_for_project(&hub.0, true)
            .lock()
            .unwrap_err();
        assert!(matches!(lock_err, LogError::Io(ref e) if e.kind() == io::ErrorKind::InvalidData));
    }

    // Revert note: breaking pre-migration legacy compatibility fails the pre-migration read/write assertions.
    #[test]
    fn old_layout_reads_and_writes_work_before_migration() {
        let hub = TempProject::new();
        let legacy_writer = ProjectLog::new_for_project(&hub.0, false);
        legacy_writer
            .append_versioned(WHEN, "message", &[("body", "\"one\"")])
            .unwrap();
        legacy_writer
            .append_versioned(WHEN, "message", &[("body", "\"two\"")])
            .unwrap();

        // Pre-migration reads resolve the legacy file without migrating.
        let resolved = routing_log_path(&hub.0, true).unwrap();
        assert_eq!(resolved, hub.0.join(".multiverse/routing.log"));
        let records = index::records(&resolved, Selector::All).unwrap();
        assert_eq!(records.len(), 2);
        assert!(!hub.0.join(".multiverse/mail").exists());

        // First hub-aware write migrates once and preserves all prior records.
        let hub_log = ProjectLog::new_for_project(&hub.0, true);
        let third = hub_log
            .append_versioned(WHEN, "message", &[("body", "\"three\"")])
            .unwrap();
        assert_eq!(third.seq, Some(3));
        let post = routing_log_path(&hub.0, true).unwrap();
        assert_eq!(post, hub.0.join(".multiverse/mail/routing.log"));
        let all = index::records(&post, Selector::All).unwrap();
        assert_eq!(all.len(), 3);
        assert!(is_tombstone(&hub.0.join(".multiverse/routing.log")));
    }

    // Revert note: skipping post-rename tombstone completion breaks the crash-recovery assertion.
    #[test]
    fn crash_after_rename_before_tombstone_recovers_idempotently() {
        let hub = TempProject::new();
        let state_dir = hub.0.join(".multiverse");
        let mail = state_dir.join("mail");
        fs::create_dir_all(&mail).unwrap();
        let line = encode_versioned(WHEN, 1, "message", &[("body", "\"moved\"")]).unwrap();
        fs::write(mail.join("routing.log"), format!("{line}\n")).unwrap();
        fs::write(state_dir.join("routing.log.lock"), b"").unwrap();

        assert_eq!(mail_dir(&hub.0, true).unwrap(), mail);
        assert_eq!(migrate_hub_mail(&hub.0).unwrap(), mail);
        assert!(is_tombstone(&state_dir.join("routing.log")));
        assert!(mail.join("routing.log.lock").is_file());
    }

    // Revert note: treating an empty mode-0600 leftover as a fork (or leaving
    // it at 0600) fails the restored-tombstone assertions.
    #[test]
    fn empty_legacy_log_beside_mail_is_restored_to_tombstone_mode() {
        let hub = TempProject::new();
        let state = hub.0.join(".multiverse");
        let mail = state.join("mail");
        fs::create_dir_all(&mail).unwrap();
        fs::write(mail.join("routing.log"), b"migrated\n").unwrap();
        fs::write(state.join("routing.log.lock"), b"").unwrap();
        let legacy = state.join("routing.log");
        fs::write(&legacy, b"").unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                fs::symlink_metadata(&legacy).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(!is_tombstone(&legacy));

        assert_eq!(mail_dir(&hub.0, true).unwrap(), mail);
        assert_eq!(migrate_hub_mail(&hub.0).unwrap(), mail);
        assert!(is_tombstone(&legacy));
        assert_eq!(fs::read(mail.join("routing.log")).unwrap(), b"migrated\n");
    }

    // Revert note: choosing mail/ despite a recreated legacy log hides the fork and makes these error assertions fail.
    #[test]
    fn crash_after_rename_with_recreated_legacy_log_reports_fork() {
        let hub = TempProject::new();
        let state = hub.0.join(".multiverse");
        let mail = state.join("mail");
        fs::create_dir_all(&mail).unwrap();
        let legacy = state.join("routing.log");
        fs::write(&legacy, b"migrated history\n").unwrap();
        fs::write(state.join("routing.log.lock"), b"").unwrap();
        fs::rename(&legacy, mail.join("routing.log")).unwrap();
        // An old binary recreates the legacy file before the tombstone is written.
        fs::write(&legacy, b"new legacy history\n").unwrap();
        for result in [mail_dir(&hub.0, true), migrate_hub_mail(&hub.0)] {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(is_forked_hub_log_error(&error), "{error}");
            let message = error.to_string();
            assert!(message.contains("forked hub routing logs"), "{message}");
            assert!(message.contains("reconcile both logs"), "{message}");
        }
        assert!(ProjectLog::new_for_project(&hub.0, true).lock().is_err());
        assert_eq!(fs::read(&legacy).unwrap(), b"new legacy history\n");
        assert_eq!(
            fs::read(mail.join("routing.log")).unwrap(),
            b"migrated history\n"
        );
    }

    // Revert note: discarding write_tombstone's result turns this failed crash-recovery write into success.
    #[test]
    fn post_rename_recovery_propagates_tombstone_write_failure() {
        let hub = TempProject::new();
        let state = hub.0.join(".multiverse");
        let mail = state.join("mail");
        fs::create_dir_all(&mail).unwrap();
        let error = finish_post_rename_migration(
            &state.join("routing.log.lock"),
            &state.join("missing-parent/routing.log"),
            &mail,
            &mail.join("routing.log.lock"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    // -- Card 20261221-b-75433e: routing history damage ------------------

    fn routing_records(log: &ProjectLog) -> Vec<LogRecord> {
        index::records(log.path(), Selector::All)
            .unwrap()
            .iter()
            .filter_map(|record| record.parse().ok())
            .collect()
    }

    #[test]
    fn a_complete_record_without_a_newline_is_completed_not_quarantined() {
        let versioned = encode_versioned(WHEN, 7, "update", &[("project", "p")]).unwrap();
        for tail in [
            versioned,
            encode_versioned(WHEN, 8, "result", &[("task", "t9")]).unwrap(),
        ] {
            let _ = take_torn_warnings();
            let project = TempProject::in_target();
            let log = project.log();
            log.append(&result_line("t1")).unwrap();
            let mut before = fs::read(log.path()).unwrap();
            before.extend_from_slice(tail.as_bytes());
            fs::write(log.path(), &before).unwrap();
            let readable_before = index::records(log.path(), Selector::All).unwrap().len();
            assert_eq!(readable_before, 2, "readers see the tail before the append");

            log.append(&result_line("t2")).unwrap();

            assert!(torn_sidecars(log.path()).is_empty(), "{tail}");
            assert!(take_torn_warnings().is_empty(), "{tail}");
            let mut expected = before.clone();
            expected.push(b'\n');
            expected.extend_from_slice(result_line("t2").as_bytes());
            expected.push(b'\n');
            assert_eq!(fs::read(log.path()).unwrap(), expected, "{tail}");
            let lines = index::records(log.path(), Selector::All).unwrap();
            assert_eq!(lines.len(), 3, "{tail}");
            assert_eq!(lines[1].bytes, format!("{tail}\n").into_bytes());
            let tasks: Vec<_> = routing_records(&log)
                .iter()
                .filter_map(|record| record.fields.get("task").cloned())
                .collect();
            assert!(tasks.contains(&"t1".to_string()) && tasks.contains(&"t2".to_string()));
            // The rebuilt fingerprint agrees with the completed file.
            assert!(index::high_water_seq(log.path()).unwrap().is_some());
        }
    }

    #[test]
    fn a_torn_tail_is_quarantined_byte_exact_and_never_joins_the_next_record() {
        let versioned = encode_versioned(WHEN, 7, "update", &[("project", "p")]).unwrap();
        for fragment in [
            // A versioned record cut short: its checksum no longer matches.
            versioned.as_bytes()[..versioned.len() - 3].to_vec(),
            // Even plausible whole legacy TSV is not self-verifying.
            format!("{WHEN}\tevent=dispatch").into_bytes(),
            format!("{WHEN}\tevent=dispatch\ttask=t9\tbranch=main").into_bytes(),
            // Unknown schemas are not self-verifying to this reader.
            {
                let prefix = format!("{WHEN}\tv=2\tseq=9\tevent=update");
                format!("{prefix}\tcrc32={}", crc32_hex(prefix.as_bytes())).into_bytes()
            },
            // A legacy record cut inside its timestamp, and one before `event`.
            b"2026-11-02T12:0".to_vec(),
            format!("{WHEN}\ttask=t9\tev").into_bytes(),
            // Invalid UTF-8.
            b"2026-11-02T12:00:00+00:00\tevent=dispatch\ttask=\xff".to_vec(),
        ] {
            let _ = take_torn_warnings();
            let project = TempProject::in_target();
            let log = project.log();
            log.append(&result_line("t1")).unwrap();
            let complete = fs::read(log.path()).unwrap();
            let mut before = complete.clone();
            before.extend_from_slice(&fragment);
            fs::write(log.path(), &before).unwrap();

            log.append(&result_line("t2")).unwrap();

            let sidecars = torn_sidecars(log.path());
            assert_eq!(sidecars.len(), 1, "{fragment:?}");
            assert_eq!(fs::read(&sidecars[0]).unwrap(), fragment);
            let mut expected = complete.clone();
            expected.extend_from_slice(result_line("t2").as_bytes());
            expected.push(b'\n');
            assert_eq!(fs::read(log.path()).unwrap(), expected, "{fragment:?}");
            assert_eq!(routing_records(&log).len(), 2);
            assert_eq!(take_torn_warnings().len(), 1);
        }
    }

    #[test]
    fn mail_tsv_is_quarantined_and_only_complete_telemetry_objects_are_completed() {
        let project = TempProject::in_target();
        let cases: [(&str, AppendKind, &[u8], bool); 4] = [
            (
                "events",
                AppendKind::MailEvents,
                b"2026-12-18T00:00:00Z\tevent=delivered",
                false,
            ),
            (
                "events-torn",
                AppendKind::MailEvents,
                b"2026-12-18T00:0",
                false,
            ),
            (
                "telemetry.jsonl",
                AppendKind::QueueTelemetry,
                br#"{"event":"queued","task":"t1"}"#,
                true,
            ),
            (
                "telemetry-torn.jsonl",
                AppendKind::QueueTelemetry,
                br#"{"event":"queued","ta"#,
                false,
            ),
        ];
        for (name, kind, tail, complete) in cases {
            let _ = take_torn_warnings();
            let path = project.0.join(name);
            fs::write(&path, tail).unwrap();
            let mut file = OpenOptions::new()
                .read(true)
                .append(true)
                .open(&path)
                .unwrap();
            append_complete_lines_for(&mut file, &path, &["next"], kind).unwrap();
            let after = fs::read(&path).unwrap();
            if complete {
                let mut expected = tail.to_vec();
                expected.extend_from_slice(b"\nnext\n");
                assert_eq!(after, expected, "{name}");
                assert!(torn_sidecars(&path).is_empty(), "{name}");
            } else {
                assert_eq!(after, b"next\n", "{name}");
                assert_eq!(fs::read(&torn_sidecars(&path)[0]).unwrap(), tail);
                assert_eq!(take_torn_warnings().len(), 1, "{name}");
            }
        }
    }

    #[test]
    fn publication_failures_preserve_the_source_and_clean_up_temp_files() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                SIDECAR_FAIL_AT.with(|slot| slot.set(None));
            }
        }
        for step in [SidecarStep::Publish, SidecarStep::DirectorySync] {
            for kind in [
                AppendKind::Routing,
                AppendKind::MailEvents,
                AppendKind::QueueTelemetry,
            ] {
                let project = TempProject::in_target();
                let path = project.0.join("log");
                let source = b"complete\nunterminated fragment";
                fs::write(&path, source).unwrap();
                let mut file = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&path)
                    .unwrap();
                SIDECAR_FAIL_AT.with(|slot| slot.set(Some(step)));
                let restore = Restore;
                assert!(append_complete_lines_for(&mut file, &path, &["next"], kind).is_err());
                drop(restore);
                assert_eq!(fs::read(&path).unwrap(), source);
                let sidecars = torn_sidecars(&path);
                assert_eq!(
                    sidecars.len(),
                    usize::from(step == SidecarStep::DirectorySync)
                );
                for sidecar in &sidecars {
                    assert_eq!(fs::read(sidecar).unwrap(), b"unterminated fragment");
                    assert_mode(sidecar, 0o600);
                }
                assert_eq!(
                    fs::read_dir(&project.0).unwrap().count(),
                    1 + sidecars.len(),
                    "no temp file survives"
                );
            }
        }
    }

    #[test]
    fn future_crlf_final_sequence_reserves_high_water_and_preserves_offsets() {
        let project = TempProject::in_target();
        let log = project.log();
        let future = format!("{WHEN}\tv=2\tevent=update\tseq=5000\r\n");
        fs::create_dir_all(log.path().parent().unwrap()).unwrap();
        fs::write(log.path(), &future).unwrap();
        let records = index::records(log.path(), Selector::All).unwrap();
        assert_eq!(records[0].bytes, future.as_bytes());
        assert_eq!(records[0].entry.seq, Some(5000));
        assert_eq!(records[0].entry.length, future.len() as u64);
        assert_eq!(records[0].parse().unwrap_err().seq, Some(5000));
        let appended = log.append_versioned(WHEN, "update", &[]).unwrap();
        assert_eq!(appended.seq, Some(5001));
        let records = index::records(log.path(), Selector::All).unwrap();
        assert_eq!(records[1].entry.offset, future.len() as u64);
    }

    #[test]
    fn crlf_lines_read_as_their_lf_equivalent() {
        let versioned = encode_versioned(WHEN, 3, "update", &[("project", "p")]).unwrap();
        let record = parse(&format!("{versioned}\r\n")).unwrap();
        assert_eq!(record, parse(&versioned).unwrap());
        let legacy = parse(&format!("{WHEN}\ttask=t1\tevent=result\r\n")).unwrap();
        assert_eq!(legacy.event(), "result");
        assert_eq!(legacy.fields["task"], "t1");
        // Only a whole `\r\n` terminator is normalized: a stray `\r` inside
        // a versioned record still fails its checksum.
        assert!(parse(&format!("{versioned}\r")).is_err());

        // The selectors match a legacy CRLF line by its normalized event,
        // and the CRLF records fold beside LF ones.
        let project = TempProject::in_target();
        let log = project.log();
        let text = format!(
            "{WHEN}\ttask=t1\tevent=dispatch\r\n{versioned}\r\n{}\n",
            result_line("t1")
        );
        fs::create_dir_all(log.path().parent().unwrap()).unwrap();
        fs::write(log.path(), text).unwrap();
        let tasks = index::records(log.path(), Selector::Tasks).unwrap();
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().all(|record| record.parse().is_ok()));
        assert_eq!(
            index::records(log.path(), Selector::Updates).unwrap().len(),
            1
        );
        assert!(history_warnings(
            log.path(),
            &index::records(log.path(), Selector::All).unwrap()
        )
        .is_empty());
    }

    #[test]
    fn a_future_schema_version_is_skipped_with_a_warning_not_damage() {
        let future =
            parse(&format!("{WHEN}\tv=2\tseq=4\tevent=update\tcrc32=00000000")).unwrap_err();
        assert!(future.future_version, "{future:?}");
        assert_eq!(future.seq, Some(4));
        for version in ["", "0", "1x", "-2", "two"] {
            let damaged = parse(&format!(
                "{WHEN}\tv={version}\tseq=4\tevent=update\tcrc32=00000000"
            ))
            .unwrap_err();
            assert!(!damaged.future_version, "v={version}");
        }
        assert!(
            !parse(&format!("{WHEN}\tseq=4\tevent=update"))
                .unwrap_err()
                .future_version
        );

        let project = TempProject::in_target();
        let log = project.log();
        log.append(&result_line("t1")).unwrap();
        let mut text = fs::read_to_string(log.path()).unwrap();
        text.push_str(&format!(
            "{WHEN}\tv=3\tseq=50\tevent=update\tcrc32=00000000\n"
        ));
        text.push_str("2026-11-02T12:00:00+00:00\tv=1\tseq=51\tevent=update\tcrc32=00000000\n");
        fs::write(log.path(), text).unwrap();
        let warnings = history_warnings(
            log.path(),
            &index::records(log.path(), Selector::All).unwrap(),
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        let path = log.path().display().to_string();
        assert!(warnings[0].contains(&path) && warnings[0].contains("line 2"));
        assert!(warnings[0].contains("newer schema"), "{}", warnings[0]);
        assert!(warnings[1].contains("line 3") && warnings[1].contains("damaged"));
        // The next sequence never reuses one a skipped record already holds.
        let appended = log.append_versioned(WHEN, "update", &[]).unwrap();
        assert_eq!(appended.seq, Some(52));
    }

    #[test]
    fn unreadable_history_refusal_names_full_path_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join(".multiverse/routing.log");
        fs::create_dir_all(&path).unwrap();
        let error = read_history(&path).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "routing history unreadable: {}: is a directory; inspect {}; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history)",
                path.display(), path.display()
            )
        );
        assert!(path.is_dir());
    }

    #[test]
    fn read_history_tells_unreadable_apart_from_empty() {
        let project = TempProject::in_target();
        let log = project.log();
        assert_eq!(read_history(log.path()).unwrap().bytes, b"");
        assert_eq!(probe_history(log.path()), Ok(false));
        assert_eq!(check_history(&project.0), Ok(Vec::new()));
        let dir = log.path().parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        fs::write(log.path(), b"").unwrap();
        assert_eq!(read_history(log.path()).unwrap().bytes, b"");
        assert_eq!(probe_history(log.path()), Ok(true));
        fs::remove_file(log.path()).unwrap();

        let target = dir.join("elsewhere.log");
        fs::write(&target, format!("{}\n", result_line("t1"))).unwrap();
        let other_dir = dir.join("elsewhere");
        fs::create_dir(&other_dir).unwrap();
        for (setup, expect) in [
            (0, "is a directory"),
            (1, "is a symlink"),
            (2, "is a symlink"),
            // Windows words it in the language of the system.
            (
                3,
                if cfg!(windows) {
                    "(os error 32)"
                } else {
                    "ermission denied"
                },
            ),
        ] {
            let _ = fs::remove_file(log.path());
            let _ = fs::remove_dir(log.path());
            let mut unreadable = None;
            match setup {
                0 => fs::create_dir(log.path()).unwrap(),
                1 => link(&target, log.path()),
                2 => link(&other_dir, log.path()),
                _ => {
                    fs::write(log.path(), b"").unwrap();
                    unreadable = Unreadable::new(log.path());
                    if unreadable.is_none() {
                        // A privileged user reads mode 000 anyway; nothing to
                        // assert about a denial that cannot happen here.
                        eprintln!("skipping mode-000 case: running with read override");
                        continue;
                    }
                }
            }
            let error = read_history(log.path()).unwrap_err();
            assert_eq!(error.path, log.path(), "case {setup}");
            assert!(error.reason.contains(expect), "case {setup}: {error}");
            assert!(error
                .to_string()
                .contains(&log.path().display().to_string()));
            assert!(probe_history(log.path()).is_err(), "case {setup}");
            assert_eq!(
                check_history(&project.0).unwrap_err(),
                error,
                "case {setup}"
            );
            drop(unreadable);
        }
    }

    /// The probe and the read are one open: a symlink swapped in after
    /// the descriptor is vetted is never followed, and the bytes come from
    /// the file that was checked. Revert check: probe the path, then
    /// reopen it by name to read (the old `probe_history` followed by
    /// `LogSnapshot::read(path)`), and the swapped-in target's record is
    /// what this read returns.
    #[test]
    fn read_history_reads_the_vetted_descriptor_not_a_swapped_in_symlink() {
        let project = TempProject::in_target();
        let log = project.log();
        let dir = log.path().parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        let original = format!("{}\n", result_line("t1"));
        fs::write(log.path(), &original).unwrap();
        let target = dir.join("elsewhere.log");
        fs::write(&target, format!("{}\n", result_line("t2"))).unwrap();
        let swap_target = target.clone();
        AFTER_HISTORY_OPEN.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path: &Path| {
                let staged = path.with_extension("swap");
                link(&swap_target, &staged);
                // Windows does not rename a folder, which a junction is, over
                // a file.
                #[cfg(windows)]
                fs::remove_file(path).unwrap();
                fs::rename(&staged, path).unwrap();
            }));
        });
        let snapshot = read_history(log.path()).unwrap();
        assert_eq!(snapshot.bytes, original.as_bytes());
        assert!(fs::symlink_metadata(log.path())
            .unwrap()
            .file_type()
            .is_symlink());
        // The swapped-in symlink is refused by the next read, unfollowed.
        let error = read_history(log.path()).unwrap_err();
        assert!(error.reason.contains("is a symlink"), "{error}");
    }

    /// A FIFO at `routing.log` is refused as non-regular without the open
    /// blocking on a writer that never comes. Windows has no FIFO in a folder:
    /// its pipes have names of their own.
    #[cfg(unix)]
    #[test]
    fn read_history_refuses_a_fifo_without_blocking() {
        let project = TempProject::in_target();
        let log = project.log();
        fs::create_dir_all(log.path().parent().unwrap()).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(log.path())
            .status()
            .unwrap()
            .success());
        let error = read_history(log.path()).unwrap_err();
        assert!(error.reason.contains("not a regular file"), "{error}");
    }

    #[test]
    fn writers_refuse_a_symlinked_routing_log() {
        let project = TempProject::in_target();
        let log = project.log();
        let dir = log.path().parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("elsewhere.log");
        fs::write(&target, b"").unwrap();
        link(&target, log.path());
        let error = log.append(&result_line("t1")).unwrap_err();
        assert!(matches!(error, LogError::Io(_)), "{error:?}");
        assert_eq!(
            fs::read(&target).unwrap(),
            b"",
            "nothing appended through it"
        );
    }
}
